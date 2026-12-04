//! Pure synchronous metric aggregation kernel (`AggregateCore`).
//!
//! Accumulates incoming metrics into fixed-width time buckets, merges samples per context, synthesizes zero-value
//! buckets for idle counters until expiration, expands histograms into configured scalar statistics and optional
//! distributions, and converts counters to rates on flush.

use std::{mem, num::NonZeroU64, time::Duration};

use ddsketch::DDSketch;
use saluki_core::data_model::event::metric::{
    context::Context, Metric, MetricMetadata, MetricValues, ScalarPoints, SketchPoints,
};
use smallvec::SmallVec;
use stringtheory::MetaString;
use tracing::{debug, trace};

use crate::histogram::{HistogramConfiguration, HistogramStatistic};

mod storage;
use self::storage::{Slot, Storage};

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

impl AggregateMetricType {
    /// All metric kinds in dense storage order.
    pub const ALL: [Self; 6] = [
        Self::Gauge,
        Self::Counter,
        Self::Rate,
        Self::Set,
        Self::Histogram,
        Self::Distribution,
    ];

    /// Returns this kind's index in [`Self::ALL`].
    pub const fn index(self) -> usize {
        match self {
            Self::Gauge => 0,
            Self::Counter => 1,
            Self::Rate => 2,
            Self::Set => 3,
            Self::Histogram => 4,
            Self::Distribution => 5,
        }
    }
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

/// Pure synchronous metric aggregation state machine.
pub struct AggregateCore<M = ()> {
    contexts: Storage<M>,
    contexts_remove_buf: Vec<Context>,
    flush_keys_buf: Vec<Context>,
    context_limit: usize,
    bucket_width_secs: NonZeroU64,
    counter_expire_secs: Option<NonZeroU64>,
    last_flush: u64,
    hist_config: HistogramConfiguration,
    context_limit_breached: bool,
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<AggregateCore<()>>();
};

impl AggregateCore<()> {
    /// Inserts `metric` into the aggregation state at `timestamp`.
    ///
    /// Returns `false` if inserting a new context would exceed `context_limit`.
    pub fn insert(&mut self, timestamp: u64, metric: Metric) -> bool {
        self.insert_with(timestamp, metric, |_, _| (), |_, _, _| {})
    }

    /// Flushes all closed buckets (or all buckets when `flush_open_buckets` is `true`) into `on_metric`.
    pub fn flush_into(&mut self, current_time: u64, flush_open_buckets: bool, mut on_metric: impl FnMut(Metric)) {
        let window = self.prepare_flush(current_time, flush_open_buckets);
        for slot in self.contexts.slots() {
            self.flush_slot(slot, &window, |_| {}, &mut on_metric);
        }
        self.finish_flush_inner(current_time, |_, _, _| {});
    }
}

impl<M> AggregateCore<M> {
    /// Estimates the dense row and index bytes per retained context at the lowest row density.
    pub const fn entry_size_bytes() -> usize {
        Storage::<M>::paged_row_bytes() + Storage::<M>::index_entry_bytes()
    }

    /// Returns the allowance in bytes for partial and spare dense row pages.
    pub const fn page_overhead_bytes() -> usize {
        Storage::<M>::page_overhead_bytes()
    }

    /// Returns the number of contexts with values in the overflow store.
    pub fn overflow_contexts(&self) -> usize {
        self.contexts.overflow_contexts()
    }

    /// Returns the bytes in live and spare value-overflow pages.
    ///
    /// Does not include the page directories, metadata pages, or heap allocations owned by the values.
    pub fn overflow_capacity_bytes(&self) -> usize {
        self.contexts.overflow_capacity_bytes()
    }

