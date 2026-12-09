use std::{num::NonZeroU64, time::Duration};

use saluki_common::collections::{find_matching_prefix, sort_and_validate_non_overlapping_prefixes, PrefixTableError};
use saluki_core::data_model::event::metric::Metric;
#[cfg(test)]
use saluki_core::topology::{interconnect::BufferedDispatcher, EventsBuffer};
use saluki_error::GenericError;
use saluki_transform_kernels::aggregate::FlushCursor;

use super::{
    config::HistogramConfiguration,
    schedule::{IntervalSchedule, UpdateAction},
    telemetry::{FlushCounts, Telemetry},
    AggregateContextSnapshotEntry, AggregationState, InsertResult,
};

/// An aggregation-window override selected by metric-name prefix.
///
/// A metric name that starts with `metric_prefix` is aggregated into an `interval_seconds`-wide window instead of
/// the transform's default window. Matching is case-sensitive, and because prefixes must not overlap, at most one
/// rule can match a given metric name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetricAggregationInterval {
    /// Case-sensitive metric-name prefix used for matching.
    ///
    /// Must be non-empty. Rules whose prefixes overlap, where one starts with the other, are rejected when the
    /// transform is built, since the intended match would be ambiguous.
    pub metric_prefix: String,

    /// Aggregation window length in seconds: one of 1, 2, 3, 4, 5, 6, 10, 12, 15, 20, 30, or 60.
    pub interval_seconds: NonZeroU64,
}

pub(super) struct CompiledMetricInterval {
    metric_prefix: String,
    lane_index: usize,
}

pub(super) fn sort_and_validate_metric_intervals(rules: &mut [MetricAggregationInterval]) -> Result<(), GenericError> {
    sort_and_validate_non_overlapping_prefixes(rules, |rule| rule.metric_prefix.as_str()).map_err(
        |error| match error {
            PrefixTableError::EmptyPrefix => {
                GenericError::msg("metric aggregation intervals must use non-empty metric prefixes")
            }
            PrefixTableError::OverlappingPrefixes { shorter, longer } => GenericError::msg(format!(
                "metric aggregation interval prefixes {:?} and {:?} overlap",
                shorter, longer
            )),
        },
    )?;

    for rule in rules.iter() {
        if !60u64.is_multiple_of(rule.interval_seconds.get()) {
            return Err(GenericError::msg(concat!(
                "metric aggregation interval durations must be positive divisors of 60: ",
                "1, 2, 3, 4, 5, 6, 10, 12, 15, 20, 30, or 60 seconds"
            )));
        }
    }

    Ok(())
}

// ScalarPoints holds four inline points and grows by doubling when merging new timestamps.
// Count the full heap capacity after a spill: the inline storage remains part of the enclosing struct.
pub(super) fn scalar_heap_point_capacity(point_count: usize) -> usize {
    if point_count <= 4 {
        0
    } else {
        point_count.checked_next_power_of_two().unwrap_or(usize::MAX)
    }
}

pub(super) struct AggregationLanes {
    schedule: IntervalSchedule,
    metric_intervals: Vec<CompiledMetricInterval>,
    pub(super) states: Vec<AggregationState>,
    counter_expiration: Option<Duration>,
    hist_config: HistogramConfiguration,
    telemetry: Telemetry,
    pub(super) context_limit: usize,
    retained_contexts: usize,
    /// Tracks whether the context limit has been breached. Starts out as `false`. Set to `true` on the first dropped
    /// metric. Reset to `false` when the context count drops below the limit during flush.
    context_limit_breached: bool,
}

impl AggregationLanes {
    pub(super) fn new(
        default_interval: NonZeroU64, metric_intervals: &[MetricAggregationInterval], context_limit: usize,
        counter_expiration: Option<Duration>, hist_config: HistogramConfiguration, telemetry: Telemetry,
    ) -> Self {
        let schedule = IntervalSchedule::from_validated(default_interval, metric_intervals.to_vec());

        // Index 0 is always the default lane; override intervals are appended as distinct lanes.
        let mut states = vec![AggregationState::new(
            default_interval,
            counter_expiration,
            hist_config.clone(),
            telemetry.clone(),
        )];
        let compiled_intervals = Self::compile_rules_into_lanes(
            schedule.active_rules(),
            &mut states,
            counter_expiration,
            &hist_config,
            &telemetry,
        );

        Self {
            schedule,
            metric_intervals: compiled_intervals,
            states,
            counter_expiration,
            hist_config,
            telemetry,
            context_limit,
            retained_contexts: 0,
            context_limit_breached: false,
        }
    }

