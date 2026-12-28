//! Datadog APM Stats encoder.

use std::mem;
use std::sync::Arc;

use async_trait::async_trait;
use datadog_protos::traces::{
    ClientGroupedStats as ProtoClientGroupedStats, ClientStatsBucket as ProtoClientStatsBucket,
    ClientStatsPayload as ProtoClientStatsPayload, StatsPayload as ProtoStatsPayload, Trilean,
};
use http::{uri::PathAndQuery, HeaderValue, Method, Request, Uri};
use metrics::Counter;
use saluki_common::buf::FrozenChunkedBytesBuffer;
use saluki_core::accounting::{MemoryBounds, MemoryBoundsBuilder};
use saluki_core::runtime;
use saluki_core::{
    components::{encoders::*, BuildContext},
    data_model::{
        event::{
            trace_stats::{ClientGroupedStats, ClientStatsBucket, ClientStatsPayload, TraceStats},
            EventType,
        },
        payload::{HttpPayload, Payload, PayloadMetadata, PayloadType},
    },
    observability::ComponentMetricsExt as _,
    topology::{EventsBuffer, PayloadsBuffer},
};
use saluki_env::{host::providers::BoxedHostProvider, EnvironmentProvider, HostProvider};
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use saluki_io::compression::CompressionScheme;
use saluki_metrics::MetricsBuilder;
use stringtheory::MetaString;
use tokio::{
    select,
    sync::mpsc::{self, Receiver, Sender},
};
use tracing::{debug, error};

use crate::common::datadog::{
    io::RB_BUFFER_CHUNK_SIZE,
    request_builder::{EndpointEncoder, FlushedRequest, RequestBuilder, RequestBuilderError},
    telemetry::ComponentTelemetry,
    DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT, DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT,
};
use crate::config::AgentEnv;

static CONTENT_TYPE_MSGPACK: HeaderValue = HeaderValue::from_static("application/msgpack");

/// Configuration for the Datadog APM Stats encoder.
pub struct DatadogApmStatsEncoderConfiguration {
    agent_hostname: Option<String>,
    agent_version: String,
    agent_env: AgentEnv,
}

impl DatadogApmStatsEncoderConfiguration {
    /// Creates a new `DatadogApmStatsEncoderConfiguration`.
    ///
    /// Each payload carries `agent_env` as its agent environment.
    pub fn new(agent_env: AgentEnv) -> Self {
        let app_details = saluki_metadata::get_app_details();
        Self {
            agent_hostname: None,
            agent_version: format!("agent-data-plane/{}", app_details.version().raw()),
            agent_env,
        }
    }

    /// Sets the agent hostname using the environment provider.
    pub async fn with_environment_provider<E>(mut self, environment_provider: E) -> Result<Self, GenericError>
    where
        E: EnvironmentProvider<Host = BoxedHostProvider>,
    {
        let host_provider = environment_provider.host();
        let hostname = host_provider.get_hostname().await?;
        self.agent_hostname = Some(hostname);
        Ok(self)
    }

    fn endpoint_encoder(&self) -> StatsEndpointEncoder {
        StatsEndpointEncoder::new(
            MetaString::from(self.agent_hostname.clone().unwrap_or_default()),
            MetaString::from(self.agent_version.clone()),
            self.agent_env.clone().into(),
        )
    }
}

#[async_trait]
impl EncoderBuilder for DatadogApmStatsEncoderConfiguration {
    fn input_event_type(&self) -> EventType {
        EventType::TraceStats
    }

    fn output_payload_type(&self) -> PayloadType {
        PayloadType::Http
    }

    async fn build(&self, context: BuildContext) -> Result<Box<dyn Encoder + Send>, GenericError> {
        let metrics_builder = MetricsBuilder::from_component_context(context.component_context());
        let telemetry = ComponentTelemetry::from_builder(&metrics_builder);
        let payload_telemetry = StatsPayloadTelemetry::from_builder(&metrics_builder);
        let compression_scheme = CompressionScheme::gzip_default();

        let stats_rb = RequestBuilder::new(self.endpoint_encoder(), compression_scheme, RB_BUFFER_CHUNK_SIZE).await?;

        Ok(Box::new(DatadogStats {
            stats_rb,
            telemetry,
            payload_telemetry,
        }))
    }
}

impl MemoryBounds for DatadogApmStatsEncoderConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder
            .minimum()
            .with_single_value::<DatadogStats>("component struct")
            .with_array::<EventsBuffer>("request builder events channel", 8)
            .with_array::<PayloadsBuffer>("request builder payloads channel", 8);

        builder.firm().with_single_value::<TraceStats>("stats re-encode buffer");
    }
}

pub struct DatadogStats {
    stats_rb: RequestBuilder<StatsEndpointEncoder>,
    telemetry: ComponentTelemetry,
    payload_telemetry: StatsPayloadTelemetry,
}

/// Telemetry for what the stats encoder writes into payloads.
struct StatsPayloadTelemetry {
    client_payloads: Counter,
    buckets: Counter,
    entries: Counter,
    bytes_uncompressed: Counter,
}

impl StatsPayloadTelemetry {
    fn from_builder(builder: &MetricsBuilder) -> Self {
        Self {
            client_payloads: builder.register_counter("component_stats_client_payloads_encoded_total"),
            buckets: builder.register_counter("component_stats_buckets_encoded_total"),
            entries: builder.register_counter("component_stats_entries_encoded_total"),
            bytes_uncompressed: builder.register_counter("component_bytes_uncompressed_total"),
        }
    }

    /// Tracks stats written into a payload.
    fn track_stats(&self, counts: StatsCounts) {
        self.client_payloads.increment(counts.client_payloads);
        self.buckets.increment(counts.buckets);
        self.entries.increment(counts.entries);
    }

