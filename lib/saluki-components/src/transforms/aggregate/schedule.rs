//! Pure, deterministic state machine for aligned metric aggregation interval transitions.
//!
//! When metric aggregation interval rules change at runtime, switching a metric immediately from an old
//! bucket width `w_old` to a new width `w_new` can produce overlapping buckets on the epoch grid (for
//! example, an open 10-second bucket `[70, 80)` alongside a newly opened 15-second bucket `[60, 75)`).
//!
//! [`IntervalSchedule`] avoids overlaps and odd-shaped buckets by scheduling each transition to take effect
//! at the earliest future timestamp `cutover > now` that is a common multiple (`lcm`) of every interval
//! participating in the change. Because all supported override intervals divide 60 seconds, any transition
//! where the default interval also divides 60 completes within at most 60 seconds.

use std::num::NonZeroU64;

#[cfg(test)]
use saluki_common::collections::find_matching_prefix;
use saluki_error::GenericError;

use super::lanes::{sort_and_validate_metric_intervals, MetricAggregationInterval};

/// Outcome of calling [`IntervalSchedule::schedule_update`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum UpdateAction {
    /// The new rules are identical to the currently active rules; no transition is pending.
    NoChange,
    /// The new rules reverted a previously pending transition back to the currently active rules.
    CancelledPending,
    /// A transition to the new rules is scheduled to take effect at `cutover` (Unix seconds).
    Scheduled { cutover: u64 },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PendingTransition {
    target: Vec<MetricAggregationInterval>,
    cutover: u64,
}

/// Deterministic schedule for active and pending prefix-based aggregation interval rules.
///
/// ## Invariants
/// - `active` and `pending.target` are always sorted by `metric_prefix`, non-overlapping, and use
///   supported positive-divisor-of-60 intervals.
/// - Whenever `pending` is `Some(p)`, `p.target != self.active`, and `p.cutover` is divisible by every
///   interval that could change between `self.active` and `p.target`.
/// - Superseding updates arriving before `p.cutover` replace `pending` directly against `self.active`,
///   coalescing multiple rapid updates into a single clean transition without visiting intermediate widths.
#[derive(Clone, Debug)]
pub(super) struct IntervalSchedule {
    default_interval: NonZeroU64,
    active: Vec<MetricAggregationInterval>,
    pending: Option<PendingTransition>,
}

impl IntervalSchedule {
    /// Creates a new schedule from an already-sorted, validated rule set.
    pub(super) fn from_validated(default_interval: NonZeroU64, active: Vec<MetricAggregationInterval>) -> Self {
        debug_assert!(active.windows(2).all(|pair| {
            pair[0].metric_prefix < pair[1].metric_prefix && !pair[1].metric_prefix.starts_with(&pair[0].metric_prefix)
        }));
        Self {
            default_interval,
            active,
            pending: None,
        }
    }

    /// Creates a new schedule from an initial rule set, sorting and validating the rules.
    #[cfg(test)]
    pub(super) fn new(
        default_interval: NonZeroU64, mut initial_rules: Vec<MetricAggregationInterval>,
    ) -> Result<Self, GenericError> {
        sort_and_validate_metric_intervals(&mut initial_rules)?;
        Ok(Self::from_validated(default_interval, initial_rules))
    }

    /// Returns the currently active sorted rule set.
    pub(super) fn active_rules(&self) -> &[MetricAggregationInterval] {
        &self.active
    }

    /// Returns the cutover timestamp of a pending transition, if one is scheduled.
    #[cfg(test)]
    pub(super) fn pending_cutover(&self) -> Option<u64> {
        self.pending.as_ref().map(|p| p.cutover)
    }

    /// Advances the schedule to `now` (Unix seconds).
    ///
    /// If a pending transition has `cutover <= now`, promotes `pending.target` to `active` and returns
    /// `Some(cutover)`. Otherwise returns `None`.
    pub(super) fn advance(&mut self, now: u64) -> Option<u64> {
        let should_promote = self.pending.as_ref().is_some_and(|p| now >= p.cutover);
        if should_promote {
            let pending = self.pending.take().expect("checked above");
            self.active = pending.target;
            Some(pending.cutover)
        } else {
            None
        }
    }

