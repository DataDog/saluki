use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Bytes;
use otlp_protos::opentelemetry::proto::collector::logs::v1::ExportLogsServiceRequest;
use otlp_protos::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceRequest;
use otlp_protos::opentelemetry::proto::collector::trace::v1::ExportTraceServiceRequest;
use otlp_protos::opentelemetry::proto::trace::v1::ResourceSpans as OtlpResourceSpans;
use prost::{DecodeError, Message};
use saluki_common::collections::FastHashSet;
use saluki_core::{
    accounting::{MemoryBounds, MemoryBoundsBuilder},
    components::{
        sources::{Source, SourceBuilder, SourceContext},
        BuildContext, ComponentContext,
    },
    data_model::{
        event::{Event, EventType},
        tags::{SharedTagSet, TagSet},
    },
    observability::ComponentMetricsExt as _,
    runtime,
    topology::{interconnect::BufferedDispatcher, EventsBuffer, OutputDefinition},
};
use saluki_env::WorkloadProvider;
use saluki_error::{generic_error, GenericError};
use saluki_io::net::{server::http::Http2Config, ListenAddress};
use saluki_metrics::MetricsBuilder;
use serde::de::DeserializeOwned;
use stringtheory::MetaString;
use tokio::pin;
use tokio::select;
use tokio::sync::mpsc;
use tokio::time::{interval, sleep_until, Instant, MissedTickBehavior};
use tracing::{debug, error};

use crate::common::otlp::{
    bad_request::BadRequestError,
    build_metrics,
    encoding::Encoding,
    handler_error::OtlpHandlerError,
    proxy::{OtlpProxy, OtlpProxyDestinations},
    receiver::OtlpReceiver,
    traces::{translator::OtlpTracesSettings, validate::validate_trace_ids},
    unavailable::UnavailableError,
    CorsConfiguration, Metrics, OtlpHandler, OtlpRoute, OtlpRoutes, OtlpServerConfiguration, OtlpTlsConfiguration,
};

mod debug_output;
mod logs;
mod metrics;
mod resolver;
use datadog_agent_apm::semantics::SemanticRegistryProvider;

use self::debug_output::OtlpDebugOutput;
pub use self::debug_output::OtlpDebugVerbosity;
pub use self::logs::batcher::OtlpLogsBatchSettings;
use self::logs::batcher::{LogsBatch, LogsBatcher};
use self::logs::render::{CONTENT_BUFFER_RETENTION_LIMIT_BYTES, CONTENT_FIELDS_RETENTION_LIMIT_BYTES};
use self::logs::sending_queue::{LogsSendingQueue, QueuedLogs, LOGS_SENDING_QUEUE_MAX_REQUESTS};
pub use self::logs::translator::OtlpLogsSettings;
use self::logs::translator::OtlpLogsTranslator;
pub use self::metrics::config::{
    CumulativeMonotonicMode, HistogramMode, InitialCumulativeMonotonicValue, OtlpMetricsSettings, SummaryMode,
};
use self::metrics::translator::OtlpMetricsTranslator;
use self::resolver::build_context_resolver;
pub use self::resolver::OtlpContextSettings;
use crate::common::otlp::origin::OtlpOriginTagResolver;
use crate::common::otlp::traces::translator::OtlpTracesTranslator;

/// Parses `otlp_config.metrics.tags` into a set of tags added to every emitted metric.
///
/// The value is a comma-separated list. An empty configuration yields no tags. The function trims each token and drops
/// empty tokens.
fn parse_configured_metric_tags(raw: &str) -> SharedTagSet {
    let mut tags = TagSet::default();
    for tag in raw.split(',') {
        let tag = tag.trim();
        if !tag.is_empty() {
            tags.insert_tag(tag);
        }
    }
    tags.into_shared()
}

/// Applies resolved static tags using replacement semantics.
fn apply_static_metric_tags(metrics: &mut OtlpMetricsSettings, static_tags: Vec<String>) {
    if !static_tags.is_empty() {
        metrics.tags = static_tags.join(",");
    }
}

/// Configuration for the OTLP source.
pub struct OtlpConfiguration {
    /// Hostname of metrics and traces whose resource carries none.
    pub default_hostname: MetaString,

    /// Receiver settings.
    pub receiver: OtlpReceiver,

    /// How the source serves each signal.
    ///
    /// The source doesn't process a proxied signal: it streams its requests to `proxy_destinations`.
    pub routes: OtlpRoutes,

    /// Upstream OTLP receivers of the proxied signals.
    ///
    /// Required when a signal is proxied.
    pub proxy_destinations: Option<OtlpProxyDestinations>,

    /// Metrics translation settings.
    ///
    /// The source checks them only when it translates metrics.
    pub metrics: OtlpMetricsSettings,

    /// Logs translation settings.
    pub logs: OtlpLogsSettings,

    /// Settings of the batcher that groups OTLP logs before translation.
    ///
    /// Required when logs are internal.
    pub logs_batch: Option<OtlpLogsBatchSettings>,

    /// Trace translation settings.
    pub traces: OtlpTracesSettings,

    /// Context resolver settings.
    pub contexts: OtlpContextSettings,

    /// How much detail to log about each OTLP export request received.
    pub debug_verbosity: OtlpDebugVerbosity,

    /// Maximum length of a span's resource name, in bytes.
    ///
    /// Resource names longer than this limit are truncated to the limit, on a UTF-8 boundary. If set to `0`, every
    /// resource name is truncated to an empty string. Use `usize::MAX` to never truncate them.
    pub max_resource_len: usize,

    /// Supplies attribute mappings for registry-based trace lookups.
    ///
    /// Pass a subscribed provider to receive remote mapping updates. The translator reads one registry snapshot per
    /// `ResourceSpans` batch, so an update cannot change mappings midway through that batch. Metrics and logs are
    /// unaffected.
    pub semantic_registry: SemanticRegistryProvider,

    /// Workload provider to utilize for origin detection/enrichment.
    pub workload_provider: Arc<dyn WorkloadProvider + Send + Sync>,
}

impl OtlpConfiguration {
    /// Replaces the configured metric tags when static tags are required.
    pub fn with_static_metric_tags(mut self, static_tags: Vec<String>) -> Self {
        apply_static_metric_tags(&mut self.metrics, static_tags);
        self
    }

    fn traces_translator(&self, origin_tag_resolver: OtlpOriginTagResolver) -> OtlpTracesTranslator {
        OtlpTracesTranslator::new(
            self.traces.clone(),
            self.max_resource_len,
            self.semantic_registry.clone(),
            origin_tag_resolver,
        )
        .with_default_hostname(self.default_hostname.clone())
    }

    /// Builds the logs translator from the logs settings.
    fn logs_translator(&self, origin_tag_resolver: OtlpOriginTagResolver) -> OtlpLogsTranslator {
        OtlpLogsTranslator::new(self.logs.clone(), origin_tag_resolver)
    }

    fn metrics_translator_config(&self) -> metrics::config::OtlpMetricsTranslatorConfig {
        metrics::config::OtlpMetricsTranslatorConfig::from_settings(&self.metrics)
    }

    /// Builds the metrics translator.
    ///
    /// Fails if the metrics settings are invalid.
    fn metrics_translator(
        &self, context: &ComponentContext, origin_tag_resolver: OtlpOriginTagResolver,
    ) -> Result<OtlpMetricsTranslator, GenericError> {
        let context_resolver = build_context_resolver(&self.contexts, context)?;

        OtlpMetricsTranslator::new(
            self.metrics_translator_config(),
            self.default_hostname.clone(),
            context_resolver,
            origin_tag_resolver,
            parse_configured_metric_tags(&self.metrics.tags),
            metrics::telemetry::OtlpMetricsTranslatorMetrics::from_component_context(context),
        )
    }
}

#[async_trait]
impl SourceBuilder for OtlpConfiguration {
    fn outputs(&self) -> &[OutputDefinition<EventType>] {
        static OUTPUTS: LazyLock<Vec<OutputDefinition<EventType>>> = LazyLock::new(|| {
            vec![
                OutputDefinition::named_output("metrics", EventType::Metric),
                OutputDefinition::named_output("logs", EventType::Log),
                OutputDefinition::named_output("traces", EventType::Trace),
            ]
        });

        &OUTPUTS
    }

    async fn build(&self, context: BuildContext) -> Result<Box<dyn Source + Send>, GenericError> {
        if self.routes == OtlpRoutes::ALL_DISABLED {
            return Err(generic_error!(
                "Every OTLP signal is disabled, so the OTLP source has nothing to serve."
            ));
        }

        self.receiver.check_endpoints()?;

        let proxy = if self.routes.any_proxied() {
            let destinations = self.proxy_destinations.as_ref().ok_or_else(|| {
                generic_error!("An OTLP signal is proxied, but the OTLP source has no proxy destinations.")
            })?;
            let metrics_builder = MetricsBuilder::from_component_context(context.component_context());
            Some(OtlpProxy::new(destinations, metrics_builder)?)
        } else {
            None
        };

        // An empty endpoint turns its server off.
        let grpc_endpoint = self.receiver.grpc.listen_address()?;
        let http_endpoint = self.receiver.http.listen_address()?;

        // The source builds a translator only for a signal it translates. A signal that is proxied or disabled has no
        // translator, so its settings can't stop the source.
        let origin_tag_resolver = OtlpOriginTagResolver::new(Arc::clone(&self.workload_provider));
        let metrics_translator = if self.routes.metrics == OtlpRoute::Internal {
            Some(self.metrics_translator(context.component_context(), origin_tag_resolver.clone())?)
        } else {
            None
        };
        let logs_converter = if self.routes.logs == OtlpRoute::Internal {
            let logs_batch = self.logs_batch.clone().ok_or_else(|| {
                generic_error!("OTLP logs are internal, but the OTLP source has no logs batch settings.")
            })?;
            Some((
                self.logs_translator(origin_tag_resolver.clone()),
                LogsBatcher::new(logs_batch),
            ))
        } else {
            None
        };
        let traces_translator =
            (self.routes.traces == OtlpRoute::Internal).then(|| self.traces_translator(origin_tag_resolver.clone()));

        let grpc_max_recv_msg_size_bytes = self.receiver.grpc.max_recv_msg_size_mib as usize * 1024 * 1024;
        let grpc_http2_config = self.receiver.grpc.http2_config();
        let http_max_request_body_size = self.receiver.http.max_request_body_size;
        let cors = self.receiver.http.cors.clone();
        let (http_tls_config, grpc_tls_config) = self.receiver.tls_configurations()?;
        let metrics = build_metrics(context.component_context());
        let debug_output = OtlpDebugOutput::new(self.debug_verbosity);

        Ok(Box::new(Otlp {
            routes: self.routes,
            proxy,
            grpc_endpoint,
            http_endpoint,
            grpc_max_recv_msg_size_bytes,
            grpc_http2_config,
            http_max_request_body_size,
            metrics_translator,
            logs_converter,
            traces_translator,
            cors,
            http_tls_config,
            grpc_tls_config,
            metrics,
            debug_output,
        }))
    }
}

