use std::{
    borrow::Cow,
    collections::{BTreeSet, VecDeque},
    fmt::Write,
    future::Future,
    slice,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use datadog_agent_apm::sampling::{RemoteSampling, SamplerSettings, TraceSamplingSubscription};
use datadog_protos::traces::builders::{
    idx::{SpanKind, TracerPayloadBuilder},
    AgentPayloadBuilder,
};
use http::{uri::PathAndQuery, HeaderMap, HeaderName, HeaderValue, Method, Uri};
use piecemeal::{ScratchBuffer, ScratchWriter};
use prost::encoding::{encode_key, encode_varint, WireType};
use saluki_common::collections::{FastHashMap, FastIndexSet};
use saluki_common::strings::StringBuilder;
use saluki_core::data_model::event::trace::AttributeValueExt;
use saluki_core::{
    accounting::{MemoryBounds, MemoryBoundsBuilder},
    components::{encoders::*, BuildContext},
    data_model::{
        event::{
            trace::{AttributeValue, Trace, TraceIngestInfo},
            EventType,
        },
        payload::{HttpPayload, Payload, PayloadMetadata, PayloadType},
        tags::{SharedTagSet, TagSet},
    },
    observability::ComponentMetricsExt as _,
    runtime,
    topology::PayloadsBuffer,
};
use saluki_env::host::providers::BoxedHostProvider;
use saluki_env::{EnvironmentProvider, HostProvider, WorkloadProvider};
use saluki_error::generic_error;
use saluki_error::{ErrorContext as _, GenericError};
use saluki_io::compression::CompressionScheme;
use saluki_metrics::{static_metrics, Counter, Histogram, MetricsBuilder};
use stringtheory::MetaString;
use tokio::pin;
use tokio::{
    select,
    sync::mpsc::{self, Receiver, Sender},
    time::{interval, sleep, Instant, MissedTickBehavior},
};
use tracing::{debug, error};

use crate::common::datadog::{
    container_tags::{self, ContainerTagsResolver, Released, RETRY_INTERVAL},
    get_tracer_hostname,
    io::RB_BUFFER_CHUNK_SIZE,
    request_builder::{EndpointEncoder, FlushResult, FlushedRequest, RequestBuilder},
    telemetry::ComponentTelemetry,
    version_data::ContainerVersionData,
    DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT, DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT, KEY_ANALYZED_SPANS,
    TAG_DECISION_MAKER,
};
use crate::common::otlp::util::extract_trace_container_tags;
use crate::common::traces::normalize::{is_normalized_tag_value, normalize_tag_value_into_unchecked};
use crate::common::traces::{TAG_PROCESS_TAGS, TAG_SDK_OTLP_EXPORT};
use crate::config::{AgentEnv, ContainerTagsBuffer};

mod size;
use self::size::estimated_size;

const CONTAINER_TAGS_META_KEY: &str = "_dd.tags.container";

/// The tracer payload attribute that holds the function tags of the payload.
///
/// The Azure App Services extension sets it, and the backend reads it to compute stats.
const FUNCTION_TAGS_META_KEY: &str = "_dd.tags.function";

const MAX_TRACES_PER_PAYLOAD: usize = 10000;

/// The size, in bytes, at which a tracer payload takes no more traces.
///
/// The request builder writes a tracer payload to one request, and starts a new request if the payload might not fit.
/// This size is small next to the size limits, so the requests stay full. It also bounds the memory that the encoder
/// keeps, and is large enough for many small traces to share a string table.
const TRACER_PAYLOAD_SIZE_TARGET: usize = 64 * 1024;

/// The field number of `AgentPayload.idxTracerPayloads`.
const IDX_TRACER_PAYLOADS_FIELD: u32 = 11;

static CONTENT_TYPE_PROTOBUF: HeaderValue = HeaderValue::from_static("application/x-protobuf");
static REPORTED_LANGUAGES_HEADER: HeaderName = HeaderName::from_static("x-datadog-reported-languages");
/// The longest language name that the reported-languages header lists. A tracer sets the name, and a longer one is skipped.
const MAX_REPORTED_LANGUAGE_BYTES: usize = 64;
/// The longest reported-languages header value. A longer value is omitted, so that the optional header never fails a request.
const MAX_REPORTED_LANGUAGES_BYTES: usize = 1024;

// Sampling metadata keys / values.
const TAG_OTLP_SAMPLING_RATE: &str = "_dd.otlp_sr";
const DEFAULT_CHUNK_PRIORITY: i32 = 1; // PRIORITY_AUTO_KEEP

// ETS chunk-level attribute keys / values.
const TAG_ETS_STANDALONE_ERROR_KEY: &str = "_dd.error_tracking_standalone.error";
const TAG_ETS_STANDALONE_ERROR_VALUE: &str = "true";

/// The `tags` entry `_dd.otel.gateway: true` of an `AgentPayload`, as protobuf bytes.
///
/// `AgentPayload.tags` is field 6, a map from string to string. The prefix holds the field key (`0x32`, field 6 with
/// wire type 2), the length of the map entry (`0x18`, 24 bytes), and the entry: the key (`0x0a`, 16 bytes) and the
/// value (`0x12`, 4 bytes).
const OTEL_GATEWAY_PAYLOAD_PREFIX: &[u8] = b"\x32\x18\x0a\x10_dd.otel.gateway\x12\x04true";

/// The `tags` entry `_dd.apm_mode: edge` of an `AgentPayload`, as protobuf bytes.
///
/// The layout is the one of [`OTEL_GATEWAY_PAYLOAD_PREFIX`]: the entry holds the key (12 bytes) and the value (4 bytes),
/// so it is 20 bytes long (`0x14`).
const APM_MODE_EDGE_PAYLOAD_PREFIX: &[u8] = b"\x32\x14\x0a\x0c_dd.apm_mode\x12\x04edge";

/// Both tags. A map decodes the same with its entries in any order.
const APM_MODE_EDGE_AND_OTEL_GATEWAY_PAYLOAD_PREFIX: &[u8] =
    b"\x32\x14\x0a\x0c_dd.apm_mode\x12\x04edge\x32\x18\x0a\x10_dd.otel.gateway\x12\x04true";

/// APM mode of the trace payloads (`apm_config.mode`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApmMode {
    /// `edge`, written as the payload tag `_dd.apm_mode: edge`.
    Edge,
}

/// String interning table for the ETP (Efficient Trace Payload) tracer payload format.
///
/// Index 0 is always the empty string. All other strings are assigned indices in insertion order.
#[derive(Debug)]
struct StringTable {
    indices: FastIndexSet<MetaString>,

    /// The total length of the strings, in bytes.
    len_bytes: usize,
}

impl Default for StringTable {
    fn default() -> Self {
        Self::new()
    }
}

impl StringTable {
    fn new() -> Self {
        let mut t = Self {
            indices: FastIndexSet::default(),
            len_bytes: 0,
        };
        t.intern("");
        t
    }

    fn clear(&mut self) {
        self.indices.clear();
        self.len_bytes = 0;
        self.intern("");
    }

    /// Interns `s`, returning its index. If `s` was already interned, returns the existing index.
    fn intern(&mut self, s: &str) -> u32 {
        // We use get_index_of to check if the string is already interned to avoid reconstructing a new meta string if it's already interned.
        if let Some(idx) = self.indices.get_index_of(s) {
            idx as u32
        } else {
            let (idx, _) = self.indices.insert_full(MetaString::from(s));
            self.len_bytes += s.len();
            idx as u32
        }
    }
}

/// Configuration for the Datadog Traces encoder.
///
/// This encoder converts trace events into Datadog's TracerPayload protobuf format and sends them
/// to the Datadog traces intake endpoint (`/api/v0.2/traces`). It handles batching, compression,
/// and enrichment with metadata such as hostname, environment, and container tags.
pub struct DatadogTraceConfiguration {
    /// Compression algorithm applied to outgoing payloads.
    pub compressor_kind: String,

    /// zstd compression level, used when the compression algorithm is zstd.
    pub zstd_compressor_level: i32,

    /// How long the encoder waits before flushing a partially filled payload.
    ///
    /// A zero duration is treated as "flush almost immediately" during `build`.
    pub flush_timeout: Duration,

    /// Agent environment of emitted payloads.
    pub agent_env: AgentEnv,

    /// Target sampled traces per second, forwarded to the intake as `target_tps` unless a remote `APM_SAMPLING`
    /// configuration sets it.
    pub target_traces_per_second: f64,

    /// Target sampled error traces per second, forwarded to the intake as `error_tps` unless a remote `APM_SAMPLING`
    /// configuration sets it.
    pub errors_per_second: f64,

    /// Whether the rare sampler is enabled by local configuration.
    ///
    /// The encoder forwards the effective value to the intake as `rare_sampler_enabled`. That value is this one, unless
    /// a remote `APM_SAMPLING` configuration sets it.
    pub rare_sampler_enabled: bool,

    /// Remote `APM_SAMPLING` updates, or an inert subscription when remote sampling is not configured.
    ///
    /// The encoder resolves each update as the trace sampler does, so the payload reports the targets and the rare
    /// sampler state that the sampler uses.
    pub remote_sampling: TraceSamplingSubscription,

    /// Whether Error Tracking standalone mode is enabled.
    pub error_tracking_standalone: bool,

    /// Whether the core agent runs as an OpenTelemetry gateway (`otelcollector.gateway.mode`).
    ///
    /// When set, each request carries the payload tag `_dd.otel.gateway` with the value `true`.
    pub otel_gateway: bool,

    /// APM mode of the trace payloads (`apm_config.mode`), if any.
    ///
    /// When set, each request carries the payload tag `_dd.apm_mode` with the name of the mode.
    pub apm_mode: Option<ApmMode>,

    /// Default hostname of emitted payloads.
    ///
    /// If unset, payloads carry an empty hostname. See
    /// [`with_environment_provider`](Self::with_environment_provider).
    pub default_hostname: Option<String>,

    /// Workload provider used to look up container tags, if any.
    ///
    /// The tags of a trace's container fill in the container tags of a trace that carries none. When a trace carries
    /// no application version, the `version` tag of its container fills it in. Without a provider, a trace keeps the
    /// container tags that it carries.
    pub workload_provider: Option<Arc<dyn WorkloadProvider + Send + Sync>>,

    /// Buffer that holds traces until their container has tags, if any.
    ///
    /// Without a buffer, the encoder looks a container up once and never waits for its tags. With a buffer, the
    /// encoder holds the traces of a container that has no `kube_` tag yet. It sends them when the container has one,
    /// or after 12 seconds, and the container's tags replace the container tags that a trace carries. The buffer has
    /// no effect without a workload provider.
    ///
    /// The stats transform shares this buffer and its cap. This encoder declares the cap in its memory bounds, which
    /// bounds the pending bytes of both components.
    pub container_tags_buffer: Option<ContainerTagsBuffer>,

    /// Function tags that the encoder writes to every tracer payload as `_dd.tags.function`, comma separated.
    ///
    /// `None` writes no function tags. The trace-agent sets them only in the Azure App Services extension. A payload
    /// that already has a different `_dd.tags.function` gets this value instead, and the encoder logs the
    /// replacement.
    pub function_tags: Option<MetaString>,
}

impl DatadogTraceConfiguration {
    /// Sets the `default_hostname` using the environment provider
    pub async fn with_environment_provider<E>(mut self, environment_provider: E) -> Result<Self, GenericError>
    where
        E: EnvironmentProvider<Host = BoxedHostProvider>,
    {
        let host_provider = environment_provider.host();
        let hostname = host_provider.get_hostname().await?;
        self.default_hostname = Some(hostname);
        Ok(self)
    }

    fn endpoint_encoder(&self) -> TraceEndpointEncoder {
        let app_details = saluki_metadata::get_app_details();
        TraceEndpointEncoder::new(
            MetaString::from(self.default_hostname.clone().unwrap_or_default()),
            format!("agent-data-plane/{}", app_details.version().raw()),
            self.agent_env.as_str().to_owned(),
            SamplerSettings {
                target_traces_per_second: self.target_traces_per_second,
                errors_per_second: self.errors_per_second,
                rare_sampler_enabled: self.rare_sampler_enabled,
            },
            self.remote_sampling.clone(),
            self.error_tracking_standalone,
            self.apm_mode,
            self.otel_gateway,
        )
        .with_function_tags(self.function_tags.clone())
    }
}

#[async_trait]
impl EncoderBuilder for DatadogTraceConfiguration {
    fn input_event_type(&self) -> EventType {
        EventType::Trace
    }

    fn output_payload_type(&self) -> PayloadType {
        PayloadType::Http
    }

    async fn build(&self, context: BuildContext) -> Result<Box<dyn Encoder + Send>, GenericError> {
        let metrics_builder = MetricsBuilder::from_component_context(context.component_context());
        let telemetry = ComponentTelemetry::from_builder(&metrics_builder);
        let payload_telemetry = TracePayloadTelemetry::new(context.component_id(), context.component_type().as_str());
        let tag_resolver = container_tags::resolver(
            self.workload_provider.clone(),
            self.container_tags_buffer.as_ref(),
            &metrics_builder,
        );
        let compression_scheme = CompressionScheme::new(&self.compressor_kind, self.zstd_compressor_level);

        // Create request builder for traces which is used to generate HTTP requests.
        let mut trace_rb =
            RequestBuilder::new(self.endpoint_encoder(), compression_scheme, RB_BUFFER_CHUNK_SIZE).await?;
        trace_rb.with_max_inputs_per_payload(MAX_TRACES_PER_PAYLOAD);

        let flush_timeout = if self.flush_timeout.is_zero() {
            // We always give ourselves a minimum flush timeout of 10ms to allow for some very minimal amount of
            // batching, while still practically flushing things almost immediately.
            Duration::from_millis(10)
        } else {
            self.flush_timeout
        };

        Ok(Box::new(DatadogTrace {
            trace_rb,
            telemetry,
            payload_telemetry,
            tag_resolver,
            replaces_container_tags: self.workload_provider.is_some() && self.container_tags_buffer.is_some(),
            flush_timeout,
        }))
    }
}

impl MemoryBounds for DatadogTraceConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        // TODO: How do we properly represent the requests we can generate that may be sitting around in-flight?
        builder
            .minimum()
            .with_single_value::<DatadogTrace>("component struct")
            .with_array::<Vec<Trace>>("request builder events channel", 8)
            .with_array::<PayloadsBuffer>("request builder payloads channel", 8);

        builder
            .firm()
            .with_array::<Trace>("traces split re-encode buffer", MAX_TRACES_PER_PAYLOAD);

        if let Some(buffer) = &self.container_tags_buffer {
            builder
                .firm()
                .with_fixed_amount("container tags buffer", buffer.max_pending_bytes());
        }
    }
}

pub struct DatadogTrace {
    trace_rb: RequestBuilder<TraceEndpointEncoder>,
    telemetry: ComponentTelemetry,
    payload_telemetry: TracePayloadTelemetry,
    tag_resolver: Box<dyn ContainerTagsResolver<Trace>>,
    replaces_container_tags: bool,
    flush_timeout: Duration,
}

/// Telemetry for what the traces encoder writes into payloads.
#[static_metrics(prefix = component, labels(component_id, component_type))]
struct TracePayloadTelemetry {
    traces_encoded_total: Counter,
    spans_encoded_total: Counter,
    trace_events_encoded_total: Counter,
    bytes_uncompressed_total: Counter,
    /// The size of each request body.
    ///
    /// Exported distributions keep their buckets, sum and count, but not the exact maximum, so a derived gauge keeps
    /// the largest body seen so far.
    #[metric(derived(max))]
    payload_size_bytes: Histogram,
}

impl TracePayloadTelemetry {
    /// Tracks a trace written into a payload.
    fn track_trace(&self, counts: TraceCounts) {
        self.traces_encoded_total().increment(1);
        self.spans_encoded_total().increment(counts.spans);
        self.trace_events_encoded_total().increment(counts.events);
    }

    /// Tracks a flushed payload, given its size before compression and the size of the request body.
    fn track_payload(&self, uncompressed_len: usize, body_len: usize) {
        self.bytes_uncompressed_total().increment(uncompressed_len as u64);
        self.payload_size_bytes().record(body_len as f64);
    }
}

/// Spans and events that a trace adds to a payload.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct TraceCounts {
    spans: u64,
    events: u64,
}

impl TraceCounts {
    /// Counts the spans and events of a trace.
    ///
    /// A trace that sampling dropped is still sent when it carries spans kept as standalone events. Only those
    /// analyzed spans count, as events, and none of its spans count as spans. A kept trace counts all of its spans as
    /// spans and no events, even when some of its spans are analyzed: those are not sent as standalone events.
    fn from_trace(trace: &Trace) -> Self {
        if trace.dropped_trace {
            let events = trace
                .spans()
                .iter()
                .filter(|span| span.attributes.contains_key(KEY_ANALYZED_SPANS))
                .count();
            Self {
                spans: 0,
                events: events as u64,
            }
        } else {
            Self {
                spans: trace.spans().len() as u64,
                events: 0,
            }
        }
    }
}