    /// Tracks a flushed payload, given its size before compression.
    fn track_payload(&self, uncompressed_len: usize) {
        self.bytes_uncompressed.increment(uncompressed_len as u64);
    }
}

/// Client payloads, buckets, and grouped entries that stats add to a payload.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct StatsCounts {
    client_payloads: u64,
    buckets: u64,
    entries: u64,
}

impl StatsCounts {
    /// Counts the client payloads, buckets, and grouped entries of stats.
    fn from_trace_stats(stats: &TraceStats) -> Self {
        let client_payloads = stats.stats();
        let buckets = client_payloads.iter().flat_map(|client_payload| client_payload.stats());
        Self {
            client_payloads: client_payloads.len() as u64,
            buckets: buckets.clone().count() as u64,
            entries: buckets.map(|bucket| bucket.stats().len() as u64).sum(),
        }
    }
}

#[async_trait]
impl Encoder for DatadogStats {
    async fn run(mut self: Box<Self>, mut context: EncoderContext) -> Result<(), GenericError> {
        let Self {
            stats_rb,
            telemetry,
            payload_telemetry,
        } = *self;

        let mut health = context.take_health_handle();

        let (events_tx, events_rx) = mpsc::channel(8);
        let (payloads_tx, mut payloads_rx) = mpsc::channel(8);

        // Run our request builder task on the worker pool.
        //
        // The request builder task ignores the shutdown signal on purpose: it drains its incoming event buffer channel
        // until the channel closes, which is what guarantees every buffered metric is encoded and dispatched.
        let request_builder_fut = run_request_builder(stats_rb, telemetry, payload_telemetry, events_rx, payloads_tx);
        runtime::worker("request_builder", request_builder_fut)
            .on_runtime(context.topology_context().global_thread_pool().clone())
            .needed()
            .spawn();

        health.mark_ready();
        debug!("Datadog APM Stats encoder started.");

        loop {
            select! {
                biased;

                _ = health.live() => continue,
                maybe_payload = payloads_rx.recv() => match maybe_payload {
                    Some(payload) => {
                        if let Err(e) = context.dispatcher().dispatch(payload).await {
                            error!(error = %e, "Failed to dispatch payload.");
                        }
                    }
                    None => break,
                },
                maybe_event_buffer = context.events().next() => match maybe_event_buffer {
                    Some(event_buffer) => {
                        // Both channels between this task and the request builder task are bounded, and each task is
                        // the producer on one and the consumer on the other. The request builder task can send several
                        // payloads for one event buffer, and blocks once `payloads_tx` is full, so it never returns to
                        // receive from `events_rx`. Keep draining payloads while we wait for capacity on `events_tx`
                        // so that at least one of the two channels is always making progress.
                        let permit = loop {
                            select! {
                                biased;

                                permit = events_tx.reserve() => break permit
                                    .error_context("Failed to reserve capacity for event buffer.")?,
                                maybe_payload = payloads_rx.recv() => match maybe_payload {
                                    Some(payload) => {
                                        if let Err(e) = context.dispatcher().dispatch(payload).await {
                                            error!(error = %e, "Failed to dispatch payload.");
                                        }
                                    }

                                    // Our payloads channel is gone, which means our request builder task went away unexpectedly.
                                    None => return Err(generic_error!("Request builder task stopped before accepting event buffer.")),
                                }
                            }
                        };

                        permit.send(event_buffer);
                    }
                    None => break,
                },
            }
        }

        drop(events_tx);

        // Continue draining the payloads receiver until it is closed.
        while let Some(payload) = payloads_rx.recv().await {
            if let Err(e) = context.dispatcher().dispatch(payload).await {
                error!(error = %e, "Failed to dispatch payload.");
            }
        }

        // Draining `payloads_rx` to completion already implies the request builder finished: it owns the only sender,
        // so the channel only closes once that child's future has run to completion (or been dropped).
        debug!("Datadog APM Stats encoder stopped.");

        Ok(())
    }
}

/// Encodes each `TraceStats` into its own request and sends it at once.
///
/// Like the Agent, we send one `StatsPayload` per request: a reader decodes one MessagePack value from the body and
/// ignores the rest.
async fn run_request_builder(
    request_builder: RequestBuilder<StatsEndpointEncoder>, telemetry: ComponentTelemetry,
    payload_telemetry: StatsPayloadTelemetry, mut events_rx: Receiver<EventsBuffer>,
    payloads_tx: Sender<PayloadsBuffer>,
) -> Result<(), GenericError> {
    let mut sender = StatsRequestSender {
        request_builder,
        telemetry,
        payload_telemetry,
        payloads_tx,
    };

    while let Some(event_buffer) = events_rx.recv().await {
        for trace_stats in event_buffer.into_events::<TraceStats>() {
            sender.send(trace_stats).await?;
        }

        debug!("Processed event buffer.");
    }

    Ok(())
}

/// Encodes stats into requests and sends them to the encoder task.
///
/// Stats that exceed a request size limit go into two pieces with half of the groups each, and each piece gets another
/// try. A piece with one group that exceeds a limit is dropped.
struct StatsRequestSender {
    request_builder: RequestBuilder<StatsEndpointEncoder>,
    telemetry: ComponentTelemetry,
    payload_telemetry: StatsPayloadTelemetry,
    payloads_tx: Sender<PayloadsBuffer>,
}