    fn compile_rules_into_lanes(
        rules: &[MetricAggregationInterval], states: &mut Vec<AggregationState>, counter_expiration: Option<Duration>,
        hist_config: &HistogramConfiguration, telemetry: &Telemetry,
    ) -> Vec<CompiledMetricInterval> {
        let mut compiled_intervals = Vec::with_capacity(rules.len());
        for rule in rules {
            let lane_index = match states
                .iter()
                .position(|state| state.core.bucket_width_secs() == rule.interval_seconds)
            {
                Some(index) => index,
                None => {
                    let index = states.len();
                    states.push(AggregationState::new(
                        rule.interval_seconds,
                        counter_expiration,
                        hist_config.clone(),
                        telemetry.clone(),
                    ));
                    index
                }
            };
            compiled_intervals.push(CompiledMetricInterval {
                metric_prefix: rule.metric_prefix.clone(),
                lane_index,
            });
        }
        compiled_intervals
    }

    /// Schedules a live update to the metric aggregation interval rules, aligned to the next common
    /// bucket boundary after `now`.
    pub(super) fn schedule_metric_intervals(
        &mut self, now: u64, next_rules: Vec<MetricAggregationInterval>,
    ) -> Result<UpdateAction, GenericError> {
        let (promoted, action) = self.schedule.schedule_update(now, next_rules)?;
        if let Some(cutover) = promoted {
            self.apply_promoted_rules(cutover);
        }
        Ok(action)
    }

    /// Advances the interval schedule to `now` and activates any pending transition whose cutover has elapsed.
    pub(super) fn advance_schedule(&mut self, now: u64) {
        if let Some(cutover) = self.schedule.advance(now) {
            self.apply_promoted_rules(cutover);
        }
    }