// Encodes Trace events to TracerPayloads.
#[async_trait]
impl Encoder for DatadogTrace {
    async fn run(mut self: Box<Self>, mut context: EncoderContext) -> Result<(), GenericError> {
        let Self {
            trace_rb,
            telemetry,
            payload_telemetry,
            mut tag_resolver,
            replaces_container_tags,
            flush_timeout,
        } = *self;

        let mut health = context.take_health_handle();

        let (events_tx, events_rx) = mpsc::channel(8);
        let (payloads_tx, mut payloads_rx) = mpsc::channel(8);

        // Run our request builder task on the worker pool.
        //
        // The request builder task ignores the shutdown signal on purpose: it drains its incoming event buffer channel
        // until the channel closes, which is what guarantees every buffered metric is encoded and dispatched.
        let request_builder_fut = run_request_builder(
            trace_rb,
            telemetry,
            payload_telemetry,
            events_rx,
            payloads_tx,
            flush_timeout,
        );
        runtime::worker("request_builder", request_builder_fut)
            .on_runtime(context.topology_context().global_thread_pool().clone())
            .needed()
            .spawn();

        health.mark_ready();
        debug!("Datadog Trace encoder started.");

        // Traces wait here for the tags of their container. The resolver returns them in `released`.
        let mut released = Vec::new();
        let mut retry_ticker = interval(RETRY_INTERVAL);
        retry_ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            select! {
                biased; // makes the branches of the select statement be evaluated in order.

                _ = health.live() => continue,
                maybe_payload = payloads_rx.recv() => match maybe_payload {
                    Some(payload) => dispatch_payload(&context, payload).await,
                    None => break,
                },
                _ = retry_ticker.tick() => {
                    tag_resolver.tick(Instant::now().into_std(), &mut released);
                    let traces = resolved_traces(&mut released, Vec::new(), replaces_container_tags);
                    send_traces(&events_tx, traces, &mut payloads_rx, |payload| dispatch_payload(&context, payload)).await?;
                },
                maybe_event_buffer = context.events().next() => match maybe_event_buffer {
                    Some(event_buffer) => {
                        let was_pending = tag_resolver.has_pending();
                        let now = Instant::now().into_std();
                        let mut ready = Vec::new();
                        for trace in event_buffer.into_events::<Trace>() {
                            route_trace(
                                trace,
                                tag_resolver.as_mut(),
                                replaces_container_tags,
                                &mut ready,
                                &mut released,
                                now,
                            );
                        }
                        if !was_pending && tag_resolver.has_pending() {
                            // The first retry comes one interval after the trace started to wait.
                            retry_ticker.reset();
                        }
                        let traces = resolved_traces(&mut released, ready, replaces_container_tags);
                        send_traces(&events_tx, traces, &mut payloads_rx, |payload| dispatch_payload(&context, payload)).await?;
                    }
                    None => break,
                },
            }
        }

        // The input is closed, so no trace waits any longer. Send the held traces with the tags known now.
        tag_resolver.flush_all(&mut released);
        let traces = resolved_traces(&mut released, Vec::new(), replaces_container_tags);
        send_traces(&events_tx, traces, &mut payloads_rx, |payload| {
            dispatch_payload(&context, payload)
        })
        .await?;

        // Drop the events sender, which signals the request builder task to stop.
        drop(events_tx);

        // Continue draining the payloads receiver until it is closed.
        while let Some(payload) = payloads_rx.recv().await {
            dispatch_payload(&context, payload).await;
        }

        // Draining `payloads_rx` to completion already implies the request builder finished: it owns the only sender,
        // so the channel only closes once that child's future has run to completion (or been dropped).
        debug!("Datadog Trace encoder stopped.");

        Ok(())
    }
}

/// Dispatches an HTTP payload to the next component.
async fn dispatch_payload(context: &EncoderContext, payload: PayloadsBuffer) {
    if let Err(e) = context.dispatcher().dispatch(payload).await {
        error!("Failed to dispatch payload: {}", e);
    }
}

/// Sends traces to the request builder task. An empty batch sends nothing.
///
/// The request builder can wait for room in the payloads channel before it reads the next batch. While this function
/// waits for room in the events channel, it passes the payloads that arrive to `dispatch`, so that neither task blocks
/// the other.
async fn send_traces<P, D, Fut>(
    events_tx: &Sender<Vec<Trace>>, traces: Vec<Trace>, payloads_rx: &mut Receiver<P>, mut dispatch: D,
) -> Result<(), GenericError>
where
    D: FnMut(P) -> Fut,
    Fut: Future<Output = ()>,
{
    if traces.is_empty() {
        return Ok(());
    }

    let reserve = events_tx.reserve();
    pin!(reserve);
    let permit = loop {
        select! {
            permit = &mut reserve => break permit.error_context("Failed to send traces to request builder task.")?,
            Some(payload) = payloads_rx.recv() => dispatch(payload).await,
        }
    };
    permit.send(traces);
    Ok(())
}

/// Routes a trace to `ready` if it has no container, or submits it to wait for the tags of its container.
///
/// A trace from a receiver that uses the legacy OTLP container tags goes to `ready` as well, unless the encoder
/// replaces the container tags (`replaces_container_tags`).
///
/// The stats have already read the original root of the trace, and the size estimate of a waiting trace does not
/// count it, so the encoder clears it before the trace can wait.
fn route_trace(
    mut trace: Trace, tag_resolver: &mut dyn ContainerTagsResolver<Trace>, replaces_container_tags: bool,
    ready: &mut Vec<Trace>, released: &mut Vec<Released<Trace>>, now: std::time::Instant,
) {
    trace.original_root = None;
    if trace.payload.container_id.is_empty()
        || (trace.payload.receiver().uses_legacy_otlp_container_tags && !replaces_container_tags)
    {
        ready.push(trace);
        return;
    }
    let container_id = trace.payload.container_id.clone();
    tag_resolver.submit(&container_id, trace, &estimated_size, now, released);
}

/// Appends the released traces to `ready`, with the tags of their containers added.
fn resolved_traces(released: &mut Vec<Released<Trace>>, mut ready: Vec<Trace>, replace: bool) -> Vec<Trace> {
    ready.extend(released.drain(..).map(|Released { mut item, tags }| {
        apply_resolved_container_tags(&mut item, &tags, replace);
        item
    }));
    ready
}

/// Applies the tags that the workload provider knows to a trace.
///
/// The `version` tag among the carried and provider tags fills in an application version that the trace leaves empty.
/// A provider tag wins over a carried one, as it does for stats. The container tags don't change that.
///
/// With `replace`, the provider's tags replace the container tags that the trace carries. Without it, the provider's
/// tags apply only to a trace that carries none. A container that has no tags, which includes a container that the
/// provider doesn't know, leaves the container tags alone.
fn apply_resolved_container_tags(trace: &mut Trace, provider_tags: &SharedTagSet, replace: bool) {
    if provider_tags.is_empty() {
        return;
    }

    let fills_version =
        trace.payload.app_version.is_empty() && !trace.payload.receiver().uses_legacy_otlp_container_tags;
    let mut carried = TagSet::default();
    if fills_version || !replace {
        extract_trace_container_tags(trace.payload.resolved_container_tags(), &trace.attributes, &mut carried);
    }
    // An OTLP trace derives its container tags from its resource. A Datadog trace carries the ones its receiver resolved.
    let carries_tags = if matches!(trace.ingest_info(), TraceIngestInfo::Otlp { .. }) {
        !carried.is_empty()
    } else {
        !trace.payload.receiver().container_tags.is_empty()
    };

    if fills_version {
        carried.merge_shared(provider_tags);
        let version = ContainerVersionData::from_tags(&carried).app_version;
        if !version.is_empty() {
            trace.payload.app_version = MetaString::from(version);
        }
    }

    if !replace && carries_tags {
        return;
    }

    let mut tags: Vec<MetaString> = provider_tags.into_iter().map(|tag| tag.clone().into_inner()).collect();
    tags.sort_unstable();
    tags.dedup();
    trace.payload.container_tags = Some(Arc::new(tags));
}

async fn run_request_builder(
    mut trace_request_builder: RequestBuilder<TraceEndpointEncoder>, telemetry: ComponentTelemetry,
    payload_telemetry: TracePayloadTelemetry, mut events_rx: Receiver<Vec<Trace>>, payloads_tx: Sender<PayloadsBuffer>,
    flush_timeout: std::time::Duration,
) -> Result<(), GenericError> {
    let mut pending_flush = false;
    let mut input_closed = false;
    let pending_flush_timeout = sleep(flush_timeout);
    pin!(pending_flush_timeout);

    loop {
        select! {
            maybe_traces = events_rx.recv(), if !input_closed => {
                let Some(traces) = maybe_traces else {
                    // Input has ended, so flush now rather than at the flush timeout.
                    input_closed = true;
                    pending_flush_timeout.as_mut().reset(tokio::time::Instant::now());
                    continue;
                };

                trace_request_builder.encoder_mut().refresh_remote_sampling();
                let mut traces = VecDeque::from(traces);
                while !traces.is_empty() {
                    match trace_request_builder.encode_group(&mut traces).await {
                        // The current request is full, so flush it before the next attempt to encode these traces.
                        Ok([]) => {
                            let maybe_requests = trace_request_builder.flush().await;
                            if maybe_requests.is_empty() {
                                // The builder holds no trace, so the first trace is too large for an empty request. It
                                // fits under the size limit by itself, but not with the framing of the request, such as
                                // the payload prefix. A retry would fail the same way.
                                error!("Trace did not fit in an empty request; dropping it.");
                                telemetry.events_dropped_encoder().increment(1);
                                traces.pop_front();
                                continue;
                            }

                            send_requests(maybe_requests, &telemetry, &payload_telemetry, &payloads_tx).await?;
                        }
                        Ok(encoded) => {
                            for trace in encoded {
                                payload_telemetry.track_trace(TraceCounts::from_trace(trace));
                            }
                        }
                        Err(e) => {
                            error!(error = %e, "Failed to encode trace.");
                            telemetry.events_dropped_encoder().increment(1);
                        }
                    }
                }

                debug!("Processed event buffer.");

                // If we're not already pending a flush, we'll start the countdown.
                if !pending_flush {
                    pending_flush_timeout.as_mut().reset(tokio::time::Instant::now() + flush_timeout);
                    pending_flush = true;
                }
            },
            _ = &mut pending_flush_timeout, if pending_flush => {
                debug!("Flushing pending request(s).");

                pending_flush = false;

                // Once we've encoded and written all traces, we flush the request builders to generate a request with
                // anything left over. Again, we'll enqueue those requests to be sent immediately.
                let maybe_trace_requests = trace_request_builder.flush().await;
                send_requests(maybe_trace_requests, &telemetry, &payload_telemetry, &payloads_tx).await?;

                debug!("All flushed requests sent to I/O task. Waiting for next event buffer...");
            },

            // Event buffers channel has been closed, and we have no pending flushing, so we're all done.
            else => break,
        }
    }

    Ok(())
}

/// Sends the requests of a flush to the payloads channel.
///
/// The request builder drops a trace that is too large for a request by itself, and gives a size error in place of its
/// request. Each of these traces counts as dropped, and the drops of a flush are logged once.
///
/// # Errors
///
/// Returns an error if a request failed for another reason, or if the payloads channel is closed.
async fn send_requests(
    requests: Vec<FlushResult<TraceEndpointEncoder>>, telemetry: &ComponentTelemetry,
    payload_telemetry: &TracePayloadTelemetry, payloads_tx: &Sender<PayloadsBuffer>,
) -> Result<(), GenericError> {
    let mut dropped_traces = 0;
    let mut size_error = None;
    for maybe_request in requests {
        match maybe_request {
            Ok(FlushedRequest {
                inputs,
                uncompressed_len,
                request,
                ..
            }) => {
                payload_telemetry.track_payload(uncompressed_len, request.body().len());
                let payload_meta = PayloadMetadata::from_event_count(inputs);
                let http_payload = HttpPayload::new(payload_meta, request);
                let payload = Payload::Http(http_payload);

                payloads_tx
                    .send(payload)
                    .await
                    .map_err(|_| generic_error!("Failed to send payload to encoder."))?;
            }
            Err(e) if e.is_recoverable() => {
                telemetry.events_dropped_encoder().increment(1);
                dropped_traces += 1;
                size_error.get_or_insert(e);
            }
            Err(e) => return Err(GenericError::from(e).context("Failed to flush request.")),
        }
    }

    if let Some(error) = size_error {
        error!(dropped_traces, %error, "Traces did not fit in a request by themselves; dropping them.");
    }

    Ok(())
}

#[derive(Debug)]
struct TraceEndpointEncoder {
    scratch: ScratchWriter<Vec<u8>>,
    /// The tracer payload that is being encoded, without its field key and length.
    tracer_payload: Vec<u8>,
    default_hostname: MetaString,
    agent_hostname: String,
    version: String,
    env: String,
    /// Local sampling settings, which a remote configuration can override.
    static_settings: SamplerSettings,
    remote_sampling: TraceSamplingSubscription,
    /// The remote configuration that `effective_settings` was last resolved from.
    applied_sampling: Option<Arc<RemoteSampling>>,
    /// The settings that the payloads report, as of the last call to `refresh_remote_sampling`.
    effective_settings: SamplerSettings,
    string_builder: StringBuilder,
    env_builder: StringBuilder,
    string_table: StringTable,
    error_tracking_standalone: bool,
    extra_headers: Vec<(HeaderName, HeaderValue)>,
    apm_mode: Option<ApmMode>,
    otel_gateway: bool,
    function_tags: Option<MetaString>,
}

impl TraceEndpointEncoder {
    fn new(
        default_hostname: MetaString, version: String, env: String, static_settings: SamplerSettings,
        remote_sampling: TraceSamplingSubscription, error_tracking_standalone: bool, apm_mode: Option<ApmMode>,
        otel_gateway: bool,
    ) -> Self {
        let extra_headers = if error_tracking_standalone {
            vec![(
                HeaderName::from_static("x-datadog-error-tracking-standalone"),
                HeaderValue::from_static("true"),
            )]
        } else {
            Vec::new()
        };
        let mut encoder = Self {
            scratch: ScratchWriter::new(Vec::with_capacity(8192)),
            tracer_payload: Vec::with_capacity(8192),
            agent_hostname: default_hostname.as_ref().to_string(),
            default_hostname,
            version,
            env,
            effective_settings: static_settings,
            static_settings,
            remote_sampling,
            applied_sampling: None,
            string_builder: StringBuilder::new(),
            env_builder: StringBuilder::new(),
            string_table: StringTable::new(),
            error_tracking_standalone,
            extra_headers,
            apm_mode,
            otel_gateway,
            function_tags: None,
        };
        encoder.refresh_remote_sampling();
        encoder
    }

    /// Resolves the settings that the payloads report from the latest remote sampling configuration.
    ///
    /// The trace sampler resolves the latest remote configuration for the agent environment against its local settings,
    /// once per batch of traces. This method does the same, and the request builder task calls it once per batch, so
    /// encoding a trace reads no shared state. The local settings apply until the subscription accepts a concrete
    /// configuration.
    fn refresh_remote_sampling(&mut self) {
        let Some(current) = self.remote_sampling.current() else {
            return;
        };
        if self
            .applied_sampling
            .as_ref()
            .is_some_and(|applied| Arc::ptr_eq(applied, &current))
        {
            return;
        }
        self.effective_settings = match &*current {
            RemoteSampling::Remote { config, .. } => config.resolve(&self.env, &self.static_settings),
            RemoteSampling::Unassigned => self.static_settings,
        };
        self.applied_sampling = Some(current);
    }

    /// Sets the function tags that every tracer payload gets as `_dd.tags.function`.
    fn with_function_tags(mut self, function_tags: Option<MetaString>) -> Self {
        self.function_tags = function_tags;
        self
    }

    /// Encodes a tracer payload with the first of `traces`, and with the traces after it that can share the payload.
    ///
    /// Returns the number of traces in the tracer payload. The payload holds each string once for all of its traces. It
    /// takes no more traces when it reaches [`TRACER_PAYLOAD_SIZE_TARGET`].
    fn encode_tracer_payload(&mut self, traces: &[Trace], output_buffer: &mut Vec<u8>) -> std::io::Result<usize> {
        let first = &traces[0];
        let app_version = payload_app_version(first);

        // The parts of a protobuf message can be written back to back, with the fields in any order. The encoder interns
        // strings as it writes the parts, so it writes the string table last, when the table is complete. Decoders that
        // do a full parse before they resolve refs handle strings after refs correctly.
        self.string_table.clear();
        self.tracer_payload.clear();
        self.encode_tracer_payload_metadata(first, &app_version)?;
        self.encode_chunk(first)?;
        let mut encoded = 1;
        for trace in &traces[1..] {
            if self.tracer_payload.len() + self.string_table.len_bytes >= TRACER_PAYLOAD_SIZE_TARGET
                || !shares_tracer_payload(first, trace)
                || payload_app_version(trace) != app_version
            {
                break;
            }
            self.encode_chunk(trace)?;
            encoded += 1;
        }
        let mut tp = TracerPayloadBuilder::new(&mut self.scratch);
        tp.strings(|sb| sb.add_many_mapped(&self.string_table.indices, |s| &**s))?;
        tp.finish(&mut self.tracer_payload)?;

        let mut ap_builder = AgentPayloadBuilder::new(&mut self.scratch);
        ap_builder
            .host_name(&self.agent_hostname)?
            .env(&self.env)?
            .agent_version(&self.version)?
            .target_tps(self.effective_settings.target_traces_per_second)?
            .error_tps(self.effective_settings.errors_per_second)?
            .rare_sampler_enabled(self.effective_settings.rare_sampler_enabled)?;
        ap_builder.finish(output_buffer)?;
        encode_key(IDX_TRACER_PAYLOADS_FIELD, WireType::LengthDelimited, output_buffer);
        encode_varint(self.tracer_payload.len() as u64, output_buffer);
        output_buffer.extend_from_slice(&self.tracer_payload);

        Ok(encoded)
    }