impl StatsRequestSender {
    /// Sends stats in as many requests as they need.
    async fn send(&mut self, trace_stats: TraceStats) -> Result<(), GenericError> {
        let mut pieces = TraceStatsPieces::new(trace_stats);
        while let Some(piece) = pieces.remaining.pop() {
            self.send_piece(piece, &mut pieces).await?;
        }

        if let Some(e) = pieces.first_size_error {
            error!(
                groups_dropped = pieces.groups_dropped,
                error = %e,
                "Stats groups do not fit in a request on their own; dropping them."
            );
        }
        // The event counts as dropped once, no matter how many of its pieces are dropped.
        if pieces.dropped {
            self.telemetry.events_dropped_encoder().increment(1);
        }

        Ok(())
    }

    /// Encodes a piece of stats into a request and sends it.
    ///
    /// A piece that exceeds a size limit goes back to `pieces` to split.
    async fn send_piece(&mut self, piece: TraceStats, pieces: &mut TraceStatsPieces) -> Result<(), GenericError> {
        // The request builder lets go of its reference when the piece exceeds a size limit, so we get the piece back
        // without a copy.
        let piece = Arc::new(piece);
        let stats_counts = StatsCounts::from_trace_stats(&piece);

        // `encode` returns `Ok(None)` when the stats were written to the current request, and `Ok(Some(stats))`,
        // handing the stats back, when the current request has no room left for them. The request builder is empty
        // here, so `Ok(Some(_))` means the stats cannot fit even in a request of their own.
        match self.request_builder.encode(Arc::clone(&piece)).await {
            Ok(None) => {
                if let Some(size_error) = self.flush(stats_counts).await? {
                    pieces.split_or_drop(piece, stats_counts, size_error);
                }
            }
            Ok(Some(_)) => {
                error!("Stats do not fit in a request; dropping them.");
                pieces.dropped = true;
            }
            Err(e @ RequestBuilderError::InputExceedsUncompressedLimit { .. }) => {
                pieces.split_or_drop(piece, stats_counts, e);
            }
            Err(e) => {
                error!(error = %e, "Failed to encode stats.");
                pieces.dropped = true;
            }
        }

        Ok(())
    }

    /// Flushes the request builder and sends each request that it builds.
    ///
    /// `stats_counts` are the counts of the stats in the request builder. Returns the error for a request that is too
    /// large once compressed, if any.
    async fn flush(
        &mut self, stats_counts: StatsCounts,
    ) -> Result<Option<RequestBuilderError<StatsEndpointEncoder>>, GenericError> {
        let mut size_error = None;
        for maybe_request in self.request_builder.flush().await {
            match maybe_request {
                Ok(FlushedRequest {
                    inputs,
                    uncompressed_len,
                    request,
                    ..
                }) => {
                    self.send_request(stats_counts, inputs, uncompressed_len, request)
                        .await?;
                }
                Err(e @ RequestBuilderError::PayloadTooLarge { .. }) => size_error = Some(e),
                Err(e) => return Err(GenericError::from(e).context("Failed to flush request.")),
            }
        }

        Ok(size_error)
    }

    /// Tracks a request that carries stats, and sends it to the encoder task.
    async fn send_request(
        &self, stats_counts: StatsCounts, events: usize, uncompressed_len: usize,
        request: Request<FrozenChunkedBytesBuffer>,
    ) -> Result<(), GenericError> {
        self.payload_telemetry.track_stats(stats_counts);
        self.payload_telemetry.track_payload(uncompressed_len);
        let payload_meta = PayloadMetadata::from_event_count(events);
        let http_payload = HttpPayload::new(payload_meta, request);
        let payload = Payload::Http(http_payload);

        self.payloads_tx
            .send(payload)
            .await
            .map_err(|_| generic_error!("Failed to send payload to encoder."))
    }
}

/// The pieces of one `TraceStats` that are left to send, and a record of the pieces that are dropped.
struct TraceStatsPieces {
    /// The last piece is the next to send, so the pieces go out in the order of their groups.
    remaining: Vec<TraceStats>,
    groups_dropped: u64,
    first_size_error: Option<RequestBuilderError<StatsEndpointEncoder>>,
    dropped: bool,
}

impl TraceStatsPieces {
    fn new(trace_stats: TraceStats) -> Self {
        Self {
            remaining: vec![trace_stats],
            groups_dropped: 0,
            first_size_error: None,
            dropped: false,
        }
    }

    /// Splits a piece that exceeds a size limit into two pieces to send, or drops it if it has one group.
    fn split_or_drop(
        &mut self, piece: Arc<TraceStats>, stats_counts: StatsCounts,
        size_error: RequestBuilderError<StatsEndpointEncoder>,
    ) {
        let piece = Arc::unwrap_or_clone(piece);
        if stats_counts.entries > 1 {
            let (first, second) = split_trace_stats(piece, (stats_counts.entries / 2) as usize);
            self.remaining.push(second);
            self.remaining.push(first);
        } else {
            self.dropped = true;
            self.groups_dropped += stats_counts.entries;
            self.first_size_error.get_or_insert(size_error);
        }
    }
}

/// Splits stats into two pieces: the first `first_groups` groups, and the rest.
///
/// Both pieces keep the groups in their original order, and both are marked as split. A client payload or bucket that
/// has groups in both pieces appears in both pieces, with the same metadata.
fn split_trace_stats(mut stats: TraceStats, first_groups: usize) -> (TraceStats, TraceStats) {
    let mut remaining = first_groups;
    let mut first = Vec::new();
    let mut second = Vec::new();

    for mut client in mem::take(stats.stats_mut()) {
        let client_groups = client.stats().iter().map(|bucket| bucket.stats().len()).sum::<usize>();
        if remaining == 0 {
            second.push(client);
        } else if client_groups <= remaining {
            remaining -= client_groups;
            first.push(client);
        } else {
            let mut first_buckets = Vec::new();
            let mut second_buckets = Vec::new();
            for mut bucket in client.take_stats() {
                let bucket_groups = bucket.stats().len();
                if remaining == 0 {
                    second_buckets.push(bucket);
                } else if bucket_groups <= remaining {
                    remaining -= bucket_groups;
                    first_buckets.push(bucket);
                } else {
                    let mut groups = bucket.take_stats();
                    let second_groups = groups.split_off(remaining);
                    remaining = 0;
                    first_buckets.push(bucket.clone().with_stats(groups));
                    second_buckets.push(bucket.with_stats(second_groups));
                }
            }
            first.push(client.clone().with_stats(first_buckets));
            second.push(client.with_stats(second_buckets));
        }
    }

    (
        TraceStats::new(first).with_split_payload(true),
        TraceStats::new(second).with_split_payload(true),
    )
}

