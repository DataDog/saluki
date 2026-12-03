//! Pure synchronous metric aggregation kernel (`AggregateCore`).
//!
//! Accumulates incoming metrics into fixed-width time buckets, merges samples per context, synthesizes zero-value
//! buckets for idle counters until expiration, expands histograms into configured scalar statistics and optional
//! distributions, and converts counters to rates on flush.

use std::{num::NonZeroU64, time::Duration};

use ddsketch::DDSketch;
use hashbrown::{hash_map::Entry, HashMap};
use saluki_core::data_model::event::metric::{
    context::Context, Metric, MetricMetadata, MetricValues, ScalarPoints, SketchPoints,
};
use smallvec::SmallVec;
use stringtheory::MetaString;
use tracing::{debug, trace};

use crate::histogram::{HistogramConfiguration, HistogramStatistic};

/// The shape of metric values retained by [`AggregateCore`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AggregateMetricType {
    /// Counter values.
    Counter,

    /// Rate values.
    Rate,

    /// Gauge values.
    Gauge,

    /// Set values.
    Set,

    /// Histogram values.
    Histogram,

    /// Distribution values.
    Distribution,
}

impl From<&MetricValues> for AggregateMetricType {
    fn from(values: &MetricValues) -> Self {
        match values {
            MetricValues::Counter(_) => Self::Counter,
            MetricValues::Rate(_, _) => Self::Rate,
            MetricValues::Gauge(_) => Self::Gauge,
            MetricValues::Set(_) => Self::Set,
            MetricValues::Histogram(_) => Self::Histogram,
            MetricValues::Distribution(_) => Self::Distribution,
        }
    }
}

/// A retained metric context and its small aggregation metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AggregateContextSnapshotEntry {
    context: Context,
    metric_type: AggregateMetricType,
}

impl AggregateContextSnapshotEntry {
    /// Creates a new snapshot entry.
    pub fn new(context: Context, metric_type: AggregateMetricType) -> Self {
        Self { context, metric_type }
    }

    /// Returns the retained metric context.
    pub fn context(&self) -> &Context {
        &self.context
    }

    /// Returns the shape of the retained metric values.
    pub fn metric_type(&self) -> AggregateMetricType {
        self.metric_type
    }

    /// Creates a snapshot entry for tests and benchmarks.
    pub fn for_test(context: Context, metric_type: AggregateMetricType) -> Self {
        Self::new(context, metric_type)
    }
}

/// One retained context entry inside [`AggregateCore`].
#[derive(Clone)]
struct AggregatedMetric<M = ()> {
    /// Accumulated metric values across open and closed buckets.
    values: MetricValues,

    /// Metric metadata (such as unit and origin).
    metadata: MetricMetadata,

    /// Wall-clock timestamp of the most recent sample merged into this entry.
    last_seen: u64,

    /// Caller-defined per-context attachment (for example, an origin telemetry handle).
    attachment: M,
}

impl<M> AggregatedMetric<M> {
    fn merge(&mut self, timestamp: u64, values: MetricValues, metadata: MetricMetadata) {
        self.last_seen = timestamp;
        self.values.merge(values);

        // The first non-empty unit wins and persists until the entry is removed.
        if self.metadata.unit.is_empty() {
            self.metadata.unit = metadata.unit;
        }
    }
}

/// Outcome of inserting a metric into [`AggregateCore`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InsertResult {
    /// A new context entry was created.
    InsertedNew,
    /// The metric was merged into an existing context entry.
    UpdatedExisting,
    /// Creating a new context was disallowed by the caller's budget or `context_limit`.
    Dropped,
}

/// Precomputed flush window parameters for a single flush pass.
struct FlushWindow {
    /// Flush values with timestamp `<= split_timestamp`.
    split_timestamp: u64,
    /// Current flush timestamp.
    current_time: u64,
    /// Counter expiration duration in seconds (`0` disables keep-alive).
    counter_expire_secs: u64,
    /// Zero-value counter buckets synthesized for idle counters since the last flush.
    zero_value_buckets: SmallVec<[(u64, MetricValues); 4]>,
}

