use std::{
    future::pending,
    num::NonZeroU64,
    sync::Mutex,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use saluki_common::{sync::live::Live, time::get_unix_timestamp};
use saluki_core::{
    accounting::{MemoryBounds, MemoryBoundsBuilder, UsageExpr},
    components::{transforms::*, BuildContext},
    data_model::event::{
        metric::{context::Context, *},
        Event, EventType,
    },
    observability::ComponentMetricsExt as _,
    topology::{interconnect::BufferedDispatcher, EventsBuffer, OutputDefinition},
};
use saluki_error::{generic_error, GenericError};
use saluki_metrics::MetricsBuilder;
#[cfg(test)]
use saluki_transform_kernels::aggregate::{align_to_bucket_start, is_bucket_closed};
pub use saluki_transform_kernels::aggregate::{AggregateContextSnapshotEntry, AggregateMetricType};
use saluki_transform_kernels::aggregate::{AggregateCore, InsertResult};
use tokio::{
    select,
    sync::{mpsc, oneshot},
    time::interval_at,
};
use tracing::{debug, error, info, trace, warn};

mod telemetry;
use self::telemetry::{origin_telemetry_bytes, FlushCounts, OriginContextId, Telemetry};

mod config;
pub use self::config::HistogramConfiguration;

mod lanes;
pub use self::lanes::MetricAggregationInterval;
use self::lanes::{
    scalar_heap_point_capacity, sort_and_validate_metric_intervals, AggregationLanes, CompiledMetricInterval,
};

mod schedule;
use self::schedule::UpdateAction;

const CONTEXT_SNAPSHOT_REQUEST_CHANNEL_CAPACITY: usize = 1;

type AggregateContextSnapshot = Vec<AggregateContextSnapshotEntry>;
type AggregateContextSnapshotRequest = oneshot::Sender<AggregateContextSnapshot>;
type AggregateContextSnapshotRequestReceiver = mpsc::Receiver<AggregateContextSnapshotRequest>;

/// A handle for requesting retained-context snapshots from an aggregate transform.
///
/// Snapshot construction runs on the aggregate owner task. The returned entries contain shared context handles and
/// small metric metadata, allowing callers to perform heavier processing after the owner resumes ingestion.
#[derive(Clone, Debug)]
pub struct AggregateContextSnapshotHandle {
    requests: mpsc::Sender<AggregateContextSnapshotRequest>,
}

impl AggregateContextSnapshotHandle {
    /// Requests the aggregate transform's current retained contexts.
    ///
    /// The returned snapshot uses O(context count) memory. After delivery, the caller owns this memory, so callers that
    /// retain snapshots must include their retained size in their own memory accounting.
    ///
    /// # Errors
    ///
    /// Returns an error if the aggregate owner is unavailable or stops before responding.
    pub async fn snapshot(&self) -> Result<Vec<AggregateContextSnapshotEntry>, GenericError> {
        let (response_tx, response_rx) = oneshot::channel();
        self.requests
            .send(response_tx)
            .await
            .map_err(|_| generic_error!("aggregate context snapshot owner is unavailable"))?;

        response_rx
            .await
            .map_err(|_| generic_error!("aggregate context snapshot owner stopped before responding"))
    }
}

/// Creates a retained-context snapshot handle and its owner-side receiver.
///
/// The receiver belongs to the aggregate transform, and is supplied to it through
/// [`AggregateConfiguration::context_snapshot_receiver`]. The handle belongs to whoever requests snapshots, and can be
/// cloned to let several callers request them.
pub fn aggregate_context_snapshot_channel() -> (AggregateContextSnapshotHandle, AggregateContextSnapshotReceiver) {
    let (requests, receiver) = mpsc::channel(CONTEXT_SNAPSHOT_REQUEST_CHANNEL_CAPACITY);
    (
        AggregateContextSnapshotHandle { requests },
        AggregateContextSnapshotReceiver {
            receiver: Mutex::new(Some(receiver)),
        },
    )
}

#[inline]
fn send_context_snapshot_if_open(
    response: AggregateContextSnapshotRequest, build_snapshot: impl FnOnce() -> AggregateContextSnapshot,
) {
    if response.is_closed() {
        return;
    }

    let _ = response.send(build_snapshot());
}

/// An accepted retained-context snapshot request for test fixtures.
#[cfg(any(test, feature = "test-util"))]
pub struct AggregateContextSnapshotPendingResponse {
    response: AggregateContextSnapshotRequest,
}

#[cfg(any(test, feature = "test-util"))]
impl AggregateContextSnapshotPendingResponse {
    /// Responds to the accepted snapshot request with the supplied entries.
    ///
    /// If the requester was canceled after the request was accepted, the response is discarded.
    pub fn respond(self, snapshot: Vec<AggregateContextSnapshotEntry>) {
        let _ = self.response.send(snapshot);
    }
}

/// A responder for retained-context snapshot test fixtures.
#[cfg(any(test, feature = "test-util"))]
pub struct AggregateContextSnapshotResponder {
    receiver: AggregateContextSnapshotRequestReceiver,
}

#[cfg(any(test, feature = "test-util"))]
impl AggregateContextSnapshotResponder {
    /// Waits for one snapshot request and responds with the supplied entries.
    ///
    /// A canceled requester is treated as a successful no-op delivery.
    ///
    /// # Errors
    ///
    /// Returns an error if the request channel closes before a request arrives.
    pub async fn respond(&mut self, snapshot: Vec<AggregateContextSnapshotEntry>) -> Result<(), GenericError> {
        self.receive().await?.respond(snapshot);
        Ok(())
    }

    /// Waits for one snapshot request and returns its pending response.
    ///
    /// The returned response lets tests deterministically control whether the owner responds, stops, or outlives a
    /// canceled requester after accepting the request.
    ///
    /// # Errors
    ///
    /// Returns an error if the request channel closes before a request arrives.
    pub async fn receive(&mut self) -> Result<AggregateContextSnapshotPendingResponse, GenericError> {
        let response = self
            .receiver
            .recv()
            .await
            .ok_or_else(|| generic_error!("aggregate context snapshot request channel is closed"))?;
        Ok(AggregateContextSnapshotPendingResponse { response })
    }

    /// Waits for one snapshot request and stops without responding.
    ///
    /// This accepts the request from the owner channel before dropping its one-shot response sender, allowing tests to
    /// distinguish an owner that stops mid-request from an owner whose request channel is unavailable.
    ///
    /// # Errors
    ///
    /// Returns an error if the request channel closes before a request arrives.
    pub async fn stop_after_receiving(&mut self) -> Result<(), GenericError> {
        drop(self.receive().await?);
        Ok(())
    }
}

/// Creates a retained-context snapshot handle and owner-side responder for tests.
#[cfg(any(test, feature = "test-util"))]
pub fn aggregate_context_snapshot_channel_for_test(
) -> (AggregateContextSnapshotHandle, AggregateContextSnapshotResponder) {
    let (requests, receiver) = mpsc::channel(CONTEXT_SNAPSHOT_REQUEST_CHANNEL_CAPACITY);
    (
        AggregateContextSnapshotHandle { requests },
        AggregateContextSnapshotResponder { receiver },
    )
}

/// The owner side of a retained-context snapshot channel.
///
/// The aggregate transform takes the receiver out of this holder when it is built. A receiver can only be taken once,
/// so an [`AggregateConfiguration`] holding one can only build a single transform.
pub struct AggregateContextSnapshotReceiver {
    receiver: Mutex<Option<AggregateContextSnapshotRequestReceiver>>,
}

impl AggregateContextSnapshotReceiver {
    fn take_receiver(&self) -> Result<AggregateContextSnapshotRequestReceiver, GenericError> {
        let mut receiver = self
            .receiver
            .lock()
            .map_err(|_| generic_error!("aggregate context snapshot receiver lock is poisoned"))?;
        receiver
            .take()
            .ok_or_else(|| generic_error!("aggregate context snapshot receiver has already been taken"))
    }
}

/// Aggregate transform.
///
/// Aggregates metrics into fixed-size windows, flushing them at a regular interval.
///
/// ## Zero-value counters
///
/// When metrics are aggregated and then flushed, they're typically removed entirely from the aggregation state. Unless
/// they're updated again, they won't be emitted again. However, for counters, a slightly different approach is
/// taken by tracking "zero-value" counters.
///
/// Counters are aggregated and flushed normally. However, when flushed, counters are added to a list of "zero-value"
/// counters, and if those counters aren't updated again, the transform emits a copy of the counter with a value of
/// zero. It does this until the counter is updated again, or the zero-value counter expires (no updates), whichever
/// comes first.
///
/// This provides a continuity in the output of a counter, from the perspective of a downstream system, when counters
/// are otherwise sparse. The expiration period is configurable, and allows a trade-off in how sparse/infrequent the
/// updates to counters can be versus how long it takes for counters that don't exist anymore to actually cease to be
/// emitted.
pub struct AggregateConfiguration {
    /// Size of the aggregation window, in seconds.
    ///
    /// Metrics are aggregated into fixed-size windows, such that all updates to the same metric within a window are
    /// aggregated into a single metric. The window size controls how efficiently metrics are aggregated, and in turn,
    /// how many data points are emitted downstream.
    pub window_duration_seconds: NonZeroU64,

    /// Metric-name prefix rules that override the default aggregation window.
    ///
    /// Each rule maps a metric-name prefix to its own aggregation window. A metric whose name starts with a rule's
    /// prefix is aggregated into that window, while metrics that match no rule keep using `window_duration_seconds`.
    ///
    /// The default is an empty list, which applies `window_duration_seconds` to every metric.
    ///
    /// Rules are validated when the transform is built, and invalid configuration stops startup rather than being
    /// silently ignored: prefixes must be non-empty and must not overlap each other, and `interval_seconds` must be
    /// a positive divisor of 60. Changes require restarting the component.
    ///
    /// Shorter intervals emit more points downstream and retain more buckets between flushes, which raises memory
    /// use under the same context limit. Only narrow the interval for prefixes that genuinely need finer-grained
    /// resolution, such as gauges feeding live dashboards, and keep everything else on the default window.
    /// Aggregation window overrides selected by metric-name prefix.
    ///
    /// Delivered as a [`Live`] view so runtime configuration updates can schedule aligned interval transitions
    /// without restarting the transform. Rules are validated at build time and on each update.
    pub metric_intervals: Live<Vec<MetricAggregationInterval>>,

    /// How often to flush buckets.
    ///
    /// This represents a trade-off between the savings in network bandwidth (sending fewer requests to downstream
    /// systems, etc) and the frequency of updates (how often updates to a metric are emitted).
    pub primary_flush_interval: Duration,

    /// Maximum number of contexts retained across all aggregation windows.
    ///
    /// A context is the unique combination of a metric name and its set of tags. For example,
    /// `metric.name.here{tag1=A,tag2=B}` represents a single context, and would be different than
    /// `metric.name.here{tag1=A,tag2=C}`.
    ///
    /// When the maximum is reached, updates to retained contexts continue while metrics introducing new contexts are
    /// dropped until a flush releases capacity.
    pub context_limit: usize,

    /// Whether to flush open buckets when stopping the transform.
    ///
    /// Normally, open buckets (a bucket whose end hasn't yet occurred) aren't flushed when the transform is stopped.
    /// This is done to avoid the chance of flushing a partial window, restarting the process, and then flushing the
    /// same window again. Downstream systems sometimes can't cope with this gracefully, as there is no way to
    /// determine that it's an incremental update, and so they treat it as an absolute update, overwriting the
    /// previously flushed value.
    ///
    /// In cases where flushing all outstanding data is paramount, this can be enabled.
    pub flush_open_windows: bool,

    /// How long to keep idle counters alive after they've been flushed, in seconds.
    ///
    /// When metrics are flushed, they're removed from the aggregation state. However, if a counter expiration is set,
    /// counters will be kept alive in an "idle" state. For as long as a counter is idle, but not yet expired, a zero
    /// value will be emitted for it during each flush. This allows more gracefully handling sparse counters, where
    /// updates are infrequent but leaving gaps in the time series would be undesirable from a user experience
    /// perspective.
    ///
    /// After a counter has been idle (no updates) for longer than the expiry period, it will be completely removed and
    /// no further zero values will be emitted.
    ///
    /// A value of `0`, or `None`, disables idle counter keep-alive.
    pub counter_expiry_seconds: Option<u64>,

    /// Statistics to calculate over histograms, and how to copy them to distributions.
    pub hist_config: HistogramConfiguration,

    /// Whether to emit active context counts grouped by resolved origin tags.
    ///
    /// Defaults to `false` in runtime configuration. Enable this to diagnose origin-specific context usage.
    /// Contexts without origin tags are skipped. At most 199 origin groups and one `origin_overflow:true`
    /// series are registered. Groups exceeding 32 tags or 4096 bytes of encoded labels also contribute to overflow.
    /// A context stays in its original group until expiry; vacant origin slots can admit new contexts. The total
    /// across all series is exact, but an origin's own series is too low while any of its contexts are counted in
    /// overflow. An emptied group reports 0 until idle eviction removes its series.
    pub origin_telemetry_enabled: bool,

    /// Owner side of the channel used to serve retained-context snapshot requests.
    ///
    /// This is runtime wiring rather than configuration: it carries no settings, and is created by the caller with
    /// [`aggregate_context_snapshot_channel`] so that the caller keeps the matching handle.
    pub context_snapshot_receiver: AggregateContextSnapshotReceiver,
}

#[cfg(test)]
impl AggregateConfiguration {
    /// Creates a fixture configuration, for tests that exercise aggregation behavior rather than configuration.
    ///
    /// The snapshot handle paired with the configuration's receiver is dropped. Tests that request snapshots build the
    /// channel with [`aggregate_context_snapshot_channel`] and override `context_snapshot_receiver`.
    fn for_test() -> Self {
        let (_handle, context_snapshot_receiver) = aggregate_context_snapshot_channel();

        Self {
            window_duration_seconds: NonZeroU64::new(10).expect("not zero"),
            metric_intervals: Live::new_fixed(Vec::new()),
            primary_flush_interval: Duration::from_secs(15),
            context_limit: 1_000_000,
            flush_open_windows: false,
            counter_expiry_seconds: Some(300),
            hist_config: HistogramConfiguration::default(),
            origin_telemetry_enabled: false,
            context_snapshot_receiver,
        }
    }
}

#[async_trait]
impl TransformBuilder for AggregateConfiguration {
    async fn build(&self, context: BuildContext) -> Result<Box<dyn Transform + Send>, GenericError> {
        let context_snapshot_requests = self.context_snapshot_receiver.take_receiver()?;
        let metrics_builder = MetricsBuilder::from_component_context(context.component_context());
        let telemetry = Telemetry::new(&metrics_builder, self.origin_telemetry_enabled);

        if !60u64.is_multiple_of(self.window_duration_seconds.get()) {
            return Err(generic_error!(
                "aggregate window duration ({}s) must be a positive divisor of 60: 1, 2, 3, 4, 5, 6, 10, 12, 15, 20, 30, or 60 seconds",
                self.window_duration_seconds.get()
            ));
        }

        let mut metric_intervals = self.metric_intervals.to_vec();
        sort_and_validate_metric_intervals(&mut metric_intervals)?;
        let state = AggregationLanes::new(
            self.window_duration_seconds,
            &metric_intervals,
            self.context_limit,
            self.counter_expiry_seconds.filter(|s| *s != 0).map(Duration::from_secs),
            self.hist_config.clone(),
            telemetry.clone(),
        );

        Ok(Box::new(Aggregate {
            state,
            metric_intervals: self.metric_intervals.clone(),
            telemetry,
            primary_flush_interval: self.primary_flush_interval,
            flush_open_windows: self.flush_open_windows,
            context_snapshot_requests: Some(context_snapshot_requests),
        }))
    }

    fn input_event_type(&self) -> EventType {
        EventType::Metric
    }

    fn outputs(&self) -> &[OutputDefinition<EventType>] {
        static OUTPUTS: &[OutputDefinition<EventType>] = &[OutputDefinition::default_output(EventType::Metric)];
        OUTPUTS
    }
}

impl MemoryBounds for AggregateConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        // Estimate retained scalar storage from the configured cadence. SmallVec spills the entire
        // buffer to the heap, including slots formerly held inline, and rounds growth up geometrically.
        // We size conservatively against the shortest configured interval across the full context limit,
        // since any fraction of active contexts can match that prefix. Delayed flushes and variable-size
        // non-scalar values retain their existing workload-dependent accounting limitations; this is not
        // a hard allocation limit.
        let minimum_interval_seconds = self
            .metric_intervals
            .iter()
            .map(|rule| rule.interval_seconds.get())
            .chain(std::iter::once(self.window_duration_seconds.get()))
            .min()
            .expect("the default aggregation interval is always present");
        let interval_nanos = u128::from(minimum_interval_seconds) * 1_000_000_000;
        let retained_scalar_points = self
            .primary_flush_interval
            .as_nanos()
            .div_ceil(interval_nanos)
            .saturating_add(1)
            .min(usize::MAX as u128) as usize;
        let heap_scalar_points = scalar_heap_point_capacity(retained_scalar_points);
        let scalar_point_size = std::mem::size_of::<Option<NonZeroU64>>() + std::mem::size_of::<f64>();
        // The transform keeps a compiled copy of every rule, where each rule holds its prefix string on the heap,
        // and one aggregation lane per distinct interval. Both are fixed by configuration.
        let prefix_table_bytes = self
            .metric_intervals
            .iter()
            .map(|rule| std::mem::size_of::<CompiledMetricInterval>() + rule.metric_prefix.len())
            .sum();
        let lane_count = self
            .metric_intervals
            .iter()
            .map(|rule| rule.interval_seconds)
            .chain(std::iter::once(self.window_duration_seconds))
            .collect::<std::collections::HashSet<NonZeroU64>>()
            .len();

        builder
            .minimum()
            // Capture the size of the heap allocation when the component is built.
            .with_single_value::<Aggregate>("component struct");
        builder
            .firm()
            // Account for the aggregation state map, where we map contexts to the merged metric.
            .with_expr(UsageExpr::product(
                "aggregation state map",
                UsageExpr::sum(
                    "context map entry",
                    UsageExpr::struct_size::<Context>("context"),
                    UsageExpr::constant(
                        "aggregated metric",
                        AggregateCore::<OriginContextId>::entry_size_bytes(),
                    ),
                ),
                UsageExpr::config("aggregate_context_limit", self.context_limit),
            ))
            // Account for the reusable flush-key buffer populated by `AggregateCore::begin_flush` and retained across
            // flushes while the aggregation state remains live.
            .with_expr(UsageExpr::product(
                "flush key buffer",
                UsageExpr::struct_size::<Context>("context"),
                UsageExpr::config("aggregate_context_limit", self.context_limit),
            ))
            .with_expr(UsageExpr::product(
                "heap scalar aggregation points",
                UsageExpr::product(
                    "heap scalar capacity per context",
                    UsageExpr::constant("scalar point", scalar_point_size),
                    UsageExpr::constant("point capacity", heap_scalar_points),
                ),
                UsageExpr::config("aggregate_context_limit", self.context_limit),
            ))
            // Account for the compiled prefix table and the per-interval lane states, which exist even before any
            // metric is aggregated.
            .with_fixed_amount("metric interval prefix table", prefix_table_bytes)
            .with_expr(UsageExpr::product(
                "aggregation lane states",
                UsageExpr::struct_size::<AggregationState>("aggregation lane state"),
                UsageExpr::constant("lane count", lane_count),
            ))
            // A snapshot is constructed while the aggregation state remains live, so its peak allocation is additive.
            .with_expr(UsageExpr::product(
                "retained context snapshot",
                UsageExpr::struct_size::<AggregateContextSnapshotEntry>("snapshot entry"),
                UsageExpr::config("aggregate_context_limit", self.context_limit),
            ));

        if self.origin_telemetry_enabled {
            // Origin telemetry has independent series and byte limits, including owned label storage and
            // registry/resolver copies rather than assuming strings share the metric context's allocation.
            builder.firm().with_fixed_amount(
                "bounded origin context telemetry",
                origin_telemetry_bytes(self.primary_flush_interval),
            );
        }
    }
}