#[derive(Debug)]
struct StatsEndpointEncoder {
    agent_hostname: MetaString,
    agent_version: MetaString,
    agent_env: MetaString,
}

impl StatsEndpointEncoder {
    fn new(agent_hostname: MetaString, agent_version: MetaString, agent_env: MetaString) -> Self {
        Self {
            agent_hostname,
            agent_version,
            agent_env,
        }
    }

    fn to_proto_stats_payload(&self, stats: &TraceStats) -> ProtoStatsPayload {
        let mut payload = ProtoStatsPayload::new();
        payload.set_agentHostname(self.agent_hostname.to_string());
        payload.set_agentEnv(self.agent_env.to_string());
        payload.set_agentVersion(self.agent_version.to_string());
        payload.set_clientComputed(false);
        payload.set_splitPayload(stats.is_split_payload());
        payload.set_stats(stats.stats().iter().map(convert_client_stats_payload).collect());

        payload
    }
}

fn convert_client_stats_payload(client_payload: &ClientStatsPayload) -> ProtoClientStatsPayload {
    let mut proto_client = ProtoClientStatsPayload::new();
    proto_client.set_hostname(client_payload.hostname().to_string());
    proto_client.set_env(client_payload.env().to_string());
    proto_client.set_version(client_payload.version().to_string());
    proto_client.set_lang(client_payload.lang().to_string());
    proto_client.set_tracerVersion(client_payload.tracer_version().to_string());
    proto_client.set_runtimeID(client_payload.runtime_id().to_string());
    proto_client.set_sequence(client_payload.sequence());
    proto_client.set_agentAggregation(client_payload.agent_aggregation().to_string());
    proto_client.set_service(client_payload.service().to_string());
    proto_client.set_containerID(client_payload.container_id().to_string());
    proto_client.set_tags(client_payload.tags().into_iter().map(|s| s.to_string()).collect());
    proto_client.set_git_commit_sha(client_payload.git_commit_sha().to_string());
    proto_client.set_image_tag(client_payload.image_tag().to_string());
    proto_client.set_process_tags_hash(client_payload.process_tags_hash());
    proto_client.set_process_tags(client_payload.process_tags().to_string());
    proto_client.set_stats(client_payload.stats().iter().map(convert_client_stats_bucket).collect());
    proto_client
}

fn convert_client_stats_bucket(bucket: &ClientStatsBucket) -> ProtoClientStatsBucket {
    let mut proto_bucket = ProtoClientStatsBucket::new();
    proto_bucket.set_start(bucket.start());
    proto_bucket.set_duration(bucket.duration());
    proto_bucket.set_agentTimeShift(bucket.agent_time_shift());
    proto_bucket.set_stats(bucket.stats().iter().map(convert_client_grouped_stats).collect());
    proto_bucket
}

fn convert_client_grouped_stats(grouped: &ClientGroupedStats) -> ProtoClientGroupedStats {
    let mut proto_grouped = ProtoClientGroupedStats::new();
    proto_grouped.set_service(grouped.service().to_string());
    proto_grouped.set_name(grouped.name().to_string());
    proto_grouped.set_resource(grouped.resource().to_string());
    proto_grouped.set_HTTP_status_code(grouped.http_status_code());
    proto_grouped.set_type(grouped.span_type().to_string());
    proto_grouped.set_DB_type(grouped.db_type().to_string());
    proto_grouped.set_hits(grouped.hits());
    proto_grouped.set_errors(grouped.errors());
    proto_grouped.set_duration(grouped.duration());
    proto_grouped.set_okSummary(grouped.ok_summary().to_vec());
    proto_grouped.set_errorSummary(grouped.error_summary().to_vec());
    proto_grouped.set_synthetics(grouped.synthetics());
    proto_grouped.set_topLevelHits(grouped.top_level_hits());
    proto_grouped.set_span_kind(grouped.span_kind().to_string());
    proto_grouped.set_peer_tags(grouped.peer_tags().iter().map(|s| s.to_string()).collect());
    proto_grouped.set_is_trace_root(match grouped.is_trace_root() {
        None => Trilean::NOT_SET,
        Some(true) => Trilean::TRUE,
        Some(false) => Trilean::FALSE,
    });
    proto_grouped.set_GRPC_status_code(grouped.grpc_status_code().to_string());
    proto_grouped.set_HTTP_method(grouped.http_method().to_string());
    proto_grouped.set_HTTP_endpoint(grouped.http_endpoint().to_string());
    proto_grouped.set_service_source(grouped.service_source().to_string());
    proto_grouped.set_additional_metric_tags(grouped.additional_metric_tags().iter().map(|s| s.to_string()).collect());
    proto_grouped
}

/// Error type for stats encoding.
#[derive(Debug)]
pub struct StatsEncodeError(rmp_serde::encode::Error);

impl std::fmt::Display for StatsEncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "failed to encode stats as MessagePack: {}", self.0)
    }
}

impl std::error::Error for StatsEncodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