    /// Writes the values that every trace of a tracer payload shares, as `trace` has them.
    ///
    /// [`shares_tracer_payload`] must compare every value of the trace that this method reads.
    fn encode_tracer_payload_metadata(&mut self, trace: &Trace, app_version: &str) -> std::io::Result<()> {
        let is_otlp = is_otlp(trace);

        // OTLP traces mark the tracer version as OTLP. Native traces keep their tracer version as sent.
        let tracer_version = if is_otlp {
            Cow::Owned(format!("otlp-{}", trace.payload.tracer_version))
        } else {
            Cow::Borrowed(trace.payload.tracer_version.as_ref())
        };

        // The payload environment is normalized like any other tag value before it's interned.
        let payload_env: &str = if is_normalized_tag_value(&trace.payload.env) {
            &trace.payload.env
        } else {
            normalize_tag_value_into_unchecked(&trace.payload.env, &mut self.env_builder);
            self.env_builder.as_str()
        };
        let env_str: Option<&str> = (!payload_env.is_empty()).then_some(payload_env);

        // OTLP traces derive container tags from their resource, and their hostname is the one the translator resolved.
        // Datadog traces carry what the receiver resolved, and an empty tracer hostname stays empty, as the trace-agent
        // writer leaves it: the agent's own hostname is reported once, on the agent payload.
        let otlp_container_tags = is_otlp
            .then(|| {
                let resolved = trace.payload.resolved_container_tags();
                if resolved.is_empty() && trace.payload.receiver().uses_legacy_otlp_container_tags {
                    return None;
                }
                resolve_container_tags_from_attrs(&trace.attributes, resolved)
            })
            .flatten();
        // The tags that the workload provider resolved for the trace's container replace the receiver's, which is the
        // case when the container tags buffer is on, or when the receiver resolved none.
        let datadog_container_tags = (!is_otlp && !trace.payload.resolved_container_tags().is_empty()).then(|| {
            let mut flattened = String::new();
            for tag in trace.payload.resolved_container_tags() {
                append_tags(&mut flattened, tag.as_ref());
            }
            flattened
        });
        let (container_tags, hostname_str): (Option<&str>, Option<&str>) = if is_otlp {
            (
                otlp_container_tags.as_deref(),
                resolve_hostname(
                    get_tracer_hostname(trace).map(|hostname| hostname.as_ref()),
                    true,
                    Some(self.default_hostname.as_ref()),
                ),
            )
        } else {
            (
                datadog_container_tags
                    .as_deref()
                    .or_else(|| non_empty(&trace.payload.receiver().container_tags)),
                non_empty(&trace.payload.hostname),
            )
        };

        let mut tp = TracerPayloadBuilder::new(&mut self.scratch);

        // Tracer payload metadata refs (skip default/empty values).
        if !trace.payload.container_id.is_empty() {
            tp.container_id_ref(self.string_table.intern(&trace.payload.container_id))?;
        }
        if !trace.payload.language_name.is_empty() {
            tp.language_name_ref(self.string_table.intern(&trace.payload.language_name))?;
        }
        if !trace.payload.language_version.is_empty() {
            tp.language_version_ref(self.string_table.intern(&trace.payload.language_version))?;
        }
        if !tracer_version.is_empty() {
            tp.tracer_version_ref(self.string_table.intern(&tracer_version))?;
        }
        if !trace.payload.runtime_id.is_empty() {
            tp.runtime_id_ref(self.string_table.intern(&trace.payload.runtime_id))?;
        }
        if let Some(e) = env_str {
            tp.env_ref(self.string_table.intern(e))?;
        }
        if let Some(h) = hostname_str {
            tp.hostname_ref(self.string_table.intern(h))?;
        }
        if !app_version.is_empty() {
            tp.app_version_ref(self.string_table.intern(app_version))?;
        }

        // The tracer's own payload attributes come first. The receiver-resolved metadata is written last, as the
        // trace-agent sets it: a resolved value replaces a same-named attribute rather than duplicating it, and an
        // unresolved one leaves the tracer's attribute in place.
        let receiver = trace.payload.receiver();
        let function_tags = self.function_tags.as_deref();
        if let Some(function_tags) = function_tags {
            log_replaced_function_tags(&receiver.payload_attributes, function_tags);
        }
        let resolved = [
            (CONTAINER_TAGS_META_KEY, container_tags),
            (TAG_PROCESS_TAGS, non_empty(&receiver.process_tags)),
            (TAG_SDK_OTLP_EXPORT, non_empty(&receiver.sdk_otlp_export)),
            (FUNCTION_TAGS_META_KEY, function_tags),
        ];
        tp.attributes(|attrs| {
            for (k, v) in &receiver.payload_attributes {
                if resolved
                    .iter()
                    .any(|(key, value)| value.is_some() && *key == k.as_ref())
                {
                    continue;
                }
                let k_ref = self.string_table.intern(k);
                attrs.write_entry(k_ref, |av: &mut _| {
                    encode_etp_attribute_value(av, v, &mut self.string_table)
                })?;
            }
            for (key, value) in resolved {
                if let Some(value) = value {
                    let k_ref = self.string_table.intern(key);
                    let v_ref = self.string_table.intern(value);
                    attrs.write_entry(k_ref, |av: &mut _| {
                        av.value(|vo| vo.string_value_ref(v_ref)).map(|_| ())
                    })?;
                }
            }
            Ok(())
        })?;

        tp.finish(&mut self.tracer_payload)
    }

    /// Writes a chunk with all the spans of `trace`.
    fn encode_chunk(&mut self, trace: &Trace) -> std::io::Result<()> {
        let is_otlp = is_otlp(trace);

        // OTLP traces report the receiver sampling rate.
        let otlp_sampling_rate = match trace.ingest_info() {
            TraceIngestInfo::Datadog => None,
            TraceIngestInfo::Otlp { receiver_sampling_rate } => {
                self.string_builder.clear();
                write!(&mut self.string_builder, "{:.2}", receiver_sampling_rate)
                    .expect("should never fail to format sampling rate");
                Some(self.string_builder.as_str())
            }
        };
        let decision_maker = trace.decision_maker.as_deref();
        let priority = trace.priority.unwrap_or(DEFAULT_CHUNK_PRIORITY);
        let dropped_trace = trace.dropped_trace;

        // Build 128-bit big-endian trace ID bytes for the chunk.
        let mut trace_id_bytes = [0u8; 16];
        trace_id_bytes[..8].copy_from_slice(&trace.trace_id_high.to_be_bytes());
        trace_id_bytes[8..].copy_from_slice(&trace.trace_id_low.to_be_bytes());

        let mut tp = TracerPayloadBuilder::new(&mut self.scratch);
        tp.add_chunks(|chunk| {
            chunk.priority(priority)?;

            if !trace.origin.is_empty() {
                chunk.origin_ref(self.string_table.intern(&trace.origin))?;
            }

            // Write 128-bit trace ID.
            chunk.trace_id(trace_id_bytes)?;

            // Sampling mechanism (only write when non-zero).
            if trace.sampling_mechanism != 0 {
                chunk.sampling_mechanism(trace.sampling_mechanism)?;
            }

            // Spans.
            for span in trace.spans() {
                let service_ref = self.string_table.intern(span.service());
                let name_ref = self.string_table.intern(span.name());
                let resource_ref = self.string_table.intern(span.resource());
                let type_ref = self.string_table.intern(span.span_type());
                let env_ref = (!span.env.is_empty()).then(|| self.string_table.intern(&span.env));
                let version_ref = (!span.version.is_empty()).then(|| self.string_table.intern(&span.version));
                let component_ref = (!span.component.is_empty()).then(|| self.string_table.intern(&span.component));

                chunk.add_spans(|s| {
                    s.service_ref(service_ref)?
                        .name_ref(name_ref)?
                        .resource_ref(resource_ref)?
                        .span_id(span.span_id())?
                        .parent_id(span.parent_id())?
                        .start(span.start())?
                        .duration(span.duration())?
                        .error(span.error() != 0)?;

                    // Unified attribute map (replaces separate meta/metrics/meta_struct).
                    s.attributes(|attrs| {
                        for (k, v) in &span.attributes {
                            let k_ref = self.string_table.intern(k);
                            attrs.write_entry(k_ref, |av: &mut _| {
                                encode_etp_attribute_value(av, v, &mut self.string_table)
                            })?;
                        }
                        Ok(())
                    })?;

                    s.type_ref(type_ref)?;

                    if let Some(er) = env_ref {
                        s.env_ref(er)?;
                    }
                    if let Some(vr) = version_ref {
                        s.version_ref(vr)?;
                    }
                    if let Some(cr) = component_ref {
                        s.component_ref(cr)?;
                    }
                    if span.kind != 0 {
                        s.kind(SpanKind::try_from(span.kind as i32).unwrap_or(SpanKind::SPAN_KIND_UNSPECIFIED))?;
                    }

                    // Span links.
                    for link in span.span_links() {
                        let mut link_trace_id_bytes = [0u8; 16];
                        link_trace_id_bytes[..8].copy_from_slice(&link.trace_id_high().to_be_bytes());
                        link_trace_id_bytes[8..].copy_from_slice(&link.trace_id().to_be_bytes());
                        let tracestate_ref = self.string_table.intern(link.tracestate());

                        s.add_links(|sl| {
                            sl.trace_id(link_trace_id_bytes)?.span_id(link.span_id())?;
                            sl.attributes(|lattrs| {
                                for (k, v) in link.attributes() {
                                    let k_ref = self.string_table.intern(k);
                                    lattrs.write_entry(k_ref, |av: &mut _| {
                                        encode_etp_attribute_value(av, v, &mut self.string_table)
                                    })?;
                                }
                                Ok(())
                            })?;
                            sl.tracestate_ref(tracestate_ref)?.flags(link.flags())?;
                            Ok(())
                        })?;
                    }

                    // Span events.
                    for event in span.span_events() {
                        let name_ref = self.string_table.intern(event.name());
                        s.add_events(|se| {
                            se.time(event.time_unix_nano())?.name_ref(name_ref)?;
                            se.attributes(|eattrs| {
                                for (k, v) in event.attributes() {
                                    let k_ref = self.string_table.intern(k);
                                    eattrs.write_entry(k_ref, |av: &mut _| {
                                        encode_etp_attribute_value(av, v, &mut self.string_table)
                                    })?;
                                }
                                Ok(())
                            })?;
                            Ok(())
                        })?;
                    }

                    Ok(())
                })?;
            }

            // Chunk attributes: the tracer's own, then decision maker, ETS tag, OTLP sampling rate. An OTLP
            // trace's attributes describe its resource, not its chunk, so they aren't written here. The
            // encoder's own keys replace a same-named tracer attribute, as in the trace-agent.
            let ets_error = self.error_tracking_standalone
                && trace.spans().iter().any(|span| {
                    span.error() != 0
                        || span
                            .attributes
                            .get("_dd.span_events.has_exception")
                            .and_then(AttributeValue::as_string)
                            .is_some_and(|v| v == "true")
                });
            chunk.attributes(|cattrs| {
                if !is_otlp {
                    for (k, v) in trace.attributes.iter() {
                        let overwritten = (decision_maker.is_some() && k == TAG_DECISION_MAKER)
                            || (ets_error && k == TAG_ETS_STANDALONE_ERROR_KEY);
                        if overwritten {
                            continue;
                        }
                        let k_ref = self.string_table.intern(k);
                        cattrs.write_entry(k_ref, |av: &mut _| {
                            encode_etp_attribute_value(av, v, &mut self.string_table)
                        })?;
                    }
                }
                if let Some(dm) = decision_maker {
                    let k_ref = self.string_table.intern(TAG_DECISION_MAKER);
                    let v_ref = self.string_table.intern(dm);
                    cattrs.write_entry(k_ref, |av: &mut _| {
                        av.value(|vo| vo.string_value_ref(v_ref)).map(|_| ())
                    })?;
                }
                if ets_error {
                    let k_ref = self.string_table.intern(TAG_ETS_STANDALONE_ERROR_KEY);
                    let v_ref = self.string_table.intern(TAG_ETS_STANDALONE_ERROR_VALUE);
                    cattrs.write_entry(k_ref, |av: &mut _| {
                        av.value(|vo| vo.string_value_ref(v_ref)).map(|_| ())
                    })?;
                }
                if let Some(rate) = otlp_sampling_rate {
                    let k_ref = self.string_table.intern(TAG_OTLP_SAMPLING_RATE);
                    let v_ref = self.string_table.intern(rate);
                    cattrs.write_entry(k_ref, |av: &mut _| {
                        av.value(|vo| vo.string_value_ref(v_ref)).map(|_| ())
                    })?;
                }

                Ok(())
            })?;

            if dropped_trace {
                chunk.dropped_trace(true)?;
            }

            Ok(())
        })?;

        tp.finish(&mut self.tracer_payload)
    }
}

impl EndpointEncoder for TraceEndpointEncoder {
    type Input = Trace;
    type EncodeError = std::io::Error;
    fn encoder_name() -> &'static str {
        "traces"
    }

    fn compressed_size_limit(&self) -> usize {
        DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT
    }

    fn uncompressed_size_limit(&self) -> usize {
        DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT
    }

    /// Returns the payload tags of the request, which the core agent writes once on the outer `AgentPayload`.
    ///
    /// The request body is a concatenation of `AgentPayload` messages, which the receiver merges into one message. The
    /// tags go in the first message only, so a request carries each one once, and not once for each trace.
    fn get_payload_prefix(&self) -> Option<&'static [u8]> {
        match (self.apm_mode, self.otel_gateway) {
            (None, false) => None,
            (None, true) => Some(OTEL_GATEWAY_PAYLOAD_PREFIX),
            (Some(ApmMode::Edge), false) => Some(APM_MODE_EDGE_PAYLOAD_PREFIX),
            (Some(ApmMode::Edge), true) => Some(APM_MODE_EDGE_AND_OTEL_GATEWAY_PAYLOAD_PREFIX),
        }
    }

    fn encode(&mut self, trace: &Self::Input, buffer: &mut Vec<u8>) -> Result<(), Self::EncodeError> {
        self.encode_tracer_payload(slice::from_ref(trace), buffer).map(|_| ())
    }

    /// Encodes the leading traces that can share a tracer payload.
    fn encode_group(&mut self, traces: &[Self::Input], buffer: &mut Vec<u8>) -> Result<usize, Self::EncodeError> {
        self.encode_tracer_payload(traces, buffer)
    }

    fn endpoint_uri(&self) -> Uri {
        PathAndQuery::from_static("/api/v0.2/traces").into()
    }

    fn endpoint_method(&self) -> Method {
        Method::POST
    }

    fn content_type(&self) -> HeaderValue {
        CONTENT_TYPE_PROTOBUF.clone()
    }

    fn additional_headers(&self) -> &[(HeaderName, HeaderValue)] {
        &self.extra_headers
    }

    /// Adds the languages of the traces in the request, sorted and joined with `|`, an empty language included.
    ///
    /// The header is present when the value is empty. A language name longer than [`MAX_REPORTED_LANGUAGE_BYTES`], or
    /// with a space or tab at either end, is skipped. A value longer than [`MAX_REPORTED_LANGUAGES_BYTES`] is omitted.
    fn add_input_headers(&self, inputs: &[Self::Input], headers: &mut HeaderMap) {
        let languages = inputs
            .iter()
            .map(|trace| trace.payload.language_name.as_ref())
            .filter(|language| language.len() <= MAX_REPORTED_LANGUAGE_BYTES)
            .filter(|language| *language == language.trim_matches([' ', '\t']))
            .collect::<BTreeSet<_>>();
        let languages = languages.into_iter().collect::<Vec<_>>().join("|");
        if languages.len() > MAX_REPORTED_LANGUAGES_BYTES {
            return;
        }
        if let Ok(value) = HeaderValue::from_str(&languages) {
            headers.insert(REPORTED_LANGUAGES_HEADER.clone(), value);
        }
    }
}

/// Encodes an [`AttributeValue`] into an ETP-format `AnyValue` builder, interning any
/// string values into `st` on the fly.
fn encode_etp_attribute_value<S: ScratchBuffer>(
    builder: &mut datadog_protos::traces::builders::idx::AnyValueBuilder<'_, S>, value: &AttributeValue,
    st: &mut StringTable,
) -> std::io::Result<()> {
    builder
        .value(|vo| match value {
            AttributeValue::String(s) => vo.string_value_ref(st.intern(s)),
            AttributeValue::Bool(b) => vo.bool_value(*b),
            AttributeValue::Int(i) => vo.int_value(*i),
            AttributeValue::Float(f) => vo.double_value(*f),
            AttributeValue::Bytes(b) => vo.bytes_value(b),
            AttributeValue::Array(values) => vo.array_value(|arr| {
                for v in values {
                    arr.add_values(|av| encode_etp_attribute_value(av, v, st))?;
                }
                Ok(())
            }),
            AttributeValue::KeyValueList(kvs) => vo.key_value_list(|kvl| {
                for (k, v) in kvs {
                    kvl.add_key_values(|kv| {
                        kv.key(st.intern(k))?
                            .value(|av| encode_etp_attribute_value(av, v, st))?;
                        Ok(())
                    })?;
                }
                Ok(())
            }),
        })
        .map(|_| ())
}

fn is_otlp(trace: &Trace) -> bool {
    matches!(trace.ingest_info(), TraceIngestInfo::Otlp { .. })
}

/// Returns `true` if one tracer payload can hold the chunks of both traces, apart from their application version.
///
/// The caller compares [`payload_app_version`], so that it can compute the version of the first trace once.
fn shares_tracer_payload(first: &Trace, other: &Trace) -> bool {
    if first.payload != other.payload || is_otlp(first) != is_otlp(other) {
        return false;
    }

    // The container tags of an OTLP trace can come from its resource attributes, and its hostname from its root span.
    // The traces of a resource share its attributes, so a pointer comparison finds them.
    !is_otlp(first)
        || (Arc::ptr_eq(&first.attributes, &other.attributes)
            && get_tracer_hostname(first) == get_tracer_hostname(other))
}

/// Returns the application version that the tracer payload of a trace reports, or an empty string if there is none.
///
/// The container's `version` tag fills in a version that the payload leaves empty. The tags are the trace's container
/// tags. The resolver has already filled in the version that the workload provider knows.
fn payload_app_version(trace: &Trace) -> Cow<'_, str> {
    let payload = &trace.payload;
    if !payload.app_version.is_empty()
        || payload.container_id.is_empty()
        || payload.receiver().uses_legacy_otlp_container_tags
    {
        return Cow::Borrowed(&payload.app_version);
    }

    let mut tags = TagSet::default();
    extract_trace_container_tags(payload.resolved_container_tags(), &trace.attributes, &mut tags);
    Cow::Owned(ContainerVersionData::from_tags(&tags).app_version.to_string())
}