pub struct Aggregate {
    state: AggregationLanes,
    metric_intervals: Live<Vec<MetricAggregationInterval>>,
    telemetry: Telemetry,
    primary_flush_interval: Duration,
    flush_open_windows: bool,
    context_snapshot_requests: Option<AggregateContextSnapshotRequestReceiver>,
}

#[async_trait]
impl Transform for Aggregate {
    async fn run(mut self: Box<Self>, mut context: TransformContext) -> Result<(), GenericError> {
        let mut health = context.take_health_handle();

        let mut primary_flush = interval_at(
            tokio::time::Instant::now() + self.primary_flush_interval,
            self.primary_flush_interval,
        );
        let mut final_primary_flush = false;

        health.mark_ready();
        debug!("Aggregation transform started.");

        loop {
            select! {
                _ = health.live() => continue,
                _ = primary_flush.tick() => {
                    // We've reached the end of the current window. Flush our aggregation state and forward the metrics
                    // onwards. Regardless of whether any metrics were aggregated, we always update the aggregation
                    // state to track the start time of the current aggregation window.
                    if !self.state.is_empty() {
                        debug!("Flushing aggregated metrics...");

                        let should_flush_open_windows = final_primary_flush && self.flush_open_windows;

                        // Remember if the context limit had been surpassed before this flush.
                        let was_breached = self.state.context_limit_breached();

                        let mut dispatcher = context.dispatcher().buffered().expect("default output should always exist");
                        let flush = async {
                            let flush_start = Instant::now();

                            if let Err(e) = self.state.flush(get_unix_timestamp(), should_flush_open_windows, &mut dispatcher).await {
                                error!(error = %e, "Failed to flush aggregation state.");
                            }

                            self.telemetry.increment_flushes();

                            // If flush recovered us from a breach, log the recovery.
                            if was_breached && !self.state.context_limit_breached() {
                                info!("Context limit no longer exceeded, metrics are being accepted again.");
                            }

                            match dispatcher.flush().await {
                                Ok(aggregated_events) => debug!(aggregated_events, "Dispatched events."),
                                Err(e) => error!(error = %e, "Failed to flush aggregated events."),
                            }

                            self.telemetry.record_last_flush_duration(flush_start.elapsed());
                        };
                        tokio::pin!(flush);

                        // A flush can wait a long time for space in a full downstream channel. Keep answering liveness
                        // probes while it waits. Probes go first so that a waiting probe is seen on every wakeup, even
                        // when the flush would use up the task's cooperative budget.
                        loop {
                            select! {
                                biased;
                                _ = health.live() => {},
                                _ = &mut flush => break,
                            }
                        }
                    }

                    // If this is the final flush, we break out of the loop.
                    if final_primary_flush {
                        debug!("All aggregation complete.");
                        break
                    }
                },
                snapshot_request = receive_context_snapshot_request(&mut self.context_snapshot_requests) => {
                    match snapshot_request {
                        Some(response) => {
                            send_context_snapshot_if_open(response, || self.state.snapshot_contexts());
                        }
                        None => self.context_snapshot_requests = None,
                    }
                },
                next_intervals = self.metric_intervals.changed(), if !final_primary_flush => {
                    let now = get_unix_timestamp();
                    match self.state.schedule_metric_intervals(now, next_intervals) {
                        Ok(UpdateAction::NoChange) => {}
                        Ok(UpdateAction::CancelledPending) => {
                            debug!("Cancelled pending metric aggregation interval transition; rules reverted to active state.");
                        }
                        Ok(UpdateAction::Scheduled { cutover }) => {
                            debug!(cutover, "Scheduled metric aggregation interval transition.");
                        }
                        Err(error) => {
                            warn!(error = %error, "Rejected invalid metric aggregation interval update; keeping active rules.");
                        }
                    }
                },
                maybe_events = context.events().next(), if !final_primary_flush => match maybe_events {
                    Some(events) => {
                        trace!(events_len = events.len(), "Received events.");

                        let current_time = get_unix_timestamp();

                        for metric in events.into_events::<Metric>() {
                            let was_breached = self.state.context_limit_breached();
                            if !self.state.insert(current_time, metric) {
                                trace!("Dropping metric due to context limit.");
                                if !was_breached {
                                    // First drop since the last recovery — emit a single warning.
                                    warn!(context_limit = self.state.context_limit, "Context limit reached, \
                                    dropping metrics. Consider increasing `aggregate_context_limit`.");
                                }
                                self.telemetry.increment_events_dropped();
                            }
                        }
                    },
                    None => {
                        // We've reached the end of our input stream, so mark ourselves for a final flush and reset the
                        // interval so it ticks immediately on the next loop iteration.
                        final_primary_flush = true;
                        primary_flush.reset_immediately();

                        debug!("Aggregation transform stopping...");
                    }
                },
            }
        }

        debug!("Aggregation transform stopped.");

        Ok(())
    }
}

async fn receive_context_snapshot_request(
    receiver: &mut Option<AggregateContextSnapshotRequestReceiver>,
) -> Option<AggregateContextSnapshotRequest> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => pending().await,
    }
}

struct AggregationState {
    core: AggregateCore<OriginContextId>,
    telemetry: Telemetry,
}

impl AggregationState {
    fn new(
        bucket_width_secs: NonZeroU64, counter_expiration: Option<Duration>, hist_config: HistogramConfiguration,
        telemetry: Telemetry,
    ) -> Self {
        Self {
            // `AggregationLanes` enforces the global context limit across all lanes via `insert_into`.
            core: AggregateCore::new(bucket_width_secs, usize::MAX, counter_expiration, hist_config),
            telemetry,
        }
    }

    fn retire_context_at(&mut self, context: &Context, cutover: u64) {
        self.core.retire_context_at(context, cutover);
    }

    fn is_empty(&self) -> bool {
        self.core.is_empty()
    }

    #[cfg(test)]
    fn snapshot_contexts(&self) -> Vec<AggregateContextSnapshotEntry> {
        self.core.snapshot_contexts()
    }

    fn append_context_snapshot(&self, snapshot: &mut Vec<AggregateContextSnapshotEntry>) {
        self.core.append_context_snapshot(snapshot);
    }

    #[cfg(test)]
    fn insert(&mut self, timestamp: u64, metric: Metric) -> bool {
        !matches!(self.insert_into(timestamp, metric, true), InsertResult::Dropped)
    }

    fn insert_into(&mut self, timestamp: u64, metric: Metric, allow_new_context: bool) -> InsertResult {
        let telemetry = &self.telemetry;
        self.core
            .insert_with_budget(timestamp, metric, allow_new_context, |context, values| {
                telemetry.increment_contexts(context, values)
            })
    }

    #[cfg(test)]
    async fn flush(
        &mut self, current_time: u64, flush_open_buckets: bool, dispatcher: &mut BufferedDispatcher<'_, EventsBuffer>,
    ) -> Result<(), GenericError> {
        let mut flush_counts = FlushCounts::default();
        self.flush_into(current_time, flush_open_buckets, dispatcher, &mut flush_counts)
            .await?;
        self.telemetry.record_last_flush_counts(&flush_counts);
        Ok(())
    }

    async fn flush_into(
        &mut self, current_time: u64, flush_open_buckets: bool, dispatcher: &mut BufferedDispatcher<'_, EventsBuffer>,
        flush_counts: &mut FlushCounts,
    ) -> Result<(), GenericError> {
        // Flush one context per chunk so that if `dispatcher.push` fails mid-flush, only the single in-flight context
        // has had its closed values drained (matching pre-cursor blast radius) while still dropping the borrow on
        // `self.core` across `.await`.
        const FLUSH_CHUNK_SIZE: usize = 1;

        let mut cursor = self.core.begin_flush(current_time, flush_open_buckets);
        let mut chunk_metrics = Vec::new();

        loop {
            chunk_metrics.clear();
            let telemetry = &self.telemetry;
            let has_more = self.core.flush_chunk(
                &mut cursor,
                FLUSH_CHUNK_SIZE,
                |closed_values| telemetry.increment_flushed(closed_values, flush_counts),
                |metric| chunk_metrics.push(metric),
            );

            for metric in chunk_metrics.drain(..) {
                dispatcher.push(Event::Metric(metric)).await?;
            }

            if !has_more {
                break;
            }
        }

        let telemetry = &self.telemetry;
        self.core.finish_flush(cursor, |context, values, origin_id| {
            telemetry.decrement_contexts(context, values, origin_id);
        });

        Ok(())
    }
}

// TODO: One thing we ought to consider is a property test, specifically a state machine property test, where we
// generate a randomized offset to start time from, a bucket width, flush interval, and operations, and so on... and
// then we run it to make sure that we are always generating sequential timestamps for data points, etc.
#[cfg(test)]
mod tests {
    use std::{cell::Cell, mem::size_of};

    use float_cmp::ApproxEqRatio as _;
    use saluki_core::{
        accounting::ComponentRegistry,
        components::{test_util::TestComponentDriver, ComponentContext},
        data_model::tags::{Tag, TagSet},
        support::SubsystemIdentifier,
        topology::{interconnect::Dispatcher, EventsDispatcher, OutputName},
    };
    use saluki_metrics::test::TestRecorder;
    use saluki_transform_kernels::histogram::HistogramStatistic;
    use stringtheory::MetaString;
    use tokio::sync::{mpsc, oneshot};

    use super::*;