impl EndpointEncoder for StatsEndpointEncoder {
    type Input = Arc<TraceStats>;
    type EncodeError = StatsEncodeError;

    fn encoder_name() -> &'static str {
        "stats"
    }

    fn compressed_size_limit(&self) -> usize {
        DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT
    }

    fn uncompressed_size_limit(&self) -> usize {
        DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT
    }

    fn encode(&mut self, stats: &Self::Input, buffer: &mut Vec<u8>) -> Result<(), Self::EncodeError> {
        let payload = self.to_proto_stats_payload(stats);
        rmp_serde::encode::write_named(buffer, &payload).map_err(StatsEncodeError)?;
        Ok(())
    }

    fn endpoint_uri(&self) -> Uri {
        PathAndQuery::from_static("/api/v0.2/stats").into()
    }

    fn endpoint_method(&self) -> Method {
        Method::POST
    }

    fn content_type(&self) -> HeaderValue {
        CONTENT_TYPE_MSGPACK.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use async_compression::tokio::bufread::GzipDecoder;
    use http_body_util::BodyExt as _;
    use saluki_core::components::test_util::TestComponentDriver;
    use saluki_core::data_model::{event::Event, tags::TagSet};
    use saluki_metrics::test::TestRecorder;
    use serde::Deserialize as _;
    use tokio::io::AsyncReadExt as _;

    use super::*;

    /// A request body that the stats encoder sends.
    struct SentBody {
        compressed_len: usize,
        body: Vec<u8>,
    }

    /// Encodes stats as one MessagePack value, without compression.
    fn encode_uncompressed(stats: &TraceStats) -> Vec<u8> {
        let mut buf = Vec::new();
        DatadogApmStatsEncoderConfiguration::new(AgentEnv::resolve(None, Some("prod"), &[], &[]))
            .endpoint_encoder()
            .encode(&Arc::new(stats.clone()), &mut buf)
            .expect("encode should succeed");
        buf
    }

    /// Collects and decompresses the body of a stats payload.
    async fn decompress_body(payload: Payload) -> SentBody {
        let (_, request) = payload
            .try_into_http_payload()
            .expect("stats are sent over HTTP")
            .into_parts();
        let compressed = request
            .into_body()
            .collect()
            .await
            .expect("body should collect")
            .to_bytes();
        let mut body = Vec::new();
        GzipDecoder::new(compressed.as_ref())
            .read_to_end(&mut body)
            .await
            .expect("body should decompress");
        SentBody {
            compressed_len: compressed.len(),
            body,
        }
    }

    /// Decodes a request body, and checks that it holds one `StatsPayload` and nothing after it.
    #[track_caller]
    fn decode_only_stats_payload(body: &[u8]) -> ProtoStatsPayload {
        let mut remaining = body;
        let decoded = ProtoStatsPayload::deserialize(&mut rmp_serde::Deserializer::new(&mut remaining))
            .expect("body should hold a StatsPayload");
        assert!(
            remaining.is_empty(),
            "the request holds {} bytes after its first StatsPayload",
            remaining.len()
        );
        decoded
    }

    /// Lists each group of a payload with the metadata of its client payload and bucket, in order.
    fn group_rows(
        mut payload: ProtoStatsPayload,
    ) -> Vec<(ProtoClientStatsPayload, ProtoClientStatsBucket, ProtoClientGroupedStats)> {
        let mut rows = Vec::new();
        for mut client in payload.take_stats() {
            for mut bucket in client.take_stats() {
                for group in bucket.take_stats() {
                    rows.push((client.clone(), bucket.clone(), group));
                }
            }
        }
        rows
    }

    /// Sends one event buffer of stats through the request builder with the given size limits, and returns the bodies
    /// of its requests in order.
    async fn send_with_len_limits(
        all_stats: Vec<TraceStats>, uncompressed_len_limit: usize, compressed_len_limit: usize,
    ) -> Vec<SentBody> {
        let metrics_builder = MetricsBuilder::default();
        let config = DatadogApmStatsEncoderConfiguration::new(AgentEnv::resolve(None, Some("prod"), &[], &[]));
        let mut request_builder = RequestBuilder::new(
            config.endpoint_encoder(),
            CompressionScheme::gzip_default(),
            RB_BUFFER_CHUNK_SIZE,
        )
        .await
        .expect("request builder should be created");
        request_builder
            .with_len_limits(uncompressed_len_limit, compressed_len_limit)
            .expect("limits should be valid");
        let (events_tx, events_rx) = mpsc::channel(1);
        let (payloads_tx, mut payloads_rx) = mpsc::channel(8);

        let mut events = EventsBuffer::default();
        for stats in all_stats {
            assert!(events.try_push(Event::TraceStats(stats)).is_none());
        }
        events_tx.send(events).await.expect("events should be sent");
        drop(events_tx);

        // The request builder can send more payloads than the channel holds, so drain it while the builder runs.
        let drain_payloads = async {
            let mut payloads = Vec::new();
            while let Some(payload) = payloads_rx.recv().await {
                payloads.push(payload);
            }
            payloads
        };
        let (result, payloads) = tokio::join!(
            run_request_builder(
                request_builder,
                ComponentTelemetry::from_builder(&metrics_builder),
                StatsPayloadTelemetry::from_builder(&metrics_builder),
                events_rx,
                payloads_tx,
            ),
            drain_payloads
        );
        result.expect("request builder should run to completion");

        let mut bodies = Vec::new();
        for payload in payloads {
            bodies.push(decompress_body(payload).await);
        }
        bodies
    }

    /// Returns `len` hexadecimal digits from a fixed seed. Gzip compresses them to about half of their size.
    fn noise(seed: u64, len: usize) -> String {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                char::from_digit((state % 16) as u32, 16).expect("digit should be below 16")
            })
            .collect()
    }

    /// Builds stats with 12 groups in three buckets of two client payloads. Each group holds about 1,700 bytes of
    /// peer tags, and gzip compresses them to about half of their size.
    ///
    /// The midpoint of the groups is inside the second bucket of the first client payload.
    fn large_stats() -> TraceStats {
        let mut next_group = 0;
        let mut bucket = |start: u64, groups: usize| {
            let stats = (0..groups)
                .map(|_| {
                    next_group += 1;
                    let peer_tags = (0..8)
                        .map(|tag| MetaString::from(format!("peer.service:{}", noise(next_group * 8 + tag, 200))))
                        .collect();
                    ClientGroupedStats::new("svc", "op", format!("res-{next_group}")).with_peer_tags(peer_tags)
                })
                .collect();
            ClientStatsBucket::new(start, 10_000_000_000, stats).with_agent_time_shift(-(start as i64))
        };
        let first_buckets = vec![bucket(1000, 3), bucket(2000, 5)];
        let second_buckets = vec![bucket(3000, 4)];

        let client = |hostname: &str, sequence: u64| {
            ClientStatsPayload::new(hostname, "env", "1.0.0")
                .with_lang("go")
                .with_tracer_version("v2.0.0")
                .with_runtime_id(format!("runtime-{sequence}"))
                .with_sequence(sequence)
                .with_container_id("container")
                .with_tags(TagSet::from_iter(["team:core".into()]))
                .with_git_commit_sha("abc123")
                .with_image_tag("v1")
                .with_process_tags_hash(42)
                .with_process_tags("entrypoint.name:app")
        };
        TraceStats::new(vec![
            client("host-a", 7).with_stats(first_buckets),
            client("host-b", 8).with_stats(second_buckets),
        ])
    }

    /// Lists the groups of the bodies in order, and checks that each body is marked as split.
    #[track_caller]
    fn split_group_rows(
        bodies: &[SentBody],
    ) -> Vec<(ProtoClientStatsPayload, ProtoClientStatsBucket, ProtoClientGroupedStats)> {
        let mut rows = Vec::new();
        for sent in bodies {
            let payload = decode_only_stats_payload(&sent.body);
            assert!(payload.splitPayload(), "every piece is marked as split");
            rows.extend(group_rows(payload));
        }
        rows
    }

    #[tokio::test]
    async fn stats_too_large_once_compressed_go_in_several_requests() {
        const COMPRESSED_LIMIT: usize = 4096;

        let stats = large_stats();
        let whole = send_with_len_limits(
            vec![stats.clone()],
            DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT,
            DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT,
        )
        .await;
        assert_eq!(whole.len(), 1);
        assert!(
            whole[0].compressed_len > COMPRESSED_LIMIT,
            "the stats fit in one request"
        );

        let bodies = send_with_len_limits(
            vec![stats.clone()],
            DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT,
            COMPRESSED_LIMIT,
        )
        .await;
        assert!(bodies.len() > 1, "the stats go in {} request(s)", bodies.len());
        for sent in &bodies {
            assert!(sent.compressed_len <= COMPRESSED_LIMIT);
        }
        assert_eq!(
            split_group_rows(&bodies),
            group_rows(decode_only_stats_payload(&encode_uncompressed(&stats)))
        );
    }

    #[tokio::test]
    async fn stats_too_large_before_compression_go_in_several_requests() {
        const UNCOMPRESSED_LIMIT: usize = 5000;

        // The compressed limit is far above the size of all the stats, so only the uncompressed limit can split them.
        let stats = large_stats();
        assert!(encode_uncompressed(&stats).len() > UNCOMPRESSED_LIMIT);
        let bodies = send_with_len_limits(
            vec![stats.clone()],
            UNCOMPRESSED_LIMIT,
            DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT,
        )
        .await;
        assert!(bodies.len() > 1, "the stats go in {} request(s)", bodies.len());
        for sent in &bodies {
            assert!(sent.body.len() <= UNCOMPRESSED_LIMIT);
        }
        assert_eq!(
            split_group_rows(&bodies),
            group_rows(decode_only_stats_payload(&encode_uncompressed(&stats)))
        );
    }

    #[tokio::test]
    async fn only_the_groups_too_large_on_their_own_are_dropped() {
        const UNCOMPRESSED_LIMIT: usize = 1024;

        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let groups = (0..5)
            .map(|i| match i {
                1 | 3 => ClientGroupedStats::new("svc", "op", "x".repeat(2 * UNCOMPRESSED_LIMIT)),
                _ => ClientGroupedStats::new("svc", "op", format!("res-{i}")),
            })
            .collect();
        let oversized = TraceStats::new(vec![ClientStatsPayload::new("host", "env", "1.0.0")
            .with_stats(vec![ClientStatsBucket::new(1000, 10_000_000_000, groups)])]);
        let next = TraceStats::new(vec![make_client_payload(&[2])]);

        let bodies = send_with_len_limits(
            vec![oversized.clone(), next.clone()],
            UNCOMPRESSED_LIMIT,
            DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT,
        )
        .await;

        let (next_body, oversized_bodies) = bodies.split_last().expect("the encoder sends requests");
        assert_eq!(next_body.body, encode_uncompressed(&next));

        let mut expected = group_rows(decode_only_stats_payload(&encode_uncompressed(&oversized)));
        expected.remove(3);
        expected.remove(1);
        assert_eq!(split_group_rows(oversized_bodies), expected);

        // The encoder drops two groups of one event, so it counts one dropped event.

        assert_eq!(
            recorder.counter((
                "component_events_dropped_total",
                &[("intentional", "false"), ("drop_reason", "encoder_failure")][..],
            )),
            Some(1)
        );
        assert_eq!(recorder.counter("component_stats_entries_encoded_total"), Some(5));
    }

    #[tokio::test]
    async fn stats_that_fit_go_in_one_request_unchanged() {
        let all_stats = [false, true]
            .map(|is_split| TraceStats::new(vec![make_client_payload(&[2, 3])]).with_split_payload(is_split));
        let bodies = send_with_len_limits(
            all_stats.to_vec(),
            DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT,
            DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT,
        )
        .await;

        let bodies = bodies.into_iter().map(|sent| sent.body).collect::<Vec<_>>();
        assert_eq!(bodies, all_stats.iter().map(encode_uncompressed).collect::<Vec<_>>());
    }

    #[test]
    fn stats_payload_agent_env_is_the_agent_env() {
        // The encoder sends the resolved agent environment unchanged: one that normalizes to empty does not become
        // `none`.
        let cases = [
            (AgentEnv::resolve(None, Some("Prod"), &[], &[]), "prod"),
            (AgentEnv::resolve(Some("!!!"), None, &[], &[]), ""),
        ];
        for (agent_env, expected) in cases {
            let config = DatadogApmStatsEncoderConfiguration::new(agent_env);
            let mut buf = Vec::new();
            config
                .endpoint_encoder()
                .encode(&Arc::new(TraceStats::new(Vec::new())), &mut buf)
                .expect("encode should succeed");

            let payload: ProtoStatsPayload = rmp_serde::from_slice(&buf).expect("StatsPayload should decode");
            assert_eq!(payload.agentEnv(), expected);
        }
    }

    #[test]
    fn stats_payload_split_flag_follows_trace_stats() {
        for is_split in [false, true] {
            let config = DatadogApmStatsEncoderConfiguration::new(AgentEnv::resolve(None, Some("prod"), &[], &[]));
            let mut buf = Vec::new();
            config
                .endpoint_encoder()
                .encode(
                    &Arc::new(TraceStats::new(Vec::new()).with_split_payload(is_split)),
                    &mut buf,
                )
                .expect("encode should succeed");

            let payload: ProtoStatsPayload = rmp_serde::from_slice(&buf).expect("StatsPayload should decode");
            assert_eq!(payload.splitPayload(), is_split);
        }
    }

    #[test]
    fn grouped_stats_carry_the_service_source_and_additional_metric_tags_under_the_stats_wire_keys() {
        // The stats protocol names the service source key `srv_src`, not `ServiceSource`.
        let grouped = ClientGroupedStats::new("svc", "op", "res")
            .with_service_source("m")
            .with_additional_metric_tags(vec![MetaString::from("aas.site.name:a"), MetaString::from("k:v")]);
        let bucket = ClientStatsBucket::new(1000, 10_000_000_000, vec![grouped]);
        let stats = Arc::new(TraceStats::new(vec![
            ClientStatsPayload::new("host", "env", "1.0.0").with_stats(vec![bucket])
        ]));
        let config = DatadogApmStatsEncoderConfiguration::new(AgentEnv::resolve(None, Some("prod"), &[], &[]));
        let mut buf = Vec::new();
        config
            .endpoint_encoder()
            .encode(&stats, &mut buf)
            .expect("encode should succeed");

        let contains = |needle: &[u8]| buf.windows(needle.len()).any(|window| window == needle);
        assert!(contains(b"srv_src"), "the payload names the key `srv_src`");
        assert!(
            !contains(b"ServiceSource"),
            "the payload does not name the key `ServiceSource`"
        );
        assert!(contains(b"AdditionalMetricTags"), "the payload names the Agent's key");

        let payload: ProtoStatsPayload = rmp_serde::from_slice(&buf).expect("StatsPayload should decode");
        let decoded = &payload.stats()[0].stats()[0].stats()[0];
        assert_eq!(decoded.service_source(), "m");
        assert_eq!(decoded.additional_metric_tags(), ["aas.site.name:a", "k:v"]);
    }

    fn make_client_payload(entries_per_bucket: &[usize]) -> ClientStatsPayload {
        let buckets = entries_per_bucket
            .iter()
            .map(|&entries| {
                let stats = (0..entries)
                    .map(|i| ClientGroupedStats::new("svc", "op", format!("res-{i}")))
                    .collect();
                ClientStatsBucket::new(1000, 10_000_000_000, stats)
            })
            .collect();
        ClientStatsPayload::new("host", "env", "1.0.0").with_stats(buckets)
    }

    #[test]
    fn stats_counts_count_client_payloads_buckets_and_entries() {
        let stats = TraceStats::new(vec![make_client_payload(&[2, 3]), make_client_payload(&[1])]);
        assert_eq!(
            StatsCounts::from_trace_stats(&stats),
            StatsCounts {
                client_payloads: 2,
                buckets: 3,
                entries: 6,
            }
        );
        assert_eq!(
            StatsCounts::from_trace_stats(&TraceStats::new(Vec::new())),
            StatsCounts::default()
        );
    }

    /// Builds one `TraceStats` with `groups` groups, named by the piece and their number.
    fn split_piece(piece: usize, groups: usize) -> TraceStats {
        let stats = (0..groups)
            .map(|group| ClientGroupedStats::new("svc", "op", format!("piece-{piece}-group-{group}")))
            .collect();
        let payload = ClientStatsPayload::new("host", "env", "1.0.0").with_stats(vec![ClientStatsBucket::new(
            1000,
            10_000_000_000,
            stats,
        )]);
        TraceStats::new(vec![payload]).with_split_payload(true)
    }

    // The Agent sends each `StatsPayload` of a split flush in its own request:
    // https://github.com/DataDog/datadog-agent/blob/92824ec3d3f4a4c5b0926452999a39df5b4eb850/pkg/trace/writer/stats.go#L245-L265
    #[tokio::test]
    async fn every_group_decodes_from_the_request_that_carries_it() {
        const PIECES: usize = 3;
        const GROUPS_PER_PIECE: usize = 2;

        let config = DatadogApmStatsEncoderConfiguration::new(AgentEnv::resolve(None, Some("prod"), &[], &[]));
        let (encoder, mut payloads) = TestComponentDriver::encoder(config)
            .await
            .expect("stats encoder should build");
        // The pieces of one split flush reach the encoder together.
        encoder
            .send_events((0..PIECES).map(|piece| Event::TraceStats(split_piece(piece, GROUPS_PER_PIECE))))
            .await;
        encoder.shutdown().await.expect("stats encoder should stop cleanly");

        let mut resources = Vec::new();
        for payload in payloads.collect().await {
            let decoded = decode_only_stats_payload(&decompress_body(payload).await.body);
            assert!(
                decoded.splitPayload(),
                "every payload of a split flush is marked as split"
            );
            for client in decoded.stats() {
                for bucket in client.stats() {
                    resources.extend(bucket.stats().iter().map(|group| group.resource().to_string()));
                }
            }
        }

        resources.sort();
        let expected = (0..PIECES)
            .flat_map(|piece| (0..GROUPS_PER_PIECE).map(move |group| format!("piece-{piece}-group-{group}")))
            .collect::<Vec<_>>();
        assert_eq!(resources, expected);
    }

    // Each event buffer below goes on the encoder's input before the encoder runs. On this single-threaded runtime, the
    // encoder hands event buffers to the request builder task until that channel is full. At the same time, the request
    // builder task fills the payloads channel from the first event buffer. That buffer holds more stats than both
    // channels together.
    #[tokio::test]
    async fn encoder_does_not_deadlock_when_one_event_buffer_fills_the_payloads_channel() {
        const FIRST_BUFFER_STATS: usize = 64;
        const LATER_BUFFERS: usize = 16;

        let config = DatadogApmStatsEncoderConfiguration::new(AgentEnv::resolve(None, Some("prod"), &[], &[]));
        let (encoder, mut payloads) = TestComponentDriver::options()
            .with_wait_timeout(Duration::from_secs(2))
            .encoder(config)
            .await
            .expect("stats encoder should build");

        let mut first_buffer = EventsBuffer::default();
        for piece in 0..FIRST_BUFFER_STATS {
            assert!(first_buffer
                .try_push(Event::TraceStats(split_piece(piece, 1)))
                .is_none());
        }
        encoder.send(first_buffer).await;
        for piece in 0..LATER_BUFFERS {
            encoder.send_event(Event::TraceStats(split_piece(piece, 1))).await;
        }

        // Each stats goes in its own request.
        for _ in 0..FIRST_BUFFER_STATS + LATER_BUFFERS {
            assert!(payloads.next().await.is_some(), "the encoder stopped early");
        }
        encoder.shutdown().await.expect("stats encoder should stop cleanly");
    }

    #[tokio::test]
    async fn request_builder_counts_stats_too_large_once_compressed_as_dropped() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        // No gzip output fits in one byte.
        let bodies = send_with_len_limits(vec![split_piece(0, 1)], DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT, 1).await;

        assert!(bodies.is_empty());
        assert_eq!(
            recorder.counter((
                "component_events_dropped_total",
                &[("intentional", "false"), ("drop_reason", "encoder_failure")][..],
            )),
            Some(1)
        );
    }

    #[tokio::test]
    async fn request_builder_tracks_written_stats_and_uncompressed_bytes() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let metrics_builder = MetricsBuilder::default();
        let config = DatadogApmStatsEncoderConfiguration::new(AgentEnv::resolve(None, Some("prod"), &[], &[]));

        let all_stats = vec![
            TraceStats::new(vec![make_client_payload(&[2, 3]), make_client_payload(&[1])]),
            TraceStats::new(vec![make_client_payload(&[4])]),
        ];

        // Without compression or framing, the payloads before compression add up to all stats encoded.
        let expected_uncompressed_len = all_stats
            .iter()
            .map(|stats| encode_uncompressed(stats).len() as u64)
            .sum::<u64>();

        let request_builder = RequestBuilder::new(
            config.endpoint_encoder(),
            CompressionScheme::noop(),
            RB_BUFFER_CHUNK_SIZE,
        )
        .await
        .expect("request builder should be created");
        let (events_tx, events_rx) = mpsc::channel(1);
        let (payloads_tx, mut payloads_rx) = mpsc::channel(8);

        let mut events = EventsBuffer::default();
        for stats in all_stats {
            assert!(events.try_push(Event::TraceStats(stats)).is_none());
        }
        events_tx.send(events).await.expect("events should be sent");
        drop(events_tx);

        run_request_builder(
            request_builder,
            ComponentTelemetry::from_builder(&metrics_builder),
            StatsPayloadTelemetry::from_builder(&metrics_builder),
            events_rx,
            payloads_tx,
        )
        .await
        .expect("request builder should run to completion");

        let mut payloads = 0;
        while payloads_rx.recv().await.is_some() {
            payloads += 1;
        }
        assert_eq!(payloads, 2);

        assert_eq!(
            recorder.counter("component_stats_client_payloads_encoded_total"),
            Some(3)
        );
        assert_eq!(recorder.counter("component_stats_buckets_encoded_total"), Some(4));
        assert_eq!(recorder.counter("component_stats_entries_encoded_total"), Some(10));
        assert_eq!(
            recorder.counter("component_bytes_uncompressed_total"),
            Some(expected_uncompressed_len)
        );
    }
}
