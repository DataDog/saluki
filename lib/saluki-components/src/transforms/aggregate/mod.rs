use std::{
    future::pending,
    num::NonZeroU64,
    sync::Mutex,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use saluki_common::time::get_unix_timestamp;
use saluki_core::{
    accounting::{ByteBudget, MemoryBounds, MemoryBoundsBuilder, UsageExpr},
    components::{transforms::*, BuildContext},
    data_model::event::{
        metric::{context::Context, *},
        Event, EventType,
    },
    health::Health,
    observability::ComponentMetricsExt as _,
    topology::{
        interconnect::EventBufferManager, EventsBuffer, EventsConsumer, EventsDispatcher, OutputDefinition,
        DEFAULT_EVENTS_BUFFER_CAPACITY,
    },
};
use saluki_error::{generic_error, GenericError};
use saluki_metrics::{Counter, Histogram, MetricsBuilder};
#[cfg(test)]
use saluki_transform_kernels::aggregate::align_to_bucket_start;
use saluki_transform_kernels::aggregate::{expand_flushed_metric, AggregateCore, FlushCursor, InsertOutcome};
pub use saluki_transform_kernels::aggregate::{AggregateContextSnapshotEntry, AggregateMetricType};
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

    /// How often to flush buckets.
    ///
    /// This represents a trade-off between the savings in network bandwidth (sending fewer requests to downstream
    /// systems, etc) and the frequency of updates (how often updates to a metric are emitted).
    pub primary_flush_interval: Duration,

    /// Maximum number of contexts to aggregate per window.
    ///
    /// A context is the unique combination of a metric name and its set of tags. For example,
    /// `metric.name.here{tag1=A,tag2=B}` represents a single context, and would be different than
    /// `metric.name.here{tag1=A,tag2=C}`.
    ///
    /// When the maximum number of contexts is reached in the current aggregation window, additional metrics are dropped
    /// until the next window starts.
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

        let state = AggregationState::new(
            self.window_duration_seconds,
            self.context_limit,
            self.counter_expiry_seconds.filter(|s| *s != 0).map(Duration::from_secs),
            self.hist_config.clone(),
            telemetry.clone(),
        );

        let flush_duration = metrics_builder.register_histogram("aggregate_flush_duration_seconds");

        Ok(Box::new(Aggregate {
            state,
            telemetry,
            flush_duration,
            byte_budget_refusals: metrics_builder.register_counter("aggregate_byte_budget_refused_events_total"),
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
    /// Bounds dense rows and their index by the context limit. This excludes side-store pages and heap storage
    /// owned by contexts or inline set buckets.
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder
            .minimum()
            // Capture the size of the heap allocation when the component is built.
            .with_single_value::<Aggregate>("component struct");
        builder
            .firm()
            .with_fixed_amount(
                "partially filled and spare aggregation pages",
                AggregateCore::<OriginContextId>::page_overhead_bytes(),
            )
            .with_expr(UsageExpr::product(
                "aggregation storage",
                UsageExpr::constant(
                    "dense row and index slot",
                    AggregateCore::<OriginContextId>::entry_size_bytes(),
                ),
                UsageExpr::config("aggregate_context_limit", self.context_limit),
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
    state: AggregationState,
    telemetry: Telemetry,
    flush_duration: Histogram,
    byte_budget_refusals: Counter,
    primary_flush_interval: Duration,
    flush_open_windows: bool,
    context_snapshot_requests: Option<AggregateContextSnapshotRequestReceiver>,
}

#[async_trait]
impl Transform for Aggregate {
    async fn run(mut self: Box<Self>, mut context: TransformContext) -> Result<(), GenericError> {
        self.state.byte_budget = context.topology_context().memory_limiter().byte_budget().cloned();
        let mut health = context.take_health_handle();
        let (events, dispatcher) = context.interconnect();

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
                tick = primary_flush.tick() => {
                    if !self.state.is_empty() {
                        debug!(?tick, final_primary_flush, "Flushing aggregated metrics...");
                        let flush_start = Instant::now();
                        let was_breached = self.state.context_limit_breached();
                        let was_final = final_primary_flush;
                        final_primary_flush = self.flush_period(was_final, &mut health, events, dispatcher).await;

                        self.telemetry.increment_flushes();
                        let elapsed = flush_start.elapsed();
                        self.flush_duration.record(elapsed);
                        self.telemetry.record_last_flush_duration(elapsed);
                        debug!(?tick, final_primary_flush = was_final, duration_ns = elapsed.as_nanos(), "Finished aggregate flush.");

                        if was_breached && !self.state.context_limit_breached() {
                            info!("Context limit no longer exceeded, metrics are being accepted again.");
                        }
                        // EOF during a regular flush still needs its own configured final pass.
                        if !was_final && final_primary_flush {
                            primary_flush.reset_immediately();
                            continue;
                        }
                    }

                    // If this is the final flush, we break out of the loop.
                    if final_primary_flush {
                        debug!("All aggregation complete.");
                        break
                    }
                },
                snapshot_request = receive_context_snapshot_request(&mut self.context_snapshot_requests) => {
                    self.answer_snapshot(snapshot_request);
                },
                maybe_events = events.next(), if !final_primary_flush => match maybe_events {
                    Some(events) => self.ingest_batch(get_unix_timestamp(), events.into_events::<Metric>()),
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

impl Aggregate {
    fn answer_snapshot(&mut self, request: Option<AggregateContextSnapshotRequest>) {
        if let Some(response) = request {
            send_context_snapshot_if_open(response, || self.state.snapshot_contexts());
        } else {
            self.context_snapshot_requests = None;
        }
    }

    fn ingest_batch(&mut self, timestamp: u64, metrics: impl Iterator<Item = Metric>) {
        for metric in metrics {
            let was_breached = self.state.context_limit_breached();
            let outcome = self.state.try_insert(timestamp, metric);
            self.record_insert_outcome(outcome, was_breached);
        }
    }

    fn record_insert_outcome(&self, outcome: InsertOutcome, was_breached: bool) {
        match outcome {
            InsertOutcome::Admitted => {}
            InsertOutcome::ContextLimit => self.record_rejected_metric(was_breached),
            InsertOutcome::ByteBudget => {
                self.byte_budget_refusals.increment(1);
                self.telemetry.increment_events_dropped();
            }
        }
    }

    fn record_rejected_metric(&self, was_breached: bool) {
        trace!("Dropping metric due to context limit.");
        if !was_breached {
            warn!(
                context_limit = self.state.context_limit(),
                "Context limit reached, dropping metrics. Consider increasing `aggregate_context_limit`."
            );
        }
        self.telemetry.increment_events_dropped();
    }

    fn ingest_during_flush(
        &mut self, cursor: &mut FlushCursor, counts: &mut FlushCounts, timestamp: u64,
        mut metrics: impl Iterator<Item = Metric>, retry: Option<Metric>,
    ) -> Option<Metric> {
        for metric in retry.into_iter().chain(&mut metrics) {
            let was_breached = self.state.context_limit_breached();
            match self.state.insert_during_flush(cursor, counts, timestamp, metric) {
                Ok(outcome) => self.record_insert_outcome(outcome, was_breached),
                Err(metric) => return Some(metric),
            }
        }
        None
    }

    async fn flush_period(
        &mut self, mut input_closed: bool, health: &mut Health, events: &mut EventsConsumer,
        dispatcher: &EventsDispatcher,
    ) -> bool {
        let mut cursor = self
            .state
            .core
            .begin_flush(get_unix_timestamp(), input_closed && self.flush_open_windows);
        let bucket_width = self.state.core.bucket_width_secs();
        let hist_config = self.state.core.shared_hist_config();
        let mut buffers = dispatcher.event_buffer_manager();
        let mut counts = FlushCounts::default();
        let mut ingress = None::<(u64, _)>;
        let mut retry = None;
        let mut failed = false;
        let mut aggregated_events = 0;

        while (!failed && !cursor.is_done()) || cursor.has_deferred() {
            let chunk = self
                .state
                .next_flush_chunk(&mut cursor, &mut counts, &mut buffers, !failed);
            // Retain the pending send when input, a snapshot, or a probe wins.
            let dispatch = dispatch_flush_chunk(dispatcher, chunk, bucket_width, &hist_config);
            tokio::pin!(dispatch);
            let mut blocked = false;

            let result = loop {
                if !failed && !blocked {
                    if let Some((timestamp, metrics)) = ingress.as_mut() {
                        retry = self.ingest_during_flush(&mut cursor, &mut counts, *timestamp, metrics, retry);
                        blocked = retry.is_some();
                        if !blocked {
                            ingress = None;
                        }
                    }
                }

                select! {
                    _ = health.live() => {},
                    result = &mut dispatch => break result,
                    request = receive_context_snapshot_request(&mut self.context_snapshot_requests) => {
                        self.answer_snapshot(request);
                    },
                    next = events.next(), if !input_closed && !failed && ingress.is_none() => match next {
                        Some(events) => ingress = Some((get_unix_timestamp(), events.into_events::<Metric>())),
                        None => input_closed = true,
                    },
                }
            };

            match result {
                Ok(count) => aggregated_events += count,
                Err(error) => {
                    error!(%error, "Failed to flush aggregated events.");
                    // Stop scanning live rows, but try to send any detached metric in the cursor.
                    failed = true;
                }
            }
        }

        self.state.complete_flush(cursor, &counts, !failed);
        if let Some((timestamp, metrics)) = ingress {
            self.ingest_batch(timestamp, retry.into_iter().chain(metrics));
        }
        debug!(aggregated_events, "Dispatched events.");
        input_closed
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
    byte_budget: Option<ByteBudget>,
    telemetry: Telemetry,
}

impl AggregationState {
    fn new(
        bucket_width_secs: NonZeroU64, context_limit: usize, counter_expiration: Option<Duration>,
        hist_config: HistogramConfiguration, telemetry: Telemetry,
    ) -> Self {
        Self {
            core: AggregateCore::new(bucket_width_secs, context_limit, counter_expiration, hist_config),
            byte_budget: None,
            telemetry,
        }
    }

    fn is_empty(&self) -> bool {
        self.core.is_empty()
    }

    fn context_limit(&self) -> usize {
        self.core.context_limit()
    }

    fn snapshot_contexts(&self) -> Vec<AggregateContextSnapshotEntry> {
        self.core.snapshot_contexts()
    }

    #[cfg(test)]
    fn insert(&mut self, timestamp: u64, metric: Metric) -> bool {
        self.try_insert(timestamp, metric) == InsertOutcome::Admitted
    }

    fn try_insert(&mut self, timestamp: u64, metric: Metric) -> InsertOutcome {
        let telemetry = &self.telemetry;
        let on_new_context = |context: &Context, kind| telemetry.increment_contexts(context, kind);
        let on_type_change = |context: &Context, old, new| telemetry.change_context_type(context, old, new);
        let Some(budget) = &self.byte_budget else {
            // The DogStatsD source uses the same topology budget; there are no tickets when it is disabled.
            return unbudgeted_outcome(self.core.insert_with(timestamp, metric, on_new_context, on_type_change));
        };
        let mut admission = DogStatsDAdmission::default();
        let outcome = self.core.try_insert_with(
            timestamp,
            metric,
            |metadata| admission = metadata.take_dogstatsd_admission(),
            |growth| budget.try_reserve(growth),
            on_new_context,
            on_type_change,
        );
        settle_admission(admission, outcome);
        outcome
    }

    #[allow(clippy::result_large_err)]
    fn insert_during_flush(
        &mut self, cursor: &mut FlushCursor, counts: &mut FlushCounts, timestamp: u64, metric: Metric,
    ) -> Result<InsertOutcome, Metric> {
        let telemetry = &self.telemetry;
        let on_new_context = |context: &Context, kind| telemetry.increment_contexts(context, kind);
        let on_type_change = |context: &Context, old, new| telemetry.change_context_type(context, old, new);
        let on_closed = |values: &MetricValues| telemetry.increment_flushed(values, counts);
        let on_removed = |context: &Context, kind, origin| telemetry.decrement_contexts(context, kind, origin);
        let Some(budget) = &self.byte_budget else {
            return self
                .core
                .insert_during_flush(
                    cursor,
                    timestamp,
                    metric,
                    on_new_context,
                    on_type_change,
                    on_closed,
                    on_removed,
                )
                .map(unbudgeted_outcome);
        };
        let mut admission = DogStatsDAdmission::default();
        let outcome = self.core.try_insert_during_flush(
            cursor,
            timestamp,
            metric,
            |metadata| admission = metadata.take_dogstatsd_admission(),
            |growth| budget.try_reserve(growth),
            on_new_context,
            on_type_change,
            on_closed,
            on_removed,
        )?;
        settle_admission(admission, outcome);
        Ok(outcome)
    }

    fn next_flush_chunk(
        &mut self, cursor: &mut FlushCursor, counts: &mut FlushCounts,
        buffers: &mut EventBufferManager<DEFAULT_EVENTS_BUFFER_CAPACITY>, scan: bool,
    ) -> Option<(EventsBuffer, bool)> {
        let mut push = |metric| {
            let overflow = buffers.try_push(Event::Metric(metric));
            assert!(
                overflow.is_none(),
                "chunk budget should keep the buffer within capacity"
            );
            None
        };
        let has_histograms = if scan {
            let telemetry = &self.telemetry;
            self.core.flush_chunk(
                cursor,
                DEFAULT_EVENTS_BUFFER_CAPACITY,
                |values| telemetry.increment_flushed(values, counts),
                |context, kind, origin| telemetry.decrement_contexts(context, kind, origin),
                push,
            )
        } else {
            let metric = cursor.take_deferred()?;
            let histogram = matches!(metric.values(), MetricValues::Histogram(_));
            push(metric);
            histogram
        };
        buffers.consume().map(|buffer| (buffer, has_histograms))
    }

    fn complete_flush(&mut self, cursor: FlushCursor, counts: &FlushCounts, success: bool) {
        if success {
            self.core.finish_flush(cursor);
            self.telemetry.record_last_flush_counts(counts);
        } else {
            self.core.abort_flush(cursor);
        }
        self.telemetry
            .record_overflow_stats(self.core.overflow_contexts(), self.core.overflow_capacity_bytes());
    }

    fn context_limit_breached(&self) -> bool {
        self.core.context_limit_breached()
    }
}

fn unbudgeted_outcome(admitted: bool) -> InsertOutcome {
    if admitted {
        InsertOutcome::Admitted
    } else {
        InsertOutcome::ContextLimit
    }
}

fn settle_admission(admission: DogStatsDAdmission, outcome: InsertOutcome) {
    match outcome {
        // Context-limit drops do not retroactively refuse a line's byte-budget admission.
        InsertOutcome::Admitted | InsertOutcome::ContextLimit => admission.admit(),
        InsertOutcome::ByteBudget => admission.refuse(),
    }
}

async fn dispatch_flush_chunk(
    dispatcher: &EventsDispatcher, chunk: Option<(EventsBuffer, bool)>, bucket_width: NonZeroU64,
    hist_config: &HistogramConfiguration,
) -> Result<usize, GenericError> {
    tokio::task::consume_budget().await;
    let Some((buffer, has_histograms)) = chunk else {
        return Ok(0);
    };
    if !has_histograms {
        let count = buffer.len();
        dispatcher.dispatch(buffer).await?;
        return Ok(count);
    }

    let mut buffered = dispatcher.buffered()?;
    let mut expanded = Vec::new();
    for metric in buffer.into_events::<Metric>() {
        if matches!(metric.values(), MetricValues::Histogram(_)) {
            let (context, values, metadata) = metric.into_parts();
            expand_flushed_metric(context, values, metadata, bucket_width, hist_config, |metric| {
                expanded.push(metric);
            });
            for metric in expanded.drain(..) {
                buffered.push(Event::Metric(metric)).await?;
            }
        } else {
            buffered.push(Event::Metric(metric)).await?;
        }
    }
    buffered.flush().await
}

// TODO: One thing we ought to consider is a property test, specifically a state machine property test, where we
// generate a randomized offset to start time from, a bucket width, flush interval, and operations, and so on... and
// then we run it to make sure that we are always generating sequential timestamps for data points, etc.
#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        mem::size_of,
        num::NonZeroUsize,
        sync::{
            atomic::{AtomicUsize, Ordering::Relaxed},
            Arc, LazyLock,
        },
    };

    use float_cmp::ApproxEqRatio as _;
    use saluki_core::{
        accounting::ComponentRegistry,
        components::{test_util::TestComponentDriver, ComponentContext},
        data_model::{
            event::metric::context::ContextResolverBuilder,
            tags::{Tag, TagSet},
        },
        health::HealthRegistry,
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

    const AGGREGATE_REFUSALS: &str = "aggregate_byte_budget_refused_events_total";

    // DogStatsD caches the counter handles globally. Serialize these tests and assert deltas.
    static ADMISSION_RECORDER: LazyLock<Mutex<Arc<TestRecorder>>> = LazyLock::new(|| {
        let recorder = Arc::new(TestRecorder::default());
        metrics::with_local_recorder(&*recorder, DogStatsDAdmission::register_counters);
        Mutex::new(recorder)
    });

    fn wire_counts(recorder: &TestRecorder) -> (u64, u64, u64) {
        (
            recorder.counter("dsd_byte_budget_admitted_events_total").unwrap(),
            recorder.counter("dsd_byte_budget_refused_events_total").unwrap(),
            recorder.counter("dsd_byte_budget_refused_wire_bytes_total").unwrap(),
        )
    }

    fn flush_test_row(state: &mut AggregationState) -> Metric {
        // Compare aggregate values before the dispatch stage expands histograms.
        let mut cursor = state.core.begin_flush(30, false);
        let mut counts = FlushCounts::default();
        let mut buffers = EventBufferManager::default();
        let (buffer, _) = state
            .next_flush_chunk(&mut cursor, &mut counts, &mut buffers, true)
            .unwrap();
        state.complete_flush(cursor, &counts, true);
        assert_eq!(buffer.len(), 1);
        buffer.into_events::<Metric>().next().unwrap()
    }

    #[test]
    fn byte_budget_reclaims_idle_contexts_and_reconciles_original_lines() {
        let recorder = ADMISSION_RECORDER.lock().unwrap();
        let (admitted_before, refused_before, bytes_before) = wire_counts(&recorder);
        let mut resolver = ContextResolverBuilder::for_tests()
            .with_cached_contexts_limit(128)
            .build();
        for i in 0..30 {
            resolver.resolve(format!("seed.{i}"), ["env:prod"], None).unwrap();
        }
        let memory = ByteBudget::new(128 * 1024, 0);
        let reaped = Arc::new(AtomicUsize::new(0));
        let _reclaim = memory.register_reclaimer({
            let reaped = Arc::clone(&reaped);
            let recorder = Arc::clone(&recorder);
            move || {
                let count = resolver.evict_idle_for_budget();
                if count != 0 {
                    assert_eq!(wire_counts(&recorder).1, refused_before);
                    reaped.fetch_add(count, Relaxed);
                }
            }
        });
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            10,
            None,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );
        state.byte_budget = Some(memory);
        let context = Context::from_static_name("budget.set");
        let mut admitted = 0;
        let mut refused_bytes = 0;
        let mut expected = SetPoints::from_buckets([]);
        let offered = 20;
        for i in 0..offered {
            let member = format!("{i:02}{}", "x".repeat(8173));
            let line = format!("rubric.w5.set:{member}|s\n");
            assert_eq!(line.len(), 8192);
            let mut metric = Metric::set(context.clone(), member.as_str());
            metric.metadata_mut().track_dogstatsd_admission(line.len());
            let side_copy = metric.clone();
            drop(side_copy);
            match state.try_insert(20, metric) {
                InsertOutcome::Admitted => {
                    admitted += 1;
                    expected.merge(SetPoints::from((20, member.as_str())));
                }
                InsertOutcome::ByteBudget => {
                    assert_eq!(reaped.load(Relaxed), 30);
                    refused_bytes += line.len();
                }
                InsertOutcome::ContextLimit => panic!("the Set always uses one context"),
            }
        }
        assert!(admitted > 0);
        assert!(admitted < offered, "must exercise Set merge refusal");
        assert_eq!(
            wire_counts(&recorder),
            (
                admitted_before + admitted,
                refused_before + offered - admitted,
                bytes_before + refused_bytes as u64
            )
        );
        assert_eq!(
            flush_test_row(&mut state),
            Metric::from_parts(context, MetricValues::Set(expected), MetricMetadata::default())
        );
    }

    #[test]
    fn byte_budget_refuses_histogram_and_sketch_overflow_without_changing_the_row() {
        for (initial, next) in [
            (MetricValues::histogram([1.0, 2.0, 3.0]), MetricValues::histogram(4.0)),
            (
                MetricValues::distribution([1.0, 2.0, 4.0, 8.0]),
                MetricValues::distribution(16.0),
            ),
        ] {
            let mut state = AggregationState::new(
                BUCKET_WIDTH_SECS,
                1,
                None,
                HistogramConfiguration::default(),
                Telemetry::noop(),
            );
            let context = Context::from_static_name("budget.overflow");
            assert!(state.insert(
                20,
                Metric::from_parts(context.clone(), initial.clone(), MetricMetadata::default())
            ));
            state.byte_budget = Some(ByteBudget::new(32 * 1024 - 1, 0));
            let incoming = Metric::from_parts(context.clone(), next, MetricMetadata::default());
            assert_eq!(state.try_insert(20, incoming), InsertOutcome::ByteBudget);
            let mut expected = initial;
            expected.collapse_non_timestamped(20);
            assert_eq!(
                flush_test_row(&mut state),
                Metric::from_parts(context, expected, MetricMetadata::default())
            );
        }
    }

    #[test]
    fn byte_budget_accepts_a_million_bounded_aggregate_contexts() {
        const MIB: usize = 1024 * 1024;
        const CONTEXTS: usize = 1_000_000;
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            CONTEXTS,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );
        state.byte_budget = Some(ByteBudget::new(896 * MIB, 400 * MIB));
        for i in 0..CONTEXTS {
            let context = Context::from_parts(format!("rubric.normal.{i}"), TagSet::default());
            let metric = match i % 4 {
                0 => Metric::gauge(context, 1.0),
                1 => Metric::counter(context, 1.0),
                2 => Metric::histogram(context, 1.0),
                _ => Metric::distribution(context, 1.0),
            };
            assert!(state.insert(20, metric), "unexpected refusal at context {i}");
        }
        assert_eq!(state.core.len(), CONTEXTS);
    }

    #[test]
    fn budget_refused_late_update_flushes_detached_values_and_settles_the_line_once() {
        let admission_recorder = ADMISSION_RECORDER.lock().unwrap();
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let builder = MetricsBuilder::default();
        let telemetry = Telemetry::new(&builder, false);
        let mut aggregate = Aggregate {
            state: AggregationState::new(
                BUCKET_WIDTH_SECS,
                1,
                None,
                HistogramConfiguration::default(),
                telemetry.clone(),
            ),
            telemetry,
            flush_duration: Histogram::noop(),
            byte_budget_refusals: builder.register_counter(AGGREGATE_REFUSALS),
            primary_flush_interval: BUCKET_WIDTH,
            flush_open_windows: false,
            context_snapshot_requests: None,
        };
        let dropped = || recorder.counter(("component_events_dropped_total", &[("intentional", "true")]));
        let wire_counts = || wire_counts(&admission_recorder);
        let (admitted, refused, bytes) = wire_counts();
        aggregate.state.byte_budget = Some(ByteBudget::new(128 * 1024, 0));
        let mut initial = Metric::gauge("late", [(10, 1.0), (40, 4.0)]);
        initial.metadata_mut().track_dogstatsd_admission(15);
        aggregate.ingest_batch(12, std::iter::once(initial));
        assert_eq!(wire_counts(), (admitted + 1, refused, bytes));

        aggregate.state.byte_budget = Some(ByteBudget::new(0, 0));
        let mut cursor = aggregate.state.core.begin_flush(20, false);
        let mut counts = FlushCounts::default();
        let mut late = Metric::gauge("late", [(11, 9.0), (12, 8.0)]);
        late.metadata_mut().track_dogstatsd_admission(17);
        let copy = late.clone();
        // The frontier claim closes the old bucket even if the late line cannot reserve overflow space.
        assert!(aggregate
            .ingest_during_flush(&mut cursor, &mut counts, 22, std::iter::once(late), None)
            .is_none());
        drop(copy);
        assert_eq!(wire_counts(), (admitted + 1, refused + 1, bytes + 17));
        assert_eq!(recorder.counter(AGGREGATE_REFUSALS), Some(1));
        assert_eq!(dropped(), Some(1));
        assert!(!aggregate.state.context_limit_breached());

        let mut fresh = Metric::gauge("fresh", 3.0);
        fresh.metadata_mut().track_dogstatsd_admission(12);
        let retry = aggregate
            .ingest_during_flush(&mut cursor, &mut counts, 22, std::iter::once(fresh), None)
            .unwrap();
        assert_eq!(wire_counts(), (admitted + 1, refused + 1, bytes + 17));
        assert_eq!(dropped(), Some(1));

        let mut buffers = EventBufferManager::default();
        let (buffer, has_histograms) = aggregate
            .state
            .next_flush_chunk(&mut cursor, &mut counts, &mut buffers, true)
            .unwrap();
        assert!(!has_histograms);
        assert_eq!(
            buffer.into_events::<Metric>().collect::<Vec<_>>(),
            [Metric::gauge("late", (10, 1.0))]
        );
        assert!(aggregate
            .ingest_during_flush(&mut cursor, &mut counts, 22, std::iter::empty(), Some(retry))
            .is_none());
        assert!(aggregate.state.context_limit_breached());
        assert_eq!(recorder.counter(AGGREGATE_REFUSALS), Some(1));
        assert_eq!(dropped(), Some(2));
        aggregate.state.complete_flush(cursor, &counts, true);
        let mut cursor = aggregate.state.core.begin_flush(50, false);
        let (buffer, _) = aggregate
            .state
            .next_flush_chunk(&mut cursor, &mut counts, &mut buffers, true)
            .unwrap();
        assert_eq!(
            buffer.into_events::<Metric>().collect::<Vec<_>>(),
            [Metric::gauge("late", (40, 4.0))]
        );
        aggregate.state.complete_flush(cursor, &counts, true);
        assert_eq!(wire_counts(), (admitted + 2, refused + 1, bytes + 17));
    }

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

    /// Constructs a basic `Dispatcher` with a fixed-size event buffer.
    fn build_basic_dispatcher() -> (EventsDispatcher, mpsc::Receiver<EventsBuffer>) {
        let context = ComponentContext::test_transform("test");
        let mut dispatcher = Dispatcher::new(context);

        let (buffer_tx, buffer_rx) = mpsc::channel(1);
        dispatcher.add_output(OutputName::Default).unwrap();
        dispatcher
            .attach_sender_to_output(&OutputName::Default, buffer_tx)
            .unwrap();

        (dispatcher, buffer_rx)
    }

    async fn get_flushed_metrics(timestamp: u64, state: &mut AggregationState) -> Vec<Metric> {
        get_flushed_metrics_with_open_windows(timestamp, true, state).await
    }

    async fn get_flushed_metrics_with_open_windows(
        timestamp: u64, flush_open_buckets: bool, state: &mut AggregationState,
    ) -> Vec<Metric> {
        let (dispatcher, mut receiver) = build_basic_dispatcher();
        let send = async move { flush_state(timestamp, flush_open_buckets, state, &dispatcher).await };
        // Drain concurrently so a full receiver cannot block the flush.
        let receive = async {
            let mut metrics = Vec::new();
            while let Some(buffer) = receiver.recv().await {
                metrics.extend(buffer.into_events::<Metric>());
            }
            metrics
        };
        let (result, mut metrics) = tokio::join!(send, receive);
        result.expect("should dispatch each flush chunk");
        metrics.sort_by(|a, b| a.context().name().cmp(b.context().name()));
        metrics
    }

    async fn flush_state(
        timestamp: u64, flush_open_buckets: bool, state: &mut AggregationState, dispatcher: &EventsDispatcher,
    ) -> Result<(), GenericError> {
        let mut cursor = state.core.begin_flush(timestamp, flush_open_buckets);
        let mut buffers = dispatcher.event_buffer_manager();
        let mut counts = FlushCounts::default();
        let result = loop {
            if cursor.is_done() && !cursor.has_deferred() {
                break Ok(());
            }
            let chunk = state.next_flush_chunk(&mut cursor, &mut counts, &mut buffers, true);
            if let Err(error) = dispatch_flush_chunk(
                dispatcher,
                chunk,
                state.core.bucket_width_secs(),
                state.core.hist_config(),
            )
            .await
            {
                break Err(error);
            }
        };
        state.complete_flush(cursor, &counts, result.is_ok());
        result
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
    async fn aggregate_flush_records_one_duration_sample() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let config = AggregateConfiguration {
            flush_open_windows: true,
            ..AggregateConfiguration::for_test()
        };
        let (control, _outputs) = TestComponentDriver::options()
            .with_component_id("aggregate")
            .transform(config)
            .await
            .expect("aggregate transform should build");

        control
            .send_event(Event::Metric(Metric::counter("timed_flush", 1.0)))
            .await;
        control
            .shutdown()
            .await
            .expect("aggregate should finish the final flush");

        let labels = &[("component_id", "aggregate"), ("component_type", "transform")];
        assert_eq!(recorder.counter(("aggregate_flushes_total", labels)), Some(1));
        let samples = recorder
            .histogram(("aggregate_flush_duration_seconds", labels))
            .unwrap();
        let elapsed_ns = recorder
            .gauge(("aggregate_last_flush_duration_nanoseconds", labels))
            .unwrap();
        assert_eq!(samples.len(), 1);
        assert!((samples[0] * 1e9 - elapsed_ns).abs() < 1.0);
    }

    #[tokio::test(start_paused = true)]
    async fn owner_ingests_while_downstream_is_full_and_finishes_shutdown() {
        const UNVISITED_ROWS: usize = 900;
        const PRE_CUTOFF_COUNT: usize = 2 * DEFAULT_EVENTS_BUFFER_CAPACITY + UNVISITED_ROWS;
        let (handle, context_snapshot_receiver) = aggregate_context_snapshot_channel();
        let config = AggregateConfiguration {
            primary_flush_interval: Duration::from_secs(60),
            context_limit: PRE_CUTOFF_COUNT + 1,
            flush_open_windows: true,
            context_snapshot_receiver,
            ..AggregateConfiguration::for_test()
        };
        let (mut control, mut outputs) = TestComponentDriver::options()
            .with_interconnect_capacity(NonZeroUsize::new(1).unwrap())
            .transform(config)
            .await
            .unwrap();
        let mut output = outputs.take_default_output();
        control
            .send_events((0..PRE_CUTOFF_COUNT).map(|i| {
                let context = Context::from_parts(format!("flush.pre.{i}"), TagSet::default());
                let metric = if i == 0 {
                    Metric::gauge(context, [(10, 1.0), (u64::MAX, 99.0)])
                } else {
                    Metric::gauge(context, (10, 1.0))
                };
                Event::Metric(metric)
            }))
            .await;
        control.wait_until_input_drained().await;
        assert_eq!(handle.snapshot().await.unwrap().len(), PRE_CUTOFF_COUNT);

        tokio::time::advance(Duration::from_secs(60)).await;
        // Snapshot round trips can keep the runtime runnable. Resume time so a stalled owner fails the deadline.
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(1), async {
            // The first chunk fills the channel; the second is blocked with the last group still unvisited.
            while handle.snapshot().await.unwrap().len() != UNVISITED_ROWS {}
        })
        .await
        .expect("the second chunk should be pending on a full downstream channel");

        let existing = Context::from_parts("flush.pre.0", TagSet::default());
        let fresh = Context::from_static_name("flush.post");
        control
            .send_events([
                Event::Metric(Metric::set(existing.clone(), (10, "late"))),
                Event::Metric(Metric::gauge(fresh.clone(), [(10, 2.0), (11, 2.0)])),
                Event::Metric(Metric::gauge(fresh.clone(), (10, 3.0))),
            ])
            .await;
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let entries = handle.snapshot().await.unwrap();
                if entries
                    .iter()
                    .any(|entry| entry.context() == &existing && entry.metric_type() == AggregateMetricType::Set)
                {
                    // Claiming the old gauge filled the deferred slot. Neither following metric can pass it.
                    assert!(!entries.iter().any(|entry| entry.context() == &fresh));
                    break;
                }
            }
        })
        .await
        .expect("the owner should ingest while the second chunk is still blocked");

        control.signal_shutdown();
        let (shutdown, buffers) = tokio::join!(control.wait(), output.collect());
        shutdown.unwrap();
        let (last, earlier) = buffers.split_last().unwrap();
        let old = earlier
            .iter()
            .flat_map(|buffer| buffer.events::<Metric>())
            .collect::<Vec<_>>();
        assert_eq!(old.len(), PRE_CUTOFF_COUNT);
        assert!(old
            .iter()
            .all(|metric| metric.values() == &MetricValues::gauge((10, 1.0))));
        assert_eq!(old.iter().filter(|metric| metric.context() == &existing).count(), 1);
        let late = last.events::<Metric>().collect::<Vec<_>>();
        assert_eq!(late.len(), 2);
        assert!(late
            .iter()
            .any(|metric| metric.context() == &existing && metric.values() == &MetricValues::set((10, "late"))));
        assert!(late.iter().any(
            |metric| metric.context() == &fresh && metric.values() == &MetricValues::gauge([(10, 3.0), (11, 2.0)])
        ));
    }

    #[tokio::test]
    async fn cutoff_detaches_closed_values_before_same_type_update() {
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            2,
            None,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );
        let context = Context::from_static_name("cutoff.updated");
        let other = Context::from_static_name("cutoff.other");
        let fresh = Context::from_static_name("cutoff.new");
        assert!(state.insert(20, Metric::gauge(context.clone(), [(10, 1.0), (40, 4.0)])));
        assert!(state.insert(20, Metric::gauge(other.clone(), (10, 5.0))));
        let mut cursor = state.core.begin_flush(30, false);
        let mut counts = FlushCounts::default();
        let new_metric = Metric::gauge(fresh.clone(), (10, 3.0));
        let retry = state
            .insert_during_flush(&mut cursor, &mut counts, 30, new_metric.clone())
            .unwrap_err();
        assert_eq!(retry, new_metric);

        let metadata = MetricMetadata::default().with_unit("bytes");
        let update = Metric::from_parts(context.clone(), MetricValues::gauge((10, 9.0)), metadata.clone());
        assert_eq!(
            state.insert_during_flush(&mut cursor, &mut counts, 30, update),
            Ok(InsertOutcome::Admitted)
        );
        let retry = state
            .insert_during_flush(&mut cursor, &mut counts, 30, retry)
            .unwrap_err();

        let mut buffers = EventBufferManager::default();
        let (buffer, has_histograms) = state
            .next_flush_chunk(&mut cursor, &mut counts, &mut buffers, true)
            .unwrap();
        assert!(!has_histograms);
        assert_eq!(
            buffer.into_events::<Metric>().collect::<Vec<_>>(),
            [
                Metric::gauge(context.clone(), (10, 1.0)),
                Metric::gauge(other, (10, 5.0))
            ]
        );
        assert_eq!(
            state.insert_during_flush(&mut cursor, &mut counts, 30, retry),
            Ok(InsertOutcome::Admitted)
        );
        state.complete_flush(cursor, &counts, true);

        assert_eq!(
            get_flushed_metrics(40, &mut state).await,
            [
                new_metric,
                Metric::from_parts(context, MetricValues::gauge([(10, 9.0), (40, 4.0)]), metadata)
            ]
        );
    }

    #[tokio::test]
    async fn flush_records_last_flush_counts() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let builder = MetricsBuilder::default();
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            10,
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
            10,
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
            10,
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
            10,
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
            10,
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
            10,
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
        let aggregation_state_bytes = context_limit * AggregateCore::<OriginContextId>::entry_size_bytes()
            + AggregateCore::<OriginContextId>::page_overhead_bytes();
        let context_snapshot_bytes = context_limit * size_of::<AggregateContextSnapshotEntry>();

        assert_eq!(bounds.total_minimum_required_bytes(), expected_minimum);
        assert_eq!(
            bounds.total_firm_limit_bytes(),
            expected_minimum + aggregation_state_bytes + context_snapshot_bytes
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
            expected_minimum + aggregation_state_bytes + context_snapshot_bytes + origin_tracking_bytes
        );
        // Faster flushes reuse slots more often while retired series wait for idle eviction.
        assert!(origin_telemetry_bytes(Duration::from_secs(1)) > origin_telemetry_bytes(Duration::from_secs(15)));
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

    #[tokio::test]
    async fn cutoff_closes_only_aligned_buckets_unless_final() {
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            1,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );
        let context = Context::from_static_name("cutoff.boundary");
        assert!(state.insert(999, Metric::gauge(context.clone(), [(999, 1.0), (1000, 2.0)])));
        assert_eq!(
            get_flushed_metrics_with_open_windows(1000, false, &mut state).await,
            [Metric::gauge(context.clone(), (999, 1.0))]
        );
        assert_eq!(
            get_flushed_metrics(1000, &mut state).await,
            [Metric::gauge(context, (1000, 2.0))]
        );
    }

    #[tokio::test]
    async fn singleton_gauges_keep_open_points_and_move_closed_metadata() {
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            2,
            None,
            HistogramConfiguration::default(),
            Telemetry::noop(),
        );
        let open = Metric::from_parts(
            Context::from_static_name("singleton.open"),
            MetricValues::gauge((20, 2.0)),
            MetricMetadata::default().with_unit("bytes"),
        );
        let closed = Metric::from_parts(
            Context::from_static_name("singleton.closed"),
            MetricValues::gauge((10, 1.0)),
            MetricMetadata::default().with_unit("bytes"),
        );
        assert!(state.insert(12, closed.clone()));
        assert!(state.insert(22, open.clone()));
        assert_eq!(
            get_flushed_metrics_with_open_windows(20, false, &mut state).await,
            [closed]
        );
        assert!(state.core.contains_context(open.context()));
        assert_eq!(
            get_flushed_metrics_with_open_windows(30, false, &mut state).await,
            [open]
        );
        assert!(state.is_empty());
    }

    #[tokio::test]
    async fn context_limit() {
        // Create our aggregation state with a context limit of 2.
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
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
        let flushed_metrics = get_flushed_metrics(flush_ts(1), &mut state).await;
        assert_eq!(flushed_metrics.len(), 2);
        assert_eq!(input_metrics[0].context(), flushed_metrics[0].context());
        assert_eq!(input_metrics[1].context(), flushed_metrics[1].context());
        assert!(!state.context_limit_breached());

        // We should be able to insert the third and fourth gauges now as the first two have been flushed, and along
        // with them, their contexts should no longer be tracked in the aggregation state:
        assert!(state.insert(insert_ts(2), input_metrics[2].clone()));
        assert!(state.insert(insert_ts(2), input_metrics[3].clone()));

        let flushed_metrics = get_flushed_metrics(flush_ts(2), &mut state).await;
        assert_eq!(flushed_metrics.len(), 2);
        assert_eq!(input_metrics[2].context(), flushed_metrics[0].context());
        assert_eq!(input_metrics[3].context(), flushed_metrics[1].context());
    }

    #[tokio::test]
    async fn context_limit_with_zero_value_counters() {
        // We test here to ensure that zero-value counters contribute to the context limit.
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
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
        let flushed_metrics = get_flushed_metrics(flush_ts(1), &mut state).await;
        assert_eq!(flushed_metrics.len(), 2);
        assert_flushed_scalar_metric!(&input_metrics[0], &flushed_metrics[0], [bucket_ts(1) => 1.0]);
        assert_flushed_scalar_metric!(&input_metrics[1], &flushed_metrics[1], [bucket_ts(1) => 2.0]);

        // Flush _again_ to ensure that we then emit zero-value variants for both counters.
        let flushed_metrics = get_flushed_metrics(flush_ts(2), &mut state).await;
        assert_eq!(flushed_metrics.len(), 2);
        assert_flushed_scalar_metric!(&input_metrics[0], &flushed_metrics[0], [bucket_ts(2) => 0.0]);
        assert_flushed_scalar_metric!(&input_metrics[1], &flushed_metrics[1], [bucket_ts(2) => 0.0]);

        // Now try to insert a third counter, which should fail because we've reached the context limit.
        assert!(!state.insert(insert_ts(3), input_metrics[2].clone()));

        // Flush the aggregation state, and observe that we only see the two original counters.
        let flushed_metrics = get_flushed_metrics(flush_ts(3), &mut state).await;
        assert_eq!(flushed_metrics.len(), 2);
        assert_flushed_scalar_metric!(&input_metrics[0], &flushed_metrics[0], [bucket_ts(3) => 0.0]);
        assert_flushed_scalar_metric!(&input_metrics[1], &flushed_metrics[1], [bucket_ts(3) => 0.0]);

        // With a fourth flush interval, the two counters should now have expired, and thus be dropped and no longer
        // contributing to the context limit.
        let flushed_metrics = get_flushed_metrics(flush_ts(4), &mut state).await;
        assert_eq!(flushed_metrics.len(), 0);

        // Now we should be able to insert the third counter, and it should be the only one present after flushing.
        assert!(state.insert(insert_ts(5), input_metrics[2].clone()));

        let flushed_metrics = get_flushed_metrics(flush_ts(5), &mut state).await;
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
            10,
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
            10,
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
                10,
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
            10,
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
            10,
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
        let mut state = AggregationState::new(BUCKET_WIDTH_SECS, 10, COUNTER_EXPIRE, hist_config, Telemetry::noop());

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
        let mut state = AggregationState::new(BUCKET_WIDTH_SECS, 10, COUNTER_EXPIRE, hist_config, Telemetry::noop());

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
                10,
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
                10,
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
            10,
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
        let mut state = AggregationState::new(BUCKET_WIDTH_SECS, 10, COUNTER_EXPIRE, hist_config, Telemetry::noop());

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
            10,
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
        let kind = AggregateMetricType::Counter;

        let mut first_origin = TagSet::default();
        first_origin.insert_tag("container:one");
        first_origin.insert_tag("namespace:default");
        let first_context = Context::from_static_parts("metric.one", &[]).with_origin_tags(first_origin);
        let mut same_origin_different_order = TagSet::default();
        same_origin_different_order.insert_tag("namespace:default");
        same_origin_different_order.insert_tag("container:one");
        let second_context =
            Context::from_static_parts("metric.two", &[]).with_origin_tags(same_origin_different_order);

        let first_id = telemetry.increment_contexts(&first_context, kind);
        let second_id = telemetry.increment_contexts(&second_context, kind);
        assert_eq!(
            recorder.gauge((
                "aggregate_active_contexts_by_origin",
                &[("container", "one"), ("namespace", "default")]
            )),
            Some(2.0)
        );

        telemetry.decrement_contexts(&first_context, kind, first_id);
        assert_eq!(
            recorder.gauge((
                "aggregate_active_contexts_by_origin",
                &[("container", "one"), ("namespace", "default")]
            )),
            Some(1.0)
        );
        telemetry.decrement_contexts(&second_context, kind, second_id);
        assert_eq!(
            recorder.gauge((
                "aggregate_active_contexts_by_origin",
                &[("container", "one"), ("namespace", "default")]
            )),
            Some(0.0)
        );

        let unresolved_context = Context::from_static_parts("metric.unresolved", &[]);
        telemetry.increment_contexts(&unresolved_context, kind);
        assert_eq!(recorder.gauge("aggregate_active_contexts_by_origin"), None);
    }

    #[tokio::test]
    async fn failed_chunk_expires_only_its_rows_and_preserves_unvisited_origin_admission() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let telemetry = Telemetry::new(&MetricsBuilder::default(), true);
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            2048,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            telemetry,
        );
        let mut origin = TagSet::default();
        origin.insert_tag("container:one");
        let count = DEFAULT_EVENTS_BUFFER_CAPACITY + 2;
        for i in 0..count {
            let context =
                Context::from_parts(format!("metric.{i}"), TagSet::default()).with_origin_tags(origin.clone());
            assert!(state.insert(insert_ts(1), Metric::gauge(context, (insert_ts(1), 1.0))));
        }
        let (dispatcher, receiver) = build_basic_dispatcher();
        drop(receiver);
        assert!(flush_state(flush_ts(1), false, &mut state, &dispatcher).await.is_err());
        assert_eq!(state.core.len(), 2);
        let metric = ("aggregate_active_contexts_by_origin", &[("container", "one")]);
        assert_eq!(recorder.gauge(metric), Some(2.0));

        // Both unvisited rows still have their old points and admission. One also gets a new open point.
        let survivors = state.snapshot_contexts();
        let revived = survivors[0].context().clone();
        let future_ts = flush_ts(1) + 100;
        assert!(state.insert(future_ts, Metric::gauge(revived.clone(), (future_ts, 1.0))));
        assert_eq!(recorder.gauge(metric), Some(2.0));
        let retried = get_flushed_metrics_with_open_windows(flush_ts(1), false, &mut state).await;
        assert_eq!(retried.len(), survivors.len());
        for entry in survivors {
            assert!(retried.contains(&Metric::gauge(entry.context().clone(), (insert_ts(1), 1.0))));
        }
        assert_eq!(state.core.len(), 1);
        assert!(state.core.contains_context(&revived));
        assert_eq!(recorder.gauge(metric), Some(1.0));
        let _ = get_flushed_metrics_with_open_windows(future_ts + 100, false, &mut state).await;
        assert!(state.core.is_empty());
        assert_eq!(recorder.gauge(metric), Some(0.0));
    }

    #[tokio::test]
    async fn failed_dispatch_still_attempts_the_detached_histogram_without_scanning() {
        let telemetry = Telemetry::noop();
        let hist_config = HistogramConfiguration::new(&["count".into(), "max".into()], &[], false, String::new());
        let mut state = AggregationState::new(BUCKET_WIDTH_SECS, 2048, None, hist_config, telemetry.clone());
        let gauge_count = DEFAULT_EVENTS_BUFFER_CAPACITY - 1;
        for i in 0..gauge_count {
            let context = Context::from_parts(format!("gauge.{i}"), TagSet::default());
            assert!(state.insert(12, Metric::gauge(context, (10, 1.0))));
        }
        let unvisited = Metric::histogram("unvisited", (10, [2.0]));
        assert!(state.insert(12, unvisited.clone()));
        assert!(state.insert(12, Metric::histogram("detached", (10, [3.0]))));

        let component = ComponentContext::test_transform("test");
        let mut dispatcher = Dispatcher::new(component.clone());
        let (healthy, mut output) = mpsc::channel(3);
        let (failed, failed_output) = mpsc::channel(1);
        failed.try_send(EventsBuffer::default()).unwrap();
        dispatcher.add_output(OutputName::Default).unwrap();
        // Observe each attempted send at the first receiver before the second receiver fails it.
        dispatcher
            .attach_sender_to_output(&OutputName::Default, healthy)
            .unwrap();
        dispatcher
            .attach_sender_to_output(&OutputName::Default, failed)
            .unwrap();
        let (input, receiver) = mpsc::channel(1);
        let mut events = EventsConsumer::new(component, receiver);
        let registry = HealthRegistry::new();
        let mut health = registry
            .register_component(&SubsystemIdentifier::from_dotted("test"))
            .unwrap();
        let mut aggregate = Aggregate {
            state,
            telemetry,
            flush_duration: Histogram::noop(),
            byte_budget_refusals: Counter::noop(),
            primary_flush_interval: Duration::from_secs(15),
            flush_open_windows: false,
            context_snapshot_requests: None,
        };

        {
            let flush = aggregate.flush_period(false, &mut health, &mut events, &dispatcher);
            tokio::pin!(flush);
            select! {
                biased;
                _ = &mut flush => panic!("the first send should wait on the full output"),
                _ = std::future::ready(()) => {},
            }
            assert_eq!(output.try_recv().unwrap().len(), gauge_count);

            drop(input);
            // With dispatch still pending, the flush must poll input to observe EOF before we fail the send.
            select! {
                biased;
                _ = &mut flush => panic!("closing input must not cancel the pending send"),
                _ = std::future::ready(()) => {},
            }
            drop(failed_output);
            assert!(flush.await, "the regular flush should have observed EOF");
        }
        let detached = output.try_recv().unwrap();
        let names: Vec<_> = detached
            .events::<Metric>()
            .map(|metric| metric.context().name())
            .collect();
        assert_eq!(names, ["detached.count", "detached.max"]);
        assert!(output.try_recv().is_err());
        assert_eq!(aggregate.state.core.len(), 1);
        assert!(aggregate.state.core.contains_context(unvisited.context()));
    }

    #[tokio::test]
    async fn origin_context_telemetry_tracks_aggregation_insertions_and_expirations() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let telemetry = Telemetry::new(&MetricsBuilder::default(), true);
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            10,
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
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let builder = MetricsBuilder::default();
        let telemetry = Telemetry::new(&builder, false);

        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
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
        let _ = get_flushed_metrics(flush_ts(1), &mut state).await;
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

    #[tokio::test]
    async fn replacing_a_gauge_with_a_counter_moves_type_telemetry_until_expiry() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let telemetry = Telemetry::new(&MetricsBuilder::default(), false);
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            1,
            COUNTER_EXPIRE,
            HistogramConfiguration::default(),
            telemetry,
        );
        let context = Context::from_static_name("type_change");
        let size = context.size_of() as f64;
        let assert_type = |kind, count, bytes| {
            let labels = [("metric_type", kind)];
            assert_eq!(
                recorder.gauge(("aggregate_active_contexts_by_type", &labels)),
                Some(count)
            );
            assert_eq!(
                recorder.gauge(("aggregate_active_contexts_bytes_by_type", &labels)),
                Some(bytes)
            );
        };

        assert!(state.insert(insert_ts(1), Metric::gauge(context.clone(), 1.0)));
        assert_type("gauge", 1.0, size);
        assert_type("counter", 0.0, 0.0);

        assert!(state.insert(insert_ts(1), Metric::counter(context, 1.0)));
        assert_type("gauge", 0.0, 0.0);
        assert_type("counter", 1.0, size);

        let _ = get_flushed_metrics(flush_ts(1), &mut state).await;
        assert_type("counter", 1.0, size);
        let _ = get_flushed_metrics(flush_ts(4), &mut state).await;
        assert!(state.is_empty());
        assert_type("counter", 0.0, 0.0);
    }

    #[tokio::test]
    async fn overflow_telemetry_tracks_open_distributions_and_trims_empty_pages() {
        // The overflow store retains two 32 KiB spare pages.
        const SPARE_OVERFLOW_BYTES: f64 = (2 * 32 * 1024) as f64;
        const CONTEXTS: usize = 1024;
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let telemetry = Telemetry::new(&MetricsBuilder::default(), false);
        let mut state = AggregationState::new(
            BUCKET_WIDTH_SECS,
            CONTEXTS,
            None,
            HistogramConfiguration::default(),
            telemetry,
        );
        for i in 0..CONTEXTS {
            let context = Context::from_parts(format!("overflow.{i}"), TagSet::default());
            assert!(state.insert(insert_ts(2), Metric::distribution(context, [1.0, 2.0, 4.0, 8.0, 16.0])));
        }

        let open = get_flushed_metrics_with_open_windows(flush_ts(1), false, &mut state).await;
        assert!(open.is_empty());
        assert_eq!(recorder.gauge("aggregate_overflow_contexts"), Some(CONTEXTS as f64));
        let capacity = recorder.gauge("aggregate_overflow_capacity_bytes").unwrap();
        assert!(capacity > SPARE_OVERFLOW_BYTES);

        let closed = get_flushed_metrics_with_open_windows(flush_ts(2), false, &mut state).await;
        assert_eq!(closed.len(), CONTEXTS);
        assert!(state.is_empty());
        assert_eq!(recorder.gauge("aggregate_overflow_contexts"), Some(0.0));
        assert_eq!(
            recorder.gauge("aggregate_overflow_capacity_bytes"),
            Some(SPARE_OVERFLOW_BYTES)
        );
    }

    #[tokio::test]
    async fn failed_flush_updates_overflow_telemetry_after_removing_closed_rows() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let telemetry = Telemetry::new(&MetricsBuilder::default(), false);
        let mut state = AggregationState::new(BUCKET_WIDTH_SECS, 1, None, HistogramConfiguration::default(), telemetry);
        let metric = Metric::distribution("overflow", [1.0, 2.0, 4.0, 8.0, 16.0]);
        assert!(state.insert(insert_ts(2), metric));
        let _ = get_flushed_metrics_with_open_windows(flush_ts(1), false, &mut state).await;
        assert_eq!(recorder.gauge("aggregate_overflow_contexts"), Some(1.0));

        let (dispatcher, receiver) = build_basic_dispatcher();
        drop(receiver);
        assert!(flush_state(flush_ts(2), false, &mut state, &dispatcher).await.is_err());
        assert!(state.is_empty());
        assert_eq!(recorder.gauge("aggregate_overflow_contexts"), Some(0.0));
        assert_eq!(
            recorder.gauge("aggregate_overflow_capacity_bytes"),
            Some(state.core.overflow_capacity_bytes() as f64)
        );
    }
}