    /// Creates a new `AggregateCore`.
    pub fn new(
        bucket_width_secs: NonZeroU64, context_limit: usize, counter_expiration: Option<Duration>,
        hist_config: HistogramConfiguration,
    ) -> Self {
        let counter_expire_secs = counter_expiration.map(|d| d.as_secs()).and_then(NonZeroU64::new);

        Self {
            contexts: Storage::default(),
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
        self.contexts.find(context).is_some()
    }

    /// Returns a snapshot of all currently retained contexts and their metric types.
    pub fn snapshot_contexts(&self) -> Vec<AggregateContextSnapshotEntry> {
        let mut snapshot = Vec::with_capacity(self.contexts.len());
        for slot in self.contexts.slots() {
            let context = self.contexts.header(slot).context.clone();
            snapshot.push(AggregateContextSnapshotEntry::new(context, slot.kind()));
        }
        snapshot
    }

    /// Inserts `metric` at `timestamp`, obtaining the attachment from `on_new_context` on admission.
    ///
    /// When a retained context changes type, invokes `on_type_change` with its old and new types and keeps the
    /// original attachment. Returns `false` if admitting a new context would exceed the context limit.
    pub fn insert_with(
        &mut self, timestamp: u64, metric: Metric, on_new_context: impl FnOnce(&Context, AggregateMetricType) -> M,
        on_type_change: impl FnOnce(&Context, AggregateMetricType, AggregateMetricType),
    ) -> bool {
        let slot = self.contexts.find(metric.context());
        if slot.is_none() && self.contexts.len() >= self.context_limit {
            self.context_limit_breached = true;
            return false;
        }

        // An empty state has no counters to keep alive; reset `last_flush` so a newly inserted counter never
        // synthesizes zero buckets from before it existed.
        if self.contexts.is_empty() {
            self.last_flush = 0;
        }

        let (context, mut values, metadata) = metric.into_parts();
        let bucket_ts = align_to_bucket_start(timestamp, self.bucket_width_secs);
        values.collapse_non_timestamped(bucket_ts);

        trace!(
            bucket_ts,
            kind = values.as_str(),
            "Inserting metric into aggregation state."
        );

        if let Some(slot) = slot {
            let new_slot = self.contexts.update(slot, values, metadata, timestamp);
            if slot.kind() != new_slot.kind() {
                on_type_change(&self.contexts.header(new_slot).context, slot.kind(), new_slot.kind());
            }
        } else {
            let attachment = on_new_context(&context, AggregateMetricType::from(&values));
            self.contexts.insert(context, values, metadata, timestamp, attachment);

            saluki_antithesis::always_le!(
                self.contexts.len(),
                self.context_limit,
                "aggregate context map within context_limit",
                { "len": self.contexts.len(), "limit": self.context_limit }
            );
        }

        true
    }

    /// Begins a chunked flush pass over retained contexts.
    pub fn begin_flush(&mut self, current_time: u64, flush_open_buckets: bool) -> FlushCursor {
        let window = self.prepare_flush(current_time, flush_open_buckets);
        let mut keys = mem::take(&mut self.flush_keys_buf);
        keys.clear();
        keys.extend(
            self.contexts
                .slots()
                .map(|slot| self.contexts.header(slot).context.clone()),
        );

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
        for context in &cursor.keys[cursor.next_index..end] {
            if let Some(slot) = self.contexts.find(context) {
                self.flush_slot(slot, &cursor.window, &mut on_closed, &mut on_metric);
            }
        }

        cursor.next_index = end;
        cursor.next_index < cursor.keys.len()
    }

    /// Completes a chunked flush pass, removing expired contexts that remain empty, shrinking storage, and recording
    /// the flush timestamp. Passes each removed context's type and attachment to `on_removed`.
    pub fn finish_flush(&mut self, mut cursor: FlushCursor, on_removed: impl FnMut(&Context, AggregateMetricType, M)) {
        cursor.keys.clear();
        self.flush_keys_buf = cursor.keys;
        self.finish_flush_inner(cursor.window.current_time, on_removed);

        let target_keys_capacity = self.contexts.len().max(256);
        self.flush_keys_buf.shrink_to(target_keys_capacity);
    }

    fn flush_slot(
        &mut self, slot: Slot, window: &FlushWindow, mut on_closed: impl FnMut(&MetricValues),
        on_metric: impl FnMut(Metric),
    ) {
        let (closed_values, should_remove) = extract_closed_values(&mut self.contexts, slot, window);
        if let Some(closed_values) = closed_values {
            on_closed(&closed_values);
            expand_flushed_metric(
                self.contexts.header(slot).context.clone(),
                closed_values,
                self.contexts.metadata(slot),
                self.bucket_width_secs,
                &self.hist_config,
                on_metric,
            );
        }
        if should_remove {
            self.contexts_remove_buf
                .push(self.contexts.header(slot).context.clone());
        }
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

    fn finish_flush_inner(&mut self, current_time: u64, mut on_removed: impl FnMut(&Context, AggregateMetricType, M)) {
        for context in self.contexts_remove_buf.drain(..) {
            // Re-check emptiness so samples inserted between flush chunks are never dropped.
            if let Some(slot) = self
                .contexts
                .find(&context)
                .filter(|&slot| self.contexts.values_are_empty(slot))
            {
                let header = self.contexts.remove(slot);
                on_removed(&header.context, slot.kind(), header.attachment);
            }
        }
        self.contexts.trim_empty_side_stores();

        if self.context_limit_breached && self.contexts.len() < self.context_limit {
            self.context_limit_breached = false;
        }

        self.last_flush = current_time;
    }
}

/// Applies idle-counter zero synthesis and splits closed bucket values from the row at `slot`.
///
/// Returns `(closed_values, should_remove_context)`.
fn extract_closed_values<M>(
    contexts: &mut Storage<M>, slot: Slot, window: &FlushWindow,
) -> (Option<MetricValues>, bool) {
    let last_seen = contexts.last_seen(slot);
    let mut values = contexts.take_values(slot);
    let should_expire_if_empty = if slot.kind() == AggregateMetricType::Counter {
        saluki_antithesis::always_le!(
            last_seen,
            u64::MAX - window.counter_expire_secs,
            "aggregate counter expiry add does not overflow",
            { "last_seen": last_seen, "counter_expire_secs": window.counter_expire_secs }
        );
        let expires_at = last_seen.saturating_add(window.counter_expire_secs);
        for (zv_bucket_start, zero_value) in &window.zero_value_buckets {
            if expires_at > *zv_bucket_start {
                values.merge(zero_value.clone());
            } else {
                break;
            }
        }
        window.counter_expire_secs == 0 || expires_at < window.current_time
    } else {
        true
    };

    let closed_values = values.split_at_timestamp(window.split_timestamp);
    let should_remove = values.is_empty() && should_expire_if_empty;
    contexts.set_values(slot, values, last_seen);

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

        assert!(core.insert_with(12, Metric::gauge("a", 1.0), |_, _| 1, |_, _, _| {}));
        assert!(core.insert_with(12, Metric::gauge("b", 2.0), |_, _| 2, |_, _, _| {}));
        assert!(core.insert_with(12, Metric::gauge("c", 3.0), |_, _| 3, |_, _, _| {}));

        let mut cursor = core.begin_flush(20, false);
        let mut closed_count = 0usize;
        let mut emitted = Vec::new();

        // Process one context at a time.
        assert!(core.flush_chunk(&mut cursor, 1, |_| closed_count += 1, |m| emitted.push(m)));
        assert_eq!(emitted.len(), 1);
        let first_context = emitted[0].context().clone();

        // Interleave a new sample for the already-flushed context before the flush completes.
        assert!(core.insert_with(22, Metric::gauge(first_context.clone(), 99.0), |_, _| 99, |_, _, _| {}));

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

    #[test]
    fn move_only_attachments_survive_kind_changes_and_row_swaps() {
        use std::cell::Cell;

        struct Attachment<'a> {
            label: &'a str,
            drops: &'a Cell<usize>,
        }

        impl Drop for Attachment<'_> {
            fn drop(&mut self) {
                self.drops.set(self.drops.get() + 1);
            }
        }

        let width = NonZeroU64::new(10).unwrap();
        let first = String::from("first");
        let second = String::from("second");
        let drops = Cell::new(0);
        let mut core = AggregateCore::new(width, 2, None, HistogramConfiguration::default());

        for (name, label) in [("a", first.as_str()), ("b", second.as_str())] {
            assert!(core.insert_with(
                12,
                Metric::gauge(name, 1.0),
                |context, kind| {
                    assert_eq!(context.name(), name);
                    assert_eq!(kind, AggregateMetricType::Gauge);
                    Attachment { label, drops: &drops }
                },
                |_, _, _| panic!("new context cannot change kind"),
            ));
        }

        let mut changes = 0;
        assert!(core.insert_with(
            13,
            Metric::counter("a", 2.0),
            |_, _| panic!("kind change cannot readmit its context"),
            |context, old, new| {
                assert_eq!(context.name(), "a");
                assert_eq!((old, new), (AggregateMetricType::Gauge, AggregateMetricType::Counter));
                changes += 1;
            },
        ));
        assert_eq!(changes, 1);

        let mut cursor = core.begin_flush(20, false);
        while core.flush_chunk(&mut cursor, 1, |_| {}, |_| {}) {}
        assert_eq!(drops.get(), 0);
        let mut removed = Vec::new();
        core.finish_flush(cursor, |context, kind, attachment| {
            let name = context.name().to_string();
            removed.push((name, kind, attachment.label));
        });
        removed.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            removed,
            [
                ("a".to_string(), AggregateMetricType::Counter, first.as_str()),
                ("b".to_string(), AggregateMetricType::Gauge, second.as_str()),
            ]
        );
        assert_eq!(drops.get(), 2);
        assert!(core.is_empty());
    }
}