fn non_empty(s: &str) -> Option<&str> {
    (!s.is_empty()).then_some(s)
}

/// Resolves the hostname to report for a trace.
///
/// `tracer_hostname` is the hostname the trace carries. Without one, OTLP traces report none: the translator already
/// applied its source cascade, so an empty hostname means a serverless resource. Other traces fall back to
/// `default_hostname`.
fn resolve_hostname<'a>(
    tracer_hostname: Option<&'a str>, is_otlp: bool, default_hostname: Option<&'a str>,
) -> Option<&'a str> {
    if let Some(hostname) = tracer_hostname {
        return Some(hostname);
    }
    if is_otlp {
        return Some("");
    }
    default_hostname
}

fn resolve_container_tags_from_attrs(
    attributes: &FastHashMap<MetaString, AttributeValue>, resolved_tags: &[MetaString],
) -> Option<MetaString> {
    // The container tags come from the tags the source resolved, or from the trace's own container-tag attributes. A
    // `datadog.container_tags` attribute is an ordinary attribute, so it adds no container tags.
    let mut flattened = String::new();

    if resolved_tags.is_empty() {
        let mut container_tags = TagSet::default();
        extract_trace_container_tags(resolved_tags, attributes, &mut container_tags);
        for tag in container_tags {
            append_tags(&mut flattened, tag.as_str());
        }
    } else {
        // The resolved tags are already deduplicated, so append them instead of copying them into a tag set.
        for tag in resolved_tags {
            append_tags(&mut flattened, tag.as_ref());
        }
    }

    (!flattened.is_empty()).then(|| MetaString::from(flattened))
}

/// Logs the replacement of a `_dd.tags.function` attribute that the tracer sent with another value.
fn log_replaced_function_tags(payload_attributes: &[(MetaString, AttributeValue)], function_tags: &str) {
    let existing = payload_attributes
        .iter()
        .find(|(key, _)| key.as_ref() == FUNCTION_TAGS_META_KEY);
    if let Some((_, existing)) = existing {
        if existing.as_string().map(AsRef::as_ref) != Some(function_tags) {
            debug!(
                ?existing,
                replacement = function_tags,
                "The trace payload already has function tags. Replacing them."
            );
        }
    }
}

fn append_tags(target: &mut String, tags: &str) {
    if tags.is_empty() {
        return;
    }
    if !target.is_empty() {
        target.push(',');
    }
    target.push_str(tags);
}

#[cfg(test)]
mod buffered_container_tags;

#[cfg(test)]
#[path = "tests/oversized_requests.rs"]
mod oversized_requests;

#[cfg(test)]
#[path = "tests/shared_tracer_payloads.rs"]
mod shared_tracer_payloads;

#[cfg(test)]
mod sampling_round_trip;

