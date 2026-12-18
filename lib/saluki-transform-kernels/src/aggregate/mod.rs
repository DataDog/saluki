//! Pure synchronous metric aggregation kernel (`AggregateCore`).
//!
//! Accumulates incoming metrics into fixed-width time buckets, merges samples per context, synthesizes zero-value
//! buckets for idle counters until expiration, expands histograms into configured scalar statistics and optional
//! distributions, and converts counters to rates on flush.

use std::{num::NonZeroU64, ops::Range, sync::Arc, time::Duration};

use ddsketch::DDSketch;
use saluki_core::data_model::{
    event::metric::{context::Context, Metric, MetricMetadata, MetricValues, ScalarPoints, SketchPoints},
    tags::SharedTagSet,
};
use stringtheory::MetaString;
use tracing::{debug, trace};

use crate::filterlist::PostAggregateFilterKernel;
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

/// Ordered metric-type label values corresponding to indices in [`AggregateContextStats`].
pub const AGGREGATE_METRIC_TYPE_LABELS: [&str; 6] = ["counter", "gauge", "rate", "set", "histogram", "distribution"];

/// Snapshot of active context counts and estimated context byte sizes grouped by metric type.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AggregateContextStats {
    /// Active retained context count indexed by [`AGGREGATE_METRIC_TYPE_LABELS`].
    pub by_type: [usize; 6],

    /// Estimated retained context byte size indexed by [`AGGREGATE_METRIC_TYPE_LABELS`].
    pub bytes_by_type: [usize; 6],
}