/// Opaque cursor that drives a chunked flush pass over [`AggregateCore`].
///
/// Create a cursor with [`AggregateCore::begin_flush`], advance it with [`AggregateCore::flush_chunk`],
/// and finalize the pass with [`AggregateCore::finish_flush`]. Callers may drop the mutable borrow on
/// [`AggregateCore`] between chunks (for example, to await downstream dispatch or interleave inserts).
pub struct FlushCursor {
    window: FlushWindow,
    keys: Vec<Context>,
    next_index: usize,
}

type RetiredWindowsMap = HashMap<Context, SmallVec<[(u64, u64); 1]>, foldhash::quality::RandomState>;

/// Pure synchronous metric aggregation state machine.
pub struct AggregateCore<M = ()> {
    contexts: HashMap<Context, AggregatedMetric<M>, foldhash::quality::RandomState>,
    /// Half-open `[cutover_out, returned_at)` windows during which a context belonged to another interval lane.
    ///
    /// Empty outside active interval transitions. An open window `(cutover_out, u64::MAX)` means the context
    /// currently belongs to another lane and should expire once empty. Zero-value counter buckets whose start
    /// falls inside any recorded window are suppressed so lanes never emit overlapping idle zeros even if a
    /// context bounces out of a lane and back before a flush occurs.
    retired_windows: RetiredWindowsMap,
    contexts_remove_buf: Vec<Context>,
    flush_keys_buf: Vec<Context>,
    context_limit: usize,
    bucket_width_secs: NonZeroU64,
    counter_expire_secs: Option<NonZeroU64>,
    last_flush: u64,
    hist_config: HistogramConfiguration,
    context_limit_breached: bool,
}

impl AggregateCore<()> {
    /// Inserts `metric` into the aggregation state at `timestamp`.
    ///
    /// Returns `false` if inserting a new context would exceed `context_limit`.
    pub fn insert(&mut self, timestamp: u64, metric: Metric) -> bool {
        self.insert_with(timestamp, metric, |_, _| ())
    }

    /// Flushes all closed buckets (or all buckets when `flush_open_buckets` is `true`) into `on_metric`.
    pub fn flush_into(&mut self, current_time: u64, flush_open_buckets: bool, mut on_metric: impl FnMut(Metric)) {
        let window = self.prepare_flush(current_time, flush_open_buckets);
        let bucket_width_secs = self.bucket_width_secs;
        let hist_config = self.hist_config.clone();

        let retired_windows = &self.retired_windows;

        for (context, am) in self.contexts.iter_mut() {
            let retired = if retired_windows.is_empty() {
                None
            } else {
                retired_windows.get(context).map(|w| w.as_slice())
            };
            let (closed_values, should_remove) = extract_closed_values(am, &window, retired);
            if let Some(closed_values) = closed_values {
                expand_flushed_metric(
                    context.clone(),
                    closed_values,
                    am.metadata.clone(),
                    bucket_width_secs,
                    &hist_config,
                    &mut on_metric,
                );
            }
            if should_remove {
                self.contexts_remove_buf.push(context.clone());
            }
        }

        self.finish_flush_inner(current_time, |_, _, _| {});
    }
}

impl<M> AggregateCore<M> {
    /// Returns the size in bytes of one retained context value entry inside `AggregateCore`.
    pub const fn entry_size_bytes() -> usize {
        std::mem::size_of::<AggregatedMetric<M>>()
    }

    /// Creates a new `AggregateCore`.
    pub fn new(
        bucket_width_secs: NonZeroU64, context_limit: usize, counter_expiration: Option<Duration>,
        hist_config: HistogramConfiguration,
    ) -> Self {
        let counter_expire_secs = counter_expiration.map(|d| d.as_secs()).and_then(NonZeroU64::new);

        Self {
            contexts: HashMap::default(),
            retired_windows: HashMap::default(),
            contexts_remove_buf: Vec::new(),
            flush_keys_buf: Vec::new(),
            context_limit,
            bucket_width_secs,
            counter_expire_secs,
            last_flush: 0,
            hist_config,
            context_limit_breached: false,
        }
    }