/// Returns trace encoder settings carrying the configuration defaults.
#[cfg(test)]
fn trace_configuration(agent_env: AgentEnv) -> DatadogTraceConfiguration {
    DatadogTraceConfiguration {
        compressor_kind: "zstd".to_string(),
        zstd_compressor_level: 3,
        flush_timeout: Duration::from_secs(2),
        agent_env,
        target_traces_per_second: 10.0,
        errors_per_second: 10.0,
        rare_sampler_enabled: false,
        remote_sampling: TraceSamplingSubscription::default(),
        error_tracking_standalone: false,
        otel_gateway: false,
        apm_mode: None,
        default_hostname: None,
        workload_provider: None,
        container_tags_buffer: None,
        function_tags: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};

    use datadog_agent_apm::sampling::test_util::TestSamplingPublisher;
    use datadog_protos::traces::{idx, AgentPayload};
    use http_body_util::BodyExt as _;
    use protobuf::Message as _;
    use saluki_core::data_model::event::{
        trace::{ReceiverMetadata, Span as DdSpan, Trace, TraceIngestInfo},
        Event,
    };
    use saluki_core::data_model::tags::Tag;
    use saluki_env::workload::providers::TestWorkloadProvider;
    use saluki_metrics::test::TestRecorder;
    use stringtheory::MetaString;

    use super::*;

    // ---------------------------------------------------------------------------
    // Decode helpers for assertions on the encoded ETP `AgentPayload`.
    //
    // The encoder emits the wire format via `piecemeal` builders; here we decode it back
    // with the independently code-generated `rust-protobuf` types (`idx::TracerPayload`
    // and friends). A full-message parse resolves protobuf field ordering for us, so the
    // fact that the encoder writes string refs before the string table is a non-issue.
    //
    // The only ETP-specific work left is resolving `u32` string-table refs and unwrapping
    // the `AnyValue` oneof, which the two helpers below handle.
    // ---------------------------------------------------------------------------

    /// Resolves a string-table ref against a tracer payload's string table.
    fn resolve_ref(strings: &[String], string_ref: u32) -> &str {
        strings.get(string_ref as usize).map(String::as_str).unwrap_or_default()
    }

    /// Resolves the string-valued entries of an ETP attribute map into a readable
    /// `key -> value` map, keeping only entries whose `AnyValue` is a string ref and
    /// whose key resolves to a non-empty string. Keys and values are resolved through
    /// the payload string table.
    fn string_attrs(attrs: &HashMap<u32, idx::AnyValue>, strings: &[String]) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for (k_ref, value) in attrs {
            if let Some(idx::any_value::Value::StringValueRef(v_ref)) = &value.value {
                let key = resolve_ref(strings, *k_ref);
                if !key.is_empty() {
                    out.insert(key.to_string(), resolve_ref(strings, *v_ref).to_string());
                }
            }
        }
        out
    }

    /// Collects the resolved string-valued attributes of every chunk across all ETP
    /// tracer payloads in an encoded `AgentPayload`, one map per chunk.
    fn decode_etp_chunk_attributes(buf: &[u8]) -> Vec<HashMap<String, String>> {
        let payload = AgentPayload::parse_from_bytes(buf).expect("AgentPayload should decode");
        payload
            .idxTracerPayloads
            .iter()
            .flat_map(|tp| {
                let strings = tp.strings();
                tp.chunks()
                    .iter()
                    .map(move |chunk| string_attrs(chunk.attributes(), strings))
            })
            .collect()
    }

    /// Collects the resolved string-valued attributes of every span across all ETP tracer payloads in an encoded
    /// `AgentPayload`, one map per span.
    fn decode_etp_span_attributes(buf: &[u8]) -> Vec<HashMap<String, String>> {
        let payload = AgentPayload::parse_from_bytes(buf).expect("AgentPayload should decode");
        payload
            .idxTracerPayloads
            .iter()
            .flat_map(|tp| {
                let strings = tp.strings();
                tp.chunks()
                    .iter()
                    .flat_map(|chunk| chunk.spans())
                    .map(move |span| string_attrs(span.attributes(), strings))
            })
            .collect()
    }

    /// Resolves the `tracerVersionRef` of every ETP tracer payload in an encoded `AgentPayload`.
    fn decode_etp_tracer_versions(buf: &[u8]) -> Vec<String> {
        let payload = AgentPayload::parse_from_bytes(buf).expect("AgentPayload should decode");
        payload
            .idxTracerPayloads
            .iter()
            .map(|tp| resolve_ref(tp.strings(), tp.tracerVersionRef()).to_string())
            .collect()
    }

    /// Resolves the `hostnameRef` of every ETP tracer payload in an encoded `AgentPayload`.
    fn decode_etp_hostnames(buf: &[u8]) -> Vec<String> {
        let payload = AgentPayload::parse_from_bytes(buf).expect("AgentPayload should decode");
        payload
            .idxTracerPayloads
            .iter()
            .map(|tp| resolve_ref(tp.strings(), tp.hostnameRef()).to_string())
            .collect()
    }

    fn encoded_hostname(trace: &Trace) -> String {
        let mut encoder = make_encoder(false);
        let mut buf = Vec::new();
        encoder.encode(trace, &mut buf).expect("encode should succeed");
        decode_etp_hostnames(&buf).remove(0)
    }

    // The APM sampler defaults: 10 target and error traces per second.
    const DEFAULT_TARGET_TPS: f64 = 10.0;
    const DEFAULT_ERRORS_PER_SECOND: f64 = 10.0;

    fn make_encoder(ets_enabled: bool) -> TraceEndpointEncoder {
        TraceEndpointEncoder::new(
            MetaString::from("test-host"),
            "0.0.0".to_string(),
            "none".to_string(),
            SamplerSettings {
                target_traces_per_second: DEFAULT_TARGET_TPS,
                errors_per_second: DEFAULT_ERRORS_PER_SECOND,
                rare_sampler_enabled: false,
            },
            TraceSamplingSubscription::default(),
            ets_enabled,
            None,
            false,
        )
    }

    #[tokio::test]
    async fn input_close_flushes_without_waiting_for_the_flush_timeout() {
        let config = DatadogTraceConfiguration {
            flush_timeout: Duration::from_secs(60),
            ..trace_configuration(AgentEnv::resolve(None, None, &[], &[]))
        };
        let (control, mut output) = saluki_core::components::test_util::TestComponentDriver::encoder(config)
            .await
            .expect("trace encoder should build");
        control
            .send_events([Event::Trace(make_trace(TraceIngestInfo::Datadog))])
            .await;

        let (result, payloads) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(control.shutdown(), output.collect())
        })
        .await
        .expect("encoder should flush as soon as its input ends");
        result.expect("encoder should stop cleanly");
        assert_eq!(payloads.len(), 1);
    }

    fn make_trace(ingest_info: TraceIngestInfo) -> Trace {
        let span = DdSpan::new(
            MetaString::from("svc"),
            MetaString::from("op"),
            MetaString::from("res"),
            MetaString::from("web"),
            1,    // span_id
            0,    // parent_id
            0,    // start
            1000, // duration
            0,    // error
        );
        let mut trace = Trace::new(vec![span], ingest_info);
        trace.priority = Some(1);
        trace
    }

    fn make_error_trace() -> Trace {
        let span = DdSpan::new(
            MetaString::from("svc"),
            MetaString::from("op"),
            MetaString::from("res"),
            MetaString::from("web"),
            1,    // span_id
            0,    // parent_id
            0,    // start
            1000, // duration
            1,    // error
        );
        let mut trace = Trace::new(vec![span], TraceIngestInfo::Datadog);
        trace.priority = Some(1);
        trace
    }

    /// Reads the spans of the first tracer payload and chunk of an encoded `AgentPayload`, with its string table.
    fn decode_etp_first_span(buf: &[u8]) -> (idx::Span, Vec<String>) {
        let payload = AgentPayload::parse_from_bytes(buf).expect("AgentPayload should decode");
        let tracer_payload = &payload.idxTracerPayloads[0];
        let span = tracer_payload.chunks()[0].spans()[0].clone();
        (span, tracer_payload.strings().to_vec())
    }

    #[test]
    fn otlp_links_and_events_are_encoded_as_span_links_and_span_events() {
        use std::num::NonZeroUsize;

        use otlp_protos::opentelemetry::proto::common::v1::{any_value::Value, AnyValue, ArrayValue, KeyValue};
        use otlp_protos::opentelemetry::proto::trace::v1::span::{Event, Link};
        use stringtheory::interning::GenericMapInterner;

        use crate::common::otlp::traces::transform::{otlp_events_to_span_events, otlp_links_to_span_links};

        let kv = |key: &str, value: Value| KeyValue {
            key: key.to_string(),
            value: Some(AnyValue { value: Some(value) }),
        };
        let link = Link {
            trace_id: (1..=16).collect(),
            span_id: vec![0, 0, 0, 0, 0, 0, 0, 9],
            trace_state: "vendor=value".to_string(),
            // The low 8 bits are the W3C trace flags; bit 8 is OTLP's `is_remote`, which Datadog doesn't carry.
            flags: 0x101,
            attributes: vec![
                kv("k", Value::StringValue("v".to_string())),
                kv("n", Value::IntValue(42)),
                kv(
                    "list",
                    Value::ArrayValue(ArrayValue {
                        values: vec![AnyValue {
                            value: Some(Value::BoolValue(true)),
                        }],
                    }),
                ),
            ],
            ..Default::default()
        };
        let event = Event {
            time_unix_nano: 1_700_000_000_123,
            name: "exception".to_string(),
            attributes: vec![
                kv("message", Value::StringValue("boom".to_string())),
                kv("count", Value::IntValue(3)),
                kv("ratio", Value::DoubleValue(0.5)),
                kv("fatal", Value::BoolValue(false)),
                kv(
                    "codes",
                    Value::ArrayValue(ArrayValue {
                        values: vec![
                            AnyValue {
                                value: Some(Value::IntValue(1)),
                            },
                            AnyValue {
                                value: Some(Value::IntValue(2)),
                            },
                        ],
                    }),
                ),
            ],
            ..Default::default()
        };

        let interner = GenericMapInterner::new(NonZeroUsize::new(64 * 1024).unwrap());
        let span = make_trace(TraceIngestInfo::Datadog).spans()[0]
            .clone()
            .with_span_links(otlp_links_to_span_links(&[link], &interner))
            .with_span_events(otlp_events_to_span_events(&[event], &interner));
        let mut trace = Trace::new(vec![span], TraceIngestInfo::Datadog);
        trace.priority = Some(1);

        let mut buf = Vec::new();
        make_encoder(false)
            .encode(&trace, &mut buf)
            .expect("encode should succeed");
        let (span, strings) = decode_etp_first_span(&buf);

        // Resolves a string-table ref, or a string-valued attribute value.
        let text = |string_ref: u32| resolve_ref(&strings, string_ref).to_string();
        let attribute = |attributes: &HashMap<u32, idx::AnyValue>, key: &str| {
            attributes
                .iter()
                .find(|(k_ref, _)| resolve_ref(&strings, **k_ref) == key)
                .map(|(_, value)| value.value.clone().expect("attribute has a value"))
        };

        assert_eq!(span.links().len(), 1);
        let link = &span.links()[0];
        let trace_id: Vec<u8> = (1..=16).collect();
        assert_eq!(
            link.traceID(),
            trace_id.as_slice(),
            "128-bit trace ID, high bytes first"
        );
        assert_eq!(link.spanID(), 9);
        assert_eq!(text(link.tracestateRef()), "vendor=value");
        assert_eq!(
            link.flags(),
            0x8000_0001,
            "trace flags kept, is_remote dropped, bit 31 marks them present"
        );
        assert!(matches!(
            attribute(link.attributes(), "k"),
            Some(idx::any_value::Value::StringValueRef(v_ref)) if text(v_ref) == "v"
        ));
        // Link attributes are strings in the Datadog model, so the int is stringified and the array is flattened.
        assert!(matches!(
            attribute(link.attributes(), "n"),
            Some(idx::any_value::Value::StringValueRef(v_ref)) if text(v_ref) == "42"
        ));
        assert!(matches!(
            attribute(link.attributes(), "list.0"),
            Some(idx::any_value::Value::StringValueRef(v_ref)) if text(v_ref) == "true"
        ));

        assert_eq!(span.events().len(), 1);
        let event = &span.events()[0];
        assert_eq!(event.time(), 1_700_000_000_123);
        assert_eq!(text(event.nameRef()), "exception");
        assert!(matches!(
            attribute(event.attributes(), "message"),
            Some(idx::any_value::Value::StringValueRef(v_ref)) if text(v_ref) == "boom"
        ));
        assert!(matches!(
            attribute(event.attributes(), "count"),
            Some(idx::any_value::Value::IntValue(3))
        ));
        assert!(
            matches!(attribute(event.attributes(), "ratio"), Some(idx::any_value::Value::DoubleValue(r)) if r == 0.5)
        );
        assert!(matches!(
            attribute(event.attributes(), "fatal"),
            Some(idx::any_value::Value::BoolValue(false))
        ));
        match attribute(event.attributes(), "codes") {
            Some(idx::any_value::Value::ArrayValue(array)) => {
                let ints: Vec<_> = array
                    .values()
                    .iter()
                    .map(|v| match v.value {
                        Some(idx::any_value::Value::IntValue(i)) => i,
                        ref other => panic!("array values keep their type, got {other:?}"),
                    })
                    .collect();
                assert_eq!(ints, [1, 2]);
            }
            other => panic!("typed arrays stay arrays on the wire, got {other:?}"),
        }
    }

    /// The size of the `_dd.otel.gateway` payload tag on the wire: the field key, the entry length and the entry.
    const OTEL_GATEWAY_TAG_LEN: usize = 26;

    /// The size of the `_dd.apm_mode` payload tag on the wire.
    const APM_MODE_TAG_LEN: usize = 22;

    /// Encodes `trace_count` identical traces into requests, and returns the body of each request.
    ///
    /// The request builder holds at most `max_traces_per_request` traces in a request, and does not compress.
    async fn encode_requests(
        otel_gateway: bool, trace_count: usize, max_traces_per_request: usize,
    ) -> Vec<bytes::Bytes> {
        let config = DatadogTraceConfiguration {
            otel_gateway,
            ..trace_configuration(AgentEnv::resolve(None, None, &[], &[]))
        };
        let mut request_builder = RequestBuilder::new(
            config.endpoint_encoder(),
            CompressionScheme::noop(),
            RB_BUFFER_CHUNK_SIZE,
        )
        .await
        .expect("request builder should be created");
        request_builder.with_max_inputs_per_payload(max_traces_per_request);

        let mut bodies = Vec::new();
        for _ in 0..trace_count {
            let mut trace = make_trace(TraceIngestInfo::Datadog);
            while let Some(rejected) = request_builder.encode(trace).await.expect("encode should succeed") {
                for request in request_builder.flush().await {
                    let FlushedRequest { request, .. } = request.expect("flush should succeed");
                    bodies.push(request.into_body().collect().await.unwrap().to_bytes());
                }
                trace = rejected;
            }
        }
        for request in request_builder.flush().await {
            let FlushedRequest { request, .. } = request.expect("flush should succeed");
            bodies.push(request.into_body().collect().await.unwrap().to_bytes());
        }
        bodies
    }

    /// Counts the occurrences of `needle` in `haystack`.
    fn count_occurrences(haystack: &[u8], needle: &[u8]) -> usize {
        haystack
            .windows(needle.len())
            .filter(|window| *window == needle)
            .count()
    }

    #[test]
    fn payload_prefix_decodes_as_the_payload_tags() {
        let apm_mode = ("_dd.apm_mode".to_string(), "edge".to_string());
        let otel_gateway = ("_dd.otel.gateway".to_string(), "true".to_string());
        let cases = [
            (None, false, HashMap::new()),
            (None, true, HashMap::from([otel_gateway.clone()])),
            (Some(ApmMode::Edge), false, HashMap::from([apm_mode.clone()])),
            (Some(ApmMode::Edge), true, HashMap::from([apm_mode, otel_gateway])),
        ];
        for (apm_mode, otel_gateway, expected_tags) in cases {
            let config = DatadogTraceConfiguration {
                apm_mode,
                otel_gateway,
                ..trace_configuration(AgentEnv::resolve(None, None, &[], &[]))
            };
            let prefix = config.endpoint_encoder().get_payload_prefix().unwrap_or_default();

            let payload = AgentPayload::parse_from_bytes(prefix).expect("AgentPayload should decode");
            assert_eq!(
                payload.tags, expected_tags,
                "for {apm_mode:?} and gateway {otel_gateway}"
            );
            // A map decodes the same with a duplicate entry, so the length shows that each tag is written once.
            let expected_len =
                (apm_mode.is_some() as usize) * APM_MODE_TAG_LEN + (otel_gateway as usize) * OTEL_GATEWAY_TAG_LEN;
            assert_eq!(
                prefix.len(),
                expected_len,
                "for {apm_mode:?} and gateway {otel_gateway}"
            );
        }
    }

    #[tokio::test]
    async fn otel_gateway_payload_tag_is_written_once_per_request() {
        let mut enabled = encode_requests(true, 2, usize::MAX).await;
        let mut disabled = encode_requests(false, 2, usize::MAX).await;
        assert_eq!(enabled.len(), 1);
        assert_eq!(disabled.len(), 1);
        let (enabled_body, disabled_body) = (enabled.remove(0), disabled.remove(0));

        let enabled_payload = AgentPayload::parse_from_bytes(&enabled_body).expect("AgentPayload should decode");
        let disabled_payload = AgentPayload::parse_from_bytes(&disabled_body).expect("AgentPayload should decode");
        assert_eq!(enabled_payload.idxTracerPayloads.len(), 2);
        assert_eq!(disabled_payload.idxTracerPayloads.len(), 2);
        assert_eq!(
            enabled_payload.tags,
            HashMap::from([("_dd.otel.gateway".to_string(), "true".to_string())])
        );
        assert!(disabled_payload.tags.is_empty());

        // The map decodes the same with a duplicate entry, so the length shows that the tag is written once.
        assert_eq!(enabled_body.len() - disabled_body.len(), OTEL_GATEWAY_TAG_LEN);
        assert_eq!(count_occurrences(&enabled_body, b"_dd.otel.gateway"), 1);
        assert_eq!(count_occurrences(&disabled_body, b"_dd.otel.gateway"), 0);
    }

    #[tokio::test]
    async fn otel_gateway_payload_tag_is_written_once_in_each_request_after_a_flush() {
        // Three traces with a limit of two traces for each request make two requests.
        let bodies = encode_requests(true, 3, 2).await;
        assert_eq!(bodies.len(), 2);

        let tracer_payload_counts = bodies
            .iter()
            .map(|body| {
                let payload = AgentPayload::parse_from_bytes(body).expect("AgentPayload should decode");
                assert_eq!(
                    payload.tags,
                    HashMap::from([("_dd.otel.gateway".to_string(), "true".to_string())])
                );
                payload.idxTracerPayloads.len()
            })
            .collect::<Vec<_>>();
        assert_eq!(tracer_payload_counts, vec![2, 1]);
        for body in &bodies {
            assert_eq!(count_occurrences(body, b"_dd.otel.gateway"), 1);
            assert!(body.starts_with(OTEL_GATEWAY_PAYLOAD_PREFIX));
        }
    }

    #[test]
    fn ets_header_present_when_enabled() {
        let encoder = make_encoder(true);
        let headers = encoder.additional_headers();
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].0.as_str(), "x-datadog-error-tracking-standalone");
        assert_eq!(headers[0].1, "true");
    }

    #[test]
    fn reported_languages_header_lists_the_sorted_languages_of_the_request() {
        let long_language = "x".repeat(MAX_REPORTED_LANGUAGE_BYTES + 1);
        let max_language = "y".repeat(MAX_REPORTED_LANGUAGE_BYTES);
        let many_languages = (0..MAX_REPORTED_LANGUAGES_BYTES / 4)
            .map(|i| format!("l{i:03}"))
            .collect::<Vec<_>>();
        let many_languages = many_languages.iter().map(String::as_str).collect::<Vec<_>>();
        let cases: [(&[&str], Option<&str>); 11] = [
            (&[], Some("")),
            (&["python"], Some("python")),
            (&["python", "go", "python"], Some("go|python")),
            (&["python", "", "go"], Some("|go|python")),
            (&["python", &long_language, "go"], Some("go|python")),
            (&[&long_language], Some("")),
            (&["python", " go", "ruby"], Some("python|ruby")),
            (&["go", "python", "ruby\t"], Some("go|python")),
            (&["python", "objective c"], Some("objective c|python")),
            (&[&max_language], Some(&max_language)),
            (&many_languages, None),
        ];
        let encoder = make_encoder(false);
        for (languages, expected) in cases {
            let traces = languages
                .iter()
                .map(|language| {
                    let mut trace = make_trace(TraceIngestInfo::Datadog);
                    trace.payload.language_name = MetaString::from(*language);
                    trace
                })
                .collect::<Vec<_>>();
            let mut headers = HeaderMap::new();
            encoder.add_input_headers(&traces, &mut headers);
            assert_eq!(
                headers
                    .get("x-datadog-reported-languages")
                    .map(|value| value.to_str().unwrap()),
                expected,
                "for {languages:?}"
            );
        }
    }

    #[test]
    fn ets_header_absent_when_disabled() {
        let encoder = make_encoder(false);
        assert!(encoder.additional_headers().is_empty());
    }

    #[test]
    fn ets_chunk_tag_present_for_error_trace() {
        let mut encoder = make_encoder(true);
        let trace = make_error_trace();
        let mut buf = Vec::new();
        encoder.encode(&trace, &mut buf).expect("encode should succeed");
        let chunk_attrs = decode_etp_chunk_attributes(&buf);
        let tag_value = chunk_attrs
            .iter()
            .find_map(|attrs| attrs.get("_dd.error_tracking_standalone.error").map(|v| v.as_str()));
        assert_eq!(
            tag_value,
            Some("true"),
            "ETS chunk tag should be present for error traces when ETS is enabled"
        );
    }

    #[test]
    fn ets_chunk_tag_absent_for_non_error_trace() {
        let mut encoder = make_encoder(true);
        let trace = make_trace(TraceIngestInfo::Datadog); // no error
        let mut buf = Vec::new();
        encoder.encode(&trace, &mut buf).expect("encode should succeed");
        let chunk_attrs = decode_etp_chunk_attributes(&buf);
        let has_tag = chunk_attrs
            .iter()
            .any(|attrs| attrs.contains_key("_dd.error_tracking_standalone.error"));
        assert!(!has_tag, "ETS chunk tag should be absent for non-error traces");
    }

    #[test]
    fn ets_chunk_tag_absent_when_disabled() {
        let mut encoder = make_encoder(false);
        let trace = make_trace(TraceIngestInfo::Datadog);
        let mut buf = Vec::new();
        encoder.encode(&trace, &mut buf).expect("encode should succeed");
        let chunk_attrs = decode_etp_chunk_attributes(&buf);
        let has_tag = chunk_attrs
            .iter()
            .any(|attrs| attrs.contains_key("_dd.error_tracking_standalone.error"));
        assert!(!has_tag, "ETS chunk tag should be absent when ETS is disabled");
    }

    /// Resolves the hostname and string-valued payload attributes of the single ETP tracer payload in `buf`.
    fn decode_etp_payload_metadata(buf: &[u8]) -> (String, HashMap<String, String>) {
        let payload = AgentPayload::parse_from_bytes(buf).expect("AgentPayload should decode");
        let [tp] = payload.idxTracerPayloads.as_slice() else {
            panic!("expected one tracer payload");
        };
        let strings = tp.strings();
        (
            resolve_ref(strings, tp.hostnameRef()).to_string(),
            string_attrs(tp.attributes(), strings),
        )
    }

    #[test]
    fn datadog_trace_with_empty_hostname_does_not_fall_back_to_agent_hostname() {
        let mut encoder = make_encoder(false);
        let mut buf = Vec::new();
        encoder
            .encode(&make_trace(TraceIngestInfo::Datadog), &mut buf)
            .expect("encode should succeed");
        let (hostname, _) = decode_etp_payload_metadata(&buf);
        assert_eq!(hostname, "");

        let mut trace = make_trace(TraceIngestInfo::Datadog);
        trace.payload.hostname = MetaString::from("tracer-host");
        buf.clear();
        encoder.encode(&trace, &mut buf).expect("encode should succeed");
        let (hostname, _) = decode_etp_payload_metadata(&buf);
        assert_eq!(hostname, "tracer-host");
    }

    #[test]
    fn datadog_trace_payload_metadata_becomes_payload_attributes() {
        let mut encoder = make_encoder(false);
        let mut buf = Vec::new();
        encoder
            .encode(&make_trace(TraceIngestInfo::Datadog), &mut buf)
            .expect("encode should succeed");
        let (_, attrs) = decode_etp_payload_metadata(&buf);
        assert!(attrs.is_empty(), "empty metadata is not emitted: {attrs:?}");

        let mut trace = make_trace(TraceIngestInfo::Datadog);
        trace.payload.receiver = Some(Arc::new(ReceiverMetadata {
            container_tags: MetaString::from("image_tag:1.0,kube_namespace:prod"),
            process_tags: MetaString::from("entrypoint.name:app"),
            sdk_otlp_export: MetaString::from("false"),
            ..ReceiverMetadata::new()
        }));
        // OTLP-style resource attributes don't describe Datadog traces, so they never become container tags.
        Arc::make_mut(&mut trace.attributes).insert(
            MetaString::from("container.id"),
            AttributeValue::String(MetaString::from("abc123")),
        );
        buf.clear();
        encoder.encode(&trace, &mut buf).expect("encode should succeed");
        let (_, attrs) = decode_etp_payload_metadata(&buf);
        assert_eq!(
            attrs,
            HashMap::from([
                (
                    "_dd.tags.container".to_string(),
                    "image_tag:1.0,kube_namespace:prod".to_string()
                ),
                ("_dd.tags.process".to_string(), "entrypoint.name:app".to_string()),
                ("_dd.sdk.otlp_export".to_string(), "false".to_string()),
            ])
        );
    }

    #[test]
    fn datadog_trace_attributes_are_written_back_with_resolved_values_last() {
        let string = |s: &str| AttributeValue::String(MetaString::from(s));
        let mut trace = make_trace(TraceIngestInfo::Datadog);
        trace.payload.receiver = Some(Arc::new(ReceiverMetadata {
            container_tags: MetaString::from("kube_namespace:prod"),
            payload_attributes: vec![
                (MetaString::from("_dd.apm_mode"), string("edge")),
                (MetaString::from("_dd.tags.container"), string("from:tracer")),
                // Unresolved by the receiver, so the tracer's value stays.
                (MetaString::from("_dd.tags.process"), string("entrypoint.name:app")),
            ],
            ..ReceiverMetadata::new()
        }));
        trace.attributes = Arc::new(FastHashMap::from_iter([
            (MetaString::from("_dd.p.dm"), string("-0")),
            (MetaString::from("chunk.key"), string("chunk-value")),
        ]));
        trace.decision_maker = Some(MetaString::from("-4"));

        let mut encoder = make_encoder(false);
        let mut buf = Vec::new();
        encoder.encode(&trace, &mut buf).expect("encode should succeed");

        let (_, payload_attrs) = decode_etp_payload_metadata(&buf);
        assert_eq!(
            payload_attrs,
            HashMap::from([
                ("_dd.apm_mode".to_string(), "edge".to_string()),
                ("_dd.tags.container".to_string(), "kube_namespace:prod".to_string()),
                ("_dd.tags.process".to_string(), "entrypoint.name:app".to_string()),
            ])
        );
        let chunk_attrs = decode_etp_chunk_attributes(&buf);
        assert_eq!(
            chunk_attrs[0],
            HashMap::from([
                ("_dd.p.dm".to_string(), "-4".to_string()),
                ("chunk.key".to_string(), "chunk-value".to_string()),
            ])
        );

        // A replaced value is skipped rather than written as a duplicate entry, so it never reaches the string table.
        let payload = AgentPayload::parse_from_bytes(&buf).expect("AgentPayload should decode");
        let strings = payload.idxTracerPayloads[0].strings();
        for replaced in ["-0", "from:tracer"] {
            assert!(
                !strings.iter().any(|s| s == replaced),
                "{replaced} should not be written"
            );
        }

        // An OTLP trace's attributes describe its resource, so they never become chunk attributes.
        let mut otlp = make_trace(TraceIngestInfo::Otlp {
            receiver_sampling_rate: 1.0,
        });
        otlp.attributes = Arc::new(FastHashMap::from_iter([(MetaString::from("chunk.key"), string("x"))]));
        buf.clear();
        encoder.encode(&otlp, &mut buf).expect("encode should succeed");
        assert!(!decode_etp_chunk_attributes(&buf)[0].contains_key("chunk.key"));
    }

    const FUNCTION_TAGS: &str = "env:prod,team:apm";

    fn make_function_tags_encoder() -> TraceEndpointEncoder {
        make_encoder(false).with_function_tags(Some(MetaString::from(FUNCTION_TAGS)))
    }

    /// Returns a Datadog trace whose tracer sent `_dd.tags.function` with the given value.
    fn trace_with_tracer_function_tags(value: &str) -> Trace {
        let mut trace = make_trace(TraceIngestInfo::Datadog);
        trace.payload.receiver = Some(Arc::new(ReceiverMetadata {
            payload_attributes: vec![(
                MetaString::from("_dd.tags.function"),
                AttributeValue::String(MetaString::from(value)),
            )],
            ..ReceiverMetadata::new()
        }));
        trace
    }

    #[test]
    fn function_tags_are_written_to_every_payload_when_configured() {
        let mut encoder = make_function_tags_encoder();
        for trace in [
            make_trace(TraceIngestInfo::Datadog),
            make_trace(TraceIngestInfo::Otlp {
                receiver_sampling_rate: 1.0,
            }),
        ] {
            let mut buf = Vec::new();
            encoder.encode(&trace, &mut buf).expect("encode should succeed");
            let (_, attrs) = decode_etp_payload_metadata(&buf);
            assert_eq!(
                attrs,
                HashMap::from([("_dd.tags.function".to_string(), FUNCTION_TAGS.to_string())])
            );
        }
    }

    #[test]
    fn function_tags_are_absent_without_configuration() {
        // Without function tags, a payload carries none, and a value that the tracer sent stays as it is.
        let mut encoder = make_encoder(false);
        let mut buf = Vec::new();
        encoder
            .encode(&make_trace(TraceIngestInfo::Datadog), &mut buf)
            .expect("encode should succeed");
        let (_, attrs) = decode_etp_payload_metadata(&buf);
        assert!(!attrs.contains_key("_dd.tags.function"), "{attrs:?}");

        buf.clear();
        encoder
            .encode(&trace_with_tracer_function_tags("from:tracer"), &mut buf)
            .expect("encode should succeed");
        let (_, attrs) = decode_etp_payload_metadata(&buf);
        assert_eq!(
            attrs,
            HashMap::from([("_dd.tags.function".to_string(), "from:tracer".to_string())])
        );
    }

    /// Runs `encode` with debug logs captured, and returns the number of times that the encoder logged a replacement.
    fn count_function_tags_replacements(encode: impl FnOnce()) -> usize {
        let logs = tempfile::NamedTempFile::new().expect("log file should be created");
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.reopen().expect("log file should reopen"))
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .without_time()
            .finish();
        let _subscriber_guard = tracing::subscriber::set_default(subscriber);

        encode();

        std::fs::read_to_string(logs.path())
            .expect("logs should be readable")
            .matches("The trace payload already has function tags. Replacing them.")
            .count()
    }

    #[test]
    fn function_tags_replace_a_different_value_from_the_tracer_and_log_it() {
        let mut encoder = make_function_tags_encoder();
        let trace = trace_with_tracer_function_tags("from:tracer");
        let mut buf = Vec::new();

        let replacements = count_function_tags_replacements(|| {
            encoder.encode(&trace, &mut buf).expect("encode should succeed");
        });

        assert_eq!(replacements, 1);
        let (_, attrs) = decode_etp_payload_metadata(&buf);
        assert_eq!(
            attrs,
            HashMap::from([("_dd.tags.function".to_string(), FUNCTION_TAGS.to_string())])
        );
        // The tracer's value is replaced rather than written next to ours.
        let payload = AgentPayload::parse_from_bytes(&buf).expect("AgentPayload should decode");
        assert!(!payload.idxTracerPayloads[0]
            .strings()
            .iter()
            .any(|s| s == "from:tracer"));
    }

    #[test]
    fn function_tags_do_not_log_when_the_tracer_sent_the_same_value_or_none() {
        let mut encoder = make_function_tags_encoder();
        let same_value = trace_with_tracer_function_tags(FUNCTION_TAGS);
        let no_value = make_trace(TraceIngestInfo::Datadog);
        let mut buf = Vec::new();

        let replacements = count_function_tags_replacements(|| {
            encoder.encode(&same_value, &mut buf).expect("encode should succeed");
            buf.clear();
            encoder.encode(&no_value, &mut buf).expect("encode should succeed");
        });

        assert_eq!(replacements, 0);
    }

    #[test]
    fn resolve_hostname_prefers_the_trace_hostname_then_the_ingest_default() {
        // A hostname carried by the trace always wins.
        assert_eq!(
            Some("tracer-host"),
            resolve_hostname(Some("tracer-host"), true, Some("default"))
        );
        // Without one, OTLP traces report an empty hostname.
        assert_eq!(Some(""), resolve_hostname(None, true, Some("default")));
        // Other traces fall back to the default hostname, which may itself be absent.
        assert_eq!(Some("default"), resolve_hostname(None, false, Some("default")));
        assert_eq!(None, resolve_hostname(None, false, None));
    }

    #[test]
    fn encoded_otlp_hostname_comes_from_the_payload_then_the_root_span() {
        let with_root_hostname = |payload_hostname: &str| {
            let mut attributes = FastHashMap::default();
            attributes.insert(
                MetaString::from("_dd.hostname"),
                AttributeValue::String(MetaString::from("root-host")),
            );
            let span = DdSpan::new("svc", "op", "res", "web", 1, 0, 0, 1000, 0).with_attributes(attributes);
            let mut trace = Trace::new(
                vec![span],
                TraceIngestInfo::Otlp {
                    receiver_sampling_rate: 1.0,
                },
            );
            trace.priority = Some(1);
            trace.payload.hostname = MetaString::from(payload_hostname);
            trace
        };

        // The payload hostname beats the root span.
        let trace = with_root_hostname("payload-host");
        assert_eq!(encoded_hostname(&trace), "payload-host");

        // The root span applies only when the payload hostname is empty.
        let trace = with_root_hostname("");
        assert_eq!(encoded_hostname(&trace), "root-host");
    }

    #[test]
    fn encoded_hostname_is_empty_for_otlp_traces_without_one() {
        // The translator leaves the hostname empty for serverless resources.
        let trace = make_trace(TraceIngestInfo::Otlp {
            receiver_sampling_rate: 1.0,
        });
        assert_eq!(encoded_hostname(&trace), "");

        // Datadog traces without one stay empty too, as the trace-agent writer leaves them.
        let trace = make_trace(TraceIngestInfo::Datadog);
        assert_eq!(encoded_hostname(&trace), "");
    }

    #[test]
    fn append_tags_joins_non_empty_segments_with_commas() {
        let mut target = String::new();

        // Appending an empty segment is a no-op.
        append_tags(&mut target, "");
        assert_eq!("", target);

        // The first non-empty append does not prepend a separator.
        append_tags(&mut target, "a:1");
        assert_eq!("a:1", target);

        // Subsequent non-empty appends are comma-separated.
        append_tags(&mut target, "b:2");
        assert_eq!("a:1,b:2", target);

        // An empty segment remains a no-op even once the target is non-empty.
        append_tags(&mut target, "");
        assert_eq!("a:1,b:2", target);
    }

    #[test]
    fn resolve_container_tags_ignores_the_datadog_container_tags_attribute() {
        let mut attributes = FastHashMap::default();
        attributes.insert(
            MetaString::from("datadog.container_tags"),
            AttributeValue::String(MetaString::from("team:core")),
        );
        attributes.insert(
            MetaString::from("kube_namespace"),
            AttributeValue::String(MetaString::from("payments")),
        );

        // `datadog.container_tags` is an ordinary attribute, so only the extracted tags resolve.
        let resolved = resolve_container_tags_from_attrs(&attributes, &[]).expect("container tags should resolve");
        assert_eq!(resolved.as_ref(), "kube_namespace:payments");

        // The attribute alone gives no container tags.
        attributes.remove(&MetaString::from("kube_namespace"));
        assert_eq!(resolve_container_tags_from_attrs(&attributes, &[]), None);
    }

    #[test]
    fn resolve_container_tags_reads_the_custom_container_tag_prefix() {
        let attributes = FastHashMap::from_iter([
            (
                MetaString::from("datadog.container.tag.team"),
                AttributeValue::String(MetaString::from("core")),
            ),
            (
                MetaString::from("datadog.container_tags"),
                AttributeValue::String(MetaString::from("ignored:tag")),
            ),
        ]);

        let tags = resolve_container_tags_from_attrs(&attributes, &[]).expect("tags");
        assert_eq!(tags.as_ref(), "team:core");
    }

    #[test]
    fn resolve_container_tags_returns_none_without_container_attributes() {
        // With no container attributes, resolved tags, or Fargate source there is nothing to emit.
        let attributes = FastHashMap::default();
        assert_eq!(None, resolve_container_tags_from_attrs(&attributes, &[]));
    }

    #[test]
    fn resolve_container_tags_uses_the_tags_the_source_resolved() {
        let resolved = [
            MetaString::from("image_tag:v1"),
            MetaString::from("kube_namespace:payments"),
        ];
        let attributes = FastHashMap::from_iter([(
            MetaString::from("datadog.container.tag.team"),
            AttributeValue::String(MetaString::from("core")),
        )]);

        // The resolved tags stand in for the attributes, which would otherwise yield `team:core`.
        let tags = resolve_container_tags_from_attrs(&attributes, &resolved).expect("tags");
        assert_eq!(
            BTreeSet::from(["image_tag:v1", "kube_namespace:payments"]),
            tags.split(',').collect::<BTreeSet<_>>()
        );

        // A `datadog.container_tags` attribute adds nothing to the resolved tags.
        let with_attribute = FastHashMap::from_iter([(
            MetaString::from("datadog.container_tags"),
            AttributeValue::String(MetaString::from("region:us")),
        )]);
        let tags = resolve_container_tags_from_attrs(&with_attribute, &resolved).expect("tags");
        assert_eq!(
            BTreeSet::from(["image_tag:v1", "kube_namespace:payments"]),
            tags.split(',').collect::<BTreeSet<_>>()
        );
    }

    #[tokio::test]
    async fn otlp_sql_and_promoted_tags_survive_obfuscation_replacement_and_encoding() {
        use std::num::NonZeroUsize;

        use datadog_agent_apm::semantics::EMBEDDED_REGISTRY;
        use libdd_trace_obfuscation::obfuscation_config::ObfuscationConfig;
        use otlp_protos::opentelemetry::proto::{
            common::v1::{any_value::Value, AnyValue, KeyValue},
            resource::v1::Resource,
            trace::v1::{span::SpanKind, Span as OtlpSpan},
        };
        use saluki_common::strings::StringBuilder;
        use saluki_core::{
            components::{transforms::SynchronousTransformBuilder, BuildContext},
            topology::EventsBuffer,
        };
        use stringtheory::interning::GenericMapInterner;

        use crate::common::otlp::traces::transform::{otel_span_to_dd_span, SpanConversion, SpanNaming};
        use crate::transforms::{ReplaceRule, TraceObfuscationConfiguration, TraceTagReplacerConfiguration};

        let conversion = SpanConversion {
            compute_top_level_by_span_kind: true,
            max_resource_len: 5000,
            naming: SpanNaming::V2,
            emit_otel_scope: true,
            keep_custom_container_tags: false,
            component2name: false,
        };
        let interner = GenericMapInterner::new(NonZeroUsize::new(65536).unwrap());
        let mut strings = StringBuilder::new().with_interner(interner.clone());
        let mut obfuscator = TraceObfuscationConfiguration::new(ObfuscationConfig::default(), "mysql".into())
            .build(BuildContext::test_transform("obfuscate"))
            .await
            .unwrap();
        let rules = [
            ("component", "private", "redacted"),
            ("version", "private", "redacted"),
            ("span.kind", "client", "server"),
            ("*", "redacted", "redacted+"),
        ]
        .into_iter()
        .map(|(name, pattern, repl)| ReplaceRule {
            name: name.into(),
            pattern: pattern.into(),
            repl: repl.into(),
        })
        .collect();
        let mut replacer = TraceTagReplacerConfiguration::new(rules, false)
            .build(BuildContext::test_transform("replace"))
            .await
            .unwrap();
        let kv = |key: &str, value: &str| KeyValue {
            key: key.into(),
            value: Some(AnyValue {
                value: Some(Value::StringValue(value.into())),
            }),
        };

        for (key, query, resource, expected) in [
            ("db.statement", "SELECT 42", None, "SELECT ?"),
            ("db.query.text", "SELECT 42", None, "SELECT ?"),
            (
                "db.statement",
                "SELECT doc #>> '{a,b}' FROM t",
                None,
                "SELECT doc #>> ? FROM t",
            ),
            ("db.statement", "SELECT 42", Some("custom_resource"), "custom_resource"),
        ] {
            let mut attributes = vec![
                kv("db.system", "postgresql"),
                kv(key, query),
                kv("component", "private"),
                kv("service.version", "private"),
            ];
            if let Some(resource) = resource {
                attributes.push(kv("resource.name", resource));
            }
            let otlp = OtlpSpan {
                name: "query".into(),
                kind: SpanKind::Client as i32,
                attributes,
                ..Default::default()
            };
            let span = otel_span_to_dd_span(
                &otlp,
                &Resource::default(),
                None,
                &conversion,
                &EMBEDDED_REGISTRY,
                &interner,
                &mut strings,
                None,
            );
            let mut events = EventsBuffer::default();
            assert!(events
                .try_push(Event::Trace(Trace::new(vec![span], TraceIngestInfo::Datadog)))
                .is_none());
            obfuscator.transform_buffer(&mut events);
            replacer.transform_buffer(&mut events);
            let trace = events.events::<Trace>().next().unwrap();
            assert!(
                !trace.spans()[0].attributes.contains_key("db.type"),
                "temporary dialect hint must not leak"
            );
            let mut bytes = Vec::new();
            make_encoder(false).encode(trace, &mut bytes).unwrap();
            let payload = AgentPayload::parse_from_bytes(&bytes).unwrap();
            let tracer = &payload.idxTracerPayloads[0];
            let span = &tracer.chunks()[0].spans()[0];
            assert_eq!(
                resolve_ref(tracer.strings(), span.resourceRef()),
                expected,
                "{key}: {query}"
            );
            let attrs = string_attrs(span.attributes(), tracer.strings());
            assert_eq!(attrs.get("component").map(String::as_str), Some("redacted+"));
            assert_eq!(attrs.get("version").map(String::as_str), Some("redacted+"));
            assert_eq!(attrs.get("span.kind").map(String::as_str), Some("server"));
        }
    }

    fn translate_otlp_trace(
        config: crate::common::otlp::traces::translator::OtlpTracesSettings, provider: TestWorkloadProvider,
        resource_attrs: &[(&str, &str)],
    ) -> Trace {
        use datadog_agent_apm::semantics::SemanticRegistryProvider;
        use otlp_protos::opentelemetry::proto::common::v1::{any_value::Value, AnyValue, KeyValue};
        use otlp_protos::opentelemetry::proto::resource::v1::Resource;
        use otlp_protos::opentelemetry::proto::trace::v1::{ResourceSpans, ScopeSpans, Span as OtlpSpan};

        use crate::common::otlp::origin::OtlpOriginTagResolver;
        use crate::common::otlp::traces::translator::OtlpTracesTranslator;
        use crate::common::otlp::Metrics;

        let kv = |(key, value): (&str, &str)| KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(Value::StringValue(value.to_string())),
            }),
        };
        let resource_spans = ResourceSpans {
            resource: Some(Resource {
                attributes: resource_attrs.iter().map(|pair| kv(*pair)).collect(),
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                spans: vec![OtlpSpan {
                    trace_id: vec![1; 16],
                    span_id: vec![1; 8],
                    name: "span".to_owned(),
                    end_time_unix_nano: 2,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };

        let mut translator = OtlpTracesTranslator::new(
            config,
            5000,
            SemanticRegistryProvider::default(),
            OtlpOriginTagResolver::new(Arc::new(provider)),
        );
        let mut traces: Vec<Trace> = translator
            .translate_spans(resource_spans, &Metrics::for_tests(), false)
            .filter_map(Event::try_into_trace)
            .collect();
        assert_eq!(traces.len(), 1);

        traces.pop().unwrap()
    }

    /// Translates and encodes a trace, then returns its string-valued payload and span attributes.
    fn encode_translated_trace(
        encoder: TraceEndpointEncoder, resource_attrs: &[(&str, &str)],
    ) -> (HashMap<String, String>, Vec<HashMap<String, String>>) {
        let trace = translate_otlp_trace(
            crate::common::otlp::traces::translator::traces_settings(),
            TestWorkloadProvider::new(),
            resource_attrs,
        );
        let mut buf = Vec::new();
        let mut encoder = encoder;
        encoder.encode(&trace, &mut buf).expect("encode should succeed");
        let payload = AgentPayload::parse_from_bytes(&buf).expect("AgentPayload should decode");
        let tracer_payload = &payload.idxTracerPayloads[0];

        let payload_attrs = string_attrs(tracer_payload.attributes(), tracer_payload.strings());
        let span_attrs = tracer_payload
            .chunks()
            .iter()
            .flat_map(|chunk| chunk.spans().iter())
            .map(|span| string_attrs(span.attributes(), tracer_payload.strings()))
            .collect();
        (payload_attrs, span_attrs)
    }

    #[test]
    fn legacy_otlp_container_tags_control_wire_tags_and_container_identity() {
        use saluki_env::workload::EntityId;

        use crate::common::otlp::traces::translator::{traces_settings, OtlpTracesSettings};

        for (receive_v1, legacy, container, launch, expected_id, expected_tags, retained) in [
            (false, false, "", "", "", "kube_namespace:sender,team:custom", false),
            (false, true, "", "", "pod-uid", "team:custom,version:high", true),
            (
                false,
                true,
                "real-id",
                "",
                "real-id",
                "container_id:real-id,team:custom,kube_workload:real",
                true,
            ),
            (
                false,
                true,
                "",
                "fargate",
                "pod-uid",
                "task_arn:arn:test,team:custom,version:high",
                true,
            ),
            (
                false,
                true,
                "missing",
                "fargate",
                "missing",
                "container_id:missing,task_arn:arn:test,team:custom,task_arn:arn:test",
                true,
            ),
            (
                true,
                false,
                "",
                "",
                "POD-UID",
                "kube_namespace:sender,team:custom",
                true,
            ),
            (true, true, "", "", "POD-UID", "kube_namespace:sender,team:custom", true),
        ] {
            let mut provider = TestWorkloadProvider::new();
            provider.add_entity_cardinalities(EntityId::Container("pod-uid".into()), &[], &[], &["version:high"]);
            provider.add_entity(EntityId::PodUid("POD-UID".into()), &["wrong_entity:pod"]);
            provider.add_entity(EntityId::Container("real-id".into()), &["kube_workload:real"]);
            let mut attrs = vec![
                ("k8s.pod.uid", "POD-UID"),
                ("container.id", container),
                ("kube_namespace", "sender"),
                ("datadog.container.tag.team", "custom"),
            ];
            if !launch.is_empty() {
                attrs.extend([("aws.ecs.launchtype", launch), ("aws.ecs.task.arn", "arn:test")]);
            }
            let trace = translate_otlp_trace(
                OtlpTracesSettings {
                    disable_receive_resource_spans_v2: receive_v1,
                    disable_otlp_container_tags_v2: legacy,
                    infra_attributes_enabled: false,
                    ..traces_settings()
                },
                provider,
                &attrs,
            );
            let mut bytes = Vec::new();
            make_encoder(false).encode(&trace, &mut bytes).unwrap();
            let payload = AgentPayload::parse_from_bytes(&bytes).unwrap();
            let tracer = &payload.idxTracerPayloads[0];
            assert_eq!(resolve_ref(tracer.strings(), tracer.containerIDRef()), expected_id);
            let payload_attrs = string_attrs(tracer.attributes(), tracer.strings());
            assert_eq!(payload_attrs[CONTAINER_TAGS_META_KEY], expected_tags);
            let span = &tracer.chunks()[0].spans()[0];
            let span_attrs = string_attrs(span.attributes(), tracer.strings());
            assert_eq!(span_attrs.contains_key("kube_namespace"), retained);
            assert_eq!(span_attrs.contains_key("datadog.container.tag.team"), retained);
            assert_eq!(resolve_ref(tracer.strings(), tracer.appVersionRef()), "");
        }
    }

    #[test]
    fn legacy_otlp_container_tags_do_not_promote_pre_mapped_attributes_on_a_lookup_miss() {
        use crate::common::otlp::traces::translator::{traces_settings, OtlpTracesSettings};

        let trace = translate_otlp_trace(
            OtlpTracesSettings {
                disable_otlp_container_tags_v2: true,
                ..traces_settings()
            },
            TestWorkloadProvider::new(),
            &[("kube_namespace", "sender"), ("k8s.pod.uid", "unknown")],
        );
        assert_eq!(encoded_container_tags(&trace), None);
        assert_eq!(
            trace.spans()[0].attributes["kube_namespace"]
                .as_string()
                .unwrap()
                .as_ref(),
            "sender"
        );
    }

    #[test]
    fn a_datadog_container_tags_resource_attribute_is_an_ordinary_span_tag() {
        // `datadog.container_tags` on the resource adds no payload container tags: they come from `kube_namespace`
        // alone. The attribute stays on the span as an ordinary tag, and `kube_namespace` doesn't reach span meta.
        let (payload_attrs, span_attrs) = encode_translated_trace(
            make_encoder(false),
            &[("datadog.container_tags", "team:core"), ("kube_namespace", "payments")],
        );

        assert_eq!(payload_attrs[CONTAINER_TAGS_META_KEY], "kube_namespace:payments");
        assert!(span_attrs.iter().all(|attrs| !attrs.contains_key("kube_namespace")));
        assert!(span_attrs
            .iter()
            .any(|attrs| attrs.get("datadog.container_tags").map(String::as_str) == Some("team:core")));
    }

    #[test]
    fn a_fargate_task_arn_is_one_container_tag() {
        const TASK_ARN: &str = "arn:aws:ecs:us-east-1:123456789012:task/cluster/0123456789abcdef";

        // The task ARN reaches the container tags from its resource attribute alone. The Fargate source of the resource
        // adds no second `task_arn`.
        let (payload_attrs, _) = encode_translated_trace(
            make_encoder(false),
            &[
                ("cloud.provider", "aws"),
                ("cloud.platform", "aws_ecs"),
                ("aws.ecs.launchtype", "fargate"),
                ("aws.ecs.task.arn", TASK_ARN),
            ],
        );

        assert_eq!(
            BTreeSet::from(["cloud_provider:aws", format!("task_arn:{TASK_ARN}").as_str()]),
            payload_attrs[CONTAINER_TAGS_META_KEY]
                .split(',')
                .collect::<BTreeSet<_>>()
        );
        assert_eq!(payload_attrs[CONTAINER_TAGS_META_KEY].matches("task_arn:").count(), 1);
    }

    #[test]
    fn the_custom_container_tag_prefix_still_reaches_the_payload_container_tags() {
        let (payload_attrs, span_attrs) =
            encode_translated_trace(make_encoder(false), &[("datadog.container.tag.team", "core")]);

        assert_eq!(payload_attrs[CONTAINER_TAGS_META_KEY], "team:core");
        assert!(span_attrs
            .iter()
            .all(|attrs| !attrs.contains_key("datadog.container.tag.team")));
    }

    #[test]
    fn otlp_image_tags_array_reaches_the_encoded_payload_container_tags() {
        use datadog_agent_apm::semantics::SemanticRegistryProvider;
        use otlp_protos::opentelemetry::proto::common::v1::{any_value::Value, AnyValue, ArrayValue, KeyValue};
        use otlp_protos::opentelemetry::proto::resource::v1::Resource;
        use otlp_protos::opentelemetry::proto::trace::v1::{ResourceSpans, ScopeSpans, Span as OtlpSpan};
        use saluki_core::data_model::event::Event;

        use crate::common::otlp::origin::OtlpOriginTagResolver;
        use crate::common::otlp::traces::translator::{traces_settings, OtlpTracesTranslator};
        use crate::common::otlp::Metrics;

        let string_value = |value: &str| AnyValue {
            value: Some(Value::StringValue(value.to_string())),
        };
        let resource_spans = ResourceSpans {
            resource: Some(Resource {
                attributes: vec![
                    KeyValue {
                        key: "container.image.tags".to_string(),
                        value: Some(AnyValue {
                            value: Some(Value::ArrayValue(ArrayValue {
                                values: vec![string_value("v1"), string_value("latest")],
                            })),
                        }),
                    },
                    KeyValue {
                        key: "container.name".to_string(),
                        value: Some(string_value("web")),
                    },
                ],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                spans: vec![OtlpSpan {
                    trace_id: vec![1; 16],
                    span_id: vec![2; 8],
                    name: "span".to_string(),
                    end_time_unix_nano: 2,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut translator = OtlpTracesTranslator::new(
            traces_settings(),
            5000,
            SemanticRegistryProvider::default(),
            OtlpOriginTagResolver::new(Arc::new(TestWorkloadProvider::new())),
        );
        let trace = translator
            .translate_spans(resource_spans, &Metrics::for_tests(), false)
            .find_map(Event::try_into_trace)
            .expect("the span should translate into a trace");

        let mut buf = Vec::new();
        make_encoder(false)
            .encode(&trace, &mut buf)
            .expect("encode should succeed");
        let payload = AgentPayload::parse_from_bytes(&buf).expect("AgentPayload should decode");
        let tracer_payload = &payload.idxTracerPayloads[0];
        let attrs = string_attrs(tracer_payload.attributes(), tracer_payload.strings());
        let container_tags = attrs
            .get(CONTAINER_TAGS_META_KEY)
            .expect("container tags should be emitted");
        assert_eq!(
            BTreeSet::from(["container_name:web", "image_tag:v1"]),
            container_tags.split(',').collect::<BTreeSet<_>>()
        );
    }

    #[test]
    fn agent_payload_env_is_the_agent_env() {
        // The encoder sends the resolved agent environment unchanged: one that normalizes to empty does not become
        // `none`.
        let cases = [
            (AgentEnv::resolve(None, Some("Prod"), &[], &[]), "prod"),
            (AgentEnv::resolve(Some("!!!"), None, &[], &[]), ""),
        ];
        for (agent_env, expected) in cases {
            let config = trace_configuration(agent_env);
            let mut buf = Vec::new();
            config
                .endpoint_encoder()
                .encode(&make_trace(TraceIngestInfo::Datadog), &mut buf)
                .expect("encode should succeed");

            let payload = AgentPayload::parse_from_bytes(&buf).expect("AgentPayload should decode");
            assert_eq!(payload.env, expected);
        }
    }

    /// Refreshes the remote sampling state as the request builder task does for each batch, encodes one trace, and
    /// returns the decoded `AgentPayload`.
    fn encoded_agent_payload(encoder: &mut TraceEndpointEncoder) -> AgentPayload {
        encoder.refresh_remote_sampling();
        let mut buf = Vec::new();
        encoder
            .encode(&make_trace(TraceIngestInfo::Datadog), &mut buf)
            .expect("encode should succeed");
        AgentPayload::parse_from_bytes(&buf).expect("AgentPayload should decode")
    }

    /// Encodes one trace and returns the `rareSamplerEnabled` flag of the `AgentPayload`.
    fn encoded_rare_sampler_enabled(encoder: &mut TraceEndpointEncoder) -> bool {
        encoded_agent_payload(encoder).rareSamplerEnabled
    }

    #[test]
    fn agent_payload_rare_sampler_flag_is_the_local_setting() {
        for enabled in [true, false] {
            let config = DatadogTraceConfiguration {
                rare_sampler_enabled: enabled,
                ..trace_configuration(AgentEnv::resolve(None, None, &[], &[]))
            };
            assert_eq!(enabled, encoded_rare_sampler_enabled(&mut config.endpoint_encoder()));
        }
    }

    /// The flag follows the remote configuration that the trace sampler applies: the entry of the agent environment,
    /// then `all_envs`, then the local setting. Each batch reads the latest update.
    #[test]
    fn agent_payload_rare_sampler_flag_follows_remote_sampling() {
        let (publisher, remote_sampling) = TestSamplingPublisher::new();
        let config = DatadogTraceConfiguration {
            rare_sampler_enabled: true,
            remote_sampling,
            ..trace_configuration(AgentEnv::resolve(None, Some("prod"), &[], &[]))
        };
        let mut encoder = config.endpoint_encoder();
        let mut encoded_flag = || encoded_rare_sampler_enabled(&mut encoder);
        assert!(encoded_flag(), "no update yet: the local setting applies");

        publisher.assign(Vec::<(&str, &str)>::new());
        assert!(encoded_flag(), "an unassigned configuration leaves the local setting");

        publisher.assign([("sampling", r#"{"all_envs":{"rare_sampler_enabled":false}}"#)]);
        assert!(!encoded_flag(), "`all_envs` turns the rare sampler off");

        publisher.assign([(
            "sampling",
            r#"{"all_envs":{"rare_sampler_enabled":false},
                "by_env":[{"env":"prod","config":{"rare_sampler_enabled":true}}]}"#,
        )]);
        assert!(
            encoded_flag(),
            "the entry of the agent environment wins over `all_envs`"
        );

        publisher.assign([(
            "sampling",
            r#"{"all_envs":{"rare_sampler_enabled":false},
                "by_env":[{"env":"staging","config":{"rare_sampler_enabled":true}}]}"#,
        )]);
        assert!(!encoded_flag(), "an entry of another environment does not apply");

        publisher.assign([("sampling", r#"{"all_envs":{"rare_sampler_enabled":null}}"#)]);
        assert!(encoded_flag(), "an unset field reverts to the local setting");
    }

    #[test]
    fn agent_payload_rare_sampler_flag_can_be_turned_on_remotely() {
        let (publisher, remote_sampling) = TestSamplingPublisher::new();
        let config = DatadogTraceConfiguration {
            rare_sampler_enabled: false,
            remote_sampling,
            ..trace_configuration(AgentEnv::resolve(None, None, &[], &[]))
        };
        let mut encoder = config.endpoint_encoder();
        assert!(!encoded_rare_sampler_enabled(&mut encoder));

        publisher.assign([("sampling", r#"{"all_envs":{"rare_sampler_enabled":true}}"#)]);
        assert!(encoded_rare_sampler_enabled(&mut encoder));
    }

    /// The targets follow the remote configuration like the rare sampler flag: the entry of the agent environment,
    /// then `all_envs`, then the local setting, field by field.
    #[test]
    fn agent_payload_targets_follow_remote_sampling() {
        let (publisher, remote_sampling) = TestSamplingPublisher::new();
        let config = DatadogTraceConfiguration {
            remote_sampling,
            ..trace_configuration(AgentEnv::resolve(None, Some("prod"), &[], &[]))
        };
        let mut encoder = config.endpoint_encoder();
        let payload = encoded_agent_payload(&mut encoder);
        assert_eq!(
            (DEFAULT_TARGET_TPS, DEFAULT_ERRORS_PER_SECOND),
            (payload.targetTPS, payload.errorTPS),
            "no update yet: the local settings apply"
        );

        publisher.assign([(
            "sampling",
            r#"{"all_envs":{"priority_sampler_target_tps":20,"errors_sampler_target_tps":5},
                "by_env":[{"env":"prod","config":{"priority_sampler_target_tps":50}}]}"#,
        )]);
        let payload = encoded_agent_payload(&mut encoder);
        assert_eq!(
            (50.0, 5.0),
            (payload.targetTPS, payload.errorTPS),
            "the entry of the agent environment wins per field"
        );

        publisher.assign([("sampling", r#"{"all_envs":{"errors_sampler_target_tps":null}}"#)]);
        let payload = encoded_agent_payload(&mut encoder);
        assert_eq!(
            (DEFAULT_TARGET_TPS, DEFAULT_ERRORS_PER_SECOND),
            (payload.targetTPS, payload.errorTPS),
            "unset fields revert to the local settings"
        );
    }

    /// Only OTLP traces get the `otlp-` tracer version prefix and `_dd.otlp_sr`, as in the Go trace agent's OTLP
    /// receiver; native tracer versions pass through unchanged. The rate is formatted like Go's
    /// `strconv.FormatFloat(rate, 'f', 2, 64)`, which rounds exact ties to even:
    /// https://github.com/DataDog/datadog-agent/blob/c6f7e0bc2d5744601a10f231751948ac7a4ee781/pkg/trace/api/otlp.go#L581-L590
    #[test]
    fn encode_marks_only_otlp_traces_with_tracer_version_prefix_and_sampling_rate() {
        let otlp = |receiver_sampling_rate| TraceIngestInfo::Otlp { receiver_sampling_rate };
        let cases = [
            (otlp(0.5), "1.2.3", "otlp-1.2.3", Some("0.50")),
            (otlp(1.0), "", "otlp-", Some("1.00")),
            (otlp(0.125), "1.2.3", "otlp-1.2.3", Some("0.12")),
            (otlp(0.375), "1.2.3", "otlp-1.2.3", Some("0.38")),
            (otlp(1.0 / 3.0), "1.2.3", "otlp-1.2.3", Some("0.33")),
            (otlp(0.001), "1.2.3", "otlp-1.2.3", Some("0.00")),
            (TraceIngestInfo::Datadog, "v2.1.0", "v2.1.0", None),
            (TraceIngestInfo::Datadog, "", "", None),
        ];
        for (ingest_info, tracer_version, want_tracer_version, want_rate) in cases {
            let mut trace = make_trace(ingest_info);
            trace.payload.tracer_version = MetaString::from(tracer_version);

            let mut buf = Vec::new();
            make_encoder(false)
                .encode(&trace, &mut buf)
                .expect("encode should succeed");

            let ctx = format!("{ingest_info:?}, tracer version {tracer_version:?}");
            assert_eq!(decode_etp_tracer_versions(&buf), [want_tracer_version], "{ctx}");
            let chunk_attrs = decode_etp_chunk_attributes(&buf);
            assert_eq!(chunk_attrs.len(), 1, "{ctx}");
            assert_eq!(
                chunk_attrs[0].get(TAG_OTLP_SAMPLING_RATE).map(String::as_str),
                want_rate,
                "{ctx}"
            );
        }
    }

    /// The chunk's `_dd.otlp_sr` comes only from the ingest information: a trace attribute of the same name, such as
    /// an OTLP resource attribute, doesn't replace it. A span attribute of the same name is span data and passes
    /// through.
    #[test]
    fn encode_otlp_sampling_rate_is_independent_of_same_named_attributes() {
        let conflicting = |ingest_info| {
            let mut trace = make_trace(ingest_info);
            trace.attributes = Arc::new(FastHashMap::from_iter([(
                MetaString::from(TAG_OTLP_SAMPLING_RATE),
                AttributeValue::String(MetaString::from("0.33")),
            )]));
            trace.spans_mut()[0].attributes.insert(
                MetaString::from(TAG_OTLP_SAMPLING_RATE),
                AttributeValue::String(MetaString::from("0.77")),
            );
            trace
        };
        let encode = |trace: &Trace| {
            let mut buf = Vec::new();
            make_encoder(false)
                .encode(trace, &mut buf)
                .expect("encode should succeed");
            buf
        };

        let buf = encode(&conflicting(TraceIngestInfo::Otlp {
            receiver_sampling_rate: 0.5,
        }));
        assert_eq!(decode_etp_chunk_attributes(&buf)[0][TAG_OTLP_SAMPLING_RATE], "0.50");
        assert_eq!(decode_etp_span_attributes(&buf)[0][TAG_OTLP_SAMPLING_RATE], "0.77");

        // The encoder never synthesizes a native chunk rate. A native trace's own attribute may be dropped or kept.
        let buf = encode(&conflicting(TraceIngestInfo::Datadog));
        let native_chunk_rate = decode_etp_chunk_attributes(&buf)[0]
            .get(TAG_OTLP_SAMPLING_RATE)
            .cloned();
        assert!(
            matches!(native_chunk_rate.as_deref(), None | Some("0.33")),
            "unexpected native chunk rate {native_chunk_rate:?}"
        );
        assert_eq!(decode_etp_span_attributes(&buf)[0][TAG_OTLP_SAMPLING_RATE], "0.77");
    }

    fn make_span(span_id: u64, analyzed: bool) -> DdSpan {
        let span = DdSpan::new(
            MetaString::from("svc"),
            MetaString::from("op"),
            MetaString::from("res"),
            MetaString::from("web"),
            span_id,
            0,    // parent_id
            0,    // start
            1000, // duration
            0,    // error
        );
        if analyzed {
            span.with_attributes(FastHashMap::from_iter([(
                MetaString::from(KEY_ANALYZED_SPANS),
                AttributeValue::Float(1.0),
            )]))
        } else {
            span
        }
    }

    fn make_sampled_trace(spans: Vec<DdSpan>, dropped_trace: bool) -> Trace {
        let mut trace = Trace::new(spans, TraceIngestInfo::Datadog);
        trace.priority = Some(1);
        trace.dropped_trace = dropped_trace;
        trace
    }

    /// Builds the key of a payload telemetry metric, with the labels that `make_payload_telemetry` uses.
    fn payload_metric_key(name: &'static str) -> metrics::Key {
        metrics::Key::from_parts(
            name,
            vec![
                metrics::Label::new("component_id", "dd_traces_encode"),
                metrics::Label::new("component_type", "encoder"),
            ],
        )
    }

    fn make_payload_telemetry() -> TracePayloadTelemetry {
        TracePayloadTelemetry::new("dd_traces_encode", "encoder")
    }

    #[test]
    fn largest_payload_gauge_only_moves_up() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let telemetry = make_payload_telemetry();
        assert_eq!(
            TracePayloadTelemetry::payload_size_bytes_max_name(),
            "component_payload_size_bytes_max"
        );

        for (body_len, expected_largest) in [(100_000, 100_000.0), (3_000_000, 3_000_000.0), (50_000, 3_000_000.0)] {
            telemetry.track_payload(body_len, body_len);
            assert_eq!(
                recorder.gauge(payload_metric_key("component_payload_size_bytes_max")),
                Some(expected_largest)
            );
        }
    }

    #[test]
    fn trace_counts_follow_the_sampling_decision() {
        // A kept trace counts every span as a span, analyzed or not, and no events.
        let kept = make_sampled_trace(vec![make_span(1, true), make_span(2, false)], false);
        assert_eq!(TraceCounts::from_trace(&kept), TraceCounts { spans: 2, events: 0 });

        // A dropped trace counts only its analyzed spans, as events.
        let dropped = make_sampled_trace(vec![make_span(1, true), make_span(2, true), make_span(3, false)], true);
        assert_eq!(TraceCounts::from_trace(&dropped), TraceCounts { spans: 0, events: 2 });
    }

    #[tokio::test]
    async fn trace_that_cannot_fit_with_the_payload_prefix_is_dropped() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let metrics_builder = MetricsBuilder::default();

        let large_trace = make_sampled_trace((1..=40).map(|span_id| make_span(span_id, false)).collect(), false);
        let small_trace = make_sampled_trace(vec![make_span(100, false)], false);

        let config = DatadogTraceConfiguration {
            otel_gateway: true,
            ..trace_configuration(AgentEnv::resolve(None, None, &[], &[]))
        };
        let mut encoder = config.endpoint_encoder();
        let mut large_buf = Vec::new();
        encoder
            .encode(&large_trace, &mut large_buf)
            .expect("encode should succeed");
        let mut small_buf = Vec::new();
        encoder
            .encode(&small_trace, &mut small_buf)
            .expect("encode should succeed");

        // The large trace fits under the limit by itself, but not with the payload prefix. The small trace fits with it.
        let limit = large_buf.len() + OTEL_GATEWAY_PAYLOAD_PREFIX.len() - 1;
        assert!(small_buf.len() + OTEL_GATEWAY_PAYLOAD_PREFIX.len() < limit);

        let mut request_builder = RequestBuilder::new(encoder, CompressionScheme::noop(), RB_BUFFER_CHUNK_SIZE)
            .await
            .expect("request builder should be created");
        request_builder
            .with_len_limits(limit, DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT)
            .expect("limits should be valid");

        let (events_tx, events_rx) = mpsc::channel(1);
        let (payloads_tx, mut payloads_rx) = mpsc::channel(8);

        events_tx
            .send(vec![large_trace, small_trace])
            .await
            .expect("traces should be sent");
        drop(events_tx);

        // The request builder task must not panic on the large trace, and must keep accepting traces after it.
        run_request_builder(
            request_builder,
            ComponentTelemetry::from_builder(&metrics_builder),
            make_payload_telemetry(),
            events_rx,
            payloads_tx,
            Duration::from_millis(1),
        )
        .await
        .expect("request builder should run to completion");

        let mut bodies = Vec::new();
        while let Some(payload) = payloads_rx.recv().await {
            let http_payload = payload.try_into_http_payload().expect("payload should be HTTP");
            let (_, request) = http_payload.into_parts();
            bodies.push(request.into_body().collect().await.unwrap().to_bytes());
        }

        // The request holds the small trace only, after the payload prefix.
        assert_eq!(bodies.len(), 1);
        let expected_body = [OTEL_GATEWAY_PAYLOAD_PREFIX, small_buf.as_slice()].concat();
        assert_eq!(bodies[0].as_ref(), expected_body.as_slice());
        assert_eq!(
            recorder.counter(payload_metric_key("component_traces_encoded_total")),
            Some(1)
        );
    }

    #[tokio::test]
    async fn request_builder_tracks_written_traces_and_payload_sizes() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let metrics_builder = MetricsBuilder::default();

        let traces = vec![
            make_sampled_trace(vec![make_span(1, false), make_span(2, true)], false),
            make_sampled_trace(vec![make_span(3, true), make_span(4, false)], true),
            make_sampled_trace(vec![make_span(5, false)], false),
        ];

        // Without compression or framing, the payload before compression is the tracer payload that the traces share.
        let mut buf = Vec::new();
        let encoded = make_encoder(false)
            .encode_group(&traces, &mut buf)
            .expect("encode should succeed");
        assert_eq!(encoded, traces.len());
        let expected_uncompressed_len = buf.len() as u64;

        let request_builder = RequestBuilder::new(make_encoder(false), CompressionScheme::noop(), RB_BUFFER_CHUNK_SIZE)
            .await
            .expect("request builder should be created");
        let (events_tx, events_rx) = mpsc::channel(1);
        let (payloads_tx, mut payloads_rx) = mpsc::channel(8);

        events_tx.send(traces).await.expect("traces should be sent");
        drop(events_tx);

        run_request_builder(
            request_builder,
            ComponentTelemetry::from_builder(&metrics_builder),
            make_payload_telemetry(),
            events_rx,
            payloads_tx,
            Duration::from_millis(1),
        )
        .await
        .expect("request builder should run to completion");

        let mut body_lens = Vec::new();
        while let Some(payload) = payloads_rx.recv().await {
            let http_payload = payload.try_into_http_payload().expect("payload should be HTTP");
            let (_, request) = http_payload.into_parts();
            body_lens.push(request.body().len() as f64);
        }
        assert_eq!(body_lens.len(), 1);
        assert_eq!(
            recorder.histogram(payload_metric_key("component_payload_size_bytes")),
            Some(body_lens.clone())
        );
        assert_eq!(
            recorder.gauge(payload_metric_key("component_payload_size_bytes_max")),
            Some(body_lens[0])
        );

        assert_eq!(
            recorder.counter(payload_metric_key("component_traces_encoded_total")),
            Some(3)
        );
        assert_eq!(
            recorder.counter(payload_metric_key("component_spans_encoded_total")),
            Some(3)
        );
        assert_eq!(
            recorder.counter(payload_metric_key("component_trace_events_encoded_total")),
            Some(1)
        );
        assert_eq!(
            recorder.counter(payload_metric_key("component_bytes_uncompressed_total")),
            Some(expected_uncompressed_len)
        );
    }

    /// Resolves the env and app version of every ETP tracer payload in an encoded `AgentPayload`.
    fn decode_etp_env_and_app_versions(buf: &[u8]) -> Vec<(String, String)> {
        let payload = AgentPayload::parse_from_bytes(buf).expect("AgentPayload should decode");
        payload
            .idxTracerPayloads
            .iter()
            .map(|tp| {
                (
                    resolve_ref(tp.strings(), tp.envRef()).to_string(),
                    resolve_ref(tp.strings(), tp.appVersionRef()).to_string(),
                )
            })
            .collect()
    }

    /// Applies the tags of a container that the workload provider knows to a trace, as the encoder does before it
    /// encodes. `replace` is `true` when the container tags buffer is on.
    fn with_provider_tags(mut trace: Trace, provider_tags: &[&str], replace: bool) -> Trace {
        let tags: SharedTagSet = provider_tags.iter().copied().map(Tag::from).collect();
        apply_resolved_container_tags(&mut trace, &tags, replace);
        trace
    }

    fn encoded_container_tags(trace: &Trace) -> Option<String> {
        let mut buf = Vec::new();
        make_encoder(false)
            .encode(trace, &mut buf)
            .expect("encode should succeed");
        let payload = AgentPayload::parse_from_bytes(&buf).expect("AgentPayload should decode");
        let tracer_payload = &payload.idxTracerPayloads[0];
        string_attrs(tracer_payload.attributes(), tracer_payload.strings()).remove(CONTAINER_TAGS_META_KEY)
    }

    #[test]
    fn app_version_falls_back_to_container_version_tag() {
        let encode = |trace: &Trace| {
            let mut buf = Vec::new();
            make_encoder(false)
                .encode(trace, &mut buf)
                .expect("encode should succeed");
            decode_etp_env_and_app_versions(&buf)[0].1.clone()
        };
        let container_tags = ["image_tag:1.2.3", "version:container-v"];

        // A payload with no version takes the container's.
        let mut trace = make_trace(TraceIngestInfo::Datadog);
        trace.payload.container_id = MetaString::from("cid-1");
        assert_eq!(
            encode(&with_provider_tags(trace.clone(), &container_tags, false)),
            "container-v"
        );

        // The payload's own version wins.
        trace.payload.app_version = MetaString::from("payload-v");
        assert_eq!(encode(&with_provider_tags(trace, &container_tags, false)), "payload-v");

        // A container the provider doesn't know supplies nothing.
        let mut trace = make_trace(TraceIngestInfo::Datadog);
        trace.payload.container_id = MetaString::from("cid-unknown");
        apply_resolved_container_tags(&mut trace, &SharedTagSet::default(), false);
        assert_eq!(encode(&trace), "");

        // Neither does a payload without a container ID.
        let trace = make_trace(TraceIngestInfo::Datadog);
        assert_eq!(encode(&trace), "");
    }

    #[test]
    fn app_version_falls_back_to_the_traces_own_container_tag_attributes() {
        // An OTLP trace carries its container's tags as attributes, and the tagger may not know the container yet.
        let mut encoder = make_encoder(false);
        let mut trace = make_trace(TraceIngestInfo::Datadog);
        trace.payload.container_id = MetaString::from("cid-1");
        trace.attributes = Arc::new(FastHashMap::from_iter([(
            MetaString::from("datadog.container.tag.version"),
            AttributeValue::String(MetaString::from("attribute-v")),
        )]));

        let mut buf = Vec::new();
        encoder.encode(&trace, &mut buf).expect("encode should succeed");
        assert_eq!(decode_etp_env_and_app_versions(&buf)[0].1, "attribute-v");

        // Without a container ID, the attributes don't apply.
        trace.payload.container_id = MetaString::default();
        let mut buf = Vec::new();
        encoder.encode(&trace, &mut buf).expect("encode should succeed");
        assert_eq!(decode_etp_env_and_app_versions(&buf)[0].1, "");
    }

    #[test]
    fn the_container_tags_of_the_workload_provider_reach_the_payload() {
        let mut trace = make_trace(TraceIngestInfo::Datadog);
        trace.payload.container_id = MetaString::from("cid-1");
        assert_eq!(encoded_container_tags(&trace), None);

        let trace = with_provider_tags(trace, &["kube_namespace:default", "version:container-v"], false);

        assert_eq!(
            encoded_container_tags(&trace).as_deref(),
            Some("kube_namespace:default,version:container-v")
        );
    }

    /// A Datadog trace whose receiver resolved the container tags `team:<team>`.
    fn trace_carrying_team_tag(team: &str) -> Trace {
        let mut trace = make_trace(TraceIngestInfo::Datadog);
        trace.payload.container_id = MetaString::from("cid-1");
        trace.payload.receiver = Some(Arc::new(ReceiverMetadata {
            container_tags: MetaString::from(format!("team:{team}")),
            ..ReceiverMetadata::new()
        }));
        trace
    }

    /// An OTLP trace whose resource carries the container tag `team:<team>`.
    fn otlp_trace_carrying_team_tag(team: &str) -> Trace {
        let mut trace = make_trace(TraceIngestInfo::Otlp {
            receiver_sampling_rate: 1.0,
        });
        trace.payload.container_id = MetaString::from("cid-1");
        trace.attributes = Arc::new(FastHashMap::from_iter([(
            MetaString::from("datadog.container.tag.team"),
            AttributeValue::String(MetaString::from(team)),
        )]));
        trace
    }

    #[test]
    fn an_otlp_trace_keeps_its_resource_tags_without_the_buffer_and_loses_them_with_it() {
        let provider_tags = ["team:new", "kube_namespace:default"];

        let kept = with_provider_tags(otlp_trace_carrying_team_tag("old"), &provider_tags, false);
        assert_eq!(kept.payload.container_tags, None);
        assert_eq!(encoded_container_tags(&kept).as_deref(), Some("team:old"));

        let replaced = with_provider_tags(otlp_trace_carrying_team_tag("old"), &provider_tags, true);
        assert_eq!(
            encoded_container_tags(&replaced).as_deref(),
            Some("kube_namespace:default,team:new")
        );
    }

    #[test]
    fn without_the_buffer_the_tags_a_trace_carries_win_over_the_workload_provider() {
        let trace = with_provider_tags(
            trace_carrying_team_tag("old"),
            &["team:new", "kube_namespace:default"],
            false,
        );

        assert_eq!(trace.payload.container_tags, None);
        assert_eq!(encoded_container_tags(&trace).as_deref(), Some("team:old"));
    }

    #[test]
    fn with_the_buffer_the_tags_of_the_workload_provider_replace_the_tags_a_trace_carries() {
        let trace = with_provider_tags(
            trace_carrying_team_tag("old"),
            &["team:new", "kube_namespace:default"],
            true,
        );

        // The provider's tags come out sorted, and nothing of the trace's own tags remains.
        assert_eq!(
            encoded_container_tags(&trace).as_deref(),
            Some("kube_namespace:default,team:new")
        );
    }

    fn encoded_app_version(trace: &Trace) -> String {
        let mut buf = Vec::new();
        make_encoder(false)
            .encode(trace, &mut buf)
            .expect("encode should succeed");
        decode_etp_env_and_app_versions(&buf)[0].1.clone()
    }

    #[test]
    fn the_providers_version_fills_a_trace_that_carries_tags_without_one() {
        for replace in [false, true] {
            let trace = with_provider_tags(
                trace_carrying_team_tag("core"),
                &["version:v1", "kube_namespace:default"],
                replace,
            );

            assert_eq!(encoded_app_version(&trace), "v1", "replace: {replace}");
        }

        // Without the buffer the carried tags stay, so the version doesn't change them.
        let trace = with_provider_tags(trace_carrying_team_tag("core"), &["version:v1"], false);
        assert_eq!(encoded_container_tags(&trace).as_deref(), Some("team:core"));
    }

    #[test]
    fn the_providers_version_wins_over_the_version_among_the_tags_a_trace_carries() {
        for replace in [false, true] {
            let mut trace = trace_carrying_team_tag("core");
            trace.attributes = Arc::new(FastHashMap::from_iter([
                (
                    MetaString::from("datadog.container.tag.team"),
                    AttributeValue::String(MetaString::from("core")),
                ),
                (
                    MetaString::from("datadog.container.tag.version"),
                    AttributeValue::String(MetaString::from("carried-v")),
                ),
            ]));
            let trace = with_provider_tags(trace, &["version:provider-v"], replace);

            assert_eq!(encoded_app_version(&trace), "provider-v", "replace: {replace}");
        }
    }

    #[test]
    fn the_payloads_own_version_wins_over_the_providers() {
        for replace in [false, true] {
            let mut trace = trace_carrying_team_tag("core");
            trace.payload.app_version = MetaString::from("payload-v");
            let trace = with_provider_tags(trace, &["version:provider-v"], replace);

            assert_eq!(encoded_app_version(&trace), "payload-v", "replace: {replace}");
        }
    }

    #[test]
    fn a_container_without_tags_leaves_the_container_tags_alone() {
        let trace = trace_carrying_team_tag("core");

        for replace in [false, true] {
            let mut resolved = trace.clone();
            apply_resolved_container_tags(&mut resolved, &SharedTagSet::default(), replace);
            assert_eq!(resolved.payload.container_tags, None);
            assert_eq!(encoded_container_tags(&resolved).as_deref(), Some("team:core"));
        }
    }

    #[test]
    fn payload_env_is_normalized() {
        let cases = [
            ("prod", "prod"),
            ("Prod Env", "prod_env"),
            ("STAGING", "staging"),
            ("!!!", ""),
            ("", ""),
        ];
        for (env, expected) in cases {
            let mut trace = make_trace(TraceIngestInfo::Datadog);
            trace.payload.env = MetaString::from(env);

            let mut buf = Vec::new();
            make_encoder(false)
                .encode(&trace, &mut buf)
                .expect("encode should succeed");
            assert_eq!(decode_etp_env_and_app_versions(&buf)[0].0, expected, "env {env:?}");
        }
    }
}

#[cfg(test)]
mod send_traces_tests {
    use saluki_core::data_model::event::trace::{Trace, TraceIngestInfo};
    use tokio::{sync::mpsc, time::timeout};

    use super::*;

    fn batch() -> Vec<Trace> {
        vec![Trace::new(Vec::new(), TraceIngestInfo::Datadog)]
    }

    #[tokio::test]
    async fn sending_traces_drains_payloads_while_the_request_builder_waits_for_room() {
        // The stand-in request builder sends a payload before it reads the next batch. With one slot in each channel,
        // a send that doesn't drain payloads fills both channels and waits forever.
        let (events_tx, mut events_rx) = mpsc::channel::<Vec<Trace>>(1);
        let (payloads_tx, mut payloads_rx) = mpsc::channel::<u32>(1);
        let builder = tokio::spawn(async move {
            let mut next = 0;
            while events_rx.recv().await.is_some() {
                if payloads_tx.send(next).await.is_err() {
                    break;
                }
                next += 1;
            }
        });

        let mut dispatched = Vec::new();
        let sent = timeout(Duration::from_secs(10), async {
            for _ in 0..8 {
                let result = send_traces(&events_tx, batch(), &mut payloads_rx, |payload| {
                    dispatched.push(payload);
                    async {}
                })
                .await;
                result.expect("the traces should be sent");
            }
        })
        .await;

        assert!(sent.is_ok(), "sending traces blocked the request builder");
        drop(events_tx);
        while let Some(payload) = payloads_rx.recv().await {
            dispatched.push(payload);
        }
        builder.await.expect("the request builder should stop");
        assert_eq!((0..8).collect::<Vec<u32>>(), dispatched);
    }

    #[tokio::test]
    async fn sending_an_empty_batch_sends_nothing() {
        let (events_tx, mut events_rx) = mpsc::channel::<Vec<Trace>>(1);
        let (_payloads_tx, mut payloads_rx) = mpsc::channel::<u32>(1);

        send_traces(&events_tx, Vec::new(), &mut payloads_rx, |_| async {})
            .await
            .expect("an empty batch should succeed");

        assert!(events_rx.try_recv().is_err());
    }
}

#[cfg(test)]
mod route_trace_tests {
    use saluki_core::data_model::event::trace::{Span, TraceIngestInfo};
    use stringtheory::MetaString;

    use super::*;

    /// A resolver that holds every submitted trace, as a buffering resolver does while the container has no tags.
    #[derive(Default)]
    struct HoldingResolver {
        held: Vec<Trace>,
    }

    impl ContainerTagsResolver<Trace> for HoldingResolver {
        fn submit(
            &mut self, _container_id: &MetaString, item: Trace, _size: &dyn Fn(&Trace) -> usize,
            _now: std::time::Instant, _released: &mut Vec<Released<Trace>>,
        ) {
            self.held.push(item);
        }

        fn tick(&mut self, _now: std::time::Instant, _released: &mut Vec<Released<Trace>>) {}

        fn flush_all(&mut self, _released: &mut Vec<Released<Trace>>) {}

        fn has_pending(&self) -> bool {
            !self.held.is_empty()
        }
    }

    #[test]
    fn a_trace_loses_its_original_root_before_it_is_held_or_sent_on() {
        let mut resolver = HoldingResolver::default();
        let mut ready = Vec::new();
        let mut released = Vec::new();

        for container_id in ["cid-1", ""] {
            let span = Span::new("svc", "op", "res", "web", 1, 0, 0, 1000, 0);
            let mut trace = Trace::new(vec![span.clone()], TraceIngestInfo::Datadog);
            trace.original_root = Some(Box::new(span));
            trace.payload.container_id = MetaString::from(container_id);
            route_trace(
                trace,
                &mut resolver,
                false,
                &mut ready,
                &mut released,
                std::time::Instant::now(),
            );
        }

        assert_eq!(resolver.held.len(), 1);
        assert_eq!(ready.len(), 1);
        for trace in resolver.held.iter().chain(&ready) {
            assert!(trace.original_root.is_none());
        }
    }
}