    fn apply_promoted_rules(&mut self, cutover: u64) {
        let compiled = Self::compile_rules_into_lanes(
            self.schedule.active_rules(),
            &mut self.states,
            self.counter_expiration,
            &self.hist_config,
            &self.telemetry,
        );
        self.metric_intervals = compiled;

        // Mark any contexts in lanes that no longer own their metric name as retired at `cutover`.
        // Their in-flight buckets ending at `<= cutover` will still flush cleanly on the next tick,
        // while idle zero-value counters past `cutover` are suppressed and the context is evicted.
        let metric_intervals = &self.metric_intervals;
        for (lane_index, state) in self.states.iter_mut().enumerate() {
            if state.is_empty() {
                continue;
            }
            let migrated: Vec<_> = state
                .core
                .context_keys()
                .filter(|ctx| Self::lane_index_for_name(metric_intervals, ctx.name()) != lane_index)
                .cloned()
                .collect();
            for ctx in migrated {
                state.retire_context_at(&ctx, cutover);
            }
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.states.iter().all(AggregationState::is_empty)
    }

    #[cfg(test)]
    pub(super) fn retained_contexts(&self) -> usize {
        self.retained_contexts
    }

    pub(super) fn snapshot_contexts(&self) -> Vec<AggregateContextSnapshotEntry> {
        let mut snapshot = Vec::with_capacity(self.retained_contexts);
        for state in &self.states {
            state.append_context_snapshot(&mut snapshot);
        }
        snapshot
    }

    fn lane_index_for_name(metric_intervals: &[CompiledMetricInterval], metric_name: &str) -> usize {
        if metric_intervals.is_empty() {
            return 0;
        }

        find_matching_prefix(metric_intervals, metric_name, |rule| rule.metric_prefix.as_str())
            .map(|rule| rule.lane_index)
            .unwrap_or(0)
    }

    fn lane_index_for_metric(&self, metric: &Metric) -> usize {
        Self::lane_index_for_name(&self.metric_intervals, metric.context().name())
    }

    #[cfg(test)]
    fn interval_for_metric(&self, metric: &Metric) -> NonZeroU64 {
        self.states[self.lane_index_for_metric(metric)].core.bucket_width_secs()
    }

    pub(super) fn insert(&mut self, timestamp: u64, metric: Metric) -> bool {
        self.advance_schedule(timestamp);
        let lane_index = self.lane_index_for_metric(&metric);
        let allow_new_context = self.retained_contexts < self.context_limit;

        match self.states[lane_index].insert_into(timestamp, metric, allow_new_context) {
            InsertResult::InsertedNew => {
                self.retained_contexts += 1;
                saluki_antithesis::always_le!(
                    self.retained_contexts,
                    self.context_limit,
                    "aggregate context map within context_limit",
                    { "len": self.retained_contexts, "limit": self.context_limit }
                );
                true
            }
            InsertResult::UpdatedExisting => true,
            InsertResult::Dropped => {
                self.context_limit_breached = true;
                false
            }
        }
    }

    pub(super) fn context_limit(&self) -> usize {
        self.context_limit
    }

    pub(super) fn lane_count(&self) -> usize {
        self.states.len()
    }

    pub(super) fn lane(&self, lane_index: usize) -> &AggregationState {
        &self.states[lane_index]
    }

    pub(super) fn lane_mut(&mut self, lane_index: usize) -> &mut AggregationState {
        &mut self.states[lane_index]
    }

    pub(super) fn sync_retained_contexts(&mut self) {
        self.retained_contexts = self.states.iter().map(|state| state.core.len()).sum();
        if self.context_limit_breached && self.retained_contexts < self.context_limit {
            self.context_limit_breached = false;
        }
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn insert_during_flush(
        &mut self, active_lane: usize, cursor: &mut FlushCursor, counts: &mut FlushCounts, timestamp: u64,
        metric: Metric,
    ) -> Result<bool, Metric> {
        self.advance_schedule(timestamp);
        let lane_index = self.lane_index_for_metric(&metric);
        let remaining_capacity = self.context_limit.saturating_sub(self.retained_contexts);

        let result = if lane_index == active_lane {
            self.states[active_lane].insert_during_flush_into(cursor, counts, timestamp, metric, remaining_capacity)?
        } else {
            if !self.states[lane_index].core.contains_context(metric.context())
                && remaining_capacity == 0
                && !cursor.is_done()
            {
                return Err(metric);
            }
            self.states[lane_index].insert_into(timestamp, metric, remaining_capacity > 0)
        };

        self.sync_retained_contexts();

        match result {
            InsertResult::InsertedNew => {
                saluki_antithesis::always_le!(
                    self.retained_contexts,
                    self.context_limit,
                    "aggregate context map within context_limit",
                    { "len": self.retained_contexts, "limit": self.context_limit }
                );
                Ok(true)
            }
            InsertResult::UpdatedExisting => Ok(true),
            InsertResult::Dropped => {
                self.context_limit_breached = true;
                Ok(false)
            }
        }
    }

    pub(super) fn complete_lane_flush(&mut self, lane_index: usize, cursor: FlushCursor, success: bool) {
        if success {
            self.states[lane_index].core.finish_flush(cursor);
        } else {
            self.states[lane_index].core.abort_flush(cursor);
        }
        self.sync_retained_contexts();
    }

    pub(super) fn finish_flush_period(&mut self, counts: &FlushCounts, success: bool) {
        if success {
            self.telemetry.record_last_flush_counts(counts);
        }
        let overflow_contexts = self.states.iter().map(|state| state.core.overflow_contexts()).sum();
        let overflow_capacity_bytes = self
            .states
            .iter()
            .map(|state| state.core.overflow_capacity_bytes())
            .sum();
        self.telemetry
            .record_overflow_stats(overflow_contexts, overflow_capacity_bytes);
        self.sync_retained_contexts();
    }

    #[cfg(test)]
    pub(super) async fn flush(
        &mut self, current_time: u64, flush_open_buckets: bool, dispatcher: &mut BufferedDispatcher<'_, EventsBuffer>,
    ) -> Result<(), GenericError> {
        self.advance_schedule(current_time);
        let mut flush_counts = FlushCounts::default();
        for state in self.states.iter_mut().filter(|state| !state.is_empty()) {
            state
                .flush_into(current_time, flush_open_buckets, dispatcher, &mut flush_counts)
                .await?;
        }
        self.finish_flush_period(&flush_counts, true);
        Ok(())
    }

    pub(super) fn context_limit_breached(&self) -> bool {
        self.context_limit_breached
    }
}

#[cfg(test)]
mod tests {
    use saluki_core::data_model::event::metric::MetricValues;
    use smallvec::SmallVec;

    use super::*;
    use crate::transforms::aggregate::{align_to_bucket_start, AggregateMetricType};

    const BUCKET_WIDTH_SECS: NonZeroU64 = NonZeroU64::new(10).expect("not zero");

    fn metric_interval(metric_prefix: impl Into<String>, interval_seconds: u64) -> MetricAggregationInterval {
        MetricAggregationInterval {
            metric_prefix: metric_prefix.into(),
            interval_seconds: NonZeroU64::new(interval_seconds).expect("test interval must be non-zero"),
        }
    }

    #[test]
    fn scalar_heap_estimate_matches_smallvec_growth() {
        // Mirror ScalarPoints' storage to check both the spill boundary and geometric capacity growth.
        let mut points = SmallVec::<[(Option<NonZeroU64>, f64); 4]>::new();
        for count in 0..=257 {
            let actual_heap_capacity = if points.spilled() { points.capacity() } else { 0 };
            assert_eq!(
                scalar_heap_point_capacity(count),
                actual_heap_capacity,
                "point count {count}"
            );
            points.push((NonZeroU64::new(count as u64 + 1), 1.0));
        }
        assert_eq!(scalar_heap_point_capacity(usize::MAX), usize::MAX);
    }

    #[test]
    fn metric_interval_rules_are_compiled_for_binary_search() {
        let mut rules = (0..10_000)
            .rev()
            .map(|index| metric_interval(format!("metric.{index:05}."), 5))
            .collect::<Vec<_>>();

        sort_and_validate_metric_intervals(&mut rules).expect("non-overlapping rules should compile");
        let state = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &rules,
            10,
            None,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        assert_eq!(
            state
                .interval_for_metric(&Metric::gauge("metric.09999.requests", 1.0))
                .get(),
            5
        );
        assert_eq!(
            state.interval_for_metric(&Metric::gauge("unmatched.requests", 1.0)),
            BUCKET_WIDTH_SECS
        );
    }

    #[test]
    fn metric_interval_rules_reject_unsupported_intervals() {
        for interval_seconds in [7, 11, 59, 61, u64::MAX] {
            let mut rules = vec![metric_interval("requests.", interval_seconds)];

            let error = sort_and_validate_metric_intervals(&mut rules).expect_err("invalid intervals must fail");
            assert!(error.to_string().contains("positive divisors of 60"));
        }
    }

    #[test]
    fn metric_interval_rules_accept_exactly_the_supported_widths() {
        for interval_seconds in 1..=120 {
            let mut rules = vec![metric_interval("requests.", interval_seconds)];
            let accepted = sort_and_validate_metric_intervals(&mut rules).is_ok();
            assert_eq!(
                accepted,
                [1, 2, 3, 4, 5, 6, 10, 12, 15, 20, 30, 60].contains(&interval_seconds)
            );
        }
    }

    #[test]
    fn metric_interval_rules_reject_overlapping_prefixes() {
        let mut rules = vec![metric_interval("requests.api.", 5), metric_interval("requests.", 10)];

        let error = sort_and_validate_metric_intervals(&mut rules).expect_err("overlapping prefixes must fail");
        assert!(error.to_string().contains("overlap"));
    }

    #[test]
    fn context_snapshot_includes_every_interval_lane() {
        let rules = vec![metric_interval("fast.", 1)];
        let mut state = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &rules,
            10,
            None,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        assert!(state.insert(61, Metric::gauge("fast.requests", 1.0)));
        assert!(state.insert(61, Metric::counter("ordinary.requests", 2.0)));

        let mut snapshot = state.snapshot_contexts();
        snapshot.sort_by(|left, right| left.context().name().cmp(right.context().name()));
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot[0].context().name(), "fast.requests");
        assert_eq!(snapshot[0].metric_type(), AggregateMetricType::Gauge);
        assert_eq!(snapshot[1].context().name(), "ordinary.requests");
        assert_eq!(snapshot[1].metric_type(), AggregateMetricType::Counter);
    }

    #[test]
    fn rules_with_the_same_interval_share_a_lane() {
        let rules = vec![
            metric_interval("default.", 10),
            metric_interval("first.", 5),
            metric_interval("second.", 5),
        ];
        let state = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &rules,
            10,
            None,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        assert_eq!(state.states.len(), 2);
    }

    proptest::proptest! {
        #[test]
        fn property_test_interval_routing_and_bucket_alignment(
            rule_interval in proptest::sample::select(vec![1u64, 2, 3, 4, 5, 6, 10, 12, 15, 20, 30, 60]),
            timestamp in 60u64..100_000,
            matches_rule in proptest::bool::ANY,
        ) {
            let rules = vec![metric_interval("matched.", rule_interval)];
            let mut state = AggregationLanes::new(
                BUCKET_WIDTH_SECS,
                &rules,
                10,
                None,
                HistogramConfiguration::default(),
                Telemetry::noop(),
            );
            let name = if matches_rule { "matched.metric" } else { "ordinary.metric" };
            let metric = Metric::gauge(name, 1.0);
            let context = metric.context().clone();

            assert!(state.insert(timestamp, metric));

            let selected_interval = if matches_rule {
                NonZeroU64::new(rule_interval).unwrap()
            } else {
                BUCKET_WIDTH_SECS
            };
            assert_eq!(state.retained_contexts(), 1);
            let lane = state
                .states
                .iter_mut()
                .find(|lane| lane.core.bucket_width_secs() == selected_interval)
                .expect("selected interval lane must exist");
            assert!(lane.core.contains_context(&context));

            let mut cursor = lane.core.begin_flush(timestamp, true);
            let mut flushed = Vec::new();
            lane.core.flush_chunk(
                &mut cursor,
                16,
                |_| {},
                |_, _, _| {},
                |m| {
                    flushed.push(m);
                    None
                },
            );
            lane.core.finish_flush(cursor);
            let expected_bucket = align_to_bucket_start(timestamp, selected_interval);
            assert_eq!(flushed.len(), 1);
            assert!(matches!(
                flushed[0].values(),
                MetricValues::Gauge(points)
                    if points.into_iter().next().and_then(|(ts, _)| ts.map(NonZeroU64::get))
                        == Some(expected_bucket)
            ));
        }
    }
}