    /// Schedules a transition to `next_rules` observed at `now` (Unix seconds).
    ///
    /// Advances any already-elapsed pending transition first so `self.active` reflects the rules in effect
    /// at `now`. Returns `(promoted_cutover, action)` where `promoted_cutover` is `Some(cutover)` if a prior
    /// transition was promoted before scheduling the new update.
    ///
    /// If `next_rules` is invalid, returns `Err` without modifying any pending transition (though an
    /// already-elapsed transition at `<= now` is still promoted because its cutover has passed).
    pub(super) fn schedule_update(
        &mut self, now: u64, mut next_rules: Vec<MetricAggregationInterval>,
    ) -> Result<(Option<u64>, UpdateAction), GenericError> {
        let promoted = self.advance(now);
        sort_and_validate_metric_intervals(&mut next_rules)?;

        if next_rules == self.active {
            let action = if self.pending.take().is_some() {
                UpdateAction::CancelledPending
            } else {
                UpdateAction::NoChange
            };
            return Ok((promoted, action));
        }

        let period = transition_alignment_period(self.default_interval, &self.active, &next_rules);
        let cutover = next_strict_multiple(now, period);
        self.pending = Some(PendingTransition {
            target: next_rules,
            cutover,
        });

        Ok((promoted, UpdateAction::Scheduled { cutover }))
    }

    /// Pure lookup of the effective interval for `metric_name` at `timestamp`.
    #[cfg(test)]
    pub(super) fn interval_for(&self, metric_name: &str, timestamp: u64) -> NonZeroU64 {
        let rules = match &self.pending {
            Some(pending) if timestamp >= pending.cutover => pending.target.as_slice(),
            _ => self.active.as_slice(),
        };

        find_matching_prefix(rules, metric_name, |rule| rule.metric_prefix.as_str())
            .map(|rule| rule.interval_seconds)
            .unwrap_or(self.default_interval)
    }
}