impl MemoryBounds for OtlpConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder
            .minimum()
            .with_single_value::<Otlp>("source struct")
            .with_single_value::<SourceHandler>("source handler")
            .with_fixed_amount("logs render buffer", CONTENT_BUFFER_RETENTION_LIMIT_BYTES)
            .with_fixed_amount("logs render field list", CONTENT_FIELDS_RETENTION_LIMIT_BYTES);

        // The logs sending queue holds the decoded requests until the logs converter dispatches their logs. Only an
        // internal logs route fills it. As in the Core Agent, the queue counts requests and not bytes, so the bounds
        // hold its slots but not the contents of the requests. Issue #4071 tracks a byte limit.
        if self.routes.logs == OtlpRoute::Internal {
            builder
                .firm()
                .with_array::<QueuedLogs>("logs sending queue slots", LOGS_SENDING_QUEUE_MAX_REQUESTS);
        }
    }
}

pub struct Otlp {
    routes: OtlpRoutes,
    proxy: Option<OtlpProxy>,
    grpc_endpoint: Option<ListenAddress>,
    http_endpoint: Option<ListenAddress>,
    grpc_max_recv_msg_size_bytes: usize,
    grpc_http2_config: Http2Config,
    http_max_request_body_size: u64,
    // A translator exists only while its signal's route is internal.
    metrics_translator: Option<OtlpMetricsTranslator>,
    logs_converter: Option<(OtlpLogsTranslator, LogsBatcher)>,
    traces_translator: Option<OtlpTracesTranslator>,
    cors: CorsConfiguration,
    http_tls_config: Option<OtlpTlsConfiguration>,
    grpc_tls_config: Option<OtlpTlsConfiguration>,
    metrics: Metrics, // Telemetry metrics, not DD native metrics.
    debug_output: OtlpDebugOutput,
}

#[async_trait]
impl Source for Otlp {
    async fn run(self: Box<Self>, mut context: SourceContext) -> Result<(), GenericError> {
        let Self {
            routes,
            proxy,
            grpc_endpoint,
            http_endpoint,
            grpc_max_recv_msg_size_bytes,
            grpc_http2_config,
            http_max_request_body_size,
            metrics_translator,
            logs_converter,
            traces_translator,
            cors,
            http_tls_config,
            grpc_tls_config,
            metrics,
            debug_output,
        } = *self;

        let global_shutdown = context.take_shutdown_handle();
        pin!(global_shutdown);

        let mut health = context.take_health_handle();
        let memory_limiter = context.topology_context().memory_limiter();

        // Create the internal channel for decoupling the servers from the converter.
        let (tx, rx) = mpsc::channel::<OtlpSignal>(SIGNAL_CHANNEL_CAPACITY);

        // Logs get a sending queue and a converter of their own. See `run_logs_converter`. A full logs sending queue
        // rejects new logs requests for a retry.
        let (logs_queue, logs_rx) = LogsSendingQueue::new(LOGS_SENDING_QUEUE_MAX_REQUESTS);

        // Build our gRPC and HTTP servers and spawn them.
        let handler = SourceHandler::new(tx, logs_queue, metrics.clone(), debug_output);
        let mut server_config =
            OtlpServerConfiguration::new(http_endpoint, grpc_endpoint, grpc_max_recv_msg_size_bytes)
                .with_routes(routes)
                .with_cors(cors)
                .with_grpc_http2_config(grpc_http2_config)
                .with_http_max_request_body_size(http_max_request_body_size);

        if let Some(tls) = http_tls_config {
            server_config = server_config.with_http_tls(tls);
        }
        if let Some(tls) = grpc_tls_config {
            server_config = server_config.with_grpc_tls(tls);
        }
        if let Some(proxy) = proxy {
            server_config = server_config.with_proxy(proxy);
        }

        server_config
            .build(
                handler,
                memory_limiter.clone(),
                metrics.clone(),
                context.topology_context().global_thread_pool(),
            )
            .await?;

        // Run the converter task on the worker pool: translating OTLP resources is highly compute-bound.
        //
        // The converter stops once the servers exit and its channel closes, which can take longer than the default
        // timeout of a closure-based child. Thus, it has no timeout of its own, and is halted with the source if the
        // component's shutdown timeout expires.
        //
        // Only the servers' internal routes hold the handler, so without an internal signal the channel closes at once.
        // There is nothing to convert then, and a needed converter that stopped would stop the source with it.
        if routes.any_internal() {
            let converter_context = context.clone();
            runtime::worker(
                "resource_converter",
                run_converter(
                    rx,
                    converter_context,
                    metrics_translator,
                    traces_translator,
                    metrics.clone(),
                ),
            )
            .on_runtime(context.topology_context().global_thread_pool().clone())
            .with_shutdown_timeout(Duration::MAX)
            .needed()
            .spawn();

            // Only an internal logs route has a logs translator.
            if let Some((logs_translator, logs_batcher)) = logs_converter {
                let converter_context = context.clone();
                runtime::worker(
                    "logs_converter",
                    run_logs_converter(logs_rx, converter_context, logs_translator, logs_batcher, metrics),
                )
                .on_runtime(context.topology_context().global_thread_pool().clone())
                .with_shutdown_timeout(Duration::MAX)
                .needed()
                .spawn();
            }
        }

        health.mark_ready();
        debug!("OTLP source started.");

        // When this body returns, the scope stops the servers, and the converter drains what they accepted.
        loop {
            select! {
                _ = &mut global_shutdown => {
                    debug!("Received shutdown signal.");
                    break
                },
                _ = health.live() => continue,
            }
        }

        debug!("OTLP source stopped.");

        Ok(())
    }
}

/// The number of metrics and traces signals that the servers hand over to the converter.
const SIGNAL_CHANNEL_CAPACITY: usize = 1024;

/// Returns `true` if the request carries at least one data point.
fn has_data_points(request: &ExportMetricsServiceRequest) -> bool {
    request
        .resource_metrics
        .iter()
        .flat_map(|resource_metrics| &resource_metrics.scope_metrics)
        .flat_map(|scope_metrics| &scope_metrics.metrics)
        .any(|metric| debug_output::count_data_points(metric) > 0)
}

enum OtlpSignal {
    Metrics(ExportMetricsServiceRequest),
    Traces {
        resource_spans: OtlpResourceSpans,
        /// Whether the request carried a true `Datadog-Client-Computed-Stats` header.
        client_computed_stats: bool,
    },
}

/// Handler that decodes OTLP bytes and sends resources to the converter.
struct SourceHandler {
    tx: mpsc::Sender<OtlpSignal>,
    logs_queue: LogsSendingQueue,
    metrics: Metrics,
    debug_output: OtlpDebugOutput,
}

impl SourceHandler {
    fn new(
        tx: mpsc::Sender<OtlpSignal>, logs_queue: LogsSendingQueue, metrics: Metrics, debug_output: OtlpDebugOutput,
    ) -> Self {
        Self {
            tx,
            logs_queue,
            metrics,
            debug_output,
        }
    }

    /// Decodes an export request of any signal from a body in `encoding`.
    ///
    /// A body that does not decode counts as a bad request, so that the servers answer the client with an error that
    /// says so.
    fn decode_request<M: Message + Default + DeserializeOwned>(
        &self, body: Bytes, encoding: Encoding,
    ) -> Result<M, BadRequestError> {
        self.decode_with(body, encoding, M::decode)
    }

    /// Decodes a logs export request from a body in `encoding`, and replaces invalid UTF-8 in its protobuf strings
    /// with U+FFFD.
    ///
    /// The OTLP specification asks decoders to replace invalid UTF-8, and replacing it keeps the other records of the
    /// request. The gRPC server decodes logs requests the same way, in `otlp_protos`. A JSON body must be valid UTF-8,
    /// so it decodes as the other signals do.
    fn decode_logs(&self, body: Bytes, encoding: Encoding) -> Result<ExportLogsServiceRequest, BadRequestError> {
        self.decode_with(body, encoding, otlp_protos::decode_utf8_lossy)
    }

    /// Decodes an export request from a body in `encoding`, with `decode_protobuf` for a protobuf body.
    fn decode_with<M: Default + DeserializeOwned>(
        &self, body: Bytes, encoding: Encoding, decode_protobuf: impl FnOnce(Bytes) -> Result<M, DecodeError>,
    ) -> Result<M, BadRequestError> {
        let request = match encoding {
            Encoding::Protobuf => decode_protobuf(body).map_err(|source| BadRequestError::Decode { source }),
            Encoding::Json => {
                otlp_protos::serde::from_json_slice(&body).map_err(|source| BadRequestError::DecodeJson { source })
            }
        };
        request.inspect_err(|_| self.metrics.errors_bad_request().increment(1))
    }

    /// Decodes a traces export request, and rejects it if an identifier in it is malformed.
    ///
    /// A rejection counts as a bad request too.
    fn decode_traces(&self, body: Bytes, encoding: Encoding) -> Result<ExportTraceServiceRequest, BadRequestError> {
        let request = self.decode_request::<ExportTraceServiceRequest>(body, encoding)?;
        validate_trace_ids(&request)
            .inspect_err(|_| self.metrics.errors_bad_request().increment(1))
            .map(|()| request)
    }
}

#[async_trait]
impl OtlpHandler for SourceHandler {
    async fn handle_metrics(&self, body: Bytes, encoding: Encoding) -> Result<(), OtlpHandlerError> {
        let request = self.decode_request::<ExportMetricsServiceRequest>(body, encoding)?;
        self.debug_output.log_metrics(&request);

        // Like the Datadog Agent's OTLP receiver, drop a request that has no data points, so that it emits no usage
        // beacon.
        if !has_data_points(&request) {
            return Ok(());
        }

        // Send the entire request as a single channel message so the converter processes it
        // atomically. This preserves the request boundary for usage beacon emission without
        // needing control markers or shared state across concurrent requests.
        self.tx.send(OtlpSignal::Metrics(request)).await.map_err(|_| {
            self.metrics.metrics_errors_channel().increment(1);
            UnavailableError::ConverterClosed
        })?;
        Ok(())
    }

    async fn handle_logs(&self, body: Bytes, encoding: Encoding) -> Result<(), OtlpHandlerError> {
        let request = self.decode_logs(body, encoding)?;
        self.debug_output.log_logs(&request);

        // The sending queue takes the whole request or none of it, so a client that retries a rejected request repeats
        // no log.
        self.logs_queue.try_send(request.resource_logs)?;
        Ok(())
    }

    async fn handle_traces(
        &self, body: Bytes, encoding: Encoding, client_computed_stats: bool,
    ) -> Result<(), OtlpHandlerError> {
        let request = self.decode_traces(body, encoding)?;
        self.debug_output.log_traces(&request);

        for resource_spans in request.resource_spans {
            self.tx
                .send(OtlpSignal::Traces {
                    resource_spans,
                    client_computed_stats,
                })
                .await
                .map_err(|_| UnavailableError::ConverterClosed)?;
        }
        Ok(())
    }
}