    /// Marks `context` as having migrated to another interval lane at `cutover`.
    ///
    /// If `context` already has an open retirement window, its earlier start is preserved.
    pub fn retire_context_at(&mut self, context: &Context, cutover: u64) {
        let windows = self.retired_windows.entry(context.clone()).or_default();
        if windows.last().is_some_and(|(_, end)| *end == u64::MAX) {
            return;
        }
        windows.push((cutover, u64::MAX));
    }

    /// Returns `true` if any retired-context windows are currently tracked.
    pub fn has_retired_windows(&self) -> bool {
        !self.retired_windows.is_empty()
    }

    /// Returns `true` when no contexts are retained.
    pub fn is_empty(&self) -> bool {
        self.contexts.is_empty()
    }

    /// Returns the number of currently retained contexts.
    pub fn len(&self) -> usize {
        self.contexts.len()
    }

    /// Returns the configured maximum number of retained contexts.
    pub fn context_limit(&self) -> usize {
        self.context_limit
    }

    /// Returns the configured bucket width in seconds.
    pub fn bucket_width_secs(&self) -> NonZeroU64 {
        self.bucket_width_secs
    }

    /// Returns the configured histogram aggregation settings.
    pub fn hist_config(&self) -> &HistogramConfiguration {
        &self.hist_config
    }

    /// Returns `true` if a metric was dropped due to `context_limit` since the last recovery.
    pub fn context_limit_breached(&self) -> bool {
        self.context_limit_breached
    }

    /// Returns `true` if `context` is currently retained.
    pub fn contains_context(&self, context: &Context) -> bool {
        self.contexts.contains_key(context)
    }

    /// Returns a reference to the retained metric values for `context`, if present.
    pub fn values(&self, context: &Context) -> Option<&MetricValues> {
        self.contexts.get(context).map(|am| &am.values)
    }

    /// Returns an iterator over all currently retained contexts.
    pub fn context_keys(&self) -> impl Iterator<Item = &Context> {
        self.contexts.keys()
    }

    /// Appends a snapshot of all currently retained contexts and their metric types into `snapshot`.
    pub fn append_context_snapshot(&self, snapshot: &mut Vec<AggregateContextSnapshotEntry>) {
        snapshot.extend(self.contexts.iter().map(|(context, aggregated)| {
            AggregateContextSnapshotEntry::new(context.clone(), AggregateMetricType::from(&aggregated.values))
        }));
    }

    /// Returns a snapshot of all currently retained contexts and their metric types.
    pub fn snapshot_contexts(&self) -> Vec<AggregateContextSnapshotEntry> {
        let mut snapshot = Vec::with_capacity(self.contexts.len());
        self.append_context_snapshot(&mut snapshot);
        snapshot
    }