/// Computes the smallest positive alignment period (in seconds) that divides every interval participating
/// in a transition from `active` to `target`.
///
/// Both `active` and `target` must be sorted by `metric_prefix` and non-overlapping. Any rule that appears
/// with the exact same `(metric_prefix, interval_seconds)` in both slices cannot change interval for any
/// matching metric (because non-overlapping prefixes guarantee a unique match), so its interval is excluded
/// from the least common multiple.
fn transition_alignment_period(
    default_interval: NonZeroU64, active: &[MetricAggregationInterval], target: &[MetricAggregationInterval],
) -> NonZeroU64 {
    let mut period: u64 = 1;
    let mut default_involved = false;

    let mut i = 0;
    let mut j = 0;
    while i < active.len() && j < target.len() {
        match active[i].metric_prefix.cmp(&target[j].metric_prefix) {
            std::cmp::Ordering::Equal => {
                if active[i].interval_seconds != target[j].interval_seconds {
                    period = lcm_saturating(period, active[i].interval_seconds.get());
                    period = lcm_saturating(period, target[j].interval_seconds.get());
                }
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => {
                // Prefix removed (or replaced by a different prefix): metrics matching it may fall back to
                // `default_interval` or match a newly added rule.
                period = lcm_saturating(period, active[i].interval_seconds.get());
                default_involved = true;
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                // Prefix added: metrics matching it may have previously used `default_interval` or a removed rule.
                period = lcm_saturating(period, target[j].interval_seconds.get());
                default_involved = true;
                j += 1;
            }
        }
    }

    while i < active.len() {
        period = lcm_saturating(period, active[i].interval_seconds.get());
        default_involved = true;
        i += 1;
    }

    while j < target.len() {
        period = lcm_saturating(period, target[j].interval_seconds.get());
        default_involved = true;
        j += 1;
    }

    if default_involved {
        period = lcm_saturating(period, default_interval.get());
    }

    NonZeroU64::new(period).expect("lcm of positive integers is non-zero")
}

/// Returns the smallest multiple of `period` strictly greater than `now` (saturating at `u64::MAX`).
fn next_strict_multiple(now: u64, period: NonZeroU64) -> u64 {
    let p = u128::from(period.get());
    let next = (u128::from(now) / p + 1) * p;
    u64::try_from(next).unwrap_or(u64::MAX)
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

fn lcm_saturating(a: u64, b: u64) -> u64 {
    if a == 0 || b == 0 {
        return 0;
    }
    let g = gcd(a, b);
    let result = u128::from(a / g) * u128::from(b);
    u64::try_from(result).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::transforms::aggregate::align_to_bucket_start;

    const SUPPORTED_INTERVALS: &[u64] = &[1, 2, 3, 4, 5, 6, 10, 12, 15, 20, 30, 60];

    fn rule(prefix: &str, interval_seconds: u64) -> MetricAggregationInterval {
        MetricAggregationInterval {
            metric_prefix: prefix.to_string(),
            interval_seconds: NonZeroU64::new(interval_seconds).expect("non-zero"),
        }
    }

    fn nz(v: u64) -> NonZeroU64 {
        NonZeroU64::new(v).expect("non-zero")
    }

    #[test]
    fn unchanged_rules_do_not_inflate_transition_period() {
        // `a.` is unchanged at 4s; only `b.` is added at 5s (default 10s).
        // Period should be lcm(10, 5) = 10s, NOT lcm(10, 4, 5) = 20s.
        let mut schedule = IntervalSchedule::new(nz(10), vec![rule("a.", 4)]).unwrap();
        let (promoted, action) = schedule
            .schedule_update(61, vec![rule("a.", 4), rule("b.", 5)])
            .unwrap();
        assert_eq!(promoted, None);
        assert_eq!(action, UpdateAction::Scheduled { cutover: 70 });
    }

    #[test]
    fn superseding_update_before_cutover_coalesces_to_single_transition() {
        // Active: 5s. At t=61, request 15s (cutover=75). At t=64 (before 75), request 30s (cutover=90).
        // Metric must go directly 5s -> 30s at t=90 and never visit 15s.
        let mut schedule = IntervalSchedule::new(nz(10), vec![rule("req.", 5)]).unwrap();
        let (_, action1) = schedule.schedule_update(61, vec![rule("req.", 15)]).unwrap();
        assert_eq!(action1, UpdateAction::Scheduled { cutover: 75 });

        let (promoted, action2) = schedule.schedule_update(64, vec![rule("req.", 30)]).unwrap();
        assert_eq!(promoted, None);
        assert_eq!(action2, UpdateAction::Scheduled { cutover: 90 });

        for t in 61..90 {
            assert_eq!(schedule.interval_for("req.latency", t), nz(5), "at t={t}");
        }
        assert_eq!(schedule.advance(90), Some(90));
        for t in 90..=150 {
            assert_eq!(schedule.interval_for("req.latency", t), nz(30), "at t={t}");
        }
    }

    #[test]
    fn reverting_before_cutover_cancels_pending_transition() {
        let mut schedule = IntervalSchedule::new(nz(10), vec![rule("req.", 5)]).unwrap();
        let (_, action1) = schedule.schedule_update(61, vec![rule("req.", 30)]).unwrap();
        assert_eq!(action1, UpdateAction::Scheduled { cutover: 90 });

        let (promoted, action2) = schedule.schedule_update(70, vec![rule("req.", 5)]).unwrap();
        assert_eq!(promoted, None);
        assert_eq!(action2, UpdateAction::CancelledPending);
        assert_eq!(schedule.pending_cutover(), None);
        assert_eq!(schedule.interval_for("req.latency", 95), nz(5));
    }

    #[test]
    fn same_prefix_interval_change_does_not_involve_default_interval() {
        // Default is 10s, but `req.` changes 3s -> 6s (neither added nor removed).
        // Period should be lcm(3, 6) = 6s, not lcm(10, 3, 6) = 30s.
        let mut schedule = IntervalSchedule::new(nz(10), vec![rule("req.", 3)]).unwrap();
        let (_, action) = schedule.schedule_update(61, vec![rule("req.", 6)]).unwrap();
        assert_eq!(action, UpdateAction::Scheduled { cutover: 66 });
    }

    fn arb_interval() -> impl Strategy<Value = u64> {
        prop::sample::select(SUPPORTED_INTERVALS)
    }

    /// Generates a valid non-overlapping rule set over a fixed disjoint prefix vocabulary.
    fn arb_rule_set() -> impl Strategy<Value = Vec<MetricAggregationInterval>> {
        let prefixes = ["a.", "b.", "c.", "d."];
        prop::collection::vec(prop::option::of(arb_interval()), prefixes.len()).prop_map(move |choices| {
            prefixes
                .iter()
                .zip(choices)
                .filter_map(|(prefix, maybe_w)| maybe_w.map(|w| rule(prefix, w)))
                .collect()
        })
    }

    proptest! {
        /// For any valid rule transition with a divisor-of-60 default interval:
        /// 1. `cutover` is strictly after `now` and within at most 60 seconds.
        /// 2. For every metric name, `cutover` is aligned to both its old and new bucket grids.
        #[test]
        fn property_cutover_is_bounded_and_aligned_for_all_metrics(
            default_interval in arb_interval(),
            active in arb_rule_set(),
            target in arb_rule_set(),
            now in 60u64..100_000,
        ) {
            let mut schedule = IntervalSchedule::new(nz(default_interval), active).unwrap();
            let (_, action) = schedule.schedule_update(now, target).unwrap();

            if let UpdateAction::Scheduled { cutover } = action {
                prop_assert!(cutover > now);
                prop_assert!(cutover - now <= 60, "cutover {cutover} - now {now} exceeded 60s");

                for metric in ["a.x", "b.x", "c.x", "d.x", "other.x"] {
                    let w_old = schedule.interval_for(metric, now);
                    let w_new = schedule.interval_for(metric, cutover);
                    if w_old != w_new {
                        prop_assert_eq!(cutover % w_old.get(), 0, "not aligned to old width {}", w_old);
                        prop_assert_eq!(cutover % w_new.get(), 0, "not aligned to new width {}", w_new);
                    }
                }
            }
        }

        /// Over an arbitrary sequence of runtime rule updates at monotonic timestamps, stepping second-by-second
        /// through time produces an exact tiling of non-overlapping, gap-free, properly aligned buckets for
        /// every metric, and never produces an odd-shaped bucket.
        #[test]
        fn property_arbitrary_update_sequence_tiles_timeline_cleanly(
            default_interval in arb_interval(),
            initial in arb_rule_set(),
            // Sequence of (delta_secs, next_rules)
            updates in prop::collection::vec((0u64..90, arb_rule_set()), 1..8),
        ) {
            let mut schedule = IntervalSchedule::new(nz(default_interval), initial).unwrap();
            let metrics = ["a.m", "b.m", "c.m", "d.m", "unmatched.m"];

            // Build the absolute schedule of updates starting at t = 120.
            let mut update_events = Vec::with_capacity(updates.len());
            let mut t_cursor = 120u64;
            for (delta, rules) in updates {
                t_cursor += delta;
                update_events.push((t_cursor, rules));
            }
            let end_time = t_cursor + 120;

            let mut per_metric_buckets: Vec<Vec<(u64, u64)>> = vec![Vec::new(); metrics.len()];
            let mut next_update = 0;

            for t in 120..=end_time {
                // Apply all updates that arrive at second `t`.
                while next_update < update_events.len() && update_events[next_update].0 == t {
                    let (_, ref rules) = update_events[next_update];
                    schedule.schedule_update(t, rules.clone()).unwrap();
                    next_update += 1;
                }
                schedule.advance(t);

                for (idx, metric) in metrics.iter().enumerate() {
                    let w = schedule.interval_for(metric, t);
                    let start = align_to_bucket_start(t, w);
                    let end = start + w.get();
                    let bucket = (start, end);
                    let history = &mut per_metric_buckets[idx];
                    if history.last() != Some(&bucket) {
                        history.push(bucket);
                    }
                }
            }

            // Every metric's emitted buckets must form an exact contiguous tiling with no overlaps and no gaps.
            for (idx, history) in per_metric_buckets.iter().enumerate() {
                for pair in history.windows(2) {
                    let (s1, e1) = pair[0];
                    let (s2, e2) = pair[1];
                    prop_assert!(s1 < e1 && s2 < e2);
                    prop_assert_eq!(
                        e1, s2,
                        "metric {} had gap or overlap between [{}, {}) and [{}, {})",
                        metrics[idx], s1, e1, s2, e2
                    );
                    prop_assert!(
                        SUPPORTED_INTERVALS.contains(&(e1 - s1)),
                        "metric {} had odd-shaped bucket [{}, {})",
                        metrics[idx], s1, e1
                    );
                }
            }
        }

        /// If a second update arrives before the first update's cutover, the metric never observes the
        /// intermediate interval; it transitions directly from `w0` to `w2` (or stays on `w0` if `w2 == w0`).
        #[test]
        fn property_rapid_superseding_update_skips_intermediate_interval(
            default_interval in arb_interval(),
            w0 in arb_interval(),
            w1 in arb_interval(),
            w2 in arb_interval(),
            t1 in 60u64..10_000,
            offset_fraction in 0u64..100,
        ) {
            prop_assume!(w0 != w1 && w1 != w2);

            let mut schedule = IntervalSchedule::new(nz(default_interval), vec![rule("req.", w0)]).unwrap();
            let (_, action1) = schedule.schedule_update(t1, vec![rule("req.", w1)]).unwrap();
            let UpdateAction::Scheduled { cutover: cutover1 } = action1 else {
                unreachable!("w0 != w1 must schedule a transition");
            };

            // Pick a second update time strictly before `cutover1`.
            let span = cutover1 - t1;
            let t2 = t1 + (offset_fraction % span);
            let (promoted, action2) = schedule.schedule_update(t2, vec![rule("req.", w2)]).unwrap();
            prop_assert_eq!(promoted, None);

            let end_time = match action2 {
                UpdateAction::Scheduled { cutover } => cutover + 60,
                UpdateAction::CancelledPending => cutover1 + 60,
                UpdateAction::NoChange => unreachable!("pending transition was active"),
            };

            let mut observed_widths = Vec::new();
            for t in t1..=end_time {
                schedule.advance(t);
                let w = schedule.interval_for("req.count", t).get();
                if observed_widths.last() != Some(&w) {
                    observed_widths.push(w);
                }
            }

            if w0 == w2 {
                prop_assert_eq!(observed_widths, vec![w0]);
            } else {
                prop_assert_eq!(observed_widths, vec![w0, w2]);
            }
        }
    }
}