async fn run_converter(
    mut receiver: mpsc::Receiver<OtlpSignal>, source_context: SourceContext,
    mut metrics_translator: Option<OtlpMetricsTranslator>, mut traces_translator: Option<OtlpTracesTranslator>,
    metrics: Metrics,
) {
    debug!("OTLP resource converter task started.");

    // Set a buffer flush interval of 100ms, which will ensure we always flush buffered events at least every 100ms if
    // we're otherwise idle and not receiving packets from the client.
    let mut buffer_flush = interval(Duration::from_millis(100));
    buffer_flush.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let mut metrics_dispatcher: Option<BufferedDispatcher<'_, EventsBuffer>> = None;
    let mut traces_dispatcher: Option<BufferedDispatcher<'_, EventsBuffer>> = None;

    loop {
        select! {
            maybe_signal = receiver.recv() => {
                let Some(otlp_signal) = maybe_signal else {
                    debug!("Converter task's input closed.");
                    break;
                };

                // The servers pass a signal to the handler only if its route is internal, and an internal route has a
                // translator.
                match otlp_signal {
                    OtlpSignal::Metrics(request) => {
                        let metrics_translator = metrics_translator
                            .as_mut()
                            .expect("metrics translator should exist for internal metrics");
                        let mut detected_languages = FastHashSet::default();

                        for resource_metrics in request.resource_metrics {
                            match metrics_translator.translate_metrics(resource_metrics, &metrics) {
                                Ok((events, languages)) => {
                                    detected_languages.extend(languages);
                                    for event in events {
                                        let dispatcher = metrics_dispatcher.get_or_insert_with(|| {
                                            source_context
                                                .dispatcher()
                                                .buffered_named("metrics")
                                                .expect("metrics output should exist")
                                        });
                                        if let Err(e) = dispatcher.push(event).await {
                                            error!(error = %e, "Failed to dispatch metric event.");
                                            metrics.metrics_errors_dispatch().increment(1);
                                        }
                                    }
                                }
                                Err(e) => {
                                    error!(error = %e, "Failed to handle resource metrics.");
                                }
                            }
                        }

                        // Emit usage beacon metrics for the completed request.
                        for event in metrics_translator.emit_usage_beacons(detected_languages) {
                            let dispatcher = metrics_dispatcher.get_or_insert_with(|| {
                                source_context
                                    .dispatcher()
                                    .buffered_named("metrics")
                                    .expect("metrics output should exist")
                            });
                            if let Err(e) = dispatcher.push(event).await {
                                error!(error = %e, "Failed to dispatch usage beacon metric event.");
                            }
                        }
                    }
                    OtlpSignal::Traces { resource_spans, client_computed_stats } => {
                        let traces_translator = traces_translator
                            .as_mut()
                            .expect("traces translator should exist for internal traces");
                        for trace_event in traces_translator.translate_spans(resource_spans, &metrics, client_computed_stats) {
                            let dispatcher = traces_dispatcher.get_or_insert_with(|| {
                                source_context
                                    .dispatcher()
                                    .buffered_named("traces")
                                    .expect("traces output should exist")
                            });
                            if let Err(e) = dispatcher.push(trace_event).await {
                                error!(error = %e, "Failed to dispatch trace event.");
                            }
                        }
                    }
                }
            },
            _ = buffer_flush.tick() => {
                if let Some(dispatcher) = metrics_dispatcher.take() {
                    if let Err(e) = dispatcher.flush().await {
                        error!(error = %e, "Failed to flush metric events.");
                        metrics.metrics_errors_flush().increment(1);
                    }
                }
                if let Some(dispatcher) = traces_dispatcher.take() {
                    if let Err(e) = dispatcher.flush().await {
                        error!(error = %e, "Failed to flush trace events.");
                    }
                }
            },
        }
    }

    if let Some(dispatcher) = metrics_dispatcher.take() {
        if let Err(e) = dispatcher.flush().await {
            error!(error = %e, "Failed to flush metric events.");
            metrics.metrics_errors_flush().increment(1);
        }
    }
    if let Some(dispatcher) = traces_dispatcher.take() {
        if let Err(e) = dispatcher.flush().await {
            error!(error = %e, "Failed to flush trace events.");
        }
    }

    debug!("OTLP resource converter task stopped.");
}

/// Translates the logs requests that the sending queue took into log events.
///
/// Logs have a converter of their own, so that a logs output that stopped accepting events holds up only the logs
/// converter, and the metrics and traces converter keeps translating what the servers hand over.
///
/// The converter groups the requests into batches, and translates and dispatches one batch at a time. A request keeps
/// its place in the sending queue until the converter has dispatched its logs.
async fn run_logs_converter(
    mut receiver: mpsc::Receiver<QueuedLogs>, source_context: SourceContext, mut logs_translator: OtlpLogsTranslator,
    mut batcher: LogsBatcher, metrics: Metrics,
) {
    debug!("OTLP logs converter task started.");

    loop {
        let deadline = batcher.deadline();
        select! {
            maybe_logs = receiver.recv() => {
                let Some(logs) = maybe_logs else {
                    debug!("Logs converter task's input closed.");
                    break;
                };

                // A request that spans several batches is split one batch at a time, so the converter dispatches each
                // part before the batcher builds the next one.
                batcher.push(logs);
                while let Some(batch) = batcher.next_ready(Instant::now()) {
                    dispatch_logs(batch, &source_context, &mut logs_translator, &metrics).await;
                }
            },
            _ = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                if let Some(batch) = batcher.flush_expired(Instant::now()) {
                    dispatch_logs(batch, &source_context, &mut logs_translator, &metrics).await;
                }
            },
        }
    }

    if let Some(batch) = batcher.flush() {
        dispatch_logs(batch, &source_context, &mut logs_translator, &metrics).await;
    }

    debug!("OTLP logs converter task stopped.");
}