    const BUCKET_WIDTH_SECS: NonZeroU64 = NonZeroU64::new(10).expect("not zero");
    const BUCKET_WIDTH: Duration = Duration::from_secs(BUCKET_WIDTH_SECS.get());
    const COUNTER_EXPIRE_SECS: u64 = 20;
    const COUNTER_EXPIRE: Option<Duration> = Some(Duration::from_secs(COUNTER_EXPIRE_SECS));

    /// Gets the bucket start timestamp for the given step.
    const fn bucket_ts(step: u64) -> u64 {
        align_to_bucket_start(insert_ts(step), BUCKET_WIDTH_SECS)
    }

    /// Gets the insert timestamp for the given step.
    const fn insert_ts(step: u64) -> u64 {
        (BUCKET_WIDTH_SECS.get() * (step + 1)) - 2
    }

    /// Gets the flush timestamp for the given step.
    const fn flush_ts(step: u64) -> u64 {
        BUCKET_WIDTH_SECS.get() * (step + 1)
    }

    struct DispatcherReceiver {
        receiver: mpsc::Receiver<EventsBuffer>,
    }

    impl DispatcherReceiver {
        fn collect_next(&mut self) -> Vec<Metric> {
            match self.receiver.try_recv() {
                Ok(event_buffer) => {
                    let mut metrics = event_buffer
                        .into_iter()
                        .filter_map(|event| event.try_into_metric())
                        .collect::<Vec<Metric>>();

                    metrics.sort_by(|a, b| a.context().name().cmp(b.context().name()));
                    metrics
                }
                Err(_) => Vec::new(),
            }
        }
    }

    /// Constructs a basic `Dispatcher` with a fixed-size event buffer.
    fn build_basic_dispatcher() -> (EventsDispatcher, DispatcherReceiver) {
        let context = ComponentContext::test_transform("test");
        let mut dispatcher = Dispatcher::new(context);

        let (buffer_tx, buffer_rx) = mpsc::channel(1);
        dispatcher.add_output(OutputName::Default).unwrap();
        dispatcher
            .attach_sender_to_output(&OutputName::Default, buffer_tx)
            .unwrap();

        (dispatcher, DispatcherReceiver { receiver: buffer_rx })
    }

    async fn get_flushed_metrics(timestamp: u64, state: &mut AggregationState) -> Vec<Metric> {
        get_flushed_metrics_with_open_windows(timestamp, true, state).await
    }

    async fn get_flushed_metrics_with_open_windows(
        timestamp: u64, flush_open_buckets: bool, state: &mut AggregationState,
    ) -> Vec<Metric> {
        let (dispatcher, mut dispatcher_receiver) = build_basic_dispatcher();
        let mut buffered_dispatcher = dispatcher.buffered().expect("default output should always exist");

        // Flush the metrics to an event buffer.
        state
            .flush(timestamp, flush_open_buckets, &mut buffered_dispatcher)
            .await
            .expect("should not fail to flush aggregation state");

        // Flush our buffered dispatcher, which should ensure that the event buffer is sent out, and then read it from the
        // receiver:
        buffered_dispatcher
            .flush()
            .await
            .expect("should not fail to flush buffered sender");

        dispatcher_receiver.collect_next()
    }

    async fn get_flushed_lane_metrics(
        timestamp: u64, flush_open_buckets: bool, state: &mut AggregationLanes,
    ) -> Vec<Metric> {
        let (dispatcher, mut dispatcher_receiver) = build_basic_dispatcher();
        let mut buffered_dispatcher = dispatcher.buffered().expect("default output should always exist");

        state
            .flush(timestamp, flush_open_buckets, &mut buffered_dispatcher)
            .await
            .expect("should not fail to flush aggregation lanes");
        buffered_dispatcher
            .flush()
            .await
            .expect("should not fail to flush buffered sender");

        dispatcher_receiver.collect_next()
    }

    macro_rules! compare_points {
        (scalar, $expected:expr, $actual:expr, $error_ratio:literal) => {
            for (idx, (expected_value, actual_value)) in $expected.into_iter().zip($actual.into_iter()).enumerate() {
                let (expected_ts, expected_point) = expected_value;
                let (actual_ts, actual_point) = actual_value;

                assert_eq!(
                    expected_ts, actual_ts,
                    "timestamp for value #{} does not match: {:?} (expected) vs {:?} (actual)",
                    idx, expected_ts, actual_ts
                );
                assert!(
                    expected_point.approx_eq_ratio(&actual_point, $error_ratio),
                    "point for value #{} does not match: {} (expected) vs {} (actual)",
                    idx,
                    expected_point,
                    actual_point
                );
            }
        };
        (distribution, $expected:expr, $actual:expr) => {
            for (idx, (expected_value, actual_value)) in $expected.into_iter().zip($actual.into_iter()).enumerate() {
                let (expected_ts, expected_sketch) = expected_value;
                let (actual_ts, actual_sketch) = actual_value;

                assert_eq!(
                    expected_ts, actual_ts,
                    "timestamp for value #{} does not match: {:?} (expected) vs {:?} (actual)",
                    idx, expected_ts, actual_ts
                );
                assert_eq!(
                    expected_sketch, actual_sketch,
                    "sketch for value #{} does not match: {:?} (expected) vs {:?} (actual)",
                    idx, expected_sketch, actual_sketch
                );
            }
        };
    }

    macro_rules! assert_flushed_scalar_metric {
        ($original:expr, $actual:expr, [$($ts:expr => $value:expr),+]) => {
            assert_flushed_scalar_metric!($original, $actual, [$($ts => $value),+], error_ratio => 0.000001);
        };
        ($original:expr, $actual:expr, [$($ts:expr => $value:expr),+], error_ratio => $error_ratio:literal) => {
            let actual_metric = $actual;

            assert_eq!($original.context(), actual_metric.context(), "expected context ({}) and actual context ({}) do not match", $original.context(), actual_metric.context());

            let expected_points = ScalarPoints::from([$(($ts, $value)),+]);

            match actual_metric.values() {
                MetricValues::Counter(ref actual_points) | MetricValues::Gauge(ref actual_points) | MetricValues::Rate(ref actual_points, _) => {
                    assert_eq!(expected_points.len(), actual_points.len(), "expected and actual values have different number of points");
                    compare_points!(scalar, expected_points, actual_points, $error_ratio);
                },
                _ => panic!("only counters, rates, and gauges are supported in assert_flushed_scalar_metric"),
            }
        };
    }

    macro_rules! assert_flushed_distribution_metric {
        ($original:expr, $actual:expr, [$($ts:expr => $value:expr),+]) => {
            assert_flushed_distribution_metric!($original, $actual, [$($ts => $value),+], error_ratio => 0.000001);
        };
        ($original:expr, $actual:expr, [$($ts:expr => $value:expr),+], error_ratio => $error_ratio:literal) => {
            let actual_metric = $actual;

            assert_eq!($original.context(), actual_metric.context());

            match actual_metric.values() {
                MetricValues::Distribution(ref actual_points) => {
                    let expected_points = SketchPoints::from([$(($ts, $value)),+]);
                    assert_eq!(expected_points.len(), actual_points.len(), "expected and actual values have different number of points");

                    compare_points!(distribution, &expected_points, actual_points);
                },
                _ => panic!("only distributions are supported in assert_flushed_distribution_metric"),
            }
        };
    }

    #[test]
    fn aggregate_metric_type_matches_every_metric_shape() {
        let cases = [
            (MetricValues::counter(1.0), AggregateMetricType::Counter),
            (
                MetricValues::rate(1.0, Duration::from_secs(10)),
                AggregateMetricType::Rate,
            ),
            (MetricValues::gauge(1.0), AggregateMetricType::Gauge),
            (MetricValues::set("value"), AggregateMetricType::Set),
            (MetricValues::histogram([1.0]), AggregateMetricType::Histogram),
            (
                MetricValues::distribution(&[1.0][..]),
                AggregateMetricType::Distribution,
            ),
        ];

        for (values, expected) in cases {
            assert_eq!(AggregateMetricType::from(&values), expected);
        }
    }

