//! Datadog APM Stats encoder.

use async_trait::async_trait;
use datadog_protos::traces::{
    ClientGroupedStats as ProtoClientGroupedStats, ClientStatsBucket as ProtoClientStatsBucket,
    ClientStatsPayload as ProtoClientStatsPayload, StatsPayload as ProtoStatsPayload, Trilean,
};
use http::{uri::PathAndQuery, HeaderValue, Method, Uri};
use metrics::Counter;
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
    request_builder::{EndpointEncoder, FlushedRequest, RequestBuilder},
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
    mut stats_request_builder: RequestBuilder<StatsEndpointEncoder>, telemetry: ComponentTelemetry,
    payload_telemetry: StatsPayloadTelemetry, mut events_rx: Receiver<EventsBuffer>,
    payloads_tx: Sender<PayloadsBuffer>,
) -> Result<(), GenericError> {
    while let Some(event_buffer) = events_rx.recv().await {
        for trace_stats in event_buffer.into_events::<TraceStats>() {
            // The request builder is empty here, so it only gives the stats back if they can never fit in a request.
            let stats_counts = StatsCounts::from_trace_stats(&trace_stats);
            match stats_request_builder.encode(trace_stats).await {
                Ok(None) => payload_telemetry.track_stats(stats_counts),
                Ok(Some(_)) => {
                    error!("Stats do not fit in a request; dropping them.");
                    telemetry.events_dropped_encoder().increment(1);
                    continue;
                }
                Err(e) => {
                    error!(error = %e, "Failed to encode stats.");
                    telemetry.events_dropped_encoder().increment(1);
                    continue;
                }
            }

            for maybe_request in stats_request_builder.flush().await {
                match maybe_request {
                    Ok(FlushedRequest {
                        inputs,
                        uncompressed_len,
                        request,
                        ..
                    }) => {
                        payload_telemetry.track_payload(uncompressed_len);
                        let payload_meta = PayloadMetadata::from_event_count(inputs);
                        let http_payload = HttpPayload::new(payload_meta, request);
                        let payload = Payload::Http(http_payload);

                        payloads_tx
                            .send(payload)
                            .await
                            .map_err(|_| generic_error!("Failed to send payload to encoder."))?;
                    }
                    Err(e) if e.is_recoverable() => {
                        error!(error = %e, "Stats do not fit in a request once compressed; dropping them.");
                        telemetry.events_dropped_encoder().increment(1);
                    }
                    Err(e) => return Err(GenericError::from(e).context("Failed to flush request.")),
                }
            }
        }

        debug!("Processed event buffer.");
    }

    Ok(())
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
    type Input = TraceStats;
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
    use saluki_core::data_model::event::Event;
    use saluki_metrics::test::TestRecorder;
    use serde::Deserialize as _;
    use tokio::io::AsyncReadExt as _;

    use super::*;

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
                .encode(&TraceStats::new(Vec::new()), &mut buf)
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
                .encode(&TraceStats::new(Vec::new()).with_split_payload(is_split), &mut buf)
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
        let stats = TraceStats::new(vec![
            ClientStatsPayload::new("host", "env", "1.0.0").with_stats(vec![bucket])
        ]);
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

            let mut remaining = body.as_slice();
            let decoded = ProtoStatsPayload::deserialize(&mut rmp_serde::Deserializer::new(&mut remaining))
                .expect("body should hold a StatsPayload");
            assert!(
                remaining.is_empty(),
                "the request holds {} bytes after its first StatsPayload",
                remaining.len()
            );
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
        let metrics_builder = MetricsBuilder::default();
        let config = DatadogApmStatsEncoderConfiguration::new(AgentEnv::resolve(None, Some("prod"), &[], &[]));

        let mut request_builder = RequestBuilder::new(
            config.endpoint_encoder(),
            CompressionScheme::gzip_default(),
            RB_BUFFER_CHUNK_SIZE,
        )
        .await
        .expect("request builder should be created");
        // No gzip output fits in one byte.
        request_builder
            .with_len_limits(DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT, 1)
            .expect("limits should be valid");
        let (events_tx, events_rx) = mpsc::channel(1);
        let (payloads_tx, mut payloads_rx) = mpsc::channel(8);

        let mut events = EventsBuffer::default();
        assert!(events.try_push(Event::TraceStats(split_piece(0, 1))).is_none());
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

        assert!(payloads_rx.recv().await.is_none());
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
            .map(|stats| {
                let mut buf = Vec::new();
                config
                    .endpoint_encoder()
                    .encode(stats, &mut buf)
                    .expect("encode should succeed");
                buf.len() as u64
            })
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