    /// Inserts `metric` at `timestamp`, invoking `on_new_context` only when creating a new context entry.
    ///
    /// Returns `false` if inserting a new context would exceed `context_limit`.
    pub fn insert_with(
        &mut self, timestamp: u64, metric: Metric, on_new_context: impl FnOnce(&Context, &MetricValues) -> M,
    ) -> bool {
        let allow_new_context = self.contexts.len() < self.context_limit;
        match self.insert_with_budget(timestamp, metric, allow_new_context, on_new_context) {
            InsertResult::InsertedNew => {
                saluki_antithesis::always_le!(
                    self.contexts.len(),
                    self.context_limit,
                    "aggregate context map within context_limit",
                    { "len": self.contexts.len(), "limit": self.context_limit }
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

    /// Inserts `metric` at `timestamp` with caller-controlled admission for new contexts.
    ///
    /// Existing contexts are always updated; new contexts are admitted only when `allow_new_context` is `true`.
    pub fn insert_with_budget(
        &mut self, timestamp: u64, metric: Metric, allow_new_context: bool,
        on_new_context: impl FnOnce(&Context, &MetricValues) -> M,
    ) -> InsertResult {
        let (context, mut values, metadata) = metric.into_parts();
        let bucket_ts = align_to_bucket_start(timestamp, self.bucket_width_secs);
        values.collapse_non_timestamped(bucket_ts);

        trace!(
            bucket_ts,
            kind = values.as_str(),
            "Inserting metric into aggregation state."
        );

        let was_empty = self.contexts.is_empty();

        match self.contexts.entry(context) {
            Entry::Occupied(mut entry) => {
                if !self.retired_windows.is_empty() {
                    if let Some(windows) = self.retired_windows.get_mut(entry.key()) {
                        if let Some((start, end)) = windows.last_mut().filter(|(_, end)| *end == u64::MAX) {
                            if bucket_ts <= *start {
                                windows.pop();
                            } else {
                                *end = bucket_ts;
                            }
                        }
                        if windows.is_empty() {
                            self.retired_windows.remove(entry.key());
                        }
                    }
                }
                entry.get_mut().merge(timestamp, values, metadata);
                InsertResult::UpdatedExisting
            }
            Entry::Vacant(entry) => {
                if !allow_new_context {
                    return InsertResult::Dropped;
                }

                let attachment = on_new_context(entry.key(), &values);

                entry.insert(AggregatedMetric {
                    values,
                    metadata,
                    last_seen: timestamp,
                    attachment,
                });

                // An empty state has no counters to keep alive; reset `last_flush` so a newly inserted counter
                // never synthesizes zero buckets from before it existed.
                if was_empty {
                    self.last_flush = 0;
                }

                InsertResult::InsertedNew
            }
        }
    }

    /// Begins a chunked flush pass over retained contexts.
    pub fn begin_flush(&mut self, current_time: u64, flush_open_buckets: bool) -> FlushCursor {
        let window = self.prepare_flush(current_time, flush_open_buckets);
        let mut keys = std::mem::take(&mut self.flush_keys_buf);
        keys.clear();
        keys.extend(self.contexts.keys().cloned());

        FlushCursor {
            window,
            keys,
            next_index: 0,
        }
    }

    /// Processes up to `max_entries` retained contexts from `cursor`.
    ///
    /// For each context with closed bucket values, invokes `on_closed` with the raw closed values before expansion,
    /// then invokes `on_metric` for each expanded output metric. Returns `true` while more contexts remain in `cursor`.
    pub fn flush_chunk(
        &mut self, cursor: &mut FlushCursor, max_entries: usize, mut on_closed: impl FnMut(&MetricValues),
        mut on_metric: impl FnMut(Metric),
    ) -> bool {
        let limit = max_entries.max(1);
        let end = cursor.next_index.saturating_add(limit).min(cursor.keys.len());
        let bucket_width_secs = self.bucket_width_secs;
        let hist_config = &self.hist_config;

        for context in &cursor.keys[cursor.next_index..end] {
            if let Some(am) = self.contexts.get_mut(context) {
                let retired = if self.retired_windows.is_empty() {
                    None
                } else {
                    self.retired_windows.get(context).map(|w| w.as_slice())
                };
                let (closed_values, should_remove) = extract_closed_values(am, &cursor.window, retired);
                if let Some(closed_values) = closed_values {
                    on_closed(&closed_values);
                    expand_flushed_metric(
                        context.clone(),
                        closed_values,
                        am.metadata.clone(),
                        bucket_width_secs,
                        hist_config,
                        &mut on_metric,
                    );
                }
                if should_remove {
                    self.contexts_remove_buf.push(context.clone());
                }
            }
        }

        cursor.next_index = end;
        cursor.next_index < cursor.keys.len()
    }

    /// Completes a chunked flush pass, removing expired contexts that remain empty, shrinking storage, and recording
    /// the flush timestamp.
    pub fn finish_flush(&mut self, mut cursor: FlushCursor, on_removed: impl FnMut(&Context, &MetricValues, M)) {
        cursor.keys.clear();
        self.flush_keys_buf = cursor.keys;
        self.finish_flush_inner(cursor.window.current_time, on_removed);

        let target_keys_capacity = self.contexts.len().max(256);
        self.flush_keys_buf.shrink_to(target_keys_capacity);
    }

    /// Prepares a flush pass over retained contexts, computing the split timestamp and idle-counter zero buckets.
    fn prepare_flush(&mut self, current_time: u64, flush_open_buckets: bool) -> FlushWindow {
        self.contexts_remove_buf.clear();
        let bucket_width_secs = self.bucket_width_secs;
        let counter_expire_secs = self.counter_expire_secs.map(|d| d.get()).unwrap_or(0);

        let split_timestamp = if flush_open_buckets {
            u64::MAX
        } else {
            align_to_bucket_start(current_time, bucket_width_secs).saturating_sub(1)
        };

        let mut zero_value_buckets = SmallVec::<[(u64, MetricValues); 4]>::new();
        if self.last_flush != 0 {
            let start = align_to_bucket_start(self.last_flush, bucket_width_secs);

            saluki_antithesis::always_ge!(
                current_time,
                self.last_flush,
                "aggregate flush wall-clock did not move backward",
                { "current_time": current_time, "last_flush": self.last_flush }
            );
            saluki_antithesis::always_le!(
                current_time.saturating_sub(self.last_flush) / bucket_width_secs.get(),
                10_000,
                "aggregate zero-value bucket span bounded across a flush",
                {
                    "current_time": current_time,
                    "last_flush": self.last_flush,
                    "bucket_width_secs": bucket_width_secs.get()
                }
            );

            for bucket_start in (start..current_time).step_by(bucket_width_secs.get() as usize) {
                if is_bucket_closed(current_time, bucket_start, bucket_width_secs, flush_open_buckets) {
                    zero_value_buckets.push((bucket_start, MetricValues::counter((bucket_start, 0.0))));
                }
            }

            saluki_antithesis::sometimes!(
                !zero_value_buckets.is_empty(),
                "aggregate flush generated zero-value counter buckets",
                { "count": zero_value_buckets.len() }
            );
        }

        debug!(timestamp = current_time, "Flushing buckets.");

        FlushWindow {
            split_timestamp,
            current_time,
            counter_expire_secs,
            zero_value_buckets,
        }
    }

    fn finish_flush_inner(&mut self, current_time: u64, mut on_removed: impl FnMut(&Context, &MetricValues, M)) {
        let contexts_len_before = self.contexts.len();
        for context in self.contexts_remove_buf.drain(..) {
            // Re-check emptiness so samples inserted between flush chunks are never dropped.
            if self.contexts.get(&context).is_some_and(|am| am.values.is_empty()) {
                self.retired_windows.remove(&context);
                if let Some(am) = self.contexts.remove(&context) {
                    on_removed(&context, &am.values, am.attachment);
                }
            }
        }
        if !self.retired_windows.is_empty() {
            let next_zero_start = align_to_bucket_start(current_time, self.bucket_width_secs);
            self.retired_windows.retain(|_, windows| {
                windows.retain(|(_, end)| *end > next_zero_start);
                !windows.is_empty()
            });
        }
        let contexts_len_after = self.contexts.len();

        let contexts_delta = contexts_len_before.saturating_sub(contexts_len_after);
        let target_contexts_capacity = contexts_len_after.saturating_add(contexts_delta / 2);
        self.contexts.shrink_to(target_contexts_capacity);

        if self.context_limit_breached && self.contexts.len() < self.context_limit {
            self.context_limit_breached = false;
        }

        self.last_flush = current_time;
    }
}

/// Applies idle-counter zero synthesis with optional retired-lane suppression windows and splits closed bucket
/// values from `am`.
///
/// Returns `(closed_values, should_remove_context)`.
fn extract_closed_values<M>(
    am: &mut AggregatedMetric<M>, window: &FlushWindow, retired_windows: Option<&[(u64, u64)]>,
) -> (Option<MetricValues>, bool) {
    let is_currently_retired =
        retired_windows.is_some_and(|windows| windows.last().is_some_and(|(_, end)| *end == u64::MAX));

    let should_expire_if_empty = if is_currently_retired {
        true
    } else {
        match &am.values {
            MetricValues::Counter(..) => {
                saluki_antithesis::always_le!(
                    am.last_seen,
                    u64::MAX - window.counter_expire_secs,
                    "aggregate counter expiry add does not overflow",
                    { "last_seen": am.last_seen, "counter_expire_secs": window.counter_expire_secs }
                );
                window.counter_expire_secs == 0
                    || am.last_seen.saturating_add(window.counter_expire_secs) < window.current_time
            }
            _ => true,
        }
    };

    if let MetricValues::Counter(..) = &mut am.values {
        let expires_at = am.last_seen.saturating_add(window.counter_expire_secs);
        for (zv_bucket_start, zero_value) in &window.zero_value_buckets {
            if expires_at > *zv_bucket_start {
                let suppressed = retired_windows.is_some_and(|windows| {
                    windows
                        .iter()
                        .any(|(start, end)| *zv_bucket_start >= *start && *zv_bucket_start < *end)
                });
                if !suppressed {
                    am.values.merge(zero_value.clone());
                }
            } else {
                break;
            }
        }
    }

    let closed_values = am.values.split_at_timestamp(window.split_timestamp);
    let should_remove = am.values.is_empty() && should_expire_if_empty;

    (closed_values, should_remove)
}

/// Transforms closed bucket values for emission (expanding histograms and converting counters to rates).
fn expand_flushed_metric(
    context: Context, mut values: MetricValues, metadata: MetricMetadata, bucket_width_secs: NonZeroU64,
    hist_config: &HistogramConfiguration, mut emit: impl FnMut(Metric),
) {
    let bucket_width = Duration::from_secs(bucket_width_secs.get());

    match values {
        MetricValues::Histogram(ref mut points) => {
            if hist_config.copy_to_distribution() {
                let sketch_points = points
                    .into_iter()
                    .map(|(ts, hist)| {
                        let mut sketch = DDSketch::default();
                        for sample in hist.samples() {
                            sketch.insert_n(sample.value.into_inner(), sample.weight.0 as u64);
                        }
                        (ts, sketch)
                    })
                    .collect::<SketchPoints>();
                let distribution_values = MetricValues::distribution(sketch_points);
                let metric_context = if !hist_config.copy_to_distribution_prefix().is_empty() {
                    context.with_name(format!(
                        "{}{}",
                        hist_config.copy_to_distribution_prefix(),
                        context.name()
                    ))
                } else {
                    context.clone()
                };
                emit(Metric::from_parts(
                    metric_context,
                    distribution_values,
                    metadata.clone(),
                ));
            }

            let mut sorted_points = Vec::new();
            for (ts, h) in points {
                sorted_points.push((ts, h.summary_view()));
            }

            for statistic in hist_config.statistics() {
                let new_points = sorted_points
                    .iter()
                    .map(|(ts, hs)| (*ts, statistic.value_from_histogram(hs)))
                    .collect::<ScalarPoints>();

                let new_values = if statistic.is_rate_statistic() {
                    MetricValues::rate(new_points, bucket_width)
                } else {
                    MetricValues::gauge(new_points)
                };

                // Counts are dimensionless, so clear any unit inherited from the input histogram.
                let new_metadata = if matches!(statistic, HistogramStatistic::Count) {
                    metadata.clone().with_unit(MetaString::empty())
                } else {
                    metadata.clone()
                };

                let new_context = context.with_name(format!("{}.{}", context.name(), statistic.suffix()));
                emit(Metric::from_parts(new_context, new_values, new_metadata));
            }
        }
        values => {
            let adjusted_values = counter_values_to_rate(values, bucket_width_secs);
            emit(Metric::from_parts(context, adjusted_values, metadata));
        }
    }
}

/// Converts counter values into rates normalized over `interval_secs`.
pub fn counter_values_to_rate(values: MetricValues, interval_secs: NonZeroU64) -> MetricValues {
    match values {
        MetricValues::Counter(points) => MetricValues::rate(points, Duration::from_secs(interval_secs.get())),
        values => values,
    }
}

/// Aligns `timestamp` down to the start of its `bucket_width_secs` bucket.
pub const fn align_to_bucket_start(timestamp: u64, bucket_width_secs: NonZeroU64) -> u64 {
    timestamp - (timestamp % bucket_width_secs.get())
}

/// Returns whether the half-open bucket `[bucket_start, bucket_start + bucket_width_secs)` is closed at `current_time`.
pub const fn is_bucket_closed(
    current_time: u64, bucket_start: u64, bucket_width_secs: NonZeroU64, flush_open_buckets: bool,
) -> bool {
    (bucket_start + bucket_width_secs.get() - 1) < current_time || flush_open_buckets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_counters_into_rates_and_emits_zero_buckets_until_expiry() {
        let width = NonZeroU64::new(10).expect("non-zero");
        let mut core = AggregateCore::<()>::new(
            width,
            100,
            Some(Duration::from_secs(20)),
            HistogramConfiguration::default(),
        );

        assert!(core.insert(12, Metric::counter("hits", 3.0)));
        assert!(core.insert(15, Metric::counter("hits", 7.0)));

        // Flush at t=20 closes bucket [10, 20).
        let mut flushed = Vec::new();
        core.flush_into(20, false, |m| flushed.push(m));
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].context().name(), "hits");
        assert!(matches!(
            flushed[0].values(),
            MetricValues::Rate(_, interval) if *interval == Duration::from_secs(10)
        ));

        // Idle flush at t=30 emits a zero-value bucket for [20, 30) because last_seen (15) + 20 > 20.
        flushed.clear();
        core.flush_into(30, false, |m| flushed.push(m));
        assert_eq!(flushed.len(), 1);
        assert!(!core.is_empty());

        // Flush at t=50 expires the counter.
        flushed.clear();
        core.flush_into(50, false, |m| flushed.push(m));
        assert!(core.is_empty());
    }

    #[test]
    fn enforces_context_limit_and_recovers_after_flush() {
        let width = NonZeroU64::new(10).expect("non-zero");
        let mut core = AggregateCore::<()>::new(width, 1, None, HistogramConfiguration::default());

        assert!(core.insert(10, Metric::gauge("a", 1.0)));
        assert!(!core.insert(10, Metric::gauge("b", 2.0)));
        assert!(core.context_limit_breached());

        let mut flushed = Vec::new();
        core.flush_into(20, false, |m| flushed.push(m));
        assert_eq!(flushed.len(), 1);
        assert!(!core.context_limit_breached());
        assert!(core.insert(20, Metric::gauge("b", 2.0)));
    }

    #[test]
    fn chunked_flush_cursor_matches_full_flush_and_preserves_interleaved_inserts() {
        let width = NonZeroU64::new(10).expect("non-zero");
        let mut core = AggregateCore::<u32>::new(width, 100, None, HistogramConfiguration::default());

        assert!(core.insert_with(12, Metric::gauge("a", 1.0), |_, _| 1));
        assert!(core.insert_with(12, Metric::gauge("b", 2.0), |_, _| 2));
        assert!(core.insert_with(12, Metric::gauge("c", 3.0), |_, _| 3));

        let mut cursor = core.begin_flush(20, false);
        let mut closed_count = 0usize;
        let mut emitted = Vec::new();

        // Process one context at a time.
        assert!(core.flush_chunk(&mut cursor, 1, |_| closed_count += 1, |m| emitted.push(m)));
        assert_eq!(emitted.len(), 1);
        let first_context = emitted[0].context().clone();

        // Interleave a new sample for the already-flushed context before the flush completes.
        assert!(core.insert_with(22, Metric::gauge(first_context.clone(), 99.0), |_, _| 99));

        while core.flush_chunk(&mut cursor, 1, |_| closed_count += 1, |m| emitted.push(m)) {}

        let mut removed_attachments = Vec::new();
        core.finish_flush(cursor, |_, _, attachment| removed_attachments.push(attachment));

        assert_eq!(closed_count, 3);
        assert_eq!(emitted.len(), 3);
        // The two untouched contexts are removed; the context that received an interleaved sample stays live.
        assert_eq!(removed_attachments.len(), 2);
        assert_eq!(core.len(), 1);

        // Next flush emits the interleaved sample.
        let mut next_cursor = core.begin_flush(30, false);
        let mut next_emitted = Vec::new();
        while core.flush_chunk(&mut next_cursor, 10, |_| {}, |m| next_emitted.push(m)) {}
        core.finish_flush(next_cursor, |_, _, _| {});

        assert_eq!(next_emitted.len(), 1);
        assert_eq!(next_emitted[0].context(), &first_context);
        assert!(core.is_empty());
    }
}