fn aggregate_metric_type_stats_index(kind: AggregateMetricType) -> usize {
    match kind {
        AggregateMetricType::Counter => 0,
        AggregateMetricType::Gauge => 1,
        AggregateMetricType::Rate => 2,
        AggregateMetricType::Set => 3,
        AggregateMetricType::Histogram => 4,
        AggregateMetricType::Distribution => 5,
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

/// Opaque cursor that drives a chunked flush pass over [`AggregateCore`].
///
/// Use the cursor with the core that created it. Between chunks, insert metrics through
/// [`AggregateCore::insert_during_flush`] rather than [`AggregateCore::insert_with`].
/// End the pass with [`AggregateCore::finish_flush`] or [`AggregateCore::abort_flush`].
pub struct FlushCursor {
    cutoff: u64,
    split_timestamp: u64,
    zero_buckets: Range<u64>,
    // Within each kind, unvisited rows precede the frontier. Visited and newly inserted rows follow it.
    frontiers: [usize; AggregateMetricType::ALL.len()],
    remaining: usize,
    next_kind: usize,
    retained: usize,
    deferred: Option<Metric>,
}

impl FlushCursor {
    /// Returns `true` when there are no unvisited rows, even if an output is deferred.
    pub fn is_done(&self) -> bool {
        self.remaining == 0
    }

    /// Returns `true` when a detached metric is waiting for the next chunk.
    pub fn has_deferred(&self) -> bool {
        self.deferred.is_some()
    }

    /// Takes the detached metric without visiting any more rows, such as after a dispatch failure.
    pub fn take_deferred(&mut self) -> Option<Metric> {
        self.deferred.take()
    }

    fn claim(&mut self, kind: AggregateMetricType) -> Slot {
        let frontier = &mut self.frontiers[kind.index()];
        *frontier -= 1;
        self.remaining -= 1;
        Slot::new(kind, *frontier)
    }

    fn next_slot(&mut self) -> Option<Slot> {
        while let Some(&kind) = AggregateMetricType::ALL.get(self.next_kind) {
            if self.frontiers[self.next_kind] != 0 {
                return Some(self.claim(kind));
            }
            self.next_kind += 1;
        }
        None
    }
}

/// Pure synchronous metric aggregation state machine.
pub struct AggregateCore<M = ()> {
    contexts: Storage<M>,
    context_limit: usize,
    bucket_width_secs: NonZeroU64,
    counter_expire_secs: Option<NonZeroU64>,
    last_flush: u64,
    cached_ts: u64,
    cached_bucket_ts: u64,
    hist_config: Arc<HistogramConfiguration>,
    context_limit_breached: bool,
    flush_active: bool,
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
    pub fn flush_into(&mut self, current_time: u64, flush_open_buckets: bool, on_metric: impl FnMut(Metric)) {
        self.flush_into_with_closed(current_time, flush_open_buckets, |_| {}, on_metric);
    }

    /// Flushes all closed buckets (or open buckets when `flush_open_buckets` is `true`), invoking `on_closed` on each
    /// pre-expansion closed `MetricValues` and `on_metric` for every emitted metric.
    pub fn flush_into_with_closed(
        &mut self, current_time: u64, flush_open_buckets: bool, on_closed: impl FnMut(&MetricValues),
        mut on_metric: impl FnMut(Metric),
    ) {
        self.flush_into_fused(
            current_time,
            flush_open_buckets,
            None,
            false,
            None,
            on_closed,
            || {},
            |metric, _| on_metric(metric),
        );
    }

    /// Flushes all closed buckets (or open buckets when `flush_open_buckets` is `true`), invoking `on_closed` on each
    /// pre-expansion closed `MetricValues`, `on_post_filtered` on each metric dropped by `post_filter`, and
    /// `on_metric(metric, histogram_host_tags_applied)` for every emitted metric.
    #[allow(clippy::too_many_arguments)]
    pub fn flush_into_fused(
        &mut self, current_time: u64, flush_open_buckets: bool, post_filter: Option<&PostAggregateFilterKernel>,
        filter_all_scalars: bool, histogram_host_tags: Option<(&SharedTagSet, &[u64])>,
        mut on_closed: impl FnMut(&MetricValues), mut on_post_filtered: impl FnMut(),
        mut on_metric: impl FnMut(Metric, bool),
    ) {
        let mut cursor = self.begin_flush(current_time, flush_open_buckets);
        while let Some(slot) = cursor.next_slot() {
            if let Some(metric) = self.close_slot(&mut cursor, slot, &mut on_closed, |_, _, _| {}).1 {
                let (context, values, metadata) = metric.into_parts();
                expand_flushed_metric_filtered(
                    context,
                    values,
                    metadata,
                    self.bucket_width_secs,
                    &self.hist_config,
                    post_filter,
                    filter_all_scalars,
                    histogram_host_tags,
                    &mut on_post_filtered,
                    &mut on_metric,
                );
            }
        }
        self.finish_flush(cursor);
    }

    /// Flushes up to `max_rows` retained contexts from `cursor`, invoking `on_closed` on each pre-expansion closed
    /// `MetricValues`, `on_post_filtered` on each metric dropped by `post_filter`, and `on_metric` for every emitted
    /// metric.
    ///
    /// Returns `true` when unvisited rows remain in `cursor`.
    #[allow(clippy::too_many_arguments)]
    pub fn flush_chunk_fused(
        &mut self, cursor: &mut FlushCursor, max_rows: usize, post_filter: Option<&PostAggregateFilterKernel>,
        filter_all_scalars: bool, histogram_host_tags: Option<(&SharedTagSet, &[u64])>,
        mut on_closed: impl FnMut(&MetricValues), mut on_post_filtered: impl FnMut(),
        mut on_metric: impl FnMut(Metric, bool),
    ) -> bool {
        debug_assert!(self.flush_active);
        let limit = max_rows.max(1);
        for _ in 0..limit {
            let Some(slot) = cursor.next_slot() else {
                return false;
            };
            if let Some(metric) = self.close_slot(cursor, slot, &mut on_closed, |_, _, _| {}).1 {
                let (context, values, metadata) = metric.into_parts();
                expand_flushed_metric_filtered(
                    context,
                    values,
                    metadata,
                    self.bucket_width_secs,
                    &self.hist_config,
                    post_filter,
                    filter_all_scalars,
                    histogram_host_tags,
                    &mut on_post_filtered,
                    &mut on_metric,
                );
            }
        }
        !cursor.is_done()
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
            context_limit,
            bucket_width_secs,
            counter_expire_secs,
            last_flush: 0,
            cached_ts: u64::MAX,
            cached_bucket_ts: 0,
            hist_config: Arc::new(hist_config),
            context_limit_breached: false,
            flush_active: false,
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

    /// Shares the histogram settings with a caller that needs them while the core remains mutable.
    pub fn shared_hist_config(&self) -> Arc<HistogramConfiguration> {
        Arc::clone(&self.hist_config)
    }

    /// Returns `true` if a metric was dropped due to `context_limit` since the last recovery.
    pub fn context_limit_breached(&self) -> bool {
        self.context_limit_breached
    }

    /// Returns `true` if `context` is currently retained.
    pub fn contains_context(&self, context: &Context) -> bool {
        self.contexts.find(context).is_some()
    }

    /// Returns a snapshot of active context counts and estimated byte sizes grouped by metric type.
    pub fn context_stats(&self) -> AggregateContextStats {
        let mut stats = AggregateContextStats::default();
        for slot in self.contexts.slots() {
            let idx = aggregate_metric_type_stats_index(slot.kind());
            stats.by_type[idx] += 1;
            stats.bytes_by_type[idx] += self.contexts.header(slot).context.size_of();
        }
        stats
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
    /// During a flush, use [`Self::insert_during_flush`] instead.
    pub fn insert_with(
        &mut self, timestamp: u64, metric: Metric, on_new_context: impl FnOnce(&Context, AggregateMetricType) -> M,
        on_type_change: impl FnOnce(&Context, AggregateMetricType, AggregateMetricType),
    ) -> bool {
        debug_assert!(!self.flush_active);

        if self.contexts.is_empty() {
            self.last_flush = 0;
        }

        let (context, mut values, metadata) = metric.into_parts();
        let bucket_ts = if timestamp == self.cached_ts {
            self.cached_bucket_ts
        } else {
            let aligned = align_to_bucket_start(timestamp, self.bucket_width_secs);
            self.cached_ts = timestamp;
            self.cached_bucket_ts = aligned;
            aligned
        };
        values.collapse_non_timestamped(bucket_ts);

        trace!(
            bucket_ts,
            kind = values.as_str(),
            "Inserting metric into aggregation state."
        );

        let inserted = self.contexts.insert_or_update(
            context,
            values,
            metadata,
            timestamp,
            self.context_limit,
            on_new_context,
            on_type_change,
        );
        if !inserted {
            self.context_limit_breached = true;
            return false;
        }

        saluki_antithesis::always_le!(
            self.contexts.len(),
            self.context_limit,
            "aggregate context map within context_limit",
            { "len": self.contexts.len(), "limit": self.context_limit }
        );

        true
    }

    /// Inserts a metric during a flush without changing the unvisited row set.
    ///
    /// An unvisited row is closed before applying the update. If the cursor already has a deferred output, or if a
    /// new context must wait for unvisited rows to expire, returns the untouched metric for a later retry.
    /// Returns `Ok(false)` when the context limit rejects the metric.
    #[allow(clippy::too_many_arguments, clippy::result_large_err)]
    pub fn insert_during_flush(
        &mut self, cursor: &mut FlushCursor, timestamp: u64, metric: Metric,
        on_new_context: impl FnOnce(&Context, AggregateMetricType) -> M,
        on_type_change: impl FnOnce(&Context, AggregateMetricType, AggregateMetricType),
        on_closed: impl FnOnce(&MetricValues), on_removed: impl FnOnce(&Context, AggregateMetricType, M),
    ) -> Result<bool, Metric> {
        debug_assert!(self.flush_active);
        if cursor.has_deferred() {
            return Err(metric);
        }

        let mut slot = self.contexts.find(metric.context());
        if let Some(current) = slot {
            if current.index() < cursor.frontiers[current.kind().index()] {
                // Swap-delete can move only a visited row after the claimed row crosses the frontier.
                let claimed = cursor.claim(current.kind());
                if claimed != current {
                    self.contexts.swap(current, claimed);
                }
                let (retained, closed) = self.close_slot(cursor, claimed, on_closed, on_removed);
                cursor.deferred = closed;
                slot = retained.then_some(claimed);
            }
        } else if self.contexts.len() >= self.context_limit && !cursor.is_done() {
            return Err(metric);
        }

        Ok(self.insert_at(slot, timestamp, metric, on_new_context, on_type_change))
    }

    fn insert_at(
        &mut self, slot: Option<Slot>, timestamp: u64, metric: Metric,
        on_new_context: impl FnOnce(&Context, AggregateMetricType) -> M,
        on_type_change: impl FnOnce(&Context, AggregateMetricType, AggregateMetricType),
    ) -> bool {
        if slot.is_none() && self.contexts.len() >= self.context_limit {
            self.context_limit_breached = true;
            return false;
        }

        // An empty state has no counters to keep alive; reset `last_flush` so a newly inserted counter never
        // synthesizes zero buckets from before it existed.
        if !self.flush_active && self.contexts.is_empty() {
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

    /// Begins a chunked flush pass over retained contexts, without taking a key snapshot.
    pub fn begin_flush(&mut self, cutoff: u64, flush_open_buckets: bool) -> FlushCursor {
        debug_assert!(!self.flush_active);
        self.flush_active = true;

        let bucket_width_secs = self.bucket_width_secs;
        let open_bucket = align_to_bucket_start(cutoff, bucket_width_secs);
        // An ordinary flush leaves the current bucket open. The final flush can take even future-dated values.
        let split_timestamp = if flush_open_buckets {
            u64::MAX
        } else {
            open_bucket.saturating_sub(1)
        };
        let zero_buckets = if self.last_flush == 0 {
            0..0
        } else {
            // The flush timer is monotonic but bucket timestamps use the wall clock. Check the span before scanning.
            saluki_antithesis::always_ge!(
                cutoff,
                self.last_flush,
                "aggregate flush wall-clock did not move backward",
                { "current_time": cutoff, "last_flush": self.last_flush }
            );
            saluki_antithesis::always_le!(
                cutoff.saturating_sub(self.last_flush) / bucket_width_secs.get(),
                10_000,
                "aggregate zero-value bucket span bounded across a flush",
                {
                    "current_time": cutoff,
                    "last_flush": self.last_flush,
                    "bucket_width_secs": bucket_width_secs.get()
                }
            );

            let start = align_to_bucket_start(self.last_flush, bucket_width_secs);
            let end = if flush_open_buckets { cutoff } else { open_bucket };
            saluki_antithesis::sometimes!(
                start < end,
                "aggregate flush generated zero-value counter buckets",
                { "count": end.saturating_sub(start).div_ceil(bucket_width_secs.get()) }
            );
            start..end
        };

        debug!(timestamp = cutoff, "Flushing buckets.");
        FlushCursor {
            cutoff,
            split_timestamp,
            zero_buckets,
            frontiers: AggregateMetricType::ALL.map(|kind| self.contexts.len_for(kind)),
            remaining: self.contexts.len(),
            next_kind: 0,
            retained: 0,
            deferred: None,
        }
    }

    /// Stages a chunk with up to `max_events` output events, visiting at most that many rows.
    ///
    /// Counters are converted to rates. Histograms remain unexpanded, but their configured output count applies to the
    /// budget. A single oversized histogram can take an entire chunk. `push` returns an unaccepted metric, which waits
    /// in the cursor for the next chunk. Returns whether `push` accepted a histogram. At least one event is allowed.
    ///
    /// `on_closed` observes raw closed values before conversion or expansion. `on_removed` receives a row's attachment
    /// as soon as the row expires, before dispatch.
    pub fn flush_chunk(
        &mut self, cursor: &mut FlushCursor, max_events: usize, mut on_closed: impl FnMut(&MetricValues),
        mut on_removed: impl FnMut(&Context, AggregateMetricType, M), mut push: impl FnMut(Metric) -> Option<Metric>,
    ) -> bool {
        debug_assert!(self.flush_active);
        let max_events = max_events.max(1);
        let mut expected_outputs = 0;
        let mut has_histograms = false;
        let histogram_output_count =
            self.hist_config.statistics().len() + usize::from(self.hist_config.copy_to_distribution());

        // Bound scan work as well as output; visiting only open rows must still yield to the caller.
        for _ in 0..max_events {
            let metric = match cursor.take_deferred() {
                Some(metric) => metric,
                None => {
                    let Some(slot) = cursor.next_slot() else { break };
                    let Some(metric) = self.close_slot(cursor, slot, &mut on_closed, &mut on_removed).1 else {
                        continue;
                    };
                    metric
                }
            };
            let histogram = matches!(metric.values(), MetricValues::Histogram(_));
            let output_count = if histogram { histogram_output_count } else { 1 };
            if output_count == 0 {
                continue;
            }
            if expected_outputs != 0 && output_count > max_events - expected_outputs {
                cursor.deferred = Some(metric);
                break;
            }
            if let Some(metric) = push(metric) {
                cursor.deferred = Some(metric);
                break;
            }
            has_histograms |= histogram;
            expected_outputs += output_count;
            if expected_outputs >= max_events {
                break;
            }
        }
        has_histograms
    }

    /// Completes a flush after the caller visits all rows and dispatches all output.
    pub fn finish_flush(&mut self, cursor: FlushCursor) {
        debug_assert!(self.flush_active && cursor.is_done() && !cursor.has_deferred());
        self.contexts.trim_empty_side_stores();
        // New rows must not inherit the zero-fill range if all pre-cutoff rows expired.
        self.last_flush = if cursor.retained == 0 && !self.contexts.is_empty() {
            0
        } else {
            cursor.cutoff
        };
        self.flush_active = false;
    }

    /// Stops a failed flush without advancing its cutoff or closing any more rows.
    ///
    /// To attempt dispatch of an already detached metric before aborting, use [`FlushCursor::take_deferred`].
    pub fn abort_flush(&mut self, _cursor: FlushCursor) {
        debug_assert!(self.flush_active);
        self.contexts.trim_empty_side_stores();
        self.flush_active = false;
    }

    fn close_slot(
        &mut self, cursor: &mut FlushCursor, slot: Slot, on_closed: impl FnOnce(&MetricValues),
        on_removed: impl FnOnce(&Context, AggregateMetricType, M),
    ) -> (bool, Option<Metric>) {
        if let Some((timestamp, value)) = self.contexts.single_packed_gauge(slot) {
            if timestamp > cursor.split_timestamp {
                cursor.retained += 1;
                return (true, None);
            }
            let values = MetricValues::gauge((timestamp, value));
            on_closed(&values);
            let metadata = self.contexts.take_metadata(slot);
            let context = self.remove_flushed_slot(slot, on_removed);
            return (false, Some(Metric::from_parts(context, values, metadata)));
        }

        if let Some((timestamp, mut value, last_seen)) = self.contexts.single_packed_counter(slot) {
            let expiry = self.counter_expire_secs.map_or(0, NonZeroU64::get);
            saluki_antithesis::always_le!(
                last_seen,
                u64::MAX - expiry,
                "aggregate counter expiry add does not overflow",
                { "last_seen": last_seen, "counter_expire_secs": expiry }
            );
            let expires_at = last_seen.saturating_add(expiry);
            let zero_end = cursor.zero_buckets.end.min(expires_at);
            let no_extra_zeros = cursor.zero_buckets.start >= zero_end
                || (cursor.zero_buckets.start == timestamp
                    && zero_end <= timestamp.saturating_add(self.bucket_width_secs.get()));

            if no_extra_zeros {
                if timestamp > cursor.split_timestamp {
                    if cursor.zero_buckets.start >= zero_end {
                        cursor.retained += 1;
                        return (true, None);
                    }
                } else {
                    if cursor.zero_buckets.start < zero_end {
                        // Preserve IEEE 754 `-0.0 + 0.0 == +0.0` matching `values.merge(counter((bucket, 0.0)))`.
                        value += 0.0;
                    }
                    let closed_counter = MetricValues::counter((timestamp, value));
                    on_closed(&closed_counter);
                    let rate = counter_values_to_rate(closed_counter, self.bucket_width_secs);
                    let expire_if_empty = expiry == 0 || expires_at < cursor.cutoff;
                    return if !expire_if_empty {
                        cursor.retained += 1;
                        self.contexts.clear_packed_counter_values(slot);
                        let metadata = self.contexts.metadata(slot);
                        let context = self.contexts.header(slot).context.clone();
                        (true, Some(Metric::from_parts(context, rate, metadata)))
                    } else {
                        let metadata = self.contexts.take_metadata(slot);
                        let context = self.remove_flushed_slot(slot, on_removed);
                        (false, Some(Metric::from_parts(context, rate, metadata)))
                    };
                }
            }
        }

        let mut values = self.contexts.take_values(slot);
        let last_seen = self.contexts.last_seen(slot);
        // Keep idle counters long enough to emit zeros for sparse series without changing their last update time.
        let expire_if_empty = if slot.kind() == AggregateMetricType::Counter {
            let expiry = self.counter_expire_secs.map_or(0, NonZeroU64::get);
            saluki_antithesis::always_le!(
                last_seen,
                u64::MAX - expiry,
                "aggregate counter expiry add does not overflow",
                { "last_seen": last_seen, "counter_expire_secs": expiry }
            );
            let expires_at = last_seen.saturating_add(expiry);
            let zero_end = cursor.zero_buckets.end.min(expires_at);
            for bucket in (cursor.zero_buckets.start..zero_end).step_by(self.bucket_width_secs.get() as usize) {
                values.merge(MetricValues::counter((bucket, 0.0)));
            }
            expiry == 0 || expires_at < cursor.cutoff
        } else {
            true
        };

        let closed = values.split_at_timestamp(cursor.split_timestamp);
        let retained = !values.is_empty() || !expire_if_empty;
        let closed = closed.map(|closed| {
            on_closed(&closed);
            let metadata = if retained {
                self.contexts.metadata(slot)
            } else {
                self.contexts.take_metadata(slot)
            };
            (counter_values_to_rate(closed, self.bucket_width_secs), metadata)
        });
        let metric = if retained {
            cursor.retained += 1;
            self.contexts.set_values(slot, values, last_seen);
            closed.map(|(values, metadata)| {
                Metric::from_parts(self.contexts.header(slot).context.clone(), values, metadata)
            })
        } else {
            let context = self.remove_flushed_slot(slot, on_removed);
            closed.map(|(values, metadata)| Metric::from_parts(context, values, metadata))
        };
        (retained, metric)
    }

    fn remove_flushed_slot(
        &mut self, slot: Slot, on_removed: impl FnOnce(&Context, AggregateMetricType, M),
    ) -> Context {
        let header = self.contexts.remove(slot);
        on_removed(&header.context, slot.kind(), header.attachment);
        if self.contexts.len() < self.context_limit {
            self.context_limit_breached = false;
        }
        header.context
    }
}

/// Transforms closed bucket values for emission (expanding histograms and converting counters to rates).
pub fn expand_flushed_metric(
    context: Context, values: MetricValues, metadata: MetricMetadata, bucket_width_secs: NonZeroU64,
    hist_config: &HistogramConfiguration, mut emit: impl FnMut(Metric),
) {
    expand_flushed_metric_filtered(
        context,
        values,
        metadata,
        bucket_width_secs,
        hist_config,
        None,
        false,
        None,
        || {},
        |metric, _| emit(metric),
    );
}

#[allow(clippy::too_many_arguments)]
fn expand_flushed_metric_filtered(
    context: Context, mut values: MetricValues, metadata: MetricMetadata, bucket_width_secs: NonZeroU64,
    hist_config: &HistogramConfiguration, post_filter: Option<&PostAggregateFilterKernel>, filter_all_scalars: bool,
    histogram_host_tags: Option<(&SharedTagSet, &[u64])>, mut on_post_filtered: impl FnMut(),
    mut emit: impl FnMut(Metric, bool),
) {
    let bucket_width = Duration::from_secs(bucket_width_secs.get());

    match values {
        MetricValues::Histogram(ref mut points) => {
            let (host_tags, host_hashes) = match histogram_host_tags {
                Some((tags, hashes)) if !tags.is_empty() => (Some(tags), hashes),
                _ => (None, &[][..]),
            };
            let host_applied = host_tags.is_some();
            // Compute the order-oblivious tag hashes ONCE for all expanded statistics (and optional distribution copy).
            let (tags_hash, origin_hash) = context.precompute_tag_hashes(host_hashes);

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
                    let prefix = hist_config.copy_to_distribution_prefix();
                    let name = context.name();
                    let total_len = prefix.len() + name.len();
                    let mut stack_buf = [0u8; 512];
                    if total_len <= stack_buf.len() {
                        stack_buf[..prefix.len()].copy_from_slice(prefix.as_bytes());
                        stack_buf[prefix.len()..total_len].copy_from_slice(name.as_bytes());
                        let full = simdutf8::basic::from_utf8(&stack_buf[..total_len]).expect("valid UTF-8");
                        context.with_name_and_precomputed_hashes(full, host_tags, tags_hash, origin_hash)
                    } else {
                        let full = format!("{prefix}{name}");
                        context.with_name_and_precomputed_hashes(&full, host_tags, tags_hash, origin_hash)
                    }
                } else if host_applied {
                    context.with_name_and_precomputed_hashes(context.name(), host_tags, tags_hash, origin_hash)
                } else {
                    context.clone()
                };
                emit(
                    Metric::from_parts(metric_context, distribution_values, metadata.clone()),
                    host_applied,
                );
            }

            let base_name = context.name();
            let mut name_buf = [0u8; 512];
            let base_fits = base_name.len() + 1 < name_buf.len();
            if base_fits {
                name_buf[..base_name.len()].copy_from_slice(base_name.as_bytes());
                name_buf[base_name.len()] = b'.';
            }

            // Fast path for the common single-bucket histogram (avoids heap `Vec` for `sorted_points`).
            if points.len() == 1 {
                let (ts, h) = points.into_iter().next().expect("points.len() == 1");
                let summary = h.summary_view();
                for statistic in hist_config.statistics() {
                    let suffix = statistic.suffix();
                    let total_len = base_name.len() + 1 + suffix.len();
                    let heap_name;
                    let full: &str = if base_fits && total_len <= name_buf.len() {
                        name_buf[base_name.len() + 1..total_len].copy_from_slice(suffix.as_bytes());
                        simdutf8::basic::from_utf8(&name_buf[..total_len]).expect("valid UTF-8")
                    } else {
                        heap_name = format!("{base_name}.{suffix}");
                        heap_name.as_str()
                    };
                    if let Some(pf) = post_filter {
                        if pf.should_filter_scalar_name(full) {
                            on_post_filtered();
                            continue;
                        }
                    }

                    let val = statistic.value_from_histogram(&summary);
                    let new_points = [(ts, val)].into_iter().collect::<ScalarPoints>();
                    let new_values = if statistic.is_rate_statistic() {
                        MetricValues::rate(new_points, bucket_width)
                    } else {
                        MetricValues::gauge(new_points)
                    };
                    let new_metadata = if matches!(statistic, HistogramStatistic::Count) {
                        metadata.clone().with_unit(MetaString::empty())
                    } else {
                        metadata.clone()
                    };
                    let new_context = context.with_name_and_precomputed_hashes(full, host_tags, tags_hash, origin_hash);
                    emit(Metric::from_parts(new_context, new_values, new_metadata), host_applied);
                }
            } else {
                let mut sorted_points = Vec::with_capacity(points.len());
                for (ts, h) in points {
                    sorted_points.push((ts, h.summary_view()));
                }

                for statistic in hist_config.statistics() {
                    let suffix = statistic.suffix();
                    let total_len = base_name.len() + 1 + suffix.len();
                    let heap_name;
                    let full: &str = if base_fits && total_len <= name_buf.len() {
                        name_buf[base_name.len() + 1..total_len].copy_from_slice(suffix.as_bytes());
                        simdutf8::basic::from_utf8(&name_buf[..total_len]).expect("valid UTF-8")
                    } else {
                        heap_name = format!("{base_name}.{suffix}");
                        heap_name.as_str()
                    };
                    if let Some(pf) = post_filter {
                        if pf.should_filter_scalar_name(full) {
                            on_post_filtered();
                            continue;
                        }
                    }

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

                    let new_context = context.with_name_and_precomputed_hashes(full, host_tags, tags_hash, origin_hash);
                    emit(Metric::from_parts(new_context, new_values, new_metadata), host_applied);
                }
            }
        }
        values => {
            let adjusted_values = counter_values_to_rate(values, bucket_width_secs);
            let metric = Metric::from_parts(context, adjusted_values, metadata);
            if filter_all_scalars {
                if let Some(pf) = post_filter {
                    if !pf.should_keep(&metric) {
                        on_post_filtered();
                        return;
                    }
                }
            }
            emit(metric, false);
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
    fn frontier_ingestion_closes_an_unvisited_row_before_changing_its_kind() {
        let width = NonZeroU64::new(10).unwrap();
        let mut core = AggregateCore::new(width, 3, None, HistogramConfiguration::default());
        assert!(core.insert_with(12, Metric::gauge("a", [(10, 1.0), (40, 4.0)]), |_, _| 1, |_, _, _| {}));
        assert!(core.insert_with(12, Metric::gauge("b", 2.0), |_, _| 2, |_, _, _| {}));
        assert!(core.insert_with(12, Metric::gauge("c", 3.0), |_, _| 3, |_, _, _| {}));
        assert!(!core.insert_with(12, Metric::gauge("over_limit", 0.0), |_, _| 0, |_, _, _| {}));

        let mut cursor = core.begin_flush(20, false);
        let fresh = Metric::gauge("d", (22, 9.0));
        let fresh = core
            .insert_during_flush(
                &mut cursor,
                22,
                fresh.clone(),
                |_, _| 4,
                |_, _, _| {},
                |_| {},
                |_, _, _| {},
            )
            .unwrap_err();
        assert_eq!(fresh, Metric::gauge("d", (22, 9.0)));

        let mut closed = Vec::new();
        let mut removed = Vec::new();
        assert!(!core.flush_chunk(
            &mut cursor,
            1,
            |_| {},
            |_, _, id| removed.push(id),
            |metric| {
                closed.push(metric);
                None
            }
        ));
        assert_eq!(removed, [3]);
        assert!(!core.context_limit_breached());

        let late = Metric::set("a", (10, "late"));
        assert_eq!(
            core.insert_during_flush(
                &mut cursor,
                22,
                late.clone(),
                |_, _| panic!("the open row keeps its attachment"),
                |context, old, new| {
                    assert_eq!(context.name(), "a");
                    assert_eq!((old, new), (AggregateMetricType::Gauge, AggregateMetricType::Set));
                },
                |values| assert_eq!(values, &MetricValues::gauge((10, 1.0))),
                |_, _, _| panic!("the open row cannot expire"),
            ),
            Ok(true)
        );
        let fresh = core
            .insert_during_flush(&mut cursor, 22, fresh, |_, _| 4, |_, _, _| {}, |_| {}, |_, _, _| {})
            .unwrap_err();

        assert!(!core.flush_chunk(
            &mut cursor,
            2,
            |_| {},
            |_, _, id| removed.push(id),
            |metric| {
                closed.push(metric);
                None
            }
        ));
        assert_eq!(
            closed,
            [
                Metric::gauge("c", (10, 3.0)),
                Metric::gauge("a", (10, 1.0)),
                Metric::gauge("b", (10, 2.0))
            ]
        );
        assert_eq!(removed, [3, 2]);
        assert!(cursor.is_done());
        assert_eq!(
            core.insert_during_flush(
                &mut cursor,
                22,
                fresh.clone(),
                |_, _| 4,
                |_, _, _| {},
                |_| {},
                |_, _, _| {}
            ),
            Ok(true)
        );
        core.finish_flush(cursor);

        let mut cursor = core.begin_flush(30, false);
        closed.clear();
        assert!(!core.flush_chunk(
            &mut cursor,
            2,
            |_| {},
            |_, _, id| removed.push(id),
            |metric| {
                closed.push(metric);
                None
            }
        ));
        core.finish_flush(cursor);
        assert_eq!(closed, [fresh, late]);
        assert_eq!(removed, [3, 2, 4, 1]);
        assert!(core.is_empty());
    }

    #[test]
    fn abort_removes_only_detached_rows_and_keeps_the_previous_cutoff() {
        let width = NonZeroU64::new(10).unwrap();
        let mut core = AggregateCore::new(width, 4, None, HistogramConfiguration::default());
        for name in ["a", "b", "c", "d"] {
            assert!(core.insert_with(12, Metric::gauge(name, (10, 1.0)), |_, _| name, |_, _, _| {}));
        }
        let mut cursor = core.begin_flush(10, false);
        core.flush_chunk(
            &mut cursor,
            4,
            |_| {},
            |_, _, _| panic!("gauges are open"),
            |_| panic!("gauges are open"),
        );
        core.finish_flush(cursor);

        let mut cursor = core.begin_flush(20, false);
        let mut removed = Vec::new();
        let mut record_removal = |context: &Context, kind, id| {
            assert_eq!(context.name(), id);
            assert_eq!(kind, AggregateMetricType::Gauge);
            removed.push(id);
        };
        core.flush_chunk(
            &mut cursor,
            2,
            |_| {},
            &mut record_removal,
            |metric| (metric.context().name() == "c").then_some(metric),
        );
        assert_eq!(cursor.take_deferred(), Some(Metric::gauge("c", (10, 1.0))));
        core.abort_flush(cursor);
        assert_eq!(core.last_flush, 10);
        assert_eq!(core.len(), 2);
        assert!(core.contains_context(Metric::gauge("a", 0.0).context()));
        assert!(core.contains_context(Metric::gauge("b", 0.0).context()));
        assert_eq!(removed, ["d", "c"]);

        assert!(core.insert_with(20, Metric::gauge("new", (20, 2.0)), |_, _| "new", |_, _, _| {}));
        let mut cursor = core.begin_flush(20, false);
        let mut emitted = Vec::new();
        core.flush_chunk(
            &mut cursor,
            3,
            |_| {},
            |_, _, id| removed.push(id),
            |metric| {
                emitted.push(metric);
                None
            },
        );
        core.finish_flush(cursor);
        assert_eq!(emitted, [Metric::gauge("b", (10, 1.0)), Metric::gauge("a", (10, 1.0))]);
        assert_eq!(removed, ["d", "c", "b", "a"]);
        assert_eq!(core.len(), 1);
    }

    #[test]
    fn chunk_budget_accounts_for_unexpanded_histogram_output() {
        let width = NonZeroU64::new(10).unwrap();
        let hist_config = HistogramConfiguration::new(&["count".into(), "sum".into()], &[], true, String::new());
        let mut core = AggregateCore::new(width, 2, None, hist_config);
        let gauge = Metric::gauge("gauge", (10, 1.0));
        let histogram = Metric::histogram("histogram", (10, [2.0]));
        assert!(core.insert(12, gauge.clone()));
        assert!(core.insert(12, histogram.clone()));

        let mut cursor = core.begin_flush(20, false);
        let mut output = Vec::new();
        let mut closed = Vec::new();
        assert!(!core.flush_chunk(
            &mut cursor,
            3,
            |values| closed.push(AggregateMetricType::from(values)),
            |_, _, _| {},
            |metric| {
                output.push(metric);
                None
            }
        ));
        assert_eq!(output, [gauge]);
        assert_eq!(closed, [AggregateMetricType::Gauge, AggregateMetricType::Histogram]);
        assert!(cursor.is_done() && cursor.has_deferred());

        output.clear();
        assert!(core.flush_chunk(
            &mut cursor,
            2,
            |_| panic!("count only once"),
            |_, _, _| panic!("remove only once"),
            |metric| {
                output.push(metric);
                None
            }
        ));
        assert_eq!(output.as_slice(), std::slice::from_ref(&histogram));
        core.finish_flush(cursor);

        assert!(core.insert(12, histogram));
        output.clear();
        core.flush_into(20, false, |metric| output.push(metric));
        let names: Vec<_> = output.iter().map(|metric| metric.context().name()).collect();
        assert_eq!(names, ["histogram", "histogram.count", "histogram.sum"]);
    }

    #[test]
    fn cursor_splits_at_the_aligned_bucket_boundary_unless_final() {
        let width = NonZeroU64::new(10).unwrap();
        let mut core = AggregateCore::<()>::new(width, 1, None, HistogramConfiguration::default());
        core.last_flush = 987;
        for (cutoff, final_flush, split, zeros) in [
            (1005, false, 999, 980..1000),
            (1010, false, 1009, 980..1010),
            (1005, true, u64::MAX, 980..1005),
        ] {
            let cursor = core.begin_flush(cutoff, final_flush);
            assert_eq!(cursor.split_timestamp, split);
            assert_eq!(cursor.zero_buckets, zeros);
            core.abort_flush(cursor);
        }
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
        let mut removed = Vec::new();
        core.flush_chunk(
            &mut cursor,
            1,
            |_| {},
            |context, kind, attachment| {
                removed.push((context.name().to_string(), kind, attachment.label));
            },
            |_| None,
        );
        assert_eq!(drops.get(), 1);
        core.flush_chunk(
            &mut cursor,
            1,
            |_| {},
            |context, kind, attachment| {
                removed.push((context.name().to_string(), kind, attachment.label));
            },
            |_| None,
        );
        core.finish_flush(cursor);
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

    #[test]
    fn single_packed_counter_close_slot_preserves_negative_zero_open_buckets_and_expiry() {
        let width = NonZeroU64::new(10).unwrap();
        let mut core = AggregateCore::<()>::new(
            width,
            100,
            Some(Duration::from_secs(30)),
            HistogramConfiguration::default(),
        );

        // Window 1 [10, 20): insert `-0.0` counter (no prior `last_flush` -> no zero-fill).
        assert!(core.insert(12, Metric::counter("neg_zero", -0.0)));
        let mut w1 = Vec::new();
        core.flush_into(20, false, |m| w1.push(m));
        assert_eq!(w1.len(), 1);
        match w1[0].values() {
            MetricValues::Rate(pts, _) => {
                let v = pts.single_point().unwrap().1;
                assert!(v == 0.0 && v.is_sign_negative(), "expected -0.0 when no zero-fill ran");
            }
            other => panic!("expected Rate, got {other:?}"),
        }

        // Window 2 [20, 30): insert `-0.0` again while `last_flush = 20` (`zero_buckets = 20..30` overlaps bucket 20 ->
        // merging `+0.0` must produce `+0.0` matching `values.merge(counter((20, 0.0)))`).
        assert!(core.insert(22, Metric::counter("neg_zero", -0.0)));
        // Also insert an open-bucket counter in [30, 40) that must stay retained at cutoff=30.
        assert!(core.insert(32, Metric::counter("future_open", 5.0)));

        let mut w2 = Vec::new();
        core.flush_into(30, false, |m| w2.push(m));
        let nz = w2
            .iter()
            .find(|m| m.context().name() == "neg_zero")
            .expect("neg_zero flushed");
        match nz.values() {
            MetricValues::Rate(pts, _) => {
                let v = pts.single_point().unwrap().1;
                assert!(
                    v == 0.0 && v.is_sign_positive(),
                    "expected +0.0 after zero-fill overlap"
                );
            }
            other => panic!("expected Rate, got {other:?}"),
        }
        // `future_open` had bucket [30, 40) open, plus zero-fill for [20, 30) since `last_flush = 20`.
        assert!(core.contains_context(Metric::counter("future_open", 0.0).context()));

        // Multi-window idle gap flush at t=70 expires `neg_zero` (`last_seen = 22 + 30 = 52 < 70`).
        let mut w3 = Vec::new();
        core.flush_into(70, false, |m| w3.push(m));
        assert!(!core.contains_context(Metric::counter("neg_zero", 0.0).context()));
        assert!(!core.contains_context(Metric::counter("future_open", 0.0).context()));
        assert!(core.is_empty());

        // `context_limit == 0` rejects admission cleanly without panicking.
        let mut zero_limit = AggregateCore::<()>::new(width, 0, None, HistogramConfiguration::default());
        assert!(!zero_limit.insert(10, Metric::counter("rejected", 1.0)));
        assert!(zero_limit.context_limit_breached());
        assert!(zero_limit.is_empty());
    }
}