/// Translates a batch of logs, and dispatches the log events to the logs output.
///
/// Dropping the batch afterwards gives the places of its requests back to the sending queue.
async fn dispatch_logs(
    batch: LogsBatch, source_context: &SourceContext, logs_translator: &mut OtlpLogsTranslator, metrics: &Metrics,
) {
    let LogsBatch {
        resource_logs,
        admissions,
        ..
    } = batch;

    let mut dispatcher = source_context
        .dispatcher()
        .buffered_named("logs")
        .expect("logs output should exist");
    for resource_logs in resource_logs {
        for log in logs_translator.translate_logs(resource_logs, metrics) {
            if let Err(e) = dispatcher.push(Event::Log(log)).await {
                error!(error = %e, "Failed to dispatch log event.");
            }
        }
    }
    if let Err(e) = dispatcher.flush().await {
        error!(error = %e, "Failed to flush log events.");
    }

    drop(admissions);
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::Arc;
    use std::time::Duration;

    use datadog_agent_apm::semantics::test_util::TestRegistryPublisher;
    use datadog_agent_apm::semantics::SemanticRegistryProvider;
    use otlp_protos::opentelemetry::proto::collector::logs::v1::logs_service_client::LogsServiceClient;
    use otlp_protos::opentelemetry::proto::collector::metrics::v1::metrics_service_client::MetricsServiceClient;
    use otlp_protos::opentelemetry::proto::collector::trace::v1::trace_service_client::TraceServiceClient;
    use otlp_protos::opentelemetry::proto::collector::trace::v1::ExportTraceServiceRequest;
    use otlp_protos::opentelemetry::proto::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
    use otlp_protos::opentelemetry::proto::metrics::v1::{
        metric::Data as MetricData, Gauge, Metric as OtlpMetric, NumberDataPoint, ResourceMetrics, ScopeMetrics,
    };
    use otlp_protos::opentelemetry::proto::trace::v1::{
        span::Link, ResourceSpans, ScopeSpans as TraceScopeSpans, Span,
    };
    use prost::Message;
    use saluki_core::accounting::{ComponentRegistry, MemoryBounds as _};
    use saluki_core::components::{
        sources::SourceBuilder as _, test_util::TestComponentDriver, BuildContext, ComponentContext,
    };
    use saluki_core::data_model::event::Event;
    use saluki_core::data_model::origin::OriginTagCardinality;
    use saluki_core::runtime::state::{DataspaceUpdate, IdentifierFilter};
    use saluki_core::runtime::NodeSnapshot;
    use saluki_core::support::SubsystemIdentifier;
    use saluki_core::topology::DEFAULT_EVENTS_BUFFER_CAPACITY;
    use saluki_io::net::client::http::HttpProtocol;
    use saluki_io::net::BoundListenAddress;
    use saluki_metrics::test::TestRecorder;
    use stringtheory::MetaString;

    use super::{
        apply_static_metric_tags, parse_configured_metric_tags, CumulativeMonotonicMode, ExportLogsServiceRequest,
        ExportMetricsServiceRequest, HistogramMode, InitialCumulativeMonotonicValue, LogsSendingQueue,
        OtlpConfiguration, OtlpContextSettings, OtlpDebugVerbosity, OtlpLogsBatchSettings, OtlpMetricsSettings,
        QueuedLogs, SummaryMode, LOGS_SENDING_QUEUE_MAX_REQUESTS,
    };
    use crate::common::datadog::test_util::init_crypto_provider;
    use crate::common::otlp::bad_request::BadRequestError;
    use crate::common::otlp::encoding::Encoding;
    use crate::common::otlp::handler_error::OtlpHandlerError;
    use crate::common::otlp::infra_attributes::ContainerTagPromotion;
    use crate::common::otlp::origin::OtlpOriginTagResolver;
    use crate::common::otlp::proxy::OtlpProxyDestinations;
    use crate::common::otlp::receiver::receiver;
    use crate::common::otlp::test_util::{TestClient, TestServers};
    use crate::common::otlp::traces::translator::{
        custom_status_code_registry, traces_settings, translate_custom_status_code,
    };
    use crate::common::otlp::unavailable::UnavailableError;
    use crate::common::otlp::{build_metrics, Metrics, OtlpHandler, OtlpRoute, OtlpRoutes};
    use crate::common::proxy::Destination;

    /// Builds a source handler with its own signal channel and logs sending queue, each holding `capacity` requests,
    /// and returns the receivers of both.
    #[allow(clippy::type_complexity)]
    fn handler(
        capacity: usize, metrics: Metrics,
    ) -> (
        super::SourceHandler,
        tokio::sync::mpsc::Receiver<super::OtlpSignal>,
        tokio::sync::mpsc::Receiver<QueuedLogs>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel::<super::OtlpSignal>(capacity);
        let (logs_queue, logs_rx) = LogsSendingQueue::new(capacity);
        let handler = super::SourceHandler::new(tx, logs_queue, metrics, super::OtlpDebugOutput::default());
        (handler, rx, logs_rx)
    }

    /// Returns logs batch settings carrying the configuration defaults.
    fn logs_batch_settings() -> OtlpLogsBatchSettings {
        OtlpLogsBatchSettings {
            min_size: 8192,
            max_size: None,
            flush_timeout: Duration::from_millis(200),
        }
    }

    /// Returns metrics settings carrying the configuration defaults.
    pub(super) fn metrics_settings() -> OtlpMetricsSettings {
        OtlpMetricsSettings {
            tag_cardinality: OriginTagCardinality::Low,
            histogram_mode: HistogramMode::Distributions,
            send_histogram_aggregations: false,
            resource_attributes_as_tags: false,
            infra_attributes_as_tags: false,
            instrumentation_scope_metadata_as_tags: true,
            cumulative_monotonic_mode: CumulativeMonotonicMode::ToDelta,
            initial_cumulative_monotonic_value: InitialCumulativeMonotonicValue::Auto,
            tags: String::new(),
            summary_mode: SummaryMode::Gauges,
            delta_ttl: Duration::from_secs(3600),
        }
    }

    /// Returns source settings carrying the configuration defaults.
    fn source_configuration() -> OtlpConfiguration {
        OtlpConfiguration {
            default_hostname: MetaString::default(),
            receiver: receiver(),
            routes: OtlpRoutes::ALL_INTERNAL,
            proxy_destinations: None,
            metrics: metrics_settings(),
            logs: super::OtlpLogsSettings::default(),
            logs_batch: Some(logs_batch_settings()),
            traces: traces_settings(),
            contexts: OtlpContextSettings {
                allow_context_heap_allocs: true,
                cached_contexts_limit: 500_000,
                cached_tagsets_limit: 500_000,
                string_interner_size: 2 * 1024 * 1024,
            },
            debug_verbosity: OtlpDebugVerbosity::None,
            max_resource_len: usize::MAX,
            semantic_registry: SemanticRegistryProvider::default(),
            workload_provider: Arc::new(saluki_env::workload::providers::NoopWorkloadProvider),
        }
    }

    fn tags(raw: &str) -> Vec<String> {
        parse_configured_metric_tags(raw)
            .into_iter()
            .map(|t| t.to_string())
            .collect()
    }

    fn config_with_metrics(metrics: OtlpMetricsSettings) -> OtlpConfiguration {
        OtlpConfiguration {
            metrics,
            ..source_configuration()
        }
    }

    #[test]
    fn injected_provider_reaches_the_traces_translator() {
        let (publisher, provider) = TestRegistryPublisher::new();
        let mut config = source_configuration();
        config.traces.string_interner_size = NonZeroUsize::new(64 * 1024).unwrap();
        config.semantic_registry = provider;
        let mut translator =
            config.traces_translator(OtlpOriginTagResolver::new(Arc::clone(&config.workload_provider)));
        let metrics = Metrics::for_tests();
        assert_eq!(translate_custom_status_code(&mut translator, &metrics), None);

        publisher.assign([("a", custom_status_code_registry())]);
        assert_eq!(translate_custom_status_code(&mut translator, &metrics), Some(418.0));
    }

    #[test]
    fn logs_tags_as_ddtags_reaches_the_logs_translator() {
        use otlp_protos::opentelemetry::proto::common::v1::{any_value::Value, AnyValue, KeyValue};
        use otlp_protos::opentelemetry::proto::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
        use saluki_env::workload::{providers::TestWorkloadProvider, EntityId};

        for tags_as_ddtags in [false, true] {
            let mut config = source_configuration();
            config.logs = super::OtlpLogsSettings { tags_as_ddtags };
            config.workload_provider = Arc::new(TestWorkloadProvider::with_entity(
                EntityId::Global,
                &["team:platform", "kube_namespace:ns"],
            ));
            let mut translator =
                config.logs_translator(OtlpOriginTagResolver::new(Arc::clone(&config.workload_provider)));
            let record = LogRecord {
                attributes: vec![KeyValue {
                    key: "ddtags".into(),
                    value: Some(AnyValue {
                        value: Some(Value::StringValue("user_set:tag".into())),
                    }),
                }],
                ..Default::default()
            };
            let resource_logs = ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![record],
                    ..Default::default()
                }],
                ..Default::default()
            };

            let metrics = Metrics::for_tests();
            let logs = translator.translate_logs(resource_logs, &metrics).collect::<Vec<_>>();
            assert_eq!(logs.len(), 1);
            let content: serde_json::Value = serde_json::from_str(logs[0].message()).expect("content should be JSON");
            let tags = logs[0].tags();

            assert!(tags.has_tag("user_set:tag"), "tags_as_ddtags: {tags_as_ddtags}");
            assert!(tags.has_tag("kube_namespace:ns"), "tags_as_ddtags: {tags_as_ddtags}");
            assert_eq!(content["kube_namespace"], "ns", "tags_as_ddtags: {tags_as_ddtags}");
            assert_eq!(tags.has_tag("team:platform"), tags_as_ddtags);
            assert_eq!(content.get("team").is_some(), !tags_as_ddtags, "content: {content}");
        }
    }

    /// The logs translator uses low-cardinality tags, as the Agent's logs pipeline does: it never sets the processor's
    /// cardinality.
    #[test]
    fn logs_use_low_cardinality_tags() {
        use otlp_protos::opentelemetry::proto::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
        use saluki_env::workload::{providers::TestWorkloadProvider, EntityId};

        let provider = TestWorkloadProvider::with_entity_cardinalities(
            EntityId::Global,
            &["low:present"],
            &["orchestrator:present"],
            &["high:present"],
        );
        let mut translator = super::OtlpLogsTranslator::new(
            super::OtlpLogsSettings::default(),
            OtlpOriginTagResolver::new(Arc::new(provider)),
        );
        let resource_logs = ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: vec![LogRecord::default()],
                ..Default::default()
            }],
            ..Default::default()
        };

        let metrics = Metrics::for_tests();
        let logs = translator.translate_logs(resource_logs, &metrics).collect::<Vec<_>>();
        assert_eq!(logs.len(), 1);
        let content: serde_json::Value = serde_json::from_str(logs[0].message()).expect("content should be JSON");
        assert_eq!(content["low"], "present");
        assert!(
            content.get("orchestrator").is_none() && content.get("high").is_none(),
            "content: {content}"
        );
    }

    #[test]
    fn default_hostname_reaches_the_traces_translator() {
        use otlp_protos::opentelemetry::proto::trace::v1::{ResourceSpans, ScopeSpans, Span};

        let mut config = source_configuration();
        config.traces.string_interner_size = NonZeroUsize::new(64 * 1024).unwrap();
        config.default_hostname = MetaString::from("data-plane-host");
        let mut translator =
            config.traces_translator(OtlpOriginTagResolver::new(Arc::clone(&config.workload_provider)));
        let resource_spans = ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![Span {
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

        // The resource carries no host, so the span falls back to the default hostname.
        let hostnames: Vec<String> = translator
            .translate_spans(resource_spans, &Metrics::for_tests(), false)
            .filter_map(Event::try_into_trace)
            .map(|trace| trace.payload.hostname.to_string())
            .collect();
        assert_eq!(hostnames, ["data-plane-host"]);
    }

    #[test]
    fn empty_static_tags_preserve_explicit_otlp_metric_tags() {
        let mut metrics = metrics_settings();
        metrics.tags = "configured:true".to_string();

        apply_static_metric_tags(&mut metrics, Vec::new());

        assert_eq!(metrics.tags, "configured:true");
    }

    #[test]
    fn static_metric_tags_replace_explicit_otlp_metric_tags() {
        let config = config_with_metrics(OtlpMetricsSettings {
            tags: "configured:true".to_string(),
            ..metrics_settings()
        })
        .with_static_metric_tags(vec!["provider_kind:autopilot".to_string()]);

        assert_eq!(config.metrics.tags, "provider_kind:autopilot");
    }

    #[test]
    fn histogram_mode_flows_to_metrics_translator() {
        for mode in [
            HistogramMode::NoBuckets,
            HistogramMode::Counters,
            HistogramMode::Distributions,
        ] {
            let config = config_with_metrics(OtlpMetricsSettings {
                histogram_mode: mode,
                ..metrics_settings()
            });

            assert_eq!(config.metrics_translator_config().hist_mode, mode);
        }
    }

    #[test]
    fn summary_mode_flows_to_metrics_translator() {
        // `gauges` emits one gauge per quantile (quantiles on); `noquantiles` omits them.
        for (mode, expected_quantiles) in [(SummaryMode::Gauges, true), (SummaryMode::NoQuantiles, false)] {
            let config = config_with_metrics(OtlpMetricsSettings {
                summary_mode: mode,
                ..metrics_settings()
            });

            assert_eq!(config.metrics_translator_config().quantiles, expected_quantiles);
        }
    }

    #[test]
    fn histogram_aggregation_flows_to_metrics_translator() {
        for send in [false, true] {
            let config = config_with_metrics(OtlpMetricsSettings {
                send_histogram_aggregations: send,
                ..metrics_settings()
            });

            assert_eq!(config.metrics_translator_config().send_histogram_aggregations, send);
        }
    }

    #[test]
    fn nobuckets_with_histogram_aggregations_is_valid() {
        let config = config_with_metrics(OtlpMetricsSettings {
            histogram_mode: HistogramMode::NoBuckets,
            send_histogram_aggregations: true,
            ..metrics_settings()
        });

        assert!(config.metrics_translator_config().validate().is_ok());
    }

    #[test]
    fn nobuckets_without_histogram_aggregations_is_invalid() {
        // Match the Agent: `nobuckets` without aggregation metrics emits nothing and is invalid.
        let config = config_with_metrics(OtlpMetricsSettings {
            histogram_mode: HistogramMode::NoBuckets,
            send_histogram_aggregations: false,
            ..metrics_settings()
        });

        assert!(config.metrics_translator_config().validate().is_err());
    }

    #[test]
    fn cumulative_monotonic_mode_flows_to_metrics_translator() {
        for mode in [CumulativeMonotonicMode::ToDelta, CumulativeMonotonicMode::RawValue] {
            let config = config_with_metrics(OtlpMetricsSettings {
                cumulative_monotonic_mode: mode,
                ..metrics_settings()
            });

            assert_eq!(config.metrics_translator_config().cumulative_monotonic_mode, mode);
        }
    }

    #[test]
    fn initial_cumulative_monotonic_value_flows_to_metrics_translator() {
        for value in [
            InitialCumulativeMonotonicValue::Auto,
            InitialCumulativeMonotonicValue::Drop,
            InitialCumulativeMonotonicValue::Keep,
        ] {
            let config = config_with_metrics(OtlpMetricsSettings {
                initial_cumulative_monotonic_value: value,
                ..metrics_settings()
            });

            assert_eq!(
                config.metrics_translator_config().initial_cumulative_monotonic_value,
                value
            );
        }
    }

    #[test]
    fn delta_ttl_flows_to_metrics_translator() {
        // An explicit TTL overrides the 3600s default end-to-end into the translator config.
        let config = config_with_metrics(OtlpMetricsSettings {
            delta_ttl: Duration::from_secs(7200),
            ..metrics_settings()
        });

        assert_eq!(config.metrics_translator_config().delta_ttl, Duration::from_secs(7200));
    }

    #[test]
    fn tag_settings_flow_to_metrics_translator() {
        let config = config_with_metrics(OtlpMetricsSettings {
            tag_cardinality: OriginTagCardinality::High,
            resource_attributes_as_tags: true,
            ..metrics_settings()
        });
        let translator_config = config.metrics_translator_config();

        assert_eq!(translator_config.tag_cardinality, OriginTagCardinality::High);
        assert!(translator_config.resource_attributes_as_tags);
    }

    #[test]
    fn infra_attributes_as_tags_flows_to_metrics_translator() {
        for (as_tags, resource_attributes_as_tags, expected) in [
            (false, false, ContainerTagPromotion::Off),
            (true, false, ContainerTagPromotion::Duplicate),
            (false, true, ContainerTagPromotion::Off),
            (true, true, ContainerTagPromotion::Off),
        ] {
            let config = config_with_metrics(OtlpMetricsSettings {
                infra_attributes_as_tags: as_tags,
                resource_attributes_as_tags,
                ..metrics_settings()
            });

            assert_eq!(
                config.metrics_translator_config().container_tag_promotion,
                expected,
                "as_tags: {as_tags}, resource_attributes_as_tags: {resource_attributes_as_tags}"
            );
        }
    }

    #[test]
    fn instrumentation_scope_metadata_as_tags_flows_to_metrics_translator() {
        let config = config_with_metrics(OtlpMetricsSettings {
            instrumentation_scope_metadata_as_tags: false,
            ..metrics_settings()
        });

        assert!(
            !config
                .metrics_translator_config()
                .instrumentation_scope_metadata_as_tags
        );
    }

    #[test]
    fn empty_configuration_yields_no_tags() {
        assert!(tags("").is_empty());
    }

    #[test]
    fn single_tag_is_parsed() {
        assert_eq!(tags("env:prod"), vec!["env:prod".to_string()]);
    }

    #[test]
    fn multiple_tags_are_split_on_comma() {
        assert_eq!(
            tags("env:prod,team:core"),
            vec!["env:prod".to_string(), "team:core".to_string()]
        );
    }

    #[test]
    fn duplicate_tags_are_deduplicated() {
        assert_eq!(tags("env:prod,env:prod"), vec!["env:prod".to_string()]);
    }

    #[test]
    fn whitespace_around_commas_is_stripped() {
        assert_eq!(
            tags("env:prod, team:core"),
            vec!["env:prod".to_string(), "team:core".to_string()]
        );
    }

    #[test]
    fn trailing_and_doubled_commas_produce_no_empty_tags() {
        assert_eq!(tags("env:prod,"), vec!["env:prod".to_string()]);
        assert_eq!(
            tags("env:prod,,team:core"),
            vec!["env:prod".to_string(), "team:core".to_string()]
        );
    }

    // -----------------------------------------------------------------------------------------------
    // Self-telemetry: server-level decode and channel error counters.
    // -----------------------------------------------------------------------------------------------

    #[tokio::test]
    async fn source_handler_increments_bad_request_error_on_malformed_body() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        let (handler, _rx, _logs_rx) = handler(1, metrics);

        // Invalid protobuf bytes cause decode to fail.
        let error = handler
            .handle_metrics(bytes::Bytes::from_static(b"not protobuf"), Encoding::Protobuf)
            .await
            .expect_err("the body should be rejected");
        assert!(matches!(
            error,
            OtlpHandlerError::BadRequest {
                source: BadRequestError::Decode { .. }
            }
        ));

        assert_eq!(bad_request_counter(&recorder), Some(1));
    }

    #[tokio::test]
    async fn source_handler_increments_channel_error_on_closed_channel() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        // Create the handler, then drop the receivers so that the sends fail.
        let (handler, rx, _logs_rx) = handler(1, metrics);
        drop(rx);

        // A valid request that decodes fine but can't be sent because the channel is closed. It carries a data point,
        // since a request without one is dropped before it reaches the channel.
        let body = bytes::Bytes::from(metrics_request_with_data_points(1).encode_to_vec());
        let error = handler
            .handle_metrics(body, Encoding::Protobuf)
            .await
            .expect_err("the send should fail");
        assert!(matches!(
            error,
            OtlpHandlerError::Unavailable {
                source: UnavailableError::ConverterClosed
            }
        ));

        let tags: &[(&str, &str)] = &[
            ("component_id", "otlp_test"),
            ("component_type", "source"),
            ("reason", "channel"),
        ];
        assert_eq!(recorder.counter(("component_errors_total", tags)), Some(1));

        // The bad request counter should not have been incremented.
        assert_eq!(bad_request_counter(&recorder), Some(0));
    }

    fn traces_body(span: Span) -> bytes::Bytes {
        let request = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![TraceScopeSpans {
                    spans: vec![span],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        bytes::Bytes::from(request.encode_to_vec())
    }

    fn valid_span() -> Span {
        Span {
            trace_id: vec![1; 16],
            span_id: vec![1; 8],
            parent_span_id: vec![1; 8],
            ..Default::default()
        }
    }

    fn bad_request_counter(recorder: &TestRecorder) -> Option<u64> {
        let tags: &[(&str, &str)] = &[
            ("component_id", "otlp_test"),
            ("component_type", "source"),
            ("reason", "bad_request"),
        ];
        recorder.counter(("component_errors_total", tags))
    }

    #[tokio::test]
    async fn source_handler_rejects_a_traces_request_with_a_malformed_id() {
        let link = |trace_id: Vec<u8>, span_id: Vec<u8>| {
            vec![Link {
                trace_id,
                span_id,
                ..Default::default()
            }]
        };
        let spans = [
            (
                "trace ID of 8 bytes",
                Span {
                    trace_id: vec![1; 8],
                    ..valid_span()
                },
            ),
            (
                "trace ID of 15 bytes",
                Span {
                    trace_id: vec![1; 15],
                    ..valid_span()
                },
            ),
            (
                "trace ID of 17 bytes",
                Span {
                    trace_id: vec![1; 17],
                    ..valid_span()
                },
            ),
            (
                "span ID of 4 bytes",
                Span {
                    span_id: vec![1; 4],
                    ..valid_span()
                },
            ),
            (
                "span ID of 9 bytes",
                Span {
                    span_id: vec![1; 9],
                    ..valid_span()
                },
            ),
            (
                "parent span ID of 4 bytes",
                Span {
                    parent_span_id: vec![1; 4],
                    ..valid_span()
                },
            ),
            (
                "parent span ID of 9 bytes",
                Span {
                    parent_span_id: vec![1; 9],
                    ..valid_span()
                },
            ),
            (
                "link trace ID",
                Span {
                    links: link(vec![1; 8], vec![1; 8]),
                    ..valid_span()
                },
            ),
            (
                "link span ID",
                Span {
                    links: link(vec![1; 16], vec![1; 4]),
                    ..valid_span()
                },
            ),
        ];

        for (name, span) in spans {
            let recorder = TestRecorder::default();
            let _recorder_guard = metrics::set_default_local_recorder(&recorder);
            let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
            let (handler, mut rx, _logs_rx) = handler(1, metrics);

            let error = handler
                .handle_traces(traces_body(span), Encoding::Protobuf, false)
                .await
                .expect_err(&format!("{name} should be rejected"));

            assert!(matches!(error, OtlpHandlerError::BadRequest { .. }), "{name}: {error}");
            assert!(rx.try_recv().is_err(), "{name}: nothing should reach the converter");
            assert_eq!(bad_request_counter(&recorder), Some(1), "{name}");
        }
    }

    #[tokio::test]
    async fn source_handler_rejects_a_logs_body_that_is_not_protobuf() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        let (handler, mut rx, mut logs_rx) = handler(1, metrics);

        let error = handler
            .handle_logs(bytes::Bytes::from_static(b"not protobuf"), Encoding::Protobuf)
            .await
            .expect_err("the body should be rejected");

        assert!(matches!(
            error,
            OtlpHandlerError::BadRequest {
                source: BadRequestError::Decode { .. }
            }
        ));
        assert!(rx.try_recv().is_err(), "nothing should reach the converter");
        assert!(logs_rx.try_recv().is_err(), "nothing should reach the logs converter");
        assert_eq!(bad_request_counter(&recorder), Some(1));
    }

    #[tokio::test]
    async fn source_handler_replaces_invalid_utf8_in_logs() {
        use otlp_protos::opentelemetry::proto::{
            collector::logs::v1::ExportLogsServiceRequest,
            common::v1::{any_value, AnyValue},
            logs::v1::{LogRecord, ResourceLogs, ScopeLogs},
        };

        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        let (handler, mut rx, mut logs_rx) = handler(1, metrics);

        // One record holds a placeholder, which becomes invalid UTF-8 of the same length, and its sibling is valid.
        let record = |body: &str| LogRecord {
            body: Some(AnyValue {
                value: Some(any_value::Value::StringValue(body.to_string())),
            }),
            ..Default::default()
        };
        let request = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![record("bad XY"), record("good")],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let mut body = request.encode_to_vec();
        let at = body
            .windows(2)
            .position(|window| window == b"XY")
            .expect("placeholder should be encoded");
        body[at..at + 2].copy_from_slice(b"\xe0\xa0");

        handler
            .handle_logs(bytes::Bytes::from(body), Encoding::Protobuf)
            .await
            .expect("the body should be accepted");

        let Ok(queued) = logs_rx.try_recv() else {
            panic!("the resource logs should reach the logs converter");
        };
        let [resource_logs] = &queued.resource_logs[..] else {
            panic!("expected one resource logs, got {queued:?}");
        };
        assert!(
            rx.try_recv().is_err(),
            "no metric or trace signal should reach the converter"
        );
        let bodies: Vec<_> = resource_logs.scope_logs[0]
            .log_records
            .iter()
            .map(|record| record.body.as_ref().and_then(|body| body.value.clone()))
            .collect();
        assert_eq!(
            bodies,
            [
                Some(any_value::Value::StringValue("bad \u{fffd}".to_string())),
                Some(any_value::Value::StringValue("good".to_string())),
            ]
        );
        assert_eq!(bad_request_counter(&recorder), Some(0));
    }

    #[tokio::test]
    async fn source_handler_rejects_a_traces_body_that_is_not_protobuf() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        let (handler, _rx, _logs_rx) = handler(1, metrics);

        let error = handler
            .handle_traces(bytes::Bytes::from_static(b"not protobuf"), Encoding::Protobuf, false)
            .await
            .expect_err("the body should be rejected");

        assert!(matches!(
            error,
            OtlpHandlerError::BadRequest {
                source: BadRequestError::Decode { .. }
            }
        ));
        assert_eq!(bad_request_counter(&recorder), Some(1));
    }

    #[tokio::test]
    async fn source_handler_decodes_a_json_request_of_each_signal() {
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        let (handler, mut rx, mut logs_rx) = handler(3, metrics);

        let metrics_body = r#"{"resourceMetrics":[{"scopeMetrics":[{"metrics":[{"name":"m","gauge":{"dataPoints":[{"asDouble":1}]}}]}]}]}"#;
        handler
            .handle_metrics(bytes::Bytes::from_static(metrics_body.as_bytes()), Encoding::Json)
            .await
            .expect("the metrics request should be accepted");
        let Ok(super::OtlpSignal::Metrics(request)) = rx.try_recv() else {
            panic!("the metrics request should reach the converter");
        };
        assert_eq!(request.resource_metrics[0].scope_metrics[0].metrics[0].name, "m");

        let logs_body = r#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[{"body":{"stringValue":"hello"}}]}]}]}"#;
        handler
            .handle_logs(bytes::Bytes::from_static(logs_body.as_bytes()), Encoding::Json)
            .await
            .expect("the logs request should be accepted");
        let Ok(queued) = logs_rx.try_recv() else {
            panic!("the logs request should reach the logs converter");
        };
        let [resource_logs] = &queued.resource_logs[..] else {
            panic!("expected one resource logs, got {queued:?}");
        };
        assert_eq!(resource_logs.scope_logs[0].log_records.len(), 1);

        let traces_body = r#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"traceId":"01010101010101010101010101010101","spanId":"0101010101010101","name":"op"}]}]}]}"#;
        handler
            .handle_traces(bytes::Bytes::from_static(traces_body.as_bytes()), Encoding::Json, true)
            .await
            .expect("the traces request should be accepted");
        let Ok(super::OtlpSignal::Traces {
            resource_spans,
            client_computed_stats,
        }) = rx.try_recv()
        else {
            panic!("the traces request should reach the converter");
        };
        assert!(client_computed_stats);
        assert_eq!(
            resource_spans.scope_spans[0].spans[0],
            Span {
                trace_id: vec![1; 16],
                span_id: vec![1; 8],
                name: "op".to_string(),
                ..Default::default()
            }
        );
    }

    #[tokio::test]
    async fn source_handler_rejects_a_body_that_is_not_json() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        let (handler, mut rx, mut logs_rx) = handler(1, metrics);

        // A protobuf body is not JSON.
        let protobuf = traces_body(valid_span());
        let errors = [
            handler
                .handle_metrics(bytes::Bytes::from_static(b"not json"), Encoding::Json)
                .await,
            handler
                .handle_logs(bytes::Bytes::from_static(b"{"), Encoding::Json)
                .await,
            handler.handle_traces(protobuf, Encoding::Json, false).await,
        ];

        for error in errors {
            let error = error.expect_err("the body should be rejected");
            assert!(
                matches!(
                    error,
                    OtlpHandlerError::BadRequest {
                        source: BadRequestError::DecodeJson { .. }
                    }
                ),
                "{error:#}"
            );
            assert!(
                error
                    .to_string()
                    .starts_with("The request body is not valid OTLP JSON: "),
                "{error:#}"
            );
        }
        assert!(rx.try_recv().is_err(), "nothing should reach the converter");
        assert!(logs_rx.try_recv().is_err(), "nothing should reach the logs converter");
        assert_eq!(bad_request_counter(&recorder), Some(3));
    }

    #[tokio::test]
    async fn source_handler_accepts_a_traces_request_with_valid_and_empty_ids() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        let (handler, mut rx, _logs_rx) = handler(2, metrics);

        for span in [valid_span(), Span::default()] {
            handler
                .handle_traces(traces_body(span), Encoding::Protobuf, false)
                .await
                .expect("the request should be accepted");
            assert!(matches!(rx.try_recv(), Ok(super::OtlpSignal::Traces { .. })));
        }
        assert_eq!(bad_request_counter(&recorder), Some(0));
    }

    /// Builds a metrics request with one resource carrying one gauge with the given number of data points.
    fn metrics_request_with_data_points(points: usize) -> ExportMetricsServiceRequest {
        ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![OtlpMetric {
                        name: "test.gauge".to_string(),
                        data: Some(MetricData::Gauge(Gauge {
                            data_points: vec![NumberDataPoint::default(); points],
                        })),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }

    #[tokio::test]
    async fn an_empty_endpoint_leaves_its_server_unbound() {
        let mut config = source_configuration();
        config.receiver.grpc.endpoint = String::new();
        config.receiver.http.endpoint = "127.0.0.1:0".to_string();

        let (control, _outputs) = TestComponentDriver::source(config)
            .await
            .expect("source should build with only an HTTP endpoint");

        let mut bound = control
            .supervisor()
            .dataspace()
            .subscribe::<BoundListenAddress>(IdentifierFilter::exact("http-server-otlp-http"));
        match bound.recv().await {
            Some(DataspaceUpdate::Asserted(_, BoundListenAddress::Tcp(_))) => {}
            update => panic!("expected the HTTP server to bind, got {update:?}"),
        }

        let grpc = control
            .supervisor()
            .dataspace()
            .current_values::<BoundListenAddress>(IdentifierFilter::exact("http-server-otlp-grpc"));
        assert!(grpc.is_empty(), "the gRPC server should not bind, got {grpc:?}");

        // A gRPC server that was spawned but hasn't bound yet would pass the check above, so also look at the
        // servers that are running. The source spawns gRPC before HTTP, so it has started by the time HTTP binds.
        // The servers are children of the source, not dynamic children of the test supervisor, so
        // `active_children` can't count them.
        fn http_servers(node: &NodeSnapshot, names: &mut Vec<String>) {
            for child in &node.children {
                if child.name.starts_with("http_server_") {
                    names.push(child.name.to_string());
                }
                http_servers(child, names);
            }
        }
        let mut servers = Vec::new();
        http_servers(&control.supervisor().tree_handle().snapshot().root, &mut servers);
        assert_eq!(servers, ["http_server_otlp-http"]);

        control.shutdown().await.expect("source should stop cleanly");
    }

    #[tokio::test]
    async fn an_empty_endpoint_leaves_its_tls_settings_unused() {
        // The server with no endpoint doesn't start, so these settings are neither valid nor readable and don't matter.
        let mut config = source_configuration();
        config.receiver.grpc.endpoint = String::new();
        config.receiver.grpc.tls.cert_file = "/missing/cert.pem".to_string();
        config.receiver.grpc.tls.ca_file = "/missing/ca.pem".to_string();
        config.receiver.http.endpoint = "127.0.0.1:0".to_string();

        let (control, _outputs) = TestComponentDriver::source(config)
            .await
            .expect("source should build when only the unused server has bad TLS settings");

        let mut bound = control
            .supervisor()
            .dataspace()
            .subscribe::<BoundListenAddress>(IdentifierFilter::exact("http-server-otlp-http"));
        match bound.recv().await {
            Some(DataspaceUpdate::Asserted(_, BoundListenAddress::Tcp(_))) => {}
            update => panic!("expected the HTTP server to bind, got {update:?}"),
        }

        control.shutdown().await.expect("source should stop cleanly");
    }

    #[tokio::test]
    async fn build_fails_when_both_endpoints_are_empty() {
        let config = source_configuration();

        let error = TestComponentDriver::source(config)
            .await
            .err()
            .expect("source should fail to build without an endpoint");
        assert!(
            format!("{error:#}").contains("receiver endpoints are both empty")
                && format!("{error:#}").contains("otlp_config.receiver.protocols.grpc.endpoint"),
            "unexpected error: {error:#}"
        );
    }

    #[tokio::test]
    async fn build_fails_when_every_signal_is_disabled() {
        let mut config = source_configuration();
        config.receiver.grpc.endpoint = "127.0.0.1:0".to_string();
        config.routes = OtlpRoutes::ALL_DISABLED;

        let error = TestComponentDriver::source(config)
            .await
            .err()
            .expect("source should fail to build without a signal to serve");
        assert!(
            format!("{error:#}").contains("Every OTLP signal is disabled"),
            "unexpected error: {error:#}"
        );
    }

    #[tokio::test]
    async fn a_stalled_logs_output_does_not_hold_up_metrics_or_traces() {
        let mut config = source_configuration();
        config.receiver.http.endpoint = "127.0.0.1:0".to_string();

        let (mut control, mut outputs) = TestComponentDriver::options()
            .with_interconnect_capacity(NonZeroUsize::MIN)
            .source(config)
            .await
            .expect("source should build");
        let mut metrics = outputs.take_named_output("metrics");
        let mut traces = outputs.take_named_output("traces");
        // Held open and never read: the logs converter blocks once the logs output is full.
        let logs = outputs.take_named_output("logs");

        let mut bound = control
            .supervisor()
            .dataspace()
            .subscribe::<BoundListenAddress>(IdentifierFilter::exact("http-server-otlp-http"));
        let address = match bound.recv().await {
            Some(DataspaceUpdate::Asserted(_, BoundListenAddress::Tcp(address))) => address,
            update => panic!("expected the HTTP server to bind, got {update:?}"),
        };

        let mut client = TestClient::new(HttpProtocol::Http1);
        let mut post = async |path: &str, body: String| {
            let response = client
                .send(
                    "POST",
                    &format!("http://{address}{path}"),
                    &[("content-type", "application/json")],
                    body.into_bytes(),
                )
                .await
                .expect("HTTP server should answer the request");
            assert_eq!(response.status, http::StatusCode::OK, "{path}");
        };

        // More records than the logs output and the converter's event buffer hold, so the logs converter blocks on the
        // logs output. The source accepts the logs before the metrics and traces, so a converter shared by all signals
        // would block on the logs before it reached them.
        let records = vec![r#"{"body":{"stringValue":"hello"}}"#; 4 * DEFAULT_EVENTS_BUFFER_CAPACITY].join(",");
        post(
            "/v1/logs",
            format!(r#"{{"resourceLogs":[{{"scopeLogs":[{{"logRecords":[{records}]}}]}}]}}"#),
        )
        .await;
        post(
            "/v1/metrics",
            r#"{"resourceMetrics":[{"scopeMetrics":[{"metrics":[{"name":"m","gauge":{"dataPoints":[{"asDouble":1}]}}]}]}]}"#
                .to_string(),
        )
        .await;
        post(
            "/v1/traces",
            r#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"traceId":"01010101010101010101010101010101","spanId":"0101010101010101","name":"op"}]}]}]}"#
                .to_string(),
        )
        .await;

        // The logs converter is blocked on its output, and the metric and the trace still reach their outputs before
        // the wait times out.
        let events: Vec<_> = metrics
            .next()
            .await
            .expect("the metrics output should stay open")
            .into_iter()
            .collect();
        assert!(
            events.iter().any(|event| matches!(event, Event::Metric(_))),
            "expected a metric event, got {events:?}"
        );
        let events: Vec<_> = traces
            .next()
            .await
            .expect("the traces output should stay open")
            .into_iter()
            .collect();
        assert!(
            events.iter().any(|event| matches!(event, Event::Trace(_))),
            "expected a trace event, got {events:?}"
        );

        // Dropping the logs output releases the blocked logs converter, so that the source stops cleanly.
        drop(logs);
        control.signal_shutdown();
        control.wait().await.expect("source should stop cleanly");
    }

    /// Returns a logs export request with one resource logs per entry of `records`, each with that many records.
    fn logs_request(records: &[usize]) -> ExportLogsServiceRequest {
        ExportLogsServiceRequest {
            resource_logs: records
                .iter()
                .map(|&records| ResourceLogs {
                    scope_logs: vec![ScopeLogs {
                        log_records: vec![LogRecord::default(); records],
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn a_full_logs_sending_queue_answers_http_503_and_grpc_unavailable() {
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        // A queue of one request, which stays full until the test reads the receiver and drops the request.
        let (handler, _rx, mut logs_rx) = handler(1, metrics);
        let servers = TestServers::start("logs-sending-queue-full", TestServers::configuration(), handler).await;

        let mut http = TestClient::new(HttpProtocol::Http1);
        let http_url = format!("http://127.0.0.1:{}/v1/logs", servers.http_port);
        let body = logs_request(&[1]).encode_to_vec();
        let mut post = async || {
            http.send(
                "POST",
                &http_url,
                &[("content-type", "application/x-protobuf")],
                body.clone(),
            )
            .await
            .expect("HTTP server should answer")
            .status
        };
        let channel = tonic::transport::Endpoint::from_shared(format!("http://127.0.0.1:{}", servers.grpc_port))
            .expect("endpoint should parse")
            .connect()
            .await
            .expect("should connect to the gRPC server");
        let mut grpc = LogsServiceClient::new(channel);

        assert_eq!(post().await, http::StatusCode::OK, "the first request fills the queue");
        assert_eq!(post().await, http::StatusCode::SERVICE_UNAVAILABLE);
        let status = grpc.export(logs_request(&[1])).await.expect_err("the queue is full");
        assert_eq!(status.code(), tonic::Code::Unavailable);
        assert_eq!(status.message(), UnavailableError::LogsSendingQueueFull.to_string());

        // Once the converter is done with the queued request, the queue takes the next one.
        drop(logs_rx.try_recv().expect("the first request should be queued"));
        assert!(
            logs_rx.try_recv().is_err(),
            "the rejected requests should not be queued"
        );
        grpc.export(logs_request(&[1])).await.expect("the queue has room again");
        assert_eq!(post().await, http::StatusCode::SERVICE_UNAVAILABLE);

        servers.shutdown().await;
    }

    #[tokio::test]
    async fn a_logs_request_with_many_resources_is_queued_whole_or_not_at_all() {
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        let (tx, _rx) = tokio::sync::mpsc::channel::<super::OtlpSignal>(1);
        // A queue of one request.
        let (logs_queue, mut logs_rx) = LogsSendingQueue::new(1);
        let handler = super::SourceHandler::new(tx, logs_queue, metrics, super::OtlpDebugOutput::default());
        let send = |request: ExportLogsServiceRequest| {
            handler.handle_logs(bytes::Bytes::from(request.encode_to_vec()), Encoding::Protobuf)
        };

        send(logs_request(&[1])).await.expect("an empty queue takes a request");

        // The full queue takes no resource of the request.
        let error = send(logs_request(&[2, 1, 3])).await.expect_err("the queue is full");
        assert!(
            matches!(
                error,
                OtlpHandlerError::Unavailable {
                    source: UnavailableError::LogsSendingQueueFull
                }
            ),
            "{error:#}"
        );
        let first = logs_rx.try_recv().expect("the first request should be queued");
        assert!(
            logs_rx.try_recv().is_err(),
            "no part of the rejected request should be queued"
        );

        // A retry, once the queue is empty, queues every resource of the request in one place.
        drop(first);
        send(logs_request(&[2, 1, 3]))
            .await
            .expect("the empty queue takes the retry");
        let retry = logs_rx.try_recv().expect("the retry should be queued");
        assert_eq!(retry.resource_logs.len(), 3);
        assert_eq!(retry.records, 6);
        assert!(logs_rx.try_recv().is_err(), "the retry should take one place");
    }

    /// Runs the source with `logs_batch`, sends one HTTP logs request per entry of `requests`, each with that many
    /// records, and returns the number of logs in each of the first `buffers` event buffers of the logs output.
    async fn logs_buffers_with_batch(
        logs_batch: OtlpLogsBatchSettings, requests: &[usize], buffers: usize,
    ) -> Vec<usize> {
        let mut config = source_configuration();
        config.receiver.http.endpoint = "127.0.0.1:0".to_string();
        config.logs_batch = Some(logs_batch);

        let (mut control, mut outputs) = TestComponentDriver::options()
            .source(config)
            .await
            .expect("source should build");
        let mut logs = outputs.take_named_output("logs");
        let mut bound = control
            .supervisor()
            .dataspace()
            .subscribe::<BoundListenAddress>(IdentifierFilter::exact("http-server-otlp-http"));
        let address = match bound.recv().await {
            Some(DataspaceUpdate::Asserted(_, BoundListenAddress::Tcp(address))) => address,
            update => panic!("expected the HTTP server to bind, got {update:?}"),
        };

        let mut client = TestClient::new(HttpProtocol::Http1);
        for &records in requests {
            let response = client
                .send(
                    "POST",
                    &format!("http://{address}/v1/logs"),
                    &[("content-type", "application/x-protobuf")],
                    logs_request(&[records]).encode_to_vec(),
                )
                .await
                .expect("HTTP server should answer the logs request");
            assert_eq!(response.status, http::StatusCode::OK);
        }

        let mut sizes = Vec::new();
        for _ in 0..buffers {
            let events = logs.next().await.expect("the logs output should stay open");
            sizes.push(events.into_iter().count());
        }

        control.signal_shutdown();
        let (result, _) = tokio::join!(control.wait(), logs.collect_events());
        result.expect("source should stop cleanly");
        sizes
    }

    #[tokio::test]
    async fn logs_are_dispatched_once_a_batch_holds_min_size_records() {
        // A flush timeout that doesn't pass during the test, so only `min_size` can make a batch ready. The first
        // request is too small for a batch, and the second one completes it.
        let logs_batch = OtlpLogsBatchSettings {
            min_size: 3,
            max_size: None,
            flush_timeout: Duration::from_secs(3600),
        };
        assert_eq!(logs_buffers_with_batch(logs_batch, &[2, 2], 1).await, [4]);
    }

    #[tokio::test]
    async fn max_size_splits_logs_across_batches() {
        let logs_batch = OtlpLogsBatchSettings {
            min_size: 1,
            max_size: NonZeroUsize::new(2),
            flush_timeout: Duration::from_secs(3600),
        };
        assert_eq!(logs_buffers_with_batch(logs_batch, &[5], 3).await, [2, 2, 1]);
    }

    #[tokio::test]
    async fn logs_smaller_than_min_size_are_dispatched_after_the_flush_timeout() {
        let logs_batch = OtlpLogsBatchSettings {
            min_size: 1000,
            max_size: None,
            flush_timeout: Duration::from_millis(50),
        };
        assert_eq!(logs_buffers_with_batch(logs_batch, &[1], 1).await, [1]);
    }

    fn memory_bounds(routes: OtlpRoutes) -> (usize, usize) {
        let mut config = source_configuration();
        config.routes = routes;
        let registry = ComponentRegistry::default();
        config.specify_bounds(&mut registry.bounds_builder(&SubsystemIdentifier::from_dotted("test")));
        let bounds = registry.as_bounds();
        (bounds.total_minimum_required_bytes(), bounds.total_firm_limit_bytes())
    }

    #[test]
    fn the_firm_memory_bound_holds_a_full_logs_sending_queue() {
        let queue_bytes = LOGS_SENDING_QUEUE_MAX_REQUESTS * std::mem::size_of::<QueuedLogs>();

        let (minimum, firm) = memory_bounds(OtlpRoutes::ALL_INTERNAL);
        assert_eq!(firm - minimum, queue_bytes);

        // Only internal logs fill the queue.
        for logs in [OtlpRoute::Proxied, OtlpRoute::Disabled] {
            let (minimum_without_logs, firm_without_logs) = memory_bounds(OtlpRoutes {
                logs,
                ..OtlpRoutes::ALL_INTERNAL
            });
            assert_eq!(minimum_without_logs, minimum, "{logs:?}");
            assert_eq!(firm_without_logs, minimum, "{logs:?}");
        }
    }

    #[tokio::test]
    async fn accepted_logs_are_dispatched_before_the_source_stops() {
        // Many more records than two event buffers hold, so that the converter blocks on the output with most of the
        // requests still queued.
        const REQUESTS: usize = 16;
        const RECORDS: usize = 512;

        let mut config = source_configuration();
        config.receiver.grpc.endpoint = "127.0.0.1:0".to_string();
        config.receiver.grpc.max_recv_msg_size_mib = 4;
        // The configuration translator resolves a zero keepalive to these defaults.
        config.receiver.grpc.keepalive.time = Duration::from_secs(2 * 60 * 60);
        config.receiver.grpc.keepalive.timeout = Duration::from_secs(20);
        config.receiver.http.endpoint = "127.0.0.1:0".to_string();

        let (mut control, mut outputs) = TestComponentDriver::options()
            .with_interconnect_capacity(NonZeroUsize::MIN)
            .source(config)
            .await
            .expect("source should build");
        let mut logs = outputs.take_named_output("logs");

        let mut bound = control
            .supervisor()
            .dataspace()
            .subscribe::<BoundListenAddress>(IdentifierFilter::exact("http-server-otlp-grpc"));
        let address = match bound.recv().await {
            Some(DataspaceUpdate::Asserted(_, BoundListenAddress::Tcp(address))) => address,
            update => panic!("expected the gRPC server to bind, got {update:?}"),
        };
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{address}"))
            .expect("endpoint should parse")
            .connect()
            .await
            .expect("should connect to the gRPC server");
        let mut client = LogsServiceClient::new(channel);
        for _ in 0..REQUESTS {
            let request = ExportLogsServiceRequest {
                resource_logs: vec![ResourceLogs {
                    scope_logs: vec![ScopeLogs {
                        log_records: vec![LogRecord::default(); RECORDS],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            };
            client.export(request).await.expect("export should succeed");
        }

        control.signal_shutdown();
        let (result, events) = tokio::join!(control.wait(), logs.collect_events());
        result.expect("source should stop cleanly");
        assert_eq!(
            events.len(),
            REQUESTS * RECORDS,
            "every accepted log must be dispatched"
        );

        for event in events {
            let Event::Log(log) = event else {
                panic!("expected a log, got {event:?}");
            };
            assert_eq!(log.message(), r#"{"message":"","status":""}"#);
            assert!(log.additional_properties().is_empty());
        }
    }

    /// Header values and whether each marks the stats as computed. `None` leaves the header out of the request.
    const CLIENT_COMPUTED_STATS_HEADERS: [(Option<&str>, bool); 6] = [
        (Some("true"), true),
        (Some("1"), true),
        (Some("yes"), true),
        (Some(""), false),
        (Some("false"), false),
        (None, false),
    ];

    /// Sends one traces request per value of `headers` to a running source, over gRPC or HTTP, and returns the
    /// `client_computed_stats` flag of each emitted trace, in order.
    async fn client_computed_stats_of_requests(grpc: bool, headers: &[Option<&str>]) -> Vec<bool> {
        let mut config = source_configuration();
        if grpc {
            config.receiver.grpc.endpoint = "127.0.0.1:0".to_string();
            config.receiver.grpc.max_recv_msg_size_mib = 4;
            // The configuration translator resolves a zero keepalive to these defaults.
            config.receiver.grpc.keepalive.time = Duration::from_secs(2 * 60 * 60);
            config.receiver.grpc.keepalive.timeout = Duration::from_secs(20);
        } else {
            config.receiver.http.endpoint = "127.0.0.1:0".to_string();
        }
        let (mut control, mut outputs) = TestComponentDriver::source(config).await.expect("source should build");
        let mut traces = outputs.take_named_output("traces");

        let server = if grpc {
            "http-server-otlp-grpc"
        } else {
            "http-server-otlp-http"
        };
        let mut bound = control
            .supervisor()
            .dataspace()
            .subscribe::<BoundListenAddress>(IdentifierFilter::exact(server));
        let address = match bound.recv().await {
            Some(DataspaceUpdate::Asserted(_, BoundListenAddress::Tcp(address))) => address,
            update => panic!("expected {server} to bind, got {update:?}"),
        };

        let request = ExportTraceServiceRequest::decode(traces_body(Span {
            name: "span".to_owned(),
            end_time_unix_nano: 2,
            ..valid_span()
        }))
        .expect("body should decode");
        if grpc {
            let channel = tonic::transport::Endpoint::from_shared(format!("http://{address}"))
                .expect("endpoint should parse")
                .connect()
                .await
                .expect("should connect to the gRPC server");
            let mut client = TraceServiceClient::new(channel);
            for header in headers {
                let mut request = tonic::Request::new(request.clone());
                if let Some(value) = header {
                    request.metadata_mut().insert(
                        "datadog-client-computed-stats",
                        value.parse().expect("metadata value should parse"),
                    );
                }
                client.export(request).await.expect("export should succeed");
            }
        } else {
            let mut client = TestClient::new(HttpProtocol::Http1);
            for header in headers {
                let mut request_headers = vec![("content-type", "application/x-protobuf")];
                if let Some(value) = header {
                    request_headers.push(("datadog-client-computed-stats", value));
                }
                let response = client
                    .send(
                        "POST",
                        &format!("http://{address}/v1/traces"),
                        &request_headers,
                        request.encode_to_vec(),
                    )
                    .await
                    .expect("HTTP server should answer");
                assert_eq!(response.status, http::StatusCode::OK);
            }
        }

        control.signal_shutdown();
        let (result, events) = tokio::join!(control.wait(), traces.collect_events());
        result.expect("source should stop cleanly");
        events
            .into_iter()
            .map(|event| {
                let trace = event.try_into_trace().expect("expected a trace");
                trace.payload.receiver().client_computed_stats
            })
            .collect()
    }

    /// Asserts that a source marks the stats of a trace as computed exactly for the header values that are true.
    async fn assert_client_computed_stats_follows_the_header(grpc: bool) {
        let headers: Vec<_> = CLIENT_COMPUTED_STATS_HEADERS
            .iter()
            .map(|(header, _)| *header)
            .collect();
        let expected: Vec<_> = CLIENT_COMPUTED_STATS_HEADERS
            .iter()
            .map(|(_, computed)| *computed)
            .collect();

        let flags = client_computed_stats_of_requests(grpc, &headers).await;

        assert_eq!(flags, expected, "headers: {headers:?}");
    }

    #[tokio::test]
    async fn the_client_computed_stats_header_marks_traces_computed_over_http() {
        assert_client_computed_stats_follows_the_header(false).await;
    }

    #[tokio::test]
    async fn the_client_computed_stats_metadata_marks_traces_computed_over_grpc() {
        assert_client_computed_stats_follows_the_header(true).await;
    }

    #[tokio::test]
    async fn metrics_requests_without_data_points_emit_no_usage_beacon() {
        // The Datadog Agent's OTLP receiver drops a metrics request that has no data points before it reaches the
        // exporter, so it sends no usage beacon for it.
        let mut config = source_configuration();
        config.receiver.grpc.endpoint = "127.0.0.1:0".to_string();
        config.receiver.grpc.max_recv_msg_size_mib = 4;
        // The configuration translator resolves a zero keepalive to these defaults.
        config.receiver.grpc.keepalive.time = Duration::from_secs(2 * 60 * 60);
        config.receiver.grpc.keepalive.timeout = Duration::from_secs(20);
        config.receiver.http.endpoint = "127.0.0.1:0".to_string();

        let (mut control, mut outputs) = TestComponentDriver::source(config).await.expect("source should build");
        let mut metrics = outputs.take_named_output("metrics");

        let mut bound = control
            .supervisor()
            .dataspace()
            .subscribe::<BoundListenAddress>(IdentifierFilter::exact("http-server-otlp-grpc"));
        let address = match bound.recv().await {
            Some(DataspaceUpdate::Asserted(_, BoundListenAddress::Tcp(address))) => address,
            update => panic!("expected the gRPC server to bind, got {update:?}"),
        };
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{address}"))
            .expect("endpoint should parse")
            .connect()
            .await
            .expect("should connect to the gRPC server");
        let mut client = MetricsServiceClient::new(channel);
        for request in [
            ExportMetricsServiceRequest::default(),
            metrics_request_with_data_points(0),
            metrics_request_with_data_points(1),
        ] {
            client.export(request).await.expect("export should succeed");
        }

        control.signal_shutdown();
        let (result, events) = tokio::join!(control.wait(), metrics.collect_events());
        result.expect("source should stop cleanly");
        let beacons = events
            .iter()
            .filter_map(|event| match event {
                Event::Metric(metric) => Some(metric.context().name()),
                _ => None,
            })
            .filter(|name| *name == "datadog.agent.otlp.metrics")
            .count();
        assert_eq!(
            beacons, 1,
            "only the request with data points should emit a usage beacon"
        );
    }

    #[tokio::test]
    async fn the_grpc_message_size_limit_is_in_mib() {
        use otlp_protos::opentelemetry::proto::common::v1::{any_value, AnyValue};

        const MIB: usize = 1024 * 1024;

        let mut config = source_configuration();
        config.receiver.grpc.endpoint = "127.0.0.1:0".to_string();
        config.receiver.grpc.max_recv_msg_size_mib = 1;
        // The configuration translator resolves a zero keepalive to these defaults.
        config.receiver.grpc.keepalive.time = Duration::from_secs(2 * 60 * 60);
        config.receiver.grpc.keepalive.timeout = Duration::from_secs(20);

        let (control, mut outputs) = TestComponentDriver::source(config).await.expect("source should build");
        let _logs = outputs.take_named_output("logs");
        let mut bound = control
            .supervisor()
            .dataspace()
            .subscribe::<BoundListenAddress>(IdentifierFilter::exact("http-server-otlp-grpc"));
        let address = match bound.recv().await {
            Some(DataspaceUpdate::Asserted(_, BoundListenAddress::Tcp(address))) => address,
            update => panic!("expected the gRPC server to bind, got {update:?}"),
        };
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{address}"))
            .expect("endpoint should parse")
            .connect()
            .await
            .expect("should connect to the gRPC server");
        let mut client = LogsServiceClient::new(channel);
        let request = |body_len: usize| ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![LogRecord {
                        body: Some(AnyValue {
                            value: Some(any_value::Value::StringValue("x".repeat(body_len))),
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        // A limit in KiB or GiB would fail the first request or accept the second.
        client
            .export(request(MIB / 2))
            .await
            .expect("a message under the limit should be accepted");
        client
            .export(request(2 * MIB))
            .await
            .expect_err("a message over the limit should be rejected");

        control.shutdown().await.expect("source should stop cleanly");
    }

    #[tokio::test]
    async fn a_source_without_internal_signals_keeps_its_outputs_open() {
        // With no internal signal, the topology connects the source to a destination that drops everything. That
        // destination stops once its input closes, which would stop the topology.
        init_crypto_provider();
        let mut config = source_configuration();
        config.receiver.grpc.endpoint = "127.0.0.1:0".to_string();
        config.receiver.http.endpoint = "127.0.0.1:0".to_string();
        config.routes = OtlpRoutes {
            metrics: OtlpRoute::Proxied,
            logs: OtlpRoute::Disabled,
            traces: OtlpRoute::Proxied,
        };
        let destination = |port| Destination::Tcp {
            host: "127.0.0.1".to_string(),
            port,
        };
        config.proxy_destinations = Some(OtlpProxyDestinations {
            grpc: Some(destination(4319)),
            http: Some(destination(4320)),
        });

        let (control, mut outputs) = TestComponentDriver::source(config).await.expect("source should build");
        let mut metrics = outputs.take_named_output("metrics");
        control.wait_until_ready().await;

        let closed = tokio::time::timeout(Duration::from_millis(500), metrics.collect_events()).await;
        assert!(
            closed.is_err(),
            "the metrics output closed while the source was running"
        );
        assert!(!control.is_finished(), "the source stopped on its own");
        control.shutdown().await.expect("source should stop cleanly");
    }

    #[tokio::test]
    async fn settings_of_disabled_metrics_do_not_stop_the_traces_proxy() {
        // `nobuckets` without aggregation metrics is invalid, but only for the metrics translator. The source doesn't
        // translate disabled metrics, so these settings don't matter.
        init_crypto_provider();
        let mut config = source_configuration();
        config.receiver.grpc.endpoint = "127.0.0.1:0".to_string();
        config.receiver.http.endpoint = "127.0.0.1:0".to_string();
        config.routes = OtlpRoutes {
            metrics: OtlpRoute::Disabled,
            logs: OtlpRoute::Disabled,
            traces: OtlpRoute::Proxied,
        };
        config.metrics = OtlpMetricsSettings {
            histogram_mode: HistogramMode::NoBuckets,
            send_histogram_aggregations: false,
            ..metrics_settings()
        };
        let destination = |port| Destination::Tcp {
            host: "127.0.0.1".to_string(),
            port,
        };
        config.proxy_destinations = Some(OtlpProxyDestinations {
            grpc: Some(destination(4319)),
            http: Some(destination(4320)),
        });

        let (control, _outputs) = TestComponentDriver::source(config).await.expect("source should build");
        control.wait_until_ready().await;

        for server in ["http-server-otlp-grpc", "http-server-otlp-http"] {
            let mut bound = control
                .supervisor()
                .dataspace()
                .subscribe::<BoundListenAddress>(IdentifierFilter::exact(server));
            match bound.recv().await {
                Some(DataspaceUpdate::Asserted(_, BoundListenAddress::Tcp(_))) => {}
                update => panic!("expected {server} to bind, got {update:?}"),
            }
        }

        control.shutdown().await.expect("source should stop cleanly");
    }

    #[tokio::test]
    async fn build_fails_when_internal_metrics_have_invalid_settings() {
        let mut config = source_configuration();
        config.receiver.grpc.endpoint = "127.0.0.1:0".to_string();
        config.metrics = OtlpMetricsSettings {
            histogram_mode: HistogramMode::NoBuckets,
            send_histogram_aggregations: false,
            ..metrics_settings()
        };

        let error = TestComponentDriver::source(config)
            .await
            .err()
            .expect("source should fail to build with invalid metrics settings");
        assert!(
            format!("{error:#}").contains("Failed to validate OTLP metrics translator configuration"),
            "unexpected error: {error:#}"
        );
    }

    #[tokio::test]
    async fn internal_logs_need_logs_batch_settings() {
        let mut config = source_configuration();
        config.receiver.http.endpoint = "127.0.0.1:0".to_string();
        config.logs_batch = None;

        match config.build(BuildContext::test_source("otlp_logs_batch")).await {
            Ok(_) => panic!("build should fail without logs batch settings"),
            Err(e) => assert_eq!(
                e.to_string(),
                "OTLP logs are internal, but the OTLP source has no logs batch settings."
            ),
        }

        // Logs that aren't internal aren't batched.
        config.routes.logs = OtlpRoute::Disabled;
        if let Err(e) = config.build(BuildContext::test_source("otlp_logs_batch")).await {
            panic!("build should succeed without internal logs: {e}");
        }
    }

    #[tokio::test]
    async fn a_proxied_signal_needs_proxy_destinations() {
        init_crypto_provider();
        let mut config = source_configuration();
        config.receiver.grpc.endpoint = "127.0.0.1:0".to_string();
        config.receiver.http.endpoint = "127.0.0.1:0".to_string();
        config.routes = OtlpRoutes {
            traces: OtlpRoute::Proxied,
            ..OtlpRoutes::ALL_INTERNAL
        };

        match config.build(BuildContext::test_source("otlp_proxy_destinations")).await {
            Ok(_) => panic!("build should fail without proxy destinations"),
            Err(e) => assert_eq!(
                e.to_string(),
                "An OTLP signal is proxied, but the OTLP source has no proxy destinations."
            ),
        }

        let destination = |port| Destination::Tcp {
            host: "127.0.0.1".to_string(),
            port,
        };
        config.proxy_destinations = Some(OtlpProxyDestinations {
            grpc: Some(destination(4319)),
            http: Some(destination(4320)),
        });
        if let Err(e) = config.build(BuildContext::test_source("otlp_proxy_destinations")).await {
            panic!("build should succeed with proxy destinations: {e}");
        }
    }
}