    #[tokio::test]
    async fn flush_records_last_flush_counts() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let builder = MetricsBuilder::default();
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::new(&builder, false),
        );

        assert!(state.insert(insert_ts(1), Metric::counter("metric1", 1.0)));
        assert!(state.insert(insert_ts(1), Metric::gauge("metric2", 2.0)));
        assert!(state.insert(insert_ts(1), Metric::distribution("metric3", 3.0)));

        let _ = get_flushed_metrics(flush_ts(1), &mut state).await;

        assert_eq!(
            recorder.gauge(("aggregate_last_flush_count", &[("data_type", "series")])),
            Some(2.0)
        );
        assert_eq!(
            recorder.gauge(("aggregate_last_flush_count", &[("data_type", "sketches")])),
            Some(1.0)
        );

        // The next flush only has the idle counter's zero value, so the gauges reflect just that flush.
        let _ = get_flushed_metrics(flush_ts(2), &mut state).await;

        assert_eq!(
            recorder.gauge(("aggregate_last_flush_count", &[("data_type", "series")])),
            Some(1.0)
        );
        assert_eq!(
            recorder.gauge(("aggregate_last_flush_count", &[("data_type", "sketches")])),
            Some(0.0)
        );
    }

    #[test]
    fn snapshot_contexts_preserves_full_context_shape() {
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        let histogram_context = Context::from_static_parts("request.duration", &["env:prod"])
            .with_host(Some(MetaString::from_static("host-a")))
            .with_origin_tags(TagSet::from(Tag::from_static("container:one")));
        let gauge_context = Context::from_static_parts("request.duration", &["env:prod"])
            .with_host(Some(MetaString::from_static("host-b")))
            .with_origin_tags(TagSet::from(Tag::from_static("container:two")));
        let histogram = Metric::from_parts(
            histogram_context.clone(),
            MetricValues::histogram([12.0]),
            MetricMetadata::default().with_unit(MetaString::from_static("millisecond")),
        );
        let gauge = Metric::gauge(gauge_context.clone(), 2.0);

        assert!(state.insert(insert_ts(1), histogram));
        assert!(state.insert(insert_ts(1), gauge));

        let mut snapshot = state.snapshot_contexts();
        assert_eq!(snapshot.len(), 2);
        assert!(snapshot.capacity() >= state.core.len());
        snapshot.sort_by(|a, b| a.context().host().cmp(&b.context().host()));

        assert_eq!(snapshot[0].context(), &histogram_context);
        assert_eq!(snapshot[0].context().tags().len(), 1);
        assert_eq!(snapshot[0].context().origin_tags().len(), 1);
        assert_eq!(snapshot[0].metric_type(), AggregateMetricType::Histogram);

        assert_eq!(snapshot[1].context(), &gauge_context);
        assert_eq!(snapshot[1].metric_type(), AggregateMetricType::Gauge);
    }

    #[tokio::test]
    async fn snapshot_contexts_follows_ordinary_context_lifecycle() {
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );
        let context = Context::from_static_name("active.gauge");

        assert!(state.insert(insert_ts(1), Metric::gauge(context.clone(), 1.0)));
        let active_snapshot = state.snapshot_contexts();
        assert_eq!(active_snapshot.len(), 1);
        assert_eq!(active_snapshot[0].context(), &context);
        assert_eq!(active_snapshot[0].metric_type(), AggregateMetricType::Gauge);

        let _ = get_flushed_metrics(flush_ts(1), &mut state).await;
        assert!(state.snapshot_contexts().is_empty());
    }

    #[tokio::test]
    async fn snapshot_contexts_retains_idle_counter_until_expiry() {
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );
        let context = Context::from_static_name("sparse.counter");

        assert!(state.insert(insert_ts(1), Metric::counter(context.clone(), 1.0)));
        let _ = get_flushed_metrics(flush_ts(1), &mut state).await;
        let first_snapshot = state.snapshot_contexts();
        assert_eq!(first_snapshot.len(), 1);
        assert_eq!(first_snapshot[0].context(), &context);
        assert_eq!(first_snapshot[0].metric_type(), AggregateMetricType::Counter);

        let _ = get_flushed_metrics(flush_ts(2), &mut state).await;
        let second_snapshot = state.snapshot_contexts();
        assert_eq!(second_snapshot.len(), 1);
        assert_eq!(second_snapshot[0].context(), &context);
        assert_eq!(second_snapshot[0].metric_type(), AggregateMetricType::Counter);

        let _ = get_flushed_metrics(flush_ts(3), &mut state).await;
        assert!(state.snapshot_contexts().is_empty());
    }

    #[test]
    fn canceled_snapshot_response_skips_snapshot_construction() {
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );
        assert!(state.insert(
            insert_ts(1),
            Metric::gauge(Context::from_static_name("canceled.snapshot"), 1.0),
        ));
        let (response, receiver) = oneshot::channel();
        drop(receiver);
        let snapshot_calls = Cell::new(0);

        send_context_snapshot_if_open(response, || {
            snapshot_calls.set(snapshot_calls.get() + 1);
            state.snapshot_contexts()
        });

        assert_eq!(snapshot_calls.get(), 0);
    }

    #[test]
    fn open_snapshot_response_constructs_once_and_returns_exact_entries() {
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );
        let context = Context::from_static_name("open.snapshot");
        assert!(state.insert(insert_ts(1), Metric::gauge(context.clone(), 1.0)));
        let expected = vec![AggregateContextSnapshotEntry::new(context, AggregateMetricType::Gauge)];
        let (response, mut receiver) = oneshot::channel();
        let snapshot_calls = Cell::new(0);

        send_context_snapshot_if_open(response, || {
            snapshot_calls.set(snapshot_calls.get() + 1);
            state.snapshot_contexts()
        });

        assert_eq!(snapshot_calls.get(), 1);
        assert_eq!(
            receiver.try_recv().expect("open requester should receive a snapshot"),
            expected
        );
    }

    #[test]
    fn aggregate_memory_bounds_include_peak_context_snapshot() {
        let context_limit = 17;
        let config = AggregateConfiguration {
            context_limit,
            ..AggregateConfiguration::for_test()
        };
        let registry = ComponentRegistry::default();
        config.specify_bounds(&mut registry.bounds_builder(&SubsystemIdentifier::from_dotted("test")));
        let bounds = registry.as_bounds();

        let expected_minimum = size_of::<Aggregate>();
        let aggregation_state_bytes =
            context_limit * (size_of::<Context>() + AggregateCore::<OriginContextId>::entry_size_bytes());
        let flush_key_buffer_bytes = context_limit * size_of::<Context>();
        let context_snapshot_bytes = context_limit * size_of::<AggregateContextSnapshotEntry>();
        let lane_state_bytes = size_of::<AggregationState>();

        assert_eq!(bounds.total_minimum_required_bytes(), expected_minimum);
        assert_eq!(
            bounds.total_firm_limit_bytes(),
            expected_minimum
                + aggregation_state_bytes
                + flush_key_buffer_bytes
                + lane_state_bytes
                + context_snapshot_bytes
        );

        let origin_config = AggregateConfiguration {
            context_limit,
            origin_telemetry_enabled: true,
            ..AggregateConfiguration::for_test()
        };
        let origin_registry = ComponentRegistry::default();
        origin_config.specify_bounds(&mut origin_registry.bounds_builder(&SubsystemIdentifier::from_dotted("test")));
        let origin_bounds = origin_registry.as_bounds();
        let origin_tracking_bytes = origin_telemetry_bytes(origin_config.primary_flush_interval);
        assert_eq!(
            origin_bounds.total_firm_limit_bytes(),
            expected_minimum
                + aggregation_state_bytes
                + flush_key_buffer_bytes
                + lane_state_bytes
                + context_snapshot_bytes
                + origin_tracking_bytes
        );
        // Faster flushes reuse slots more often while retired series wait for idle eviction.
        assert!(origin_telemetry_bytes(Duration::from_secs(1)) > origin_telemetry_bytes(Duration::from_secs(15)));
    }

    fn metric_interval(metric_prefix: impl Into<String>, interval_seconds: u64) -> MetricAggregationInterval {
        MetricAggregationInterval {
            metric_prefix: metric_prefix.into(),
            interval_seconds: NonZeroU64::new(interval_seconds).expect("test interval must be non-zero"),
        }
    }

    #[test]
    fn aggregate_memory_bounds_include_short_interval_scalar_spill() {
        let mut config = AggregateConfiguration::for_test();
        config.context_limit = 17;
        config.metric_intervals = Live::new_fixed(vec![metric_interval("high_resolution.", 1)]);
        let registry = ComponentRegistry::default();
        config.specify_bounds(&mut registry.bounds_builder(&SubsystemIdentifier::from_dotted("test")));
        let bounds = registry.as_bounds();

        let aggregation_state_bytes =
            config.context_limit * (size_of::<Context>() + AggregateCore::<OriginContextId>::entry_size_bytes());
        let flush_key_buffer_bytes = config.context_limit * size_of::<Context>();
        let context_snapshot_bytes = config.context_limit * size_of::<AggregateContextSnapshotEntry>();
        // At the configured 15-second cadence, reserve 16 one-second buckets including the open
        // bucket. Once spilled, all 16 points live on the heap, not just the 12 beyond inline capacity.
        let scalar_spill_bytes = config.context_limit * 16 * (size_of::<Option<NonZeroU64>>() + size_of::<f64>());
        // One lane for the default window plus one for the 1-second rule, and the compiled copy of the rule
        // itself, prefix string included.
        let lane_state_bytes = 2 * size_of::<AggregationState>();
        let prefix_table_bytes = size_of::<CompiledMetricInterval>() + "high_resolution.".len();

        assert_eq!(
            bounds.total_firm_limit_bytes(),
            size_of::<Aggregate>()
                + aggregation_state_bytes
                + flush_key_buffer_bytes
                + lane_state_bytes
                + prefix_table_bytes
                + context_snapshot_bytes
                + scalar_spill_bytes
        );
    }

    #[test]
    fn aggregate_memory_bounds_round_up_partial_spills_and_saturate() {
        let mut config = AggregateConfiguration::for_test();
        config.context_limit = 1;
        config.window_duration_seconds = NonZeroU64::new(1).unwrap();
        let bounds_for = |config: &AggregateConfiguration| {
            let registry = ComponentRegistry::default();
            config.specify_bounds(&mut registry.bounds_builder(&SubsystemIdentifier::from_dotted("test")));
            registry.as_bounds().total_firm_limit_bytes()
        };
        config.primary_flush_interval = Duration::from_secs(3);
        let inline_bounds = bounds_for(&config);
        for (flush_seconds, heap_capacity) in [(4, 8), (7, 8), (8, 16), (15, 16), (16, 32)] {
            config.primary_flush_interval = Duration::from_secs(flush_seconds);
            assert_eq!(bounds_for(&config) - inline_bounds, heap_capacity * 16);
        }
        config.primary_flush_interval = Duration::MAX;
        assert_eq!(bounds_for(&config), usize::MAX);
    }

    #[tokio::test]
    async fn production_owner_loop_serves_snapshots_and_stops_after_cancellation() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (snapshot_handle, context_snapshot_receiver) = aggregate_context_snapshot_channel();
            let config = AggregateConfiguration {
                primary_flush_interval: Duration::from_secs(60),
                context_snapshot_receiver,
                ..AggregateConfiguration::for_test()
            };

            let available_request_capacity = snapshot_handle.requests.capacity();
            let canceled_request = tokio::spawn({
                let snapshot_handle = snapshot_handle.clone();
                async move { snapshot_handle.snapshot().await }
            });
            while snapshot_handle.requests.capacity() == available_request_capacity {
                tokio::task::yield_now().await;
            }
            canceled_request.abort();
            assert!(canceled_request
                .await
                .expect_err("snapshot requester should be canceled")
                .is_cancelled());

            // The default output has to stay open, since the aggregate dispatches what it doesn't retain.
            let (control, _outputs) = TestComponentDriver::transform(config)
                .await
                .expect("aggregate transform should build");

            let retained_context = Context::from_static_name("owner.loop.mixed.counter");
            let mixed_values = ScalarPoints::from_iter([(None, 2.0), (NonZeroU64::new(insert_ts(1)), 3.0)]);
            control
                .send_event(Event::Metric(Metric::counter(retained_context.clone(), mixed_values)))
                .await;

            let snapshot = loop {
                let snapshot = snapshot_handle
                    .snapshot()
                    .await
                    .expect("running aggregate should fulfill snapshots");
                if snapshot.iter().any(|entry| entry.context() == &retained_context) {
                    break snapshot;
                }
                tokio::task::yield_now().await;
            };
            assert_eq!(
                snapshot.len(),
                1,
                "only the mixed metric's retained portion belongs in state"
            );
            let entry = &snapshot[0];
            assert_eq!(entry.context(), &retained_context);
            assert_eq!(entry.metric_type(), AggregateMetricType::Counter);

            drop(snapshot_handle);
            control.shutdown().await.expect("aggregate should stop cleanly");
        })
        .await
        .expect("production aggregate owner loop should complete without spinning or hanging");
    }

    #[tokio::test]
    async fn snapshot_handle_round_trips_through_responder() {
        let (handle, mut responder) = aggregate_context_snapshot_channel_for_test();
        let expected = vec![AggregateContextSnapshotEntry::for_test(
            Context::from_static_name("round.trip"),
            AggregateMetricType::Gauge,
        )];
        let snapshot_task = tokio::spawn(async move { handle.snapshot().await });

        responder
            .respond(expected.clone())
            .await
            .expect("responder should receive and fulfill a snapshot request");

        let actual = snapshot_task
            .await
            .expect("snapshot task should complete")
            .expect("snapshot request should succeed");
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn snapshot_handle_reports_dropped_receiver() {
        let (handle, responder) = aggregate_context_snapshot_channel_for_test();
        drop(responder);

        let error = handle
            .snapshot()
            .await
            .expect_err("snapshot should fail after its owner is dropped");
        assert!(error.to_string().contains("unavailable"));
    }

    #[tokio::test]
    async fn snapshot_responder_stops_after_accepting_request_and_cancels_response() {
        let (handle, mut responder) = aggregate_context_snapshot_channel_for_test();
        let snapshot_task = tokio::spawn(async move { handle.snapshot().await });

        responder
            .stop_after_receiving()
            .await
            .expect("responder should accept the snapshot request before stopping");

        let error = snapshot_task
            .await
            .expect("snapshot task should complete")
            .expect_err("snapshot should fail when the accepted response is dropped");
        assert!(error.to_string().contains("stopped before responding"));
    }

    #[tokio::test]
    async fn aggregate_configuration_receiver_can_only_be_taken_once() {
        let config = AggregateConfiguration::for_test();
        let first = config.build(BuildContext::test_transform("aggregate_one")).await;
        assert!(first.is_ok());

        let second = config.build(BuildContext::test_transform("aggregate_two")).await;
        let error = match second {
            Ok(_) => panic!("second build should not take the snapshot receiver again"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("already been taken"));
    }

    #[tokio::test]
    async fn snapshot_responder_reports_closed_request_channel() {
        let (handle, mut responder) = aggregate_context_snapshot_channel_for_test();
        drop(handle);

        let error = responder
            .respond(Vec::new())
            .await
            .expect_err("responder should fail when every request handle is dropped");
        assert!(error.to_string().contains("closed"));
    }

    #[tokio::test]
    async fn snapshot_responder_ignores_canceled_requester() {
        let (handle, mut responder) = aggregate_context_snapshot_channel_for_test();
        let snapshot_task = tokio::spawn(async move { handle.snapshot().await });
        let pending_response = responder
            .receive()
            .await
            .expect("responder should accept the snapshot request");

        snapshot_task.abort();
        let _ = snapshot_task.await;

        pending_response.respond(Vec::new());
    }

    #[test]
    fn bucket_is_closed() {
        // Cases are defined as:
        // (current time, bucket start, bucket width, flush open buckets, expected result)
        let cases = [
            // Bucket goes from [995, 1005), current time of 1000, so bucket is open.
            (1000, 995, BUCKET_WIDTH_SECS, false, false),
            (1000, 995, BUCKET_WIDTH_SECS, true, true),
            // Bucket goes from [1000, 1010), current time of 1000, so bucket is open.
            (1000, 1000, BUCKET_WIDTH_SECS, false, false),
            (1000, 1000, BUCKET_WIDTH_SECS, true, true),
            // Bucket goes from [1000, 1010), current time of 1010, so bucket is closed.
            (1010, 1000, BUCKET_WIDTH_SECS, false, true),
            (1010, 1000, BUCKET_WIDTH_SECS, true, true),
        ];

        for (current_time, bucket_start, bucket_width_secs, flush_open_buckets, expected) in cases {
            let expected_reason = if expected {
                "closed, was open"
            } else {
                "open, was closed"
            };

            assert_eq!(
                is_bucket_closed(current_time, bucket_start, bucket_width_secs, flush_open_buckets),
                expected,
                "expected bucket to be {} (current_time={}, bucket_start={}, bucket_width={}, flush_open_buckets={})",
                expected_reason,
                current_time,
                bucket_start,
                bucket_width_secs,
                flush_open_buckets
            );
        }
    }

    #[tokio::test]
    async fn no_interval_rules_match_the_existing_aggregation_state() {
        let mut lanes = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &[],
            10,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );
        let mut existing = AggregationState::new(
            BUCKET_WIDTH_SECS,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );
        let metrics = [Metric::gauge("requests.active", 3.0), Metric::counter("requests", 7.0)];

        for metric in metrics {
            assert!(lanes.insert(61, metric.clone()));
            assert!(existing.insert(61, metric));
        }

        assert_eq!(
            get_flushed_lane_metrics(70, true, &mut lanes).await,
            get_flushed_metrics(70, &mut existing).await
        );
        assert_eq!(
            get_flushed_lane_metrics(80, true, &mut lanes).await,
            get_flushed_metrics(80, &mut existing).await
        );
    }

    #[tokio::test]
    async fn configured_lanes_match_independent_aggregation_states() {
        let rules = vec![metric_interval("archival.", 60), metric_interval("fast.", 1)];
        let mut lanes = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &rules,
            10,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );
        let mut reference = [
            AggregationState::new(
                NonZeroU64::new(1).unwrap(),
                COUNTER_EXPIRE,
                HistogramConfiguration::default(),
                Telemetry::noop(),
            ),
            AggregationState::new(
                BUCKET_WIDTH_SECS,
                COUNTER_EXPIRE,
                HistogramConfiguration::default(),
                Telemetry::noop(),
            ),
            AggregationState::new(
                NonZeroU64::new(60).unwrap(),
                COUNTER_EXPIRE,
                HistogramConfiguration::default(),
                Telemetry::noop(),
            ),
        ];
        let metrics = [
            (0, Metric::gauge("fast.requests", 1.0)),
            (1, Metric::counter("ordinary.requests", 2.0)),
            (2, Metric::gauge("archival.requests", 3.0)),
        ];
        for (reference_index, metric) in metrics {
            assert!(lanes.insert(61, metric.clone()));
            assert!(reference[reference_index].insert(61, metric));
        }

        for timestamp in [70, 120] {
            let actual = get_flushed_lane_metrics(timestamp, false, &mut lanes).await;
            let mut expected = Vec::new();
            for state in &mut reference {
                expected.extend(get_flushed_metrics_with_open_windows(timestamp, false, state).await);
            }
            expected.sort_by(|left, right| left.context().name().cmp(right.context().name()));
            assert_eq!(actual, expected);
        }
    }

    #[tokio::test]
    async fn routes_metrics_to_epoch_aligned_interval_lanes() {
        let rules = vec![metric_interval("archival.", 60), metric_interval("high_resolution.", 1)];
        let mut state = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &rules,
            10,
            None,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        assert!(state.insert(61, Metric::gauge("high_resolution.requests", 1.0)));
        assert!(state.insert(61, Metric::gauge("ordinary.requests", 2.0)));
        assert!(state.insert(61, Metric::gauge("archival.requests", 3.0)));

        let first_flush = get_flushed_lane_metrics(70, false, &mut state).await;
        assert_eq!(first_flush.len(), 2);
        assert_eq!(first_flush[0].context().name(), "high_resolution.requests");
        assert_eq!(first_flush[1].context().name(), "ordinary.requests");
        assert!(
            matches!(first_flush[0].values(), MetricValues::Gauge(points) if points.into_iter().next().and_then(|(ts, _)| ts.map(NonZeroU64::get)) == Some(61))
        );
        assert!(
            matches!(first_flush[1].values(), MetricValues::Gauge(points) if points.into_iter().next().and_then(|(ts, _)| ts.map(NonZeroU64::get)) == Some(60))
        );

        let second_flush = get_flushed_lane_metrics(120, false, &mut state).await;
        assert_eq!(second_flush.len(), 1);
        assert_eq!(second_flush[0].context().name(), "archival.requests");
        assert!(
            matches!(second_flush[0].values(), MetricValues::Gauge(points) if points.into_iter().next().and_then(|(ts, _)| ts.map(NonZeroU64::get)) == Some(60))
        );
    }

    #[tokio::test]
    async fn context_limit_is_global_across_interval_lanes() {
        let rules = vec![metric_interval("fast.", 1)];
        let mut state = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &rules,
            2,
            None,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        assert!(state.insert(61, Metric::gauge("fast.one", 1.0)));
        assert!(state.insert(61, Metric::gauge("default.one", 1.0)));
        assert!(state.insert(62, Metric::gauge("fast.one", 2.0)));
        assert!(!state.insert(61, Metric::gauge("default.two", 1.0)));
        assert!(state.context_limit_breached());
        assert_eq!(state.retained_contexts(), 2);

        let flushed = get_flushed_lane_metrics(70, false, &mut state).await;
        assert_eq!(flushed.len(), 2);
        assert!(!state.context_limit_breached());
        assert!(state.insert(71, Metric::gauge("default.two", 1.0)));
    }

    #[tokio::test]
    async fn reusing_an_empty_lane_does_not_backfill_counter_zeros() {
        let rules = vec![metric_interval("fast.", 1)];
        let mut state = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &rules,
            10,
            Some(Duration::from_secs(300)),
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        assert!(state.insert(1, Metric::gauge("fast.previous", 1.0)));
        let flushed = get_flushed_lane_metrics(2, false, &mut state).await;
        assert_eq!(flushed.len(), 1);
        assert!(state.states[1].is_empty());

        let counter = Metric::counter("fast.counter", 7.0);
        assert!(state.insert(1_000, counter.clone()));
        let flushed = get_flushed_lane_metrics(1_001, false, &mut state).await;

        assert_eq!(flushed.len(), 1);
        assert_flushed_scalar_metric!(&counter, &flushed[0], [1_000 => 7.0]);
    }

    /// Builds the transform from its configuration and runs it, covering rule validation, lane routing, and the
    /// owner's final flush together rather than the lane state alone.
    #[tokio::test]
    async fn configured_prefix_rules_route_metrics_through_the_running_transform() {
        let config = AggregateConfiguration {
            metric_intervals: Live::new_fixed(vec![metric_interval("slow.", 60), metric_interval("fast.", 1)]),
            // Emit the still-open windows at shutdown, so the test doesn't wait for windows to close.
            flush_open_windows: true,
            ..AggregateConfiguration::for_test()
        };
        let (control, mut outputs) = TestComponentDriver::transform(config)
            .await
            .expect("aggregate transform should build");
        control
            .send_events(
                ["fast.requests", "slow.requests", "other.requests"]
                    .map(|name| Event::Metric(Metric::counter(name, 1.0))),
            )
            .await;
        control
            .shutdown()
            .await
            .expect("aggregate transform should stop cleanly");

        let mut intervals = outputs
            .default_output()
            .collect_events()
            .await
            .into_iter()
            .map(|event| {
                let metric = event.try_into_metric().expect("aggregate emits metrics");
                let MetricValues::Rate(_, interval) = metric.values() else {
                    panic!("counters are emitted as rates: {metric:?}");
                };
                (metric.context().name().to_string(), interval.as_secs())
            })
            .collect::<Vec<_>>();
        intervals.sort();

        assert_eq!(
            intervals,
            [
                ("fast.requests".to_string(), 1),
                ("other.requests".to_string(), 10),
                ("slow.requests".to_string(), 60),
            ]
        );
    }

    #[tokio::test]
    async fn invalid_default_window_duration_fails_the_transform_build() {
        let config = AggregateConfiguration {
            window_duration_seconds: NonZeroU64::new(7).unwrap(),
            ..AggregateConfiguration::for_test()
        };

        let error = match TestComponentDriver::transform(config).await {
            Ok(_) => panic!("non-divisor-of-60 default window must fail the build"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("positive divisor of 60"),
            "unexpected error: {error}"
        );
    }

    /// The configuration layer rejects these rules first, but the transform also validates them when it is built.
    #[tokio::test]
    async fn invalid_prefix_rules_fail_the_transform_build() {
        let config = AggregateConfiguration {
            metric_intervals: Live::new_fixed(vec![
                metric_interval("requests.", 1),
                metric_interval("requests.api.", 60),
            ]),
            ..AggregateConfiguration::for_test()
        };

        let error = match TestComponentDriver::transform(config).await {
            Ok(_) => panic!("overlapping prefix rules must fail the build"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("overlap"), "unexpected error: {error}");
    }

    #[tokio::test]
    async fn flush_records_last_flush_counts_across_interval_lanes() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let rules = vec![metric_interval("fast.", 1), metric_interval("slow.", 60)];
        let mut lanes = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &rules,
            10,
            Some(Duration::from_secs(120)),
            HistogramConfiguration::default(),
            Telemetry::new(&MetricsBuilder::default(), false),
        );

        assert!(lanes.insert(65, Metric::counter("fast.counter", 1.0)));
        assert!(lanes.insert(65, Metric::distribution("fast.dist", 2.0)));
        assert!(lanes.insert(65, Metric::gauge("default.gauge", 3.0)));
        assert!(lanes.insert(65, Metric::gauge("slow.gauge", 4.0)));

        // At t=70, the 1s lane flushes 1 series + 1 sketch, the 10s lane flushes 1 series, and the 60s lane is still
        // open (0 flushed). The gauges must report the combined totals across all lanes rather than the 60s lane's 0.
        let _ = get_flushed_lane_metrics(70, false, &mut lanes).await;
        assert_eq!(
            recorder.gauge(("aggregate_last_flush_count", &[("data_type", "series")])),
            Some(2.0)
        );
        assert_eq!(
            recorder.gauge(("aggregate_last_flush_count", &[("data_type", "sketches")])),
            Some(1.0)
        );

        // At t=120, the 1s lane emits idle counter zeros (1 series) and the 60s lane flushes its gauge (1 series).
        let _ = get_flushed_lane_metrics(120, false, &mut lanes).await;
        assert_eq!(
            recorder.gauge(("aggregate_last_flush_count", &[("data_type", "series")])),
            Some(2.0)
        );
        assert_eq!(
            recorder.gauge(("aggregate_last_flush_count", &[("data_type", "sketches")])),
            Some(0.0)
        );
    }

    #[tokio::test]
    async fn origin_context_telemetry_shares_counts_across_interval_lanes() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let rules = vec![metric_interval("fast.", 1), metric_interval("slow.", 60)];
        let mut lanes = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &rules,
            10,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::new(&MetricsBuilder::default(), true),
        );

        let mut shared_origin = TagSet::default();
        shared_origin.insert_tag("container:shared");
        let mut other_origin = TagSet::default();
        other_origin.insert_tag("container:other");

        let fast_metric = Metric::from_parts(
            Context::from_static_parts("fast.gauge", &[]).with_origin_tags(shared_origin.clone()),
            MetricValues::gauge(1.0),
            MetricMetadata::default(),
        );
        let slow_metric = Metric::from_parts(
            Context::from_static_parts("slow.gauge", &[]).with_origin_tags(shared_origin),
            MetricValues::gauge(2.0),
            MetricMetadata::default(),
        );
        let default_metric = Metric::from_parts(
            Context::from_static_parts("default.gauge", &[]).with_origin_tags(other_origin),
            MetricValues::gauge(3.0),
            MetricMetadata::default(),
        );

        assert!(lanes.insert(65, fast_metric));
        assert!(lanes.insert(65, slow_metric));
        assert!(lanes.insert(65, default_metric));

        assert_eq!(
            recorder.gauge(("aggregate_active_contexts_by_origin", &[("container", "shared")])),
            Some(2.0)
        );
        assert_eq!(
            recorder.gauge(("aggregate_active_contexts_by_origin", &[("container", "other")])),
            Some(1.0)
        );

        // At t=70, the 1s and 10s lanes flush and remove their gauges while the 60s gauge stays active.
        let _ = get_flushed_lane_metrics(70, false, &mut lanes).await;
        assert_eq!(
            recorder.gauge(("aggregate_active_contexts_by_origin", &[("container", "shared")])),
            Some(1.0)
        );
        assert_eq!(
            recorder.gauge(("aggregate_active_contexts_by_origin", &[("container", "other")])),
            Some(0.0)
        );

        // At t=120, the 60s gauge flushes and expires.
        let _ = get_flushed_lane_metrics(120, false, &mut lanes).await;
        assert_eq!(
            recorder.gauge(("aggregate_active_contexts_by_origin", &[("container", "shared")])),
            Some(0.0)
        );
    }

    fn extract_rate_buckets(metrics: Vec<Metric>) -> Vec<(u64, u64, f64)> {
        let mut buckets = Vec::new();
        for metric in metrics {
            let MetricValues::Rate(points, interval) = metric.values() else {
                panic!("expected rate metric, got {metric:?}");
            };
            let width = interval.as_secs();
            for (ts, value) in points {
                let start = ts.map(NonZeroU64::get).expect("flushed bucket must be timestamped");
                buckets.push((start, width, value));
            }
        }
        buckets.sort_by_key(|(start, width, _)| (*start, *width));
        buckets
    }

    #[tokio::test]
    async fn live_transition_migrates_counter_without_overlapping_zero_values() {
        let mut lanes = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &[],
            10,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        // Initial counter in default 10s lane; flush at t=70 to establish `last_flush` and idle keep-alive.
        assert!(lanes.insert(62, Metric::counter("req.count", 3.0)));
        let first = extract_rate_buckets(get_flushed_lane_metrics(70, false, &mut lanes).await);
        assert_eq!(first, vec![(60, 10, 3.0)]);
        assert_eq!(lanes.retained_contexts(), 1);

        // New sample in [70, 80), then schedule a live update moving `req.` to 5s at t=75 (cutover=80).
        assert!(lanes.insert(72, Metric::counter("req.count", 4.0)));
        let action = lanes
            .schedule_metric_intervals(75, vec![metric_interval("req.", 5)])
            .expect("valid rule update");
        assert_eq!(action, UpdateAction::Scheduled { cutover: 80 });

        // Sample at t=78 is still before cutover=80 -> merges into the 10s bucket [70, 80).
        assert!(lanes.insert(78, Metric::counter("req.count", 5.0)));

        // Sample at t=82 is >= cutover=80 -> promotes schedule and inserts into new 5s lane [80, 85).
        assert!(lanes.insert(82, Metric::counter("req.count", 7.0)));

        // Flush at t=90:
        // - Old 10s lane flushes [70, 80) with count 9.0, emits NO zero for [80, 90), and evicts `req.count`.
        // - New 5s lane flushes [80, 85) with count 7.0.
        let flushed = extract_rate_buckets(get_flushed_lane_metrics(90, false, &mut lanes).await);
        assert_eq!(flushed, vec![(70, 10, 9.0), (80, 5, 7.0)]);
        assert!(lanes.states[0].is_empty());
        assert_eq!(lanes.retained_contexts(), 1);

        // Next flush at t=100: only the new 5s lane emits idle zeros (from its `last_flush = 90` onward);
        // the old 10s lane stays completely empty.
        let idle = extract_rate_buckets(get_flushed_lane_metrics(100, false, &mut lanes).await);
        assert_eq!(idle, vec![(90, 5, 0.0), (95, 5, 0.0)]);
    }

    #[tokio::test]
    async fn live_transition_idle_counter_emits_zeros_only_up_to_cutover() {
        let mut lanes = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &[],
            10,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        assert!(lanes.insert(62, Metric::counter("req.idle", 1.0)));
        let first = extract_rate_buckets(get_flushed_lane_metrics(70, false, &mut lanes).await);
        assert_eq!(first, vec![(60, 10, 1.0)]);

        // Schedule `req. -> 5s` at t=75 (cutover=80) and send no further samples.
        let action = lanes
            .schedule_metric_intervals(75, vec![metric_interval("req.", 5)])
            .expect("valid rule update");
        assert_eq!(action, UpdateAction::Scheduled { cutover: 80 });

        // Flush at t=90: old 10s lane emits idle zero for [70, 80) only, suppresses [80, 90), and evicts.
        let flushed = extract_rate_buckets(get_flushed_lane_metrics(90, false, &mut lanes).await);
        assert_eq!(flushed, vec![(70, 10, 0.0)]);
        assert_eq!(lanes.retained_contexts(), 0);
    }

    #[tokio::test]
    async fn live_transition_superseding_update_before_cutover_skips_intermediate_lane() {
        let mut lanes = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &[metric_interval("req.", 5)],
            10,
            None,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        assert!(lanes.insert(62, Metric::counter("req.lat", 1.0)));

        // Request 15s at t=63 (cutover=75), then supersede with 30s at t=66 (cutover=90).
        let action1 = lanes
            .schedule_metric_intervals(63, vec![metric_interval("req.", 15)])
            .unwrap();
        assert_eq!(action1, UpdateAction::Scheduled { cutover: 75 });
        let action2 = lanes
            .schedule_metric_intervals(66, vec![metric_interval("req.", 30)])
            .unwrap();
        assert_eq!(action2, UpdateAction::Scheduled { cutover: 90 });

        for t in [67, 72, 77, 82, 87, 92] {
            assert!(lanes.insert(t, Metric::counter("req.lat", 1.0)));
        }

        let flushed = extract_rate_buckets(get_flushed_lane_metrics(120, false, &mut lanes).await);
        assert_eq!(
            flushed,
            vec![
                (60, 5, 1.0),
                (65, 5, 1.0),
                (70, 5, 1.0),
                (75, 5, 1.0),
                (80, 5, 1.0),
                (85, 5, 1.0),
                (90, 30, 1.0),
            ]
        );
        // No 15s lane was ever created.
        assert!(lanes.states.iter().all(|s| s.core.bucket_width_secs().get() != 15));
    }

    #[tokio::test]
    async fn live_transition_invalid_update_preserves_active_rules() {
        let mut lanes = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &[metric_interval("req.", 5)],
            10,
            None,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        let err = lanes
            .schedule_metric_intervals(65, vec![metric_interval("req.", 5), metric_interval("req.api.", 10)])
            .expect_err("overlapping prefixes must fail");
        assert!(err.to_string().contains("overlap"));

        assert!(lanes.insert(72, Metric::counter("req.api.count", 2.0)));
        let flushed = extract_rate_buckets(get_flushed_lane_metrics(75, false, &mut lanes).await);
        assert_eq!(flushed, vec![(70, 5, 2.0)]);
    }

    proptest::proptest! {
        /// Drives the real `AggregationLanes` + `AggregationState::flush_into` (with idle counter keep-alive
        /// enabled) through an arbitrary sequence of runtime rule updates, sample inserts, and periodic flushes,
        /// asserting:
        /// 1. Emitted buckets for every metric are strictly non-overlapping and aligned to their width.
        /// 2. The total emitted counter sum equals the exact sum of inserted samples (no lost or double-counted values).
        #[test]
        fn property_test_aggregation_lanes_live_transitions_emit_disjoint_aligned_buckets(
            initial_w in proptest::sample::select(vec![1u64, 2, 3, 4, 5, 6, 10, 12, 15, 20, 30, 60]),
            updates in proptest::collection::vec(
                (1u64..45, proptest::option::of(proptest::sample::select(vec![1u64, 2, 3, 4, 5, 6, 10, 12, 15, 20, 30, 60]))),
                1..5,
            ),
            flush_step in 5u64..25,
        ) {
            let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
            rt.block_on(async {
                let mut lanes = AggregationLanes::new(
                    BUCKET_WIDTH_SECS,
                    &[metric_interval("req.", initial_w)],
                    100,
                    COUNTER_EXPIRE,
                    HistogramConfiguration::default(),
                    Telemetry::noop(),
                );

                // Build absolute update schedule starting at t=120.
                let mut update_events = Vec::with_capacity(updates.len());
                let mut t_cursor = 120u64;
                for (delta, maybe_w) in updates {
                    t_cursor += delta;
                    let rules = maybe_w.map(|w| vec![metric_interval("req.", w)]).unwrap_or_default();
                    update_events.push((t_cursor, rules));
                }
                let end_time = t_cursor + 120;

                let mut emitted = Vec::new();
                let mut total_inserted = 0.0f64;
                let mut next_update = 0;

                for t in 120..=end_time {
                    while next_update < update_events.len() && update_events[next_update].0 == t {
                        let (_, ref rules) = update_events[next_update];
                        lanes.schedule_metric_intervals(t, rules.clone()).unwrap();
                        next_update += 1;
                    }

                    // Insert a sample on every 3rd second so we exercise both active buckets and idle zeros.
                    if t % 3 == 0 {
                        assert!(lanes.insert(t, Metric::counter("req.total", 1.0)));
                        total_inserted += 1.0;
                    }

                    if (t - 120) % flush_step == 0 {
                        emitted.extend(extract_rate_buckets(get_flushed_lane_metrics(t, false, &mut lanes).await));
                    }
                }

                // Final flush with open windows so every inserted sample is emitted.
                emitted.extend(extract_rate_buckets(
                    get_flushed_lane_metrics(end_time + 60, true, &mut lanes).await,
                ));

                emitted.sort_by_key(|(start, width, _)| (*start, *width));

                // 1. Every emitted bucket is aligned and strictly non-overlapping.
                for (start, width, _) in &emitted {
                    assert_eq!(start % width, 0, "bucket [{start}, + {width}) not aligned");
                }
                for pair in emitted.windows(2) {
                    let (s1, w1, _) = pair[0];
                    let (s2, _, _) = pair[1];
                    assert!(
                        s1 + w1 <= s2,
                        "overlapping buckets emitted: [{s1}, {}) and [{s2}, ...)",
                        s1 + w1
                    );
                }

                // 2. Total emitted count equals total inserted count (within floating-point tolerance).
                let total_emitted: f64 = emitted.iter().map(|(_, _, count)| *count).sum();
                assert!(
                    (total_emitted - total_inserted).abs() < 1e-6,
                    "emitted sum {total_emitted} != inserted sum {total_inserted}"
                );
            });
        }
    }

    #[tokio::test]
    async fn live_interval_updates_take_effect_in_running_transform() {
        let (mut publisher, source) = saluki_common::sync::live::channel(Vec::<MetricAggregationInterval>::new());
        let config = AggregateConfiguration {
            window_duration_seconds: NonZeroU64::new(1).expect("not zero"),
            metric_intervals: source.live(|rules| rules),
            primary_flush_interval: Duration::from_secs(60),
            flush_open_windows: true,
            counter_expiry_seconds: None,
            ..AggregateConfiguration::for_test()
        };

        let (control, mut outputs) = TestComponentDriver::transform(config)
            .await
            .expect("valid initial configuration should build");

        // Send an initial metric routed to the default 1s lane.
        control
            .send_events([Event::Metric(Metric::counter("req.count", 1.0))])
            .await;

        // Publish an invalid overlapping update; the running transform must reject it without failing.
        publisher.publish(vec![metric_interval("req.", 2), metric_interval("req.sub.", 5)]);

        // Publish a valid update changing `req.` from 1s to 2s. Cutover is the next even unix second (<= 2s).
        let update_ts = get_unix_timestamp();
        publisher.publish(vec![metric_interval("req.", 2)]);

        // Wait until wall-clock time is strictly past the worst-case 2s cutover boundary.
        let target_ts = update_ts + 3;
        while get_unix_timestamp() < target_ts {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Send a post-cutover metric; it must be routed to the new 2s lane.
        control
            .send_events([Event::Metric(Metric::counter("req.count", 2.0))])
            .await;
        control
            .shutdown()
            .await
            .expect("aggregate transform should stop cleanly");

        let emitted = outputs
            .default_output()
            .collect_events()
            .await
            .into_iter()
            .map(|event| event.try_into_metric().expect("aggregate emits metrics"))
            .collect::<Vec<_>>();
        let buckets = extract_rate_buckets(emitted);

        assert_eq!(
            buckets.len(),
            2,
            "expected one 1s bucket and one 2s bucket: {buckets:?}"
        );
        assert_eq!(buckets[0].1, 1);
        assert_eq!(buckets[0].2, 1.0);
        assert_eq!(buckets[1].1, 2);
        assert_eq!(buckets[1].2, 2.0);
        assert!(
            buckets[0].0 + buckets[0].1 <= buckets[1].0,
            "buckets must not overlap: {buckets:?}"
        );
    }

    #[tokio::test]
    async fn live_transition_respects_context_limit_and_recovers_after_old_lane_flushes() {
        let mut lanes = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &[],
            1,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        assert!(lanes.insert(62, Metric::counter("req.count", 1.0)));
        assert_eq!(lanes.retained_contexts(), 1);
        assert!(!lanes.context_limit_breached());

        let action = lanes
            .schedule_metric_intervals(65, vec![metric_interval("req.", 5)])
            .unwrap();
        assert_eq!(action, UpdateAction::Scheduled { cutover: 70 });

        // At t=72, `req.count` routes to the new 5s lane, but the old 10s lane still holds its un-flushed
        // bucket, occupying the single global context slot. The insert must be dropped rather than exceeding
        // `context_limit`.
        assert!(!lanes.insert(72, Metric::counter("req.count", 2.0)));
        assert!(lanes.context_limit_breached());
        assert_eq!(lanes.retained_contexts(), 1);

        // Flushing at t=75 drains and evicts the retired context from the old 10s lane, clearing the breach.
        let flushed = extract_rate_buckets(get_flushed_lane_metrics(75, false, &mut lanes).await);
        assert_eq!(flushed, vec![(60, 10, 1.0)]);
        assert_eq!(lanes.retained_contexts(), 0);
        assert!(!lanes.context_limit_breached());

        // Subsequent inserts succeed cleanly in the new 5s lane.
        assert!(lanes.insert(76, Metric::counter("req.count", 3.0)));
        assert_eq!(lanes.retained_contexts(), 1);
        let next = extract_rate_buckets(get_flushed_lane_metrics(80, false, &mut lanes).await);
        assert_eq!(next, vec![(75, 5, 3.0)]);
    }

    #[tokio::test]
    async fn live_transition_updates_origin_context_telemetry_accurately() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let mut lanes = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &[],
            10,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::new(&MetricsBuilder::default(), true),
        );

        let mut origin = TagSet::default();
        origin.insert_tag("container:app");
        let make_counter = |value: f64| {
            Metric::from_parts(
                Context::from_static_parts("req.count", &[]).with_origin_tags(origin.clone()),
                MetricValues::counter(value),
                MetricMetadata::default(),
            )
        };
        let origin_gauge = ("aggregate_active_contexts_by_origin", &[("container", "app")]);

        assert!(lanes.insert(62, make_counter(1.0)));
        assert_eq!(recorder.gauge(origin_gauge), Some(1.0));

        lanes
            .schedule_metric_intervals(65, vec![metric_interval("req.", 5)])
            .unwrap();

        // Post-cutover insert creates the new 5s context while the old 10s context is still draining.
        assert!(lanes.insert(72, make_counter(2.0)));
        assert_eq!(recorder.gauge(origin_gauge), Some(2.0));

        // Flushing at t=75 evicts the retired 10s context; only the new 5s context remains active.
        let _ = get_flushed_lane_metrics(75, false, &mut lanes).await;
        assert_eq!(recorder.gauge(origin_gauge), Some(1.0));
    }

    #[tokio::test]
    async fn live_transition_migrates_gauges_distributions_and_histograms_cleanly() {
        let hist_config = HistogramConfiguration::new(&["avg".to_string()], &[], false, String::new());
        let mut lanes = AggregationLanes::new(BUCKET_WIDTH_SECS, &[], 20, None, hist_config, Telemetry::noop());

        let make_hist = |value: f64| {
            let metadata = MetricMetadata {
                unit: MetaString::from_static("millisecond"),
                ..Default::default()
            };
            Metric::from_parts(
                Context::from_static_parts("req.hist", &[]),
                MetricValues::histogram(value),
                metadata,
            )
        };

        assert!(lanes.insert(62, Metric::gauge("req.gauge", 10.0)));
        assert!(lanes.insert(62, Metric::distribution("req.dist", 4.0)));
        assert!(lanes.insert(62, make_hist(20.0)));

        let action = lanes
            .schedule_metric_intervals(65, vec![metric_interval("req.", 5)])
            .unwrap();
        assert_eq!(action, UpdateAction::Scheduled { cutover: 70 });

        assert!(lanes.insert(72, Metric::gauge("req.gauge", 25.0)));
        assert!(lanes.insert(72, Metric::distribution("req.dist", 8.0)));
        assert!(lanes.insert(72, make_hist(40.0)));

        let flushed = get_flushed_lane_metrics(75, false, &mut lanes).await;
        let mut gauge_points = Vec::new();
        let mut dist_timestamps = Vec::new();
        let mut hist_points = Vec::new();

        for metric in flushed {
            match (metric.context().name(), metric.values()) {
                ("req.gauge", MetricValues::Gauge(points)) => {
                    for (ts, v) in points {
                        gauge_points.push((ts.unwrap().get(), v));
                    }
                }
                ("req.dist", MetricValues::Distribution(points)) => {
                    for (ts, _) in points {
                        dist_timestamps.push(ts.unwrap().get());
                    }
                }
                ("req.hist.avg", MetricValues::Gauge(points)) => {
                    assert_eq!(metric.metadata().unit.as_ref(), "millisecond");
                    for (ts, v) in points {
                        hist_points.push((ts.unwrap().get(), v));
                    }
                }
                other => panic!("unexpected metric emitted: {other:?}"),
            }
        }

        gauge_points.sort_by_key(|(ts, _)| *ts);
        dist_timestamps.sort();
        hist_points.sort_by_key(|(ts, _)| *ts);

        assert_eq!(gauge_points, vec![(60, 10.0), (70, 25.0)]);
        assert_eq!(dist_timestamps, vec![60, 70]);
        assert_eq!(hist_points, vec![(60, 20.0), (70, 40.0)]);
        assert_eq!(lanes.retained_contexts(), 0);
    }

    #[tokio::test]
    async fn live_transition_preserves_retired_windows_across_failed_flush_retry() {
        async fn flush_draining(timestamp: u64, lanes: &mut AggregationLanes) -> Vec<Metric> {
            let (dispatcher, mut receiver) = build_basic_dispatcher();
            let drain = tokio::spawn(async move {
                let mut collected = Vec::new();
                while let Some(buf) = receiver.receiver.recv().await {
                    collected.extend(buf.into_iter().filter_map(|event| event.try_into_metric()));
                }
                collected
            });

            {
                let mut buffered = dispatcher.buffered().expect("default output should always exist");
                lanes
                    .flush(timestamp, false, &mut buffered)
                    .await
                    .expect("healthy flush should succeed");
                buffered.flush().await.expect("buffered flush should succeed");
            }
            drop(dispatcher);

            drain.await.expect("drain task should complete")
        }

        let mut lanes = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &[],
            2_000,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        // Insert enough counters (> 1024 buffer size) to force a mid-flush dispatch when the receiver is dropped.
        let count = 1026;
        for i in 0..count {
            let context = Context::from_parts(format!("req.{i}"), TagSet::default());
            assert!(lanes.insert(62, Metric::counter(context, 1.0)));
        }
        let _ = flush_draining(70, &mut lanes).await;

        // Migrate `req.` to 5s at t=75 (cutover=80) and insert a new sample post-cutover.
        lanes
            .schedule_metric_intervals(75, vec![metric_interval("req.", 5)])
            .unwrap();
        assert!(lanes.insert(82, Metric::counter("req.0", 2.0)));

        // Trigger a failed flush at t=90: `retired_windows` must remain intact for the retry.
        let (dispatcher, receiver) = build_basic_dispatcher();
        drop(receiver);
        let mut buffered = dispatcher.buffered().unwrap();
        assert!(lanes.flush(90, false, &mut buffered).await.is_err());
        assert!(lanes.states[0].core.has_retired_windows());

        // Retry at t=90 with a healthy dispatcher: old 10s lane must NOT emit overlapping [80, 90) zeros,
        // and must evict all retired counters cleanly.
        let flushed = flush_draining(90, &mut lanes).await;
        let req0_buckets =
            extract_rate_buckets(flushed.into_iter().filter(|m| m.context().name() == "req.0").collect());
        assert_eq!(req0_buckets, vec![(70, 10, 0.0), (80, 5, 2.0)]);
        assert!(lanes.states[0].is_empty());
        assert!(!lanes.states[0].core.has_retired_windows());
        assert_eq!(lanes.retained_contexts(), 1);
    }

    #[tokio::test]
    async fn context_limit() {
        // Create our aggregation state with a context limit of 2.
        let mut state = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &[],
            2,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        // Create four unique gauges, and insert all of them. The third and fourth should fail because we've reached
        // the context limit.
        let input_metrics = [
            Metric::gauge("metric1", 1.0),
            Metric::gauge("metric2", 2.0),
            Metric::gauge("metric3", 3.0),
            Metric::gauge("metric4", 4.0),
        ];

        assert!(!state.context_limit_breached());

        assert!(state.insert(insert_ts(1), input_metrics[0].clone()));
        assert!(state.insert(insert_ts(1), input_metrics[1].clone()));
        assert!(!state.context_limit_breached());

        assert!(!state.insert(insert_ts(1), input_metrics[2].clone()));
        assert!(state.context_limit_breached());
        assert!(!state.insert(insert_ts(1), input_metrics[3].clone()));
        assert!(state.context_limit_breached());

        // We should only see the first two gauges after flushing. The flush should also clear the breached flag since
        // contexts drop below the limit.
        let flushed_metrics = get_flushed_lane_metrics(flush_ts(1), false, &mut state).await;
        assert_eq!(flushed_metrics.len(), 2);
        assert_eq!(input_metrics[0].context(), flushed_metrics[0].context());
        assert_eq!(input_metrics[1].context(), flushed_metrics[1].context());
        assert!(!state.context_limit_breached());

        // We should be able to insert the third and fourth gauges now as the first two have been flushed, and along
        // with them, their contexts should no longer be tracked in the aggregation state:
        assert!(state.insert(insert_ts(2), input_metrics[2].clone()));
        assert!(state.insert(insert_ts(2), input_metrics[3].clone()));

        let flushed_metrics = get_flushed_lane_metrics(flush_ts(2), false, &mut state).await;
        assert_eq!(flushed_metrics.len(), 2);
        assert_eq!(input_metrics[2].context(), flushed_metrics[0].context());
        assert_eq!(input_metrics[3].context(), flushed_metrics[1].context());
    }

    #[tokio::test]
    async fn context_limit_with_zero_value_counters() {
        // We test here to ensure that zero-value counters contribute to the context limit.
        let mut state = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &[],
            2,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        // Create our input metrics.
        let input_metrics = [
            Metric::counter("metric1", 1.0),
            Metric::counter("metric2", 2.0),
            Metric::counter("metric3", 3.0),
        ];

        assert!(state.insert(insert_ts(1), input_metrics[0].clone()));
        assert!(state.insert(insert_ts(1), input_metrics[1].clone()));

        // Flush the aggregation state, and observe they're both present.
        let flushed_metrics = get_flushed_lane_metrics(flush_ts(1), false, &mut state).await;
        assert_eq!(flushed_metrics.len(), 2);
        assert_flushed_scalar_metric!(&input_metrics[0], &flushed_metrics[0], [bucket_ts(1) => 1.0]);
        assert_flushed_scalar_metric!(&input_metrics[1], &flushed_metrics[1], [bucket_ts(1) => 2.0]);

        // Flush _again_ to ensure that we then emit zero-value variants for both counters.
        let flushed_metrics = get_flushed_lane_metrics(flush_ts(2), false, &mut state).await;
        assert_eq!(flushed_metrics.len(), 2);
        assert_flushed_scalar_metric!(&input_metrics[0], &flushed_metrics[0], [bucket_ts(2) => 0.0]);
        assert_flushed_scalar_metric!(&input_metrics[1], &flushed_metrics[1], [bucket_ts(2) => 0.0]);

        // Now try to insert a third counter, which should fail because we've reached the context limit.
        assert!(!state.insert(insert_ts(3), input_metrics[2].clone()));

        // Flush the aggregation state, and observe that we only see the two original counters.
        let flushed_metrics = get_flushed_lane_metrics(flush_ts(3), false, &mut state).await;
        assert_eq!(flushed_metrics.len(), 2);
        assert_flushed_scalar_metric!(&input_metrics[0], &flushed_metrics[0], [bucket_ts(3) => 0.0]);
        assert_flushed_scalar_metric!(&input_metrics[1], &flushed_metrics[1], [bucket_ts(3) => 0.0]);

        // With a fourth flush interval, the two counters should now have expired, and thus be dropped and no longer
        // contributing to the context limit.
        let flushed_metrics = get_flushed_lane_metrics(flush_ts(4), false, &mut state).await;
        assert_eq!(flushed_metrics.len(), 0);

        // Now we should be able to insert the third counter, and it should be the only one present after flushing.
        assert!(state.insert(insert_ts(5), input_metrics[2].clone()));

        let flushed_metrics = get_flushed_lane_metrics(flush_ts(5), false, &mut state).await;
        assert_eq!(flushed_metrics.len(), 1);
        assert_flushed_scalar_metric!(&input_metrics[2], &flushed_metrics[0], [bucket_ts(5) => 3.0]);
    }

    /// Regression test: with idle-counter keep-alive disabled (`dogstatsd_expiry_seconds: 0`), a flushed counter used
    /// to stay in the aggregation state forever. It emitted no zero values, but still counted toward
    /// `aggregate_context_limit`, so enough distinct counters eventually blocked new contexts.
    #[tokio::test]
    async fn disabled_counter_keep_alive_releases_contexts_after_flush() {
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            None,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        assert!(state.insert(insert_ts(1), Metric::counter("counter", 1.0)));
        let flushed = get_flushed_metrics(flush_ts(1), &mut state).await;

        assert_eq!(flushed.len(), 1);
        assert!(state.is_empty());
    }

    /// Regression test: after the state emptied and sat idle, its last flush time stayed behind. The next flush then
    /// generated zero-value buckets for the whole idle period and merged them into a counter inserted afterward, so
    /// the counter reported points from before it existed (97 extra zeros in this scenario).
    #[tokio::test]
    async fn counter_after_idle_single_window_does_not_backfill_zeros() {
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            Some(Duration::from_secs(300)),
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        assert!(state.insert(11, Metric::gauge("previous", 1.0)));
        let flushed = get_flushed_metrics_with_open_windows(30, false, &mut state).await;
        assert_eq!(flushed.len(), 1);
        assert!(state.is_empty());

        let counter = Metric::counter("counter", 7.0);
        assert!(state.insert(1_000, counter.clone()));
        let flushed = get_flushed_metrics_with_open_windows(1_010, false, &mut state).await;

        assert_eq!(flushed.len(), 1);
        assert_flushed_scalar_metric!(&counter, &flushed[0], [1_000 => 7.0]);
    }

    /// Regression test: flushing open windows (`dogstatsd_flush_incomplete_buckets`) only affected idle-counter zero
    /// values. Real values in the still-open window stayed behind the closed-bucket cutoff, so a shutdown flush
    /// discarded them. The Core Agent flushes every bucket, open or not, when forced:
    /// https://github.com/DataDog/datadog-agent/blob/78c2c984e848055b4aa63c5f6a9e94a534a07a44/pkg/aggregator/time_sampler.go#L184
    #[tokio::test]
    async fn flushing_open_windows_emits_values_in_the_open_window() {
        for flush_open_buckets in [false, true] {
            let mut state = AggregationState::new(
                BUCKET_WIDTH_SECS,
                COUNTER_EXPIRE,
                HistogramConfiguration::default(),
                Telemetry::noop(),
            );
            let gauge = Metric::gauge("gauge", 1.0);
            let counter = Metric::counter("counter", 2.0);
            let distribution = Metric::distribution("distribution", 3.0);
            for metric in [&gauge, &counter, &distribution] {
                assert!(state.insert(1_001, metric.clone()));
            }

            // The window [1000, 1010) is still open at 1005.
            let mut flushed = get_flushed_metrics_with_open_windows(1_005, flush_open_buckets, &mut state).await;
            if !flush_open_buckets {
                assert!(
                    flushed.is_empty(),
                    "open windows must wait unless they're being flushed"
                );
                continue;
            }

            flushed.sort_by(|a, b| a.context().name().cmp(b.context().name()));
            let names = flushed.iter().map(|metric| metric.context().name()).collect::<Vec<_>>();
            assert_eq!(names, ["counter", "distribution", "gauge"]);
            assert_flushed_scalar_metric!(&counter, &flushed[0], [1_000 => 2.0]);
            assert_flushed_distribution_metric!(&distribution, &flushed[1], [1_000 => &[3.0][..]]);
            assert_flushed_scalar_metric!(&gauge, &flushed[2], [1_000 => 1.0]);
        }
    }

    #[tokio::test]
    async fn zero_value_counters() {
        // We're testing that we properly emit and expire zero-value counters in all relevant scenarios.
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        // Create two unique counters, and insert both of them.
        let input_metrics = [Metric::counter("metric1", 1.0), Metric::counter("metric2", 2.0)];

        assert!(state.insert(insert_ts(1), input_metrics[0].clone()));
        assert!(state.insert(insert_ts(1), input_metrics[1].clone()));

        // Flush the aggregation state, and observe they're both present.
        let flushed_metrics = get_flushed_metrics(flush_ts(1), &mut state).await;
        assert_eq!(flushed_metrics.len(), 2);
        assert_flushed_scalar_metric!(&input_metrics[0], &flushed_metrics[0], [bucket_ts(1) => 1.0]);
        assert_flushed_scalar_metric!(&input_metrics[1], &flushed_metrics[1], [bucket_ts(1) => 2.0]);

        // Perform our second flush, which should have them as zero-value counters.
        let flushed_metrics = get_flushed_metrics(flush_ts(2), &mut state).await;
        assert_eq!(flushed_metrics.len(), 2);
        assert_flushed_scalar_metric!(&input_metrics[0], &flushed_metrics[0], [bucket_ts(2) => 0.0]);
        assert_flushed_scalar_metric!(&input_metrics[1], &flushed_metrics[1], [bucket_ts(2) => 0.0]);

        // Now, we'll pretend to skip a flush period and add updates to them again after that.
        assert!(state.insert(insert_ts(4), input_metrics[0].clone()));
        assert!(state.insert(insert_ts(4), input_metrics[1].clone()));

        // Flush the aggregation state, and observe that we have two zero-value counters for the flush period we
        // skipped, but that we see them appear again in the fourth flush period.
        let flushed_metrics = get_flushed_metrics(flush_ts(4), &mut state).await;
        assert_eq!(flushed_metrics.len(), 2);
        assert_flushed_scalar_metric!(&input_metrics[0], &flushed_metrics[0], [bucket_ts(3) => 0.0, bucket_ts(4) => 1.0]);
        assert_flushed_scalar_metric!(&input_metrics[1], &flushed_metrics[1], [bucket_ts(3) => 0.0, bucket_ts(4) => 2.0]);

        // Now we'll skip multiple flush periods and ensure that we emit zero-value counters up until the point they
        // expire. As our zero-value counter expiration is 20 seconds, this is two flush periods, so we skip by three
        // flush periods, and we should only see the counters emitted for the first two.
        let flushed_metrics = get_flushed_metrics(flush_ts(7), &mut state).await;
        assert_eq!(flushed_metrics.len(), 2);
        assert_flushed_scalar_metric!(&input_metrics[0], &flushed_metrics[0], [bucket_ts(5) => 0.0, bucket_ts(6) => 0.0]);
        assert_flushed_scalar_metric!(&input_metrics[1], &flushed_metrics[1], [bucket_ts(5) => 0.0, bucket_ts(6) => 0.0]);
    }

    #[tokio::test]
    async fn merge_identical_timestamped_values_on_flush() {
        // We're testing that we properly emit and expire zero-value counters in all relevant scenarios.
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        // Create one multi-value counter, and insert it.
        let input_metric = Metric::counter("metric1", [1.0, 2.0, 3.0, 4.0, 5.0]);

        assert!(state.insert(insert_ts(1), input_metric.clone()));

        // Flush the aggregation state, and observe the metric is present _and_ that we've properly merged all of the
        // values within the same timestamp.
        let flushed_metrics = get_flushed_metrics(flush_ts(1), &mut state).await;
        assert_eq!(flushed_metrics.len(), 1);
        assert_flushed_scalar_metric!(&input_metric, &flushed_metrics[0], [bucket_ts(1) => 15.0]);
    }

    #[tokio::test]
    async fn histogram_statistics() {
        // We're testing that we properly emit individual metrics (min, max, sum, etc) for a histogram.
        let hist_config = HistogramConfiguration::from_statistics(
            &[
                HistogramStatistic::Count,
                HistogramStatistic::Sum,
                HistogramStatistic::Percentile {
                    q: 0.5,
                    suffix: "p50".into(),
                },
            ],
            false,
            "".into(),
        );
        let mut state = AggregationState::new(BUCKET_WIDTH_SECS, COUNTER_EXPIRE, hist_config, Telemetry::noop());

        // Create one multi-value histogram and insert it.
        let input_metric = Metric::histogram("metric1", [1.0, 2.0, 3.0, 4.0, 5.0]);
        assert!(state.insert(insert_ts(1), input_metric.clone()));

        // Flush the aggregation state, and observe that we've emitted all of the configured distribution statistics in
        // the form of three metrics: count, sum, and p50.
        let flushed_metrics = get_flushed_metrics(flush_ts(1), &mut state).await;
        assert_eq!(flushed_metrics.len(), 3);

        // Create versions of the metric for each of the statistics we're expecting to emit. The values themselves don't
        // matter here, but we do need a `Metric` for it to compare the context to.
        let count_metric = Metric::rate("metric1.count", 0.0, Duration::from_secs(BUCKET_WIDTH_SECS.get()));
        let sum_metric = Metric::gauge("metric1.sum", 0.0);
        let p50_metric = Metric::gauge("metric1.p50", 0.0);

        // We use a less strict error ratio (how much the expected vs actual) for the percentile check, as we generally
        // expect the value to be somewhat off the exact value due to the lossy nature of `DDSketch`.
        assert_flushed_scalar_metric!(count_metric, &flushed_metrics[0], [bucket_ts(1) => 5.0]);
        assert_flushed_scalar_metric!(p50_metric, &flushed_metrics[1], [bucket_ts(1) => 3.0], error_ratio => 0.0025);
        assert_flushed_scalar_metric!(sum_metric, &flushed_metrics[2], [bucket_ts(1) => 15.0]);
    }

    #[tokio::test]
    async fn histogram_statistics_unit_propagation() {
        // We're testing that the unit from the input histogram metadata propagates to all flushed output metrics.
        let hist_config = HistogramConfiguration::from_statistics(
            &[
                HistogramStatistic::Count,
                HistogramStatistic::Sum,
                HistogramStatistic::Percentile {
                    q: 0.5,
                    suffix: "p50".into(),
                },
            ],
            false,
            "".into(),
        );
        let mut state = AggregationState::new(BUCKET_WIDTH_SECS, COUNTER_EXPIRE, hist_config, Telemetry::noop());

        // Build a histogram with unit = "millisecond", simulating what arrives from a DogStatsD `ms` metric.
        let context = Context::from_static_parts("metric1", &[]);
        let metadata = MetricMetadata::default().with_unit(MetaString::from_static("millisecond"));
        let input_metric = Metric::from_parts(
            context,
            MetricValues::histogram([1.0_f64, 2.0, 3.0, 4.0, 5.0]),
            metadata,
        );
        assert!(state.insert(insert_ts(1), input_metric));

        let flushed_metrics = get_flushed_metrics(flush_ts(1), &mut state).await;
        assert_eq!(flushed_metrics.len(), 3);

        // Counts are dimensionless: the `.count` series must drop the unit while all other
        // aggregate series carry the unit from the input histogram.
        for metric in &flushed_metrics {
            let name = metric.context().name();
            if name.ends_with(".count") {
                assert_eq!(
                    metric.metadata().unit(),
                    None,
                    "flushed metric '{}' should be dimensionless",
                    name
                );
            } else {
                assert_eq!(
                    metric.metadata().unit(),
                    Some("millisecond"),
                    "flushed metric '{}' should carry unit='millisecond'",
                    name
                );
            }
        }
    }

    fn histogram_with_unit(context: &Context, value: f64, unit: &'static str) -> Metric {
        Metric::from_parts(
            context.clone(),
            MetricValues::histogram([value]),
            MetricMetadata::default().with_unit(MetaString::from_static(unit)),
        )
    }

    fn max_only_histogram_config() -> HistogramConfiguration {
        HistogramConfiguration::from_statistics(&[HistogramStatistic::Maximum], false, "".into())
    }

    #[tokio::test]
    async fn histogram_unit_first_non_empty_wins() {
        // DogStatsD `h` and `ms` samples for one context land in one histogram, which carries a unit if any sample did.
        for units in [["", "millisecond"], ["millisecond", ""]] {
            let mut state = AggregationState::new(
                BUCKET_WIDTH_SECS,
                COUNTER_EXPIRE,
                max_only_histogram_config(),
                Telemetry::noop(),
            );
            let context = Context::from_static_name("mixed.timer");
            for (value, unit) in units.into_iter().enumerate() {
                assert!(state.insert(insert_ts(1), histogram_with_unit(&context, value as f64, unit)));
            }

            let flushed_metrics = get_flushed_metrics(flush_ts(1), &mut state).await;
            assert_eq!(flushed_metrics.len(), 1);
            assert_eq!(
                flushed_metrics[0].metadata().unit(),
                Some("millisecond"),
                "units {units:?}"
            );
        }
    }

    #[tokio::test]
    async fn histogram_unit_lasts_until_the_context_is_removed() {
        // The unit isn't tracked per bucket: every unflushed value of the context shares it until the context is removed.
        for (units, expected) in [
            (["millisecond", "millisecond"], ["millisecond", "millisecond"]),
            (["millisecond", ""], ["millisecond", "millisecond"]),
            (["", "millisecond"], ["millisecond", "millisecond"]),
            (["", ""], ["", ""]),
        ] {
            let mut state = AggregationState::new(
                BUCKET_WIDTH_SECS,
                COUNTER_EXPIRE,
                max_only_histogram_config(),
                Telemetry::noop(),
            );
            let context = Context::from_static_name("timer");
            assert!(state.insert(insert_ts(1), histogram_with_unit(&context, 1.0, units[0])));
            assert!(state.insert(insert_ts(2), histogram_with_unit(&context, 2.0, units[1])));

            for (step, unit) in [1, 2].into_iter().zip(expected) {
                let flushed_metrics = get_flushed_metrics_with_open_windows(flush_ts(step), false, &mut state).await;
                assert_eq!(flushed_metrics.len(), 1, "units {units:?}, step {step}");
                let max_metric = Metric::gauge(Context::from_static_name("timer.max"), 0.0);
                assert_flushed_scalar_metric!(max_metric, &flushed_metrics[0], [bucket_ts(step) => step as f64]);
                assert_eq!(
                    flushed_metrics[0].metadata().unit(),
                    (!unit.is_empty()).then_some(unit),
                    "units {units:?}, step {step}"
                );
            }
            assert!(state.is_empty());

            // A context recreated after removal doesn't inherit the old unit.
            assert!(state.insert(insert_ts(3), histogram_with_unit(&context, 3.0, "")));
            let flushed_metrics = get_flushed_metrics_with_open_windows(flush_ts(3), false, &mut state).await;
            assert_eq!(flushed_metrics.len(), 1, "units {units:?}, step 3");
            assert_eq!(flushed_metrics[0].metadata().unit(), None, "units {units:?}, step 3");
        }
    }

    #[tokio::test]
    async fn distributions() {
        // We're testing that we pass through distributions untouched.
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        // Create one multi-value distribution, with server-side aggregation, and insert it.
        let values = [1.0, 2.0, 3.0, 4.0, 5.0];
        let input_metric = Metric::distribution("metric1", &values[..]);

        assert!(state.insert(insert_ts(1), input_metric.clone()));

        // Flush the aggregation state, and observe that we've emitted the original distribution.
        let flushed_metrics = get_flushed_metrics(flush_ts(1), &mut state).await;
        assert_eq!(flushed_metrics.len(), 1);

        assert_flushed_distribution_metric!(&input_metric, &flushed_metrics[0], [bucket_ts(1) => &values[..]]);
    }

    #[tokio::test]
    async fn histogram_copy_to_distribution() {
        let hist_config = HistogramConfiguration::from_statistics(
            &[
                HistogramStatistic::Count,
                HistogramStatistic::Sum,
                HistogramStatistic::Percentile {
                    q: 0.5,
                    suffix: "p50".into(),
                },
            ],
            true,
            "dist_prefix.".into(),
        );
        let mut state = AggregationState::new(BUCKET_WIDTH_SECS, COUNTER_EXPIRE, hist_config, Telemetry::noop());

        // Create one multi-value histogram and insert it.
        let values = [1.0, 2.0, 3.0, 4.0, 5.0];
        let input_metric = Metric::histogram("metric1", values);
        assert!(state.insert(insert_ts(1), input_metric.clone()));

        // Flush the aggregation state, and observe that we've emitted all of the configured distribution statistics in
        // the form of three metrics: count, sum, and p50 as well as the additional metric from copying the histogram.
        let flushed_metrics = get_flushed_metrics(flush_ts(1), &mut state).await;
        assert_eq!(flushed_metrics.len(), 4);

        // Create versions of the metric for each of the statistics we're expecting to emit. The values themselves don't
        // matter here, but we do need a `Metric` for it to compare the context to.
        let count_metric = Metric::rate("metric1.count", 0.0, BUCKET_WIDTH);
        let sum_metric = Metric::gauge("metric1.sum", 0.0);
        let p50_metric = Metric::gauge("metric1.p50", 0.0);
        let expected_distribution = Metric::distribution("dist_prefix.metric1", &values[..]);

        // We use a less strict error ratio (how much the expected vs actual) for the percentile check, as we generally
        // expect the value to be somewhat off the exact value due to the lossy nature of `DDSketch`.
        assert_flushed_distribution_metric!(expected_distribution, &flushed_metrics[0], [bucket_ts(1) => &values[..]]);
        assert_flushed_scalar_metric!(count_metric, &flushed_metrics[1], [bucket_ts(1) => 5.0]);
        assert_flushed_scalar_metric!(p50_metric, &flushed_metrics[2], [bucket_ts(1) => 3.0], error_ratio => 0.0025);
        assert_flushed_scalar_metric!(sum_metric, &flushed_metrics[3], [bucket_ts(1) => 15.0]);
    }

    #[tokio::test]
    async fn nonaggregated_counters_to_rate() {
        let counter_value = 42.0;

        // Create a basic aggregation state.
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );

        // Create a simple non-aggregated counter, and insert it.
        let input_metric = Metric::counter("metric1", counter_value);
        assert!(state.insert(insert_ts(1), input_metric.clone()));

        // Flush the aggregation state, and observe that we've emitted the expected counter and that it has the right
        // value, but specifically that it's a rate with an interval that matches our configured bucket width:
        let flushed_metrics = get_flushed_metrics(flush_ts(1), &mut state).await;
        assert_eq!(flushed_metrics.len(), 1);
        let flushed_metric = &flushed_metrics[0];

        assert_flushed_scalar_metric!(&input_metric, flushed_metric, [bucket_ts(1) => counter_value]);
        assert_eq!(flushed_metric.values().as_str(), "rate");
    }

    #[test]
    fn origin_context_telemetry_groups_tag_order_and_skips_unresolved_origins() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let telemetry = Telemetry::new(&MetricsBuilder::default(), true);
        let values = MetricValues::counter((insert_ts(1), 1.0));

        let mut first_origin = TagSet::default();
        first_origin.insert_tag("container:one");
        first_origin.insert_tag("namespace:default");
        let first_context = Context::from_static_parts("metric.one", &[]).with_origin_tags(first_origin);
        let mut same_origin_different_order = TagSet::default();
        same_origin_different_order.insert_tag("namespace:default");
        same_origin_different_order.insert_tag("container:one");
        let second_context =
            Context::from_static_parts("metric.two", &[]).with_origin_tags(same_origin_different_order);

        let first_id = telemetry.increment_contexts(&first_context, &values);
        let second_id = telemetry.increment_contexts(&second_context, &values);
        assert_eq!(
            recorder.gauge((
                "aggregate_active_contexts_by_origin",
                &[("container", "one"), ("namespace", "default")]
            )),
            Some(2.0)
        );

        telemetry.decrement_contexts(&first_context, &values, first_id);
        assert_eq!(
            recorder.gauge((
                "aggregate_active_contexts_by_origin",
                &[("container", "one"), ("namespace", "default")]
            )),
            Some(1.0)
        );
        telemetry.decrement_contexts(&second_context, &values, second_id);
        assert_eq!(
            recorder.gauge((
                "aggregate_active_contexts_by_origin",
                &[("container", "one"), ("namespace", "default")]
            )),
            Some(0.0)
        );

        let unresolved_context = Context::from_static_parts("metric.unresolved", &[]);
        telemetry.increment_contexts(&unresolved_context, &values);
        assert_eq!(recorder.gauge("aggregate_active_contexts_by_origin"), None);
    }

    #[tokio::test]
    async fn origin_admission_survives_failed_flush_and_new_values_before_retry() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let telemetry = Telemetry::new(&MetricsBuilder::default(), true);
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            telemetry,
        );
        let mut origin = TagSet::default();
        origin.insert_tag("container:one");
        // `BufferedDispatcher` buffers 1,024 events before flushing to the dropped receiver on the 1,025th push, so
        // using exactly 1,025 contexts ensures every context (including `metric.0`) has been drained and marked for
        // removal before `flush` returns `Err`.
        let count = 1025;
        for i in 0..count {
            let context =
                Context::from_parts(format!("metric.{i}"), TagSet::default()).with_origin_tags(origin.clone());
            assert!(state.insert(insert_ts(1), Metric::gauge(context, (insert_ts(1), 1.0))));
        }
        let (dispatcher, receiver) = build_basic_dispatcher();
        drop(receiver);
        let mut buffered = dispatcher.buffered().unwrap();
        assert!(state.flush(flush_ts(1), false, &mut buffered).await.is_err());
        assert_eq!(state.core.len(), count);
        let metric = ("aggregate_active_contexts_by_origin", &[("container", "one")]);
        assert_eq!(recorder.gauge(metric), Some(count as f64));

        // A context marked for removal before the failure can receive new, still-open values.
        let revived = Context::from_parts("metric.0", TagSet::default()).with_origin_tags(origin);
        let future_ts = flush_ts(1) + 100;
        assert!(state.insert(future_ts, Metric::gauge(revived.clone(), (future_ts, 1.0))));
        let _ = get_flushed_metrics_with_open_windows(flush_ts(1), false, &mut state).await;
        assert_eq!(state.core.len(), 1);
        assert!(state.core.contains_context(&revived));
        assert_eq!(recorder.gauge(metric), Some(1.0));
        let _ = get_flushed_metrics_with_open_windows(future_ts + 100, false, &mut state).await;
        assert!(state.core.is_empty());
        assert_eq!(recorder.gauge(metric), Some(0.0));
    }

    #[tokio::test]
    async fn origin_context_telemetry_tracks_aggregation_insertions_and_expirations() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let telemetry = Telemetry::new(&MetricsBuilder::default(), true);
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            telemetry,
        );

        let mut origin_tags = TagSet::default();
        origin_tags.insert_tag("container_id:container-1");
        origin_tags.insert_tag("kube_namespace:default");
        let first_context = Context::from_static_parts("metric.one", &[]).with_origin_tags(origin_tags.clone());
        let second_context = Context::from_static_parts("metric.two", &[]).with_origin_tags(origin_tags);

        assert!(state.insert(insert_ts(1), Metric::gauge(first_context, (insert_ts(1), 1.0))));
        assert!(state.insert(insert_ts(1), Metric::gauge(second_context, (insert_ts(1), 1.0))));
        let origin_metric = (
            "aggregate_active_contexts_by_origin",
            &[("container_id", "container-1"), ("kube_namespace", "default")],
        );
        assert_eq!(recorder.gauge(origin_metric), Some(2.0));

        let _ = get_flushed_metrics(flush_ts(1), &mut state).await;
        assert!(state.is_empty());
        assert_eq!(recorder.gauge(origin_metric), Some(0.0));
    }

    #[tokio::test]
    async fn telemetry() {
        // TODO: We don't check that `component_events_dropped_total` increments when a context limit is hit,
        // since that increment happens in the aggregate component future rather than `AggregationState`,
        // which is harder to drive overall and would have required even more boilerplate.
        //
        // Leaving that as a future improvement.

        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let builder = MetricsBuilder::default();
        let telemetry = Telemetry::new(&builder, false);

        let mut state = AggregationLanes::new(
            BUCKET_WIDTH_SECS,
            &[],
            2,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            telemetry,
        );

        // Make sure our telemetry is registered at default values.
        assert_eq!(recorder.gauge("aggregate_active_contexts"), Some(0.0));
        assert_eq!(
            recorder.counter(("component_events_dropped_total", &[("intentional", "true")])),
            Some(0)
        );
        for metric_type in &["counter", "gauge", "rate", "set", "histogram", "distribution"] {
            assert_eq!(
                recorder.gauge(("aggregate_active_contexts_by_type", &[("metric_type", *metric_type)])),
                Some(0.0)
            );
        }

        // Insert a counter with a non-timestamped value.
        assert!(state.insert(insert_ts(1), Metric::counter("metric1", 42.0)));
        assert_eq!(recorder.gauge("aggregate_active_contexts"), Some(1.0));
        assert_eq!(
            recorder.gauge(("aggregate_active_contexts_by_type", &[("metric_type", "counter")])),
            Some(1.0)
        );

        // Insert a gauge with a timestamped value.
        assert!(state.insert(insert_ts(1), Metric::gauge("metric2", (insert_ts(1), 42.0))));
        assert_eq!(recorder.gauge("aggregate_active_contexts"), Some(2.0));
        assert_eq!(
            recorder.gauge(("aggregate_active_contexts_by_type", &[("metric_type", "gauge")])),
            Some(1.0)
        );

        // We've reached our context limit at this point, so the next metric should not be inserted.
        assert!(!state.insert(insert_ts(1), Metric::counter("metric3", 42.0)));
        assert_eq!(recorder.gauge("aggregate_active_contexts"), Some(2.0));
        assert_eq!(
            recorder.gauge(("aggregate_active_contexts_by_type", &[("metric_type", "counter")])),
            Some(1.0)
        );

        // Now let's flush the state which should flush the gauge entirely, reducing the context count, but not flush
        // the counter, since it'll be in zero-value mode.
        let _ = get_flushed_lane_metrics(flush_ts(1), false, &mut state).await;
        assert_eq!(recorder.gauge("aggregate_active_contexts"), Some(1.0));
        assert_eq!(
            recorder.gauge(("aggregate_active_contexts_by_type", &[("metric_type", "counter")])),
            Some(1.0)
        );
        assert_eq!(
            recorder.gauge(("aggregate_active_contexts_by_type", &[("metric_type", "gauge")])),
            Some(0.0)
        );
    }
}
