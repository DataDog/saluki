//! Common OTLP server infrastructure.
//!
//! Provides shared server setup code for both OTLP receiver (proxy mode) and OTLP source (translation mode).

pub mod attributes;
pub mod bad_request;
pub mod client_spans;
pub mod container_id;
mod decompression;
pub mod encoding;
pub mod infra_attributes;
pub mod origin;
pub mod proxy;
pub mod receiver;
pub mod semantics;
pub mod source;
pub mod traces;
pub mod unavailable;
pub mod util;
pub mod value;

#[cfg(test)]
pub(crate) mod test_util;

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use ::metrics::Counter;
use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderName, Method, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::response;
use axum::routing::post;
use axum::Router;
use otlp_protos::opentelemetry::proto::collector::logs::v1::logs_service_server::{
    self, LogsService, LogsServiceServer,
};
use otlp_protos::opentelemetry::proto::collector::logs::v1::{ExportLogsServiceRequest, ExportLogsServiceResponse};
use otlp_protos::opentelemetry::proto::collector::metrics::v1::metrics_service_server::{
    self, MetricsService, MetricsServiceServer,
};
use otlp_protos::opentelemetry::proto::collector::metrics::v1::{
    ExportMetricsServiceRequest, ExportMetricsServiceResponse,
};
use otlp_protos::opentelemetry::proto::collector::trace::v1::trace_service_server::{
    self, TraceService, TraceServiceServer,
};
use otlp_protos::opentelemetry::proto::collector::trace::v1::{ExportTraceServiceRequest, ExportTraceServiceResponse};
use prost::Message;
use saluki_core::accounting::MemoryLimiter;
use saluki_core::components::ComponentContext;
use saluki_core::observability::ComponentMetricsExt;
use saluki_core::runtime;
use saluki_error::{generic_error, GenericError};
use saluki_io::net::server::grpc::unmatched_route;
use saluki_io::net::server::http::{Http2Config, HttpServer};
use saluki_io::net::ListenAddress;
use saluki_metrics::MetricsBuilder;
use saluki_tls::ServerTLSConfigBuilder;
use stringtheory::MetaString;
use tokio::runtime::Handle;
use tonic::metadata::MetadataMap;
use tonic::{Code, Request as TonicRequest, Response, Status};
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tracing::{error, warn};

use self::bad_request::BadRequestError;
use self::client_spans::ClientSpanCounters;
use self::decompression::Decompression;
use self::encoding::Encoding;
use self::proxy::OtlpProxy;
use self::unavailable::UnavailableError;
use crate::common::datadog::headers::{header_str, is_header_true, COMPUTED_STATS_HEADER};

const IMPLICIT_HEADERS: [HeaderName; 4] = [
    HeaderName::from_static("accept"),
    HeaderName::from_static("accept-language"),
    HeaderName::from_static("content-type"),
    HeaderName::from_static("content-language"),
];

#[derive(Clone)]
pub struct Metrics {
    metrics_received: Counter,
    logs_received: Counter,
    logs_dropped_render_failure: Counter,
    bytes_received: Counter,
    spans_received: ClientSpanCounters,
    traces_dropped_span_id_zero: Counter,
    spans_dropped_span_id_zero: Counter,
    metrics_errors_channel: Counter,
    metrics_errors_dispatch: Counter,
    metrics_errors_flush: Counter,
    errors_bad_request: Counter,
    spans_dropped_invalid_trace_id: Counter,
    spans_malformed_peer_service_truncate: Counter,
    spans_malformed_peer_service_invalid: Counter,
    spans_malformed_base_service_truncate: Counter,
    spans_malformed_base_service_invalid: Counter,
    spans_malformed_http_status_code_invalid: Counter,
}

impl Metrics {
    pub fn metrics_received(&self) -> &Counter {
        &self.metrics_received
    }

    pub fn logs_received(&self) -> &Counter {
        &self.logs_received
    }

    /// Counter for logs dropped because their content couldn't be rendered.
    pub fn logs_dropped_render_failure(&self) -> &Counter {
        &self.logs_dropped_render_failure
    }

    /// Counters for spans received, resolved by the sending client's SDK language and version.
    pub fn spans_received(&self) -> &ClientSpanCounters {
        &self.spans_received
    }

    /// Counter for traces dropped because they contained a span with a span ID of zero.
    pub fn traces_dropped_span_id_zero(&self) -> &Counter {
        &self.traces_dropped_span_id_zero
    }

    /// Counter for individual spans dropped as part of a trace dropped for containing a span ID of
    /// zero. Mirrors the Go trace-agent's separate `TracesDropped.SpanIDZero` and `SpansDropped`
    /// counters, since `component_events_received_total{message_type:otlp_spans}` counts spans.
    pub fn spans_dropped_span_id_zero(&self) -> &Counter {
        &self.spans_dropped_span_id_zero
    }

    pub fn bytes_received(&self) -> &Counter {
        &self.bytes_received
    }

    pub fn metrics_errors_channel(&self) -> &Counter {
        &self.metrics_errors_channel
    }

    pub fn metrics_errors_dispatch(&self) -> &Counter {
        &self.metrics_errors_dispatch
    }

    pub fn metrics_errors_flush(&self) -> &Counter {
        &self.metrics_errors_flush
    }

    /// Counter for requests of any signal rejected because the request itself is invalid.
    pub fn errors_bad_request(&self) -> &Counter {
        &self.errors_bad_request
    }

    /// Spans dropped because their trace has an invalid trace ID: a length other than 0 or 16 bytes, or a zero low half.
    pub fn spans_dropped_invalid_trace_id(&self) -> &Counter {
        &self.spans_dropped_invalid_trace_id
    }

    pub fn spans_malformed_peer_service_truncate(&self) -> &Counter {
        &self.spans_malformed_peer_service_truncate
    }

    pub fn spans_malformed_peer_service_invalid(&self) -> &Counter {
        &self.spans_malformed_peer_service_invalid
    }

    pub fn spans_malformed_base_service_truncate(&self) -> &Counter {
        &self.spans_malformed_base_service_truncate
    }

    pub fn spans_malformed_base_service_invalid(&self) -> &Counter {
        &self.spans_malformed_base_service_invalid
    }

    /// Counter for spans whose `http.status_code` tag was deleted because it is not a valid HTTP status code.
    pub fn spans_malformed_http_status_code_invalid(&self) -> &Counter {
        &self.spans_malformed_http_status_code_invalid
    }

    /// Test-only helper to construct a `Metrics` instance.
    #[cfg(test)]
    pub fn for_tests() -> Self {
        Metrics {
            metrics_received: Counter::noop(),
            logs_received: Counter::noop(),
            logs_dropped_render_failure: Counter::noop(),
            bytes_received: Counter::noop(),
            spans_received: ClientSpanCounters::new(MetricsBuilder::default()),
            traces_dropped_span_id_zero: Counter::noop(),
            spans_dropped_span_id_zero: Counter::noop(),
            metrics_errors_channel: Counter::noop(),
            metrics_errors_dispatch: Counter::noop(),
            metrics_errors_flush: Counter::noop(),
            errors_bad_request: Counter::noop(),
            spans_dropped_invalid_trace_id: Counter::noop(),
            spans_malformed_peer_service_truncate: Counter::noop(),
            spans_malformed_peer_service_invalid: Counter::noop(),
            spans_malformed_base_service_truncate: Counter::noop(),
            spans_malformed_base_service_invalid: Counter::noop(),
            spans_malformed_http_status_code_invalid: Counter::noop(),
        }
    }
}

/// Builds the metrics for the OTLP server.
pub fn build_metrics(component_context: &ComponentContext) -> Metrics {
    let builder = MetricsBuilder::from_component_context(component_context);

    Metrics {
        metrics_received: builder
            .register_counter_with_tags("component_events_received_total", [("message_type", "otlp_metrics")]),
        logs_received: builder
            .register_counter_with_tags("component_events_received_total", [("message_type", "otlp_logs")]),
        logs_dropped_render_failure: builder.register_counter_with_tags(
            "component_events_dropped_total",
            [
                "intentional:false",
                "drop_reason:render_failure",
                "message_type:otlp_logs",
            ],
        ),
        bytes_received: builder.register_counter_with_tags("component_bytes_received_total", [("source", "otlp")]),
        spans_received: ClientSpanCounters::new(builder.clone()),
        traces_dropped_span_id_zero: builder.register_counter_with_tags(
            "component_events_dropped_total",
            ["intentional:true", "drop_reason:span_id_zero"],
        ),
        spans_dropped_span_id_zero: builder.register_counter_with_tags(
            "component_events_dropped_total",
            [
                "intentional:true",
                "drop_reason:span_id_zero",
                "message_type:otlp_spans",
            ],
        ),
        metrics_errors_channel: builder.register_counter_with_tags("component_errors_total", [("reason", "channel")]),
        metrics_errors_dispatch: builder.register_counter_with_tags("component_errors_total", [("reason", "dispatch")]),
        metrics_errors_flush: builder.register_counter_with_tags("component_errors_total", [("reason", "flush")]),
        errors_bad_request: builder.register_counter_with_tags("component_errors_total", [("reason", "bad_request")]),
        spans_dropped_invalid_trace_id: builder.register_counter_with_tags(
            "component_events_dropped_total",
            [("message_type", "otlp_spans"), ("reason", "invalid_trace_id")],
        ),
        spans_malformed_peer_service_truncate: builder.register_counter_with_tags(
            "component_spans_malformed_total",
            [("tag", "peer.service"), ("reason", "truncate")],
        ),
        spans_malformed_peer_service_invalid: builder.register_counter_with_tags(
            "component_spans_malformed_total",
            [("tag", "peer.service"), ("reason", "invalid")],
        ),
        spans_malformed_base_service_truncate: builder.register_counter_with_tags(
            "component_spans_malformed_total",
            [("tag", "_dd.base_service"), ("reason", "truncate")],
        ),
        spans_malformed_base_service_invalid: builder.register_counter_with_tags(
            "component_spans_malformed_total",
            [("tag", "_dd.base_service"), ("reason", "invalid")],
        ),
        spans_malformed_http_status_code_invalid: builder.register_counter_with_tags(
            "component_spans_malformed_total",
            [("tag", "http.status_code"), ("reason", "invalid")],
        ),
    }
}

/// Handler for OTLP data.
///
/// Each method takes an export request of its signal, as a body in `encoding`.
#[async_trait]
pub trait OtlpHandler: Send + Sync + 'static {
    async fn handle_metrics(&self, body: Bytes, encoding: Encoding) -> Result<(), GenericError>;
    async fn handle_logs(&self, body: Bytes, encoding: Encoding) -> Result<(), GenericError>;

    /// Handles a traces export request.
    ///
    /// `client_computed_stats` reports that the request carried a true `Datadog-Client-Computed-Stats` header, as an
    /// HTTP header or as gRPC metadata.
    async fn handle_traces(
        &self, body: Bytes, encoding: Encoding, client_computed_stats: bool,
    ) -> Result<(), GenericError>;
}

/// CORS settings for an OTLP HTTP server.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CorsConfiguration {
    /// Origins allowed to make cross-origin requests.
    pub allowed_origins: Vec<String>,
    /// Request headers allowed in cross-origin requests.
    pub allowed_headers: Vec<String>,
    /// Response headers exposed to browser clients.
    pub exposed_headers: Vec<String>,
    /// Seconds browsers may cache a preflight response.
    pub max_age: u64,
}

/// TLS configuration for an OTLP receiver, loaded from file paths on disk.
///
/// Both `cert_file` and `key_file` are required to enable TLS. When `ca_file` is set, the server requests client
/// certificates and verifies them if presented, but does not require them (optional verification).
#[derive(Clone, Debug)]
pub struct OtlpTlsConfiguration {
    cert_file: PathBuf,
    key_file: PathBuf,
    ca_file: Option<PathBuf>,
}

impl OtlpTlsConfiguration {
    /// Creates a new TLS configuration with the given certificate and key file paths.
    pub fn new(cert_file: PathBuf, key_file: PathBuf) -> Self {
        Self {
            cert_file,
            key_file,
            ca_file: None,
        }
    }

    /// Sets the CA certificate file for optional client certificate verification.
    pub fn with_ca_file(mut self, ca_file: PathBuf) -> Self {
        self.ca_file = Some(ca_file);
        self
    }

    /// Builds a `rustls::ServerConfig` from the configured file paths.
    ///
    /// # Errors
    ///
    /// If the certificate or key files cannot be read or parsed, or if the resulting configuration isn't FIPS
    /// compliant, an error will be returned.
    fn build(self) -> Result<rustls::ServerConfig, GenericError> {
        let mut builder = ServerTLSConfigBuilder::new()
            .with_cert_file(self.cert_file)
            .with_key_file(self.key_file);

        if let Some(ca_file) = self.ca_file {
            builder = builder.with_ca_file(ca_file);
        }

        builder.build()
    }
}

/// The default HTTP request body size limit (20 MiB) applied when `max_request_body_size` is `0`.
const HTTP_DEFAULT_MAX_REQUEST_BODY_SIZE: usize = 20 * 1024 * 1024;

/// Server identifier of the OTLP HTTP endpoint.
const HTTP_SERVER_ID: &str = "otlp-http";

/// Server identifier of the OTLP gRPC endpoint.
const GRPC_SERVER_ID: &str = "otlp-grpc";

/// An OTLP signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Signal {
    Metrics,
    Logs,
    Traces,
}

impl Signal {
    /// Every signal.
    pub(crate) const ALL: [Self; 3] = [Self::Metrics, Self::Logs, Self::Traces];

    /// Returns the name of the signal.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Metrics => "metrics",
            Self::Logs => "logs",
            Self::Traces => "traces",
        }
    }

    /// Returns the path of the signal's OTLP/HTTP endpoint.
    pub(crate) const fn http_path(self) -> &'static str {
        match self {
            Self::Metrics => "/v1/metrics",
            Self::Logs => "/v1/logs",
            Self::Traces => "/v1/traces",
        }
    }

    /// Returns the fully qualified name of the signal's gRPC service.
    pub(crate) const fn grpc_service_name(self) -> &'static str {
        match self {
            Self::Metrics => metrics_service_server::SERVICE_NAME,
            Self::Logs => logs_service_server::SERVICE_NAME,
            Self::Traces => trace_service_server::SERVICE_NAME,
        }
    }
}

/// How the OTLP servers serve a signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OtlpRoute {
    /// The servers don't serve the signal: a gRPC call gets `UNIMPLEMENTED`, and an HTTP request gets 404.
    Disabled,

    /// The servers decode the signal's requests and pass them to the OTLP handler.
    Internal,

    /// The servers stream the signal's requests to an upstream OTLP receiver, and stream its responses back.
    ///
    /// The proxy doesn't decode or limit the requests: the upstream receiver enforces its own limits.
    Proxied,
}

/// The route of each OTLP signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OtlpRoutes {
    /// Route of OTLP metrics.
    pub metrics: OtlpRoute,

    /// Route of OTLP logs.
    pub logs: OtlpRoute,

    /// Route of OTLP traces.
    pub traces: OtlpRoute,
}

impl OtlpRoutes {
    /// Every signal internal.
    pub const ALL_INTERNAL: Self = Self {
        metrics: OtlpRoute::Internal,
        logs: OtlpRoute::Internal,
        traces: OtlpRoute::Internal,
    };

    /// Every signal disabled.
    pub const ALL_DISABLED: Self = Self {
        metrics: OtlpRoute::Disabled,
        logs: OtlpRoute::Disabled,
        traces: OtlpRoute::Disabled,
    };

    const fn get(&self, signal: Signal) -> OtlpRoute {
        match signal {
            Signal::Metrics => self.metrics,
            Signal::Logs => self.logs,
            Signal::Traces => self.traces,
        }
    }

    /// Returns `true` if any signal is proxied.
    pub fn any_proxied(&self) -> bool {
        Signal::ALL
            .into_iter()
            .any(|signal| self.get(signal) == OtlpRoute::Proxied)
    }

    /// Returns `true` if any signal is internal.
    pub(crate) fn any_internal(&self) -> bool {
        Signal::ALL
            .into_iter()
            .any(|signal| self.get(signal) == OtlpRoute::Internal)
    }
}

/// OTLP server configuration.
///
/// Holds the raw inputs needed to construct and start the OTLP HTTP and gRPC servers. Call [`build`][Self::build] to
/// validate the configuration and spawn the servers.
///
/// A server with no endpoint doesn't start.
pub struct OtlpServerConfiguration {
    http_endpoint: Option<ListenAddress>,
    grpc_endpoint: Option<ListenAddress>,
    grpc_max_recv_msg_size_bytes: usize,
    grpc_http2_config: Http2Config,
    http_max_request_body_size: u64,
    cors: CorsConfiguration,
    http_tls: Option<OtlpTlsConfiguration>,
    grpc_tls: Option<OtlpTlsConfiguration>,
    http_server_id: MetaString,
    grpc_server_id: MetaString,
    routes: OtlpRoutes,
    proxy: Option<OtlpProxy>,
}

impl OtlpServerConfiguration {
    /// Creates a new OTLP server configuration.
    pub fn new(
        http_endpoint: Option<ListenAddress>, grpc_endpoint: Option<ListenAddress>, grpc_max_recv_msg_size_bytes: usize,
    ) -> Self {
        Self {
            http_endpoint,
            grpc_endpoint,
            grpc_max_recv_msg_size_bytes,
            grpc_http2_config: Http2Config::grpc_defaults(),
            http_max_request_body_size: 0,
            cors: CorsConfiguration::default(),
            http_tls: None,
            grpc_tls: None,
            http_server_id: MetaString::from_static(HTTP_SERVER_ID),
            grpc_server_id: MetaString::from_static(GRPC_SERVER_ID),
            routes: OtlpRoutes::ALL_INTERNAL,
            proxy: None,
        }
    }

    /// Sets the route of each signal.
    ///
    /// Defaults to [`OtlpRoutes::ALL_INTERNAL`]. A proxied signal also needs a proxy: see
    /// [`with_proxy`][Self::with_proxy].
    pub(crate) fn with_routes(mut self, routes: OtlpRoutes) -> Self {
        self.routes = routes;
        self
    }

    /// Sets the proxy that serves the proxied signals.
    pub(crate) fn with_proxy(mut self, proxy: OtlpProxy) -> Self {
        self.proxy = Some(proxy);
        self
    }

    /// Sets the HTTP/2 settings used by the gRPC endpoint.
    pub fn with_grpc_http2_config(mut self, config: Http2Config) -> Self {
        self.grpc_http2_config = config;
        self
    }

    /// Sets the maximum HTTP request body size in bytes for the HTTP receiver.
    ///
    /// A value of `0` (the default) applies the receiver's 20 MiB compatibility default. A positive
    /// value sets the limit in bytes.
    pub fn with_http_max_request_body_size(mut self, max_request_body_size: u64) -> Self {
        self.http_max_request_body_size = max_request_body_size;
        self
    }

    /// Overrides the identifiers used for the HTTP and gRPC servers.
    ///
    /// Tests give each server a unique identifier so that concurrently running tests can each find the ephemeral port
    /// their own server bound to, without picking up another test's listen address assertion.
    #[cfg(test)]
    fn with_server_ids(mut self, http_id: impl Into<MetaString>, grpc_id: impl Into<MetaString>) -> Self {
        self.http_server_id = http_id.into();
        self.grpc_server_id = grpc_id.into();
        self
    }

    /// Sets the CORS configuration for the HTTP receiver.
    pub fn with_cors(mut self, cors: CorsConfiguration) -> Self {
        self.cors = cors;
        self
    }

    /// Sets the TLS configuration for the HTTP receiver.
    ///
    /// When set, the HTTP receiver only accepts encrypted TLS connections.
    pub fn with_http_tls(mut self, tls: OtlpTlsConfiguration) -> Self {
        self.http_tls = Some(tls);
        self
    }

    /// Sets the TLS configuration for the gRPC receiver.
    ///
    /// When set, the gRPC receiver only accepts encrypted TLS connections.
    pub fn with_grpc_tls(mut self, tls: OtlpTlsConfiguration) -> Self {
        self.grpc_tls = Some(tls);
        self
    }

    /// Returns the routes of the HTTP server.
    ///
    /// A proxied signal takes every method of its path, so the upstream answers them all, CORS preflight requests
    /// included. The decoding, body limit, and CORS layers apply to the internal routes only: the upstream does its
    /// own.
    ///
    /// # Errors
    ///
    /// If a signal is proxied without an HTTP destination, an error is returned.
    fn http_router<H: OtlpHandler>(
        &self, handler: Arc<H>, memory_limiter: MemoryLimiter, metrics: Arc<Metrics>,
    ) -> Result<Router, GenericError> {
        // Apply an explicit body-size limit. A configured `0` selects the receiver's 20 MiB compatibility default;
        // a positive value is the limit in bytes. Axum's own default is not the receiver's default and must not be
        // left implicit.
        let max_body_size = if self.http_max_request_body_size == 0 {
            HTTP_DEFAULT_MAX_REQUEST_BODY_SIZE
        } else {
            self.http_max_request_body_size as usize
        };

        let mut internal_routes = Router::new();
        let mut proxied_routes = Router::new();
        for signal in Signal::ALL {
            match (self.routes.get(signal), &self.proxy) {
                // The check at the top of `build` rules out a proxied signal without a proxy.
                (OtlpRoute::Disabled, _) | (OtlpRoute::Proxied, None) => {}
                (OtlpRoute::Internal, _) => {
                    let handler = match signal {
                        Signal::Metrics => post(http_metrics_handler::<H>),
                        Signal::Logs => post(http_logs_handler::<H>),
                        Signal::Traces => post(http_traces_handler::<H>),
                    };
                    internal_routes = internal_routes.route(signal.http_path(), handler);
                }
                (OtlpRoute::Proxied, Some(proxy)) => {
                    proxied_routes = proxied_routes.route(signal.http_path(), proxy.http_service(signal)?);
                }
            }
        }

        // The middleware reads the body of each request under the limit, and decodes it. It also limits the decoded
        // body, so the routes don't apply a limit of their own.
        let decompression = Decompression::new(max_body_size, memory_limiter, metrics.clone());
        let router = internal_routes
            .layer(DefaultBodyLimit::disable())
            .layer(from_fn_with_state(decompression, Decompression::run))
            .with_state((handler, metrics));

        // Apply CORS middleware when origins are configured.
        let router = if !self.cors.allowed_origins.is_empty() {
            router.layer(build_cors_layer(&self.cors))
        } else {
            router
        };
        Ok(router.merge(proxied_routes))
    }

    /// Builds and starts the OTLP servers (HTTP and gRPC).
    ///
    /// Both servers are spawned into the scope of the current process, and they stop as soon as that process is told to
    /// stop. The handler is dropped once both have exited, so the component can drain a channel that the handler feeds
    /// until it closes. The servers run on `worker_pool` rather than the component's runtime, since request handling
    /// shouldn't contend with the runtime driving the topology, and decoding can be compute-heavy for large requests.
    ///
    /// # Errors
    ///
    /// If the gRPC endpoint isn't a TCP or Unix address, the listen addresses can't be bound, the TLS configuration is
    /// invalid, or a signal is proxied without a proxy or without a destination for the protocol it arrives on, an
    /// error is returned.
    pub async fn build<H: OtlpHandler>(
        self, handler: H, memory_limiter: MemoryLimiter, metrics: Metrics, worker_pool: &Handle,
    ) -> Result<(), GenericError> {
        if self.routes.any_proxied() && self.proxy.is_none() {
            return Err(generic_error!("An OTLP signal is proxied, but no OTLP proxy is set."));
        }

        let otlp_handler = Arc::new(handler);
        let metrics = Arc::new(metrics);
        let http_server = match self.http_endpoint.clone() {
            Some(endpoint) => Some((
                endpoint,
                self.http_router(otlp_handler.clone(), memory_limiter.clone(), metrics.clone())?,
            )),
            None => None,
        };

        // Validate TLS configurations before spawning. A server with no endpoint doesn't start, so its TLS
        // configuration isn't loaded.
        let http_tls_config = match self.http_tls {
            Some(tls) if self.http_endpoint.is_some() => Some(tls.build()?),
            _ => None,
        };
        let grpc_tls_config = match self.grpc_tls {
            Some(tls) if self.grpc_endpoint.is_some() => Some(tls.build()?),
            _ => None,
        };

        // Create and spawn the gRPC server.
        //
        // The gRPC endpoint is served by an HTTP server: gRPC is HTTP/2 with a distinct route naming convention, so
        // the generated services are just another route set. It is restricted to HTTP/2 because the OTLP gRPC port
        // only ever serves gRPC, and an HTTP/1.1 caller belongs on the HTTP endpoint instead.
        //
        // A proxied signal takes the whole path prefix of its service, so the upstream answers every method of it. It
        // replaces the internal service rather than sitting next to it, since both register the same paths.
        if let Some(grpc_endpoint) = self.grpc_endpoint {
            let inner_grpc = GrpcServiceImpl::new(otlp_handler.clone(), memory_limiter.clone(), metrics.clone());
            let max_decoding_message_size = self.grpc_max_recv_msg_size_bytes;
            let mut grpc_server = HttpServer::from_listen_address(grpc_endpoint);
            let mut proxied_grpc_routes = Router::new();
            for signal in Signal::ALL {
                match (self.routes.get(signal), &self.proxy) {
                    // The check at the top of `build` rules out a proxied signal without a proxy.
                    (OtlpRoute::Disabled, _) | (OtlpRoute::Proxied, None) => {}
                    (OtlpRoute::Internal, _) => {
                        let inner = inner_grpc.clone();
                        grpc_server = match signal {
                            Signal::Metrics => grpc_server.add_grpc_service(
                                MetricsServiceServer::new(inner).max_decoding_message_size(max_decoding_message_size),
                            ),
                            Signal::Logs => grpc_server.add_grpc_service(
                                LogsServiceServer::new(inner).max_decoding_message_size(max_decoding_message_size),
                            ),
                            Signal::Traces => grpc_server.add_grpc_service(
                                TraceServiceServer::new(inner).max_decoding_message_size(max_decoding_message_size),
                            ),
                        };
                    }
                    (OtlpRoute::Proxied, Some(proxy)) => {
                        let path = format!("/{}/{{*method}}", signal.grpc_service_name());
                        proxied_grpc_routes = proxied_grpc_routes.route(&path, proxy.grpc_service(signal)?);
                    }
                }
            }

            // The server answers misses with `UNIMPLEMENTED` only when it has an internal service, so set that answer
            // here too, for a server with only proxied or disabled signals.
            let mut grpc_server = grpc_server
                .add_routes(proxied_grpc_routes.fallback(unmatched_route))
                .with_http2_only()
                .with_http2_config(self.grpc_http2_config)
                .with_server_id(self.grpc_server_id)
                .with_worker_pool(worker_pool.clone());

            if let Some(tls_config) = grpc_tls_config {
                grpc_server = grpc_server.with_tls_config(tls_config);
            }

            runtime::nested_supervisor(grpc_server.into_supervisor())
                .needed()
                .stops_with_owner()
                .spawn();
        }

        // Create and spawn the HTTP server.
        if let Some((http_endpoint, http_router)) = http_server {
            let mut http_server = HttpServer::from_listen_address(http_endpoint)
                .add_routes(http_router)
                .with_server_id(self.http_server_id)
                .with_worker_pool(worker_pool.clone());

            if let Some(tls_config) = http_tls_config {
                http_server = http_server.with_tls_config(tls_config);
            }

            runtime::nested_supervisor(http_server.into_supervisor())
                .needed()
                .stops_with_owner()
                .spawn();
        }

        Ok(())
    }
}

/// Builds a CORS layer from the resolved CORS configuration.
///
/// A bare `*` in the list of allowed origins enables allow-all; otherwise the first `*` in an origin is a partial wildcard
/// (for example, `http://*.domain.com` matches `http://foo.domain.com`).
fn build_cors_layer(cors: &CorsConfiguration) -> CorsLayer {
    let mut layer = CorsLayer::new();
    let allowed_origins = cors
        .allowed_origins
        .iter()
        .map(|origin| origin.to_ascii_lowercase())
        .collect::<Vec<_>>();

    let allows_any_origin = allowed_origins.iter().any(|origin| origin == "*");
    if allows_any_origin {
        layer = layer.allow_origin(Any);
    } else {
        layer = layer.allow_origin(AllowOrigin::predicate(move |origin, _request_parts| {
            let Ok(origin) = origin.to_str() else {
                return false;
            };
            let origin = origin.to_ascii_lowercase();

            allowed_origins.iter().any(|pattern| origin_matches(pattern, &origin))
        }));
    }

    // Preflight must permit the methods browser exporters use; without this the browser blocks
    // the actual request even when the origin is allowed.
    layer = layer.allow_methods([Method::GET, Method::POST, Method::HEAD]);

    if cors.allowed_headers.iter().any(|h| h == "*") {
        layer = layer.allow_headers(Any);
    } else {
        let mut headers: Vec<HeaderName> = cors
            .allowed_headers
            .iter()
            .filter_map(|h| HeaderName::from_str(h).ok())
            .collect();
        headers.extend_from_slice(&IMPLICIT_HEADERS);
        if cors.allowed_headers.is_empty() {
            headers.push(HeaderName::from_static("x-requested-with"));
        }
        layer = layer.allow_headers(headers);
    }

    // Exposed headers.
    if !cors.exposed_headers.is_empty() {
        let headers: Vec<HeaderName> = cors
            .exposed_headers
            .iter()
            .filter_map(|h| HeaderName::from_str(h).ok())
            .collect();
        layer = layer.expose_headers(headers);
    }

    // Max age.
    if cors.max_age > 0 {
        layer = layer.max_age(std::time::Duration::from_secs(cors.max_age));
    }

    // Wildcard CORS responses cannot permit browser credentials.
    if !allows_any_origin
        && !cors.allowed_headers.iter().any(|header| header == "*")
        && !cors.exposed_headers.iter().any(|header| header == "*")
    {
        layer = layer.allow_credentials(true);
    }

    layer
}

/// Matches an Origin header against an allowed-origin pattern with first-`*` wildcard semantics.
fn origin_matches(pattern: &str, origin: &str) -> bool {
    let mut parts = pattern.splitn(2, '*');
    let prefix = parts.next().unwrap_or("");
    let Some(suffix) = parts.next() else {
        return pattern == origin;
    };

    origin.starts_with(prefix) && origin.ends_with(suffix) && origin.len() >= prefix.len() + suffix.len()
}

/// HTTP handler for OTLP metrics requests.
async fn http_metrics_handler<H: OtlpHandler>(
    State((handler, metrics)): State<(Arc<H>, Arc<Metrics>)>, encoding: Encoding, body: Bytes,
) -> response::Response {
    metrics.bytes_received().increment(body.len() as u64);

    match handler.handle_metrics(body, encoding).await {
        Ok(()) => encoding.export_response(Signal::Metrics),
        Err(e) => http_failure(Signal::Metrics, encoding, &e),
    }
}

/// HTTP handler for OTLP logs requests.
async fn http_logs_handler<H: OtlpHandler>(
    State((handler, metrics)): State<(Arc<H>, Arc<Metrics>)>, encoding: Encoding, body: Bytes,
) -> response::Response {
    metrics.bytes_received().increment(body.len() as u64);

    match handler.handle_logs(body, encoding).await {
        Ok(()) => encoding.export_response(Signal::Logs),
        Err(e) => http_failure(Signal::Logs, encoding, &e),
    }
}

/// HTTP handler for OTLP traces requests.
async fn http_traces_handler<H: OtlpHandler>(
    State((handler, metrics)): State<(Arc<H>, Arc<Metrics>)>, encoding: Encoding, headers: HeaderMap, body: Bytes,
) -> response::Response {
    metrics.bytes_received().increment(body.len() as u64);
    let client_computed_stats = is_header_true(header_str(&headers, &COMPUTED_STATS_HEADER));

    match handler.handle_traces(body, encoding, client_computed_stats).await {
        Ok(()) => encoding.export_response(Signal::Traces),
        Err(e) => http_failure(Signal::Traces, encoding, &e),
    }
}

/// Returns the HTTP answer for a request of `signal` that failed.
///
/// The body is a `google.rpc.Status` in `encoding`, as the OpenTelemetry Collector's OTLP receiver writes it. The
/// error sets the codes:
///
/// - A request that is at fault gets `400` and `InvalidArgument`, with the reason.
/// - A request that the pipeline can't take gets `503` and `Unavailable`, with the reason. The client can retry it.
/// - Every other failure gets `500` and `Internal`. The message doesn't show the internal error.
fn http_failure(signal: Signal, encoding: Encoding, error: &GenericError) -> response::Response {
    let signal_name = signal.as_str();
    if let Some(bad_request) = error.downcast_ref::<BadRequestError>() {
        warn!(%error, "Rejected invalid OTLP {signal_name} request.");
        return encoding.status(StatusCode::BAD_REQUEST, Code::InvalidArgument, bad_request.to_string());
    }

    error!(%error, "Failed to handle OTLP {signal_name}.");
    match error.downcast_ref::<UnavailableError>() {
        Some(unavailable) => encoding.status(
            StatusCode::SERVICE_UNAVAILABLE,
            Code::Unavailable,
            unavailable.to_string(),
        ),
        None => encoding.status(
            StatusCode::INTERNAL_SERVER_ERROR,
            Code::Internal,
            "Internal processing error".to_string(),
        ),
    }
}

/// Returns the gRPC status for a traces request that failed.
///
/// A request that is at fault gets `InvalidArgument`, with the reason. This is the code that the gRPC specification
/// gives to a request that the client got wrong. It keeps client mistakes apart from server faults, so that the status
/// alone tells an operator whether to look at the client or at the data plane.
///
/// This differs on purpose from the OpenTelemetry Collector's OTLP receiver. It checks the length of an identifier
/// while its gRPC codec decodes the request, and grpc-go answers any decode failure with `Internal`. Over HTTP the
/// Collector answers `400`, as ADP does.
///
/// Every other failure gets the status of [`grpc_failure`].
fn grpc_traces_failure(error: &GenericError) -> Status {
    if let Some(bad_request) = error.downcast_ref::<BadRequestError>() {
        warn!(%error, "Rejected invalid OTLP traces request.");
        Status::invalid_argument(bad_request.to_string())
    } else {
        grpc_failure(Signal::Traces, error)
    }
}

/// Returns the gRPC status for a request of `signal` that failed.
///
/// A request that the pipeline can't take gets `Unavailable`, with the reason, as the OpenTelemetry Collector answers a pipeline error
/// that isn't permanent. The client can retry it. Every other failure gets `Internal`. The message doesn't show the
/// internal error.
fn grpc_failure(signal: Signal, error: &GenericError) -> Status {
    error!(%error, "Failed to handle OTLP {}.", signal.as_str());
    match error.downcast_ref::<UnavailableError>() {
        Some(unavailable) => Status::unavailable(unavailable.to_string()),
        None => Status::internal("Internal processing error"),
    }
}

/// Returns whether gRPC request metadata carries a true `Datadog-Client-Computed-Stats` header.
///
/// gRPC metadata keys are lowercase, which is how the header's name is spelled.
fn grpc_client_computed_stats(metadata: &MetadataMap) -> bool {
    let value = metadata
        .get(COMPUTED_STATS_HEADER.as_str())
        .and_then(|value| simdutf8::basic::from_utf8(value.as_bytes()).ok());
    is_header_true(value)
}

/// gRPC service implementation that delegates to the handler.
struct GrpcServiceImpl<H> {
    handler: Arc<H>,
    memory_limiter: MemoryLimiter,
    metrics: Arc<Metrics>,
}

impl<H> GrpcServiceImpl<H> {
    fn new(handler: Arc<H>, memory_limiter: MemoryLimiter, metrics: Arc<Metrics>) -> Self {
        Self {
            handler,
            memory_limiter,
            metrics,
        }
    }
}

impl<H> Clone for GrpcServiceImpl<H> {
    fn clone(&self) -> Self {
        Self {
            handler: self.handler.clone(),
            memory_limiter: self.memory_limiter.clone(),
            metrics: self.metrics.clone(),
        }
    }
}

#[async_trait]
impl<H: OtlpHandler> MetricsService for GrpcServiceImpl<H> {
    async fn export(
        &self, request: TonicRequest<ExportMetricsServiceRequest>,
    ) -> Result<Response<ExportMetricsServiceResponse>, Status> {
        self.memory_limiter.wait_for_capacity().await;

        let raw_bytes = request.into_inner().encode_to_vec();
        self.metrics.bytes_received().increment(raw_bytes.len() as u64);

        match self
            .handler
            .handle_metrics(Bytes::from(raw_bytes), Encoding::Protobuf)
            .await
        {
            Ok(()) => Ok(Response::new(ExportMetricsServiceResponse { partial_success: None })),
            Err(e) => Err(grpc_failure(Signal::Metrics, &e)),
        }
    }
}

#[async_trait]
impl<H: OtlpHandler> LogsService for GrpcServiceImpl<H> {
    async fn export(
        &self, request: TonicRequest<ExportLogsServiceRequest>,
    ) -> Result<Response<ExportLogsServiceResponse>, Status> {
        self.memory_limiter.wait_for_capacity().await;

        let raw_bytes = request.into_inner().encode_to_vec();
        self.metrics.bytes_received().increment(raw_bytes.len() as u64);

        match self
            .handler
            .handle_logs(Bytes::from(raw_bytes), Encoding::Protobuf)
            .await
        {
            Ok(()) => Ok(Response::new(ExportLogsServiceResponse { partial_success: None })),
            Err(e) => Err(grpc_failure(Signal::Logs, &e)),
        }
    }
}

#[async_trait]
impl<H: OtlpHandler> TraceService for GrpcServiceImpl<H> {
    async fn export(
        &self, request: TonicRequest<ExportTraceServiceRequest>,
    ) -> Result<Response<ExportTraceServiceResponse>, Status> {
        self.memory_limiter.wait_for_capacity().await;

        let client_computed_stats = grpc_client_computed_stats(request.metadata());
        let raw_bytes = request.into_inner().encode_to_vec();
        self.metrics.bytes_received().increment(raw_bytes.len() as u64);

        match self
            .handler
            .handle_traces(Bytes::from(raw_bytes), Encoding::Protobuf, client_computed_stats)
            .await
        {
            Ok(()) => Ok(Response::new(ExportTraceServiceResponse { partial_success: None })),
            Err(e) => Err(grpc_traces_failure(&e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::{
        body::Body,
        http::{header, Request},
        routing::post,
    };
    use rustls::pki_types::ServerName;
    use saluki_core::{
        accounting::MemoryLimiter,
        components::ComponentContext,
        runtime::{state::IdentifierFilter, test_util::TestSupervisor},
    };
    use saluki_io::net::{client::http::HttpProtocol, BoundListenAddress};
    use saluki_metrics::test::TestRecorder;
    use saluki_tls::test_util::SelfSignedCert;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::TlsConnector;
    use tower::ServiceExt;

    use super::decompression::BODY_TOO_LARGE;
    use super::proxy::OtlpProxyDestinations;
    use super::test_util::{
        bound_port, grpc_frame, grpc_ok, http_ok, proxy_to, wait_for_port, FakeUpstream, Received, RecordingHandler,
        TestClient, TestServers,
    };
    use super::*;
    use crate::common::datadog::test_util::init_crypto_provider;

    struct NoopHandler;

    #[async_trait]
    impl OtlpHandler for NoopHandler {
        async fn handle_metrics(&self, _body: Bytes, _encoding: Encoding) -> Result<(), GenericError> {
            Ok(())
        }

        async fn handle_logs(&self, _body: Bytes, _encoding: Encoding) -> Result<(), GenericError> {
            Ok(())
        }

        async fn handle_traces(
            &self, _body: Bytes, _encoding: Encoding, _client_computed_stats: bool,
        ) -> Result<(), GenericError> {
            Ok(())
        }
    }

    /// A kind of error that a handler can fail with.
    #[derive(Clone, Copy, Debug)]
    enum Failure {
        BadRequest,
        Unavailable,
        Internal,
    }

    /// A handler that fails every request with the same kind of error.
    struct FailingHandler {
        failure: Failure,
    }

    impl FailingHandler {
        fn error(&self) -> GenericError {
            match self.failure {
                Failure::BadRequest => BadRequestError::InvalidId {
                    kind: bad_request::IdKind::TraceId,
                    field: "trace ID",
                    length: 8,
                    expected: 16,
                }
                .into(),
                Failure::Unavailable => UnavailableError::ConverterClosed.into(),
                Failure::Internal => generic_error!("The internal state is broken."),
            }
        }
    }

    #[async_trait]
    impl OtlpHandler for FailingHandler {
        async fn handle_metrics(&self, _body: Bytes, _encoding: Encoding) -> Result<(), GenericError> {
            Err(self.error())
        }

        async fn handle_logs(&self, _body: Bytes, _encoding: Encoding) -> Result<(), GenericError> {
            Err(self.error())
        }

        async fn handle_traces(
            &self, _body: Bytes, _encoding: Encoding, _client_computed_stats: bool,
        ) -> Result<(), GenericError> {
            Err(self.error())
        }
    }

    fn failing_service(failure: Failure) -> GrpcServiceImpl<FailingHandler> {
        GrpcServiceImpl::new(
            Arc::new(FailingHandler { failure }),
            MemoryLimiter::noop(),
            Arc::new(Metrics::for_tests()),
        )
    }

    #[tokio::test]
    async fn grpc_traces_export_rejects_a_bad_request_with_invalid_argument() {
        let status = TraceService::export(
            &failing_service(Failure::BadRequest),
            TonicRequest::new(Default::default()),
        )
        .await
        .unwrap_err();

        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert_eq!(
            status.message(),
            "invalid TraceID length: the trace ID has 8 bytes. It must be empty or have 16 bytes."
        );
    }

    #[tokio::test]
    async fn grpc_traces_export_fails_other_errors_with_internal() {
        let status = TraceService::export(
            &failing_service(Failure::Internal),
            TonicRequest::new(Default::default()),
        )
        .await
        .unwrap_err();

        assert_eq!(status.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn grpc_export_fails_an_unavailable_pipeline_with_unavailable() {
        let service = failing_service(Failure::Unavailable);

        let statuses = [
            MetricsService::export(&service, TonicRequest::new(Default::default()))
                .await
                .unwrap_err(),
            LogsService::export(&service, TonicRequest::new(Default::default()))
                .await
                .unwrap_err(),
            TraceService::export(&service, TonicRequest::new(Default::default()))
                .await
                .unwrap_err(),
        ];

        for status in statuses {
            assert_eq!(status.code(), tonic::Code::Unavailable);
            assert_eq!(status.message(), "The converter is closed.");
        }
    }

    #[tokio::test]
    async fn grpc_metrics_and_logs_export_fail_a_bad_request_with_internal() {
        let service = failing_service(Failure::BadRequest);

        let metrics = MetricsService::export(&service, TonicRequest::new(Default::default()))
            .await
            .unwrap_err();
        let logs = LogsService::export(&service, TonicRequest::new(Default::default()))
            .await
            .unwrap_err();

        assert_eq!(metrics.code(), tonic::Code::Internal);
        assert_eq!(logs.code(), tonic::Code::Internal);
    }

    /// Returns the `google.rpc.Status` of a failure answer, and checks that it is in `encoding`.
    fn status_in(response: Received, encoding: Encoding) -> otlp_protos::google::rpc::Status {
        assert_eq!(response.headers[header::CONTENT_TYPE], encoding.content_type());
        match encoding {
            Encoding::Protobuf => {
                otlp_protos::google::rpc::Status::decode(response.body).expect("body should be a protobuf status")
            }
            Encoding::Json => {
                otlp_protos::serde::from_json_slice(&response.body).expect("body should be a JSON status")
            }
        }
    }

    /// Checks that an HTTP export of `signal` in each encoding fails as `failure` asks.
    async fn assert_http_failure(port: u16, signal: Signal, failure: Failure) {
        let (expected_status, expected_code, expected_message) = match failure {
            Failure::BadRequest => (
                StatusCode::BAD_REQUEST,
                tonic::Code::InvalidArgument,
                "invalid TraceID length: the trace ID has 8 bytes. It must be empty or have 16 bytes.",
            ),
            Failure::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                tonic::Code::Unavailable,
                "The converter is closed.",
            ),
            Failure::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                tonic::Code::Internal,
                "Internal processing error",
            ),
        };

        for encoding in [Encoding::Protobuf, Encoding::Json] {
            let response = http_export(port, signal, encoding, Vec::new()).await;
            assert_eq!(
                response.status, expected_status,
                "{signal:?}, {failure:?}, {encoding:?}"
            );
            let status = status_in(response, encoding);
            assert_eq!(
                status.code,
                i32::from(expected_code),
                "{signal:?}, {failure:?}, {encoding:?}"
            );
            assert_eq!(
                status.message, expected_message,
                "{signal:?}, {failure:?}, {encoding:?}"
            );
            assert!(status.details.is_empty(), "{signal:?}, {failure:?}, {encoding:?}");
        }
    }

    #[tokio::test]
    async fn http_request_status_follows_the_error() {
        for failure in [Failure::BadRequest, Failure::Unavailable, Failure::Internal] {
            let servers = TestServers::start(
                &format!("http-failure-{failure:?}"),
                TestServers::configuration(),
                FailingHandler { failure },
            )
            .await;

            for signal in Signal::ALL {
                assert_http_failure(servers.http_port, signal, failure).await;
            }

            servers.shutdown().await;
        }
    }

    #[tokio::test]
    async fn http_request_success_returns_an_export_response() {
        let servers = TestServers::start("http-success", TestServers::configuration(), NoopHandler).await;

        for signal in Signal::ALL {
            let response = http_export(servers.http_port, signal, Encoding::Protobuf, Vec::new()).await;
            assert_eq!(response.status, StatusCode::OK, "{signal:?}");
            assert_eq!(
                response.headers[header::CONTENT_TYPE],
                "application/x-protobuf",
                "{signal:?}"
            );
            assert_eq!(response.body.as_ref(), [0x0a, 0x00], "{signal:?}");
            let has_partial_success = match signal {
                Signal::Metrics => ExportMetricsServiceResponse::decode(response.body)
                    .expect("body should be a metrics export response")
                    .partial_success
                    .is_some(),
                Signal::Logs => ExportLogsServiceResponse::decode(response.body)
                    .expect("body should be a logs export response")
                    .partial_success
                    .is_some(),
                Signal::Traces => ExportTraceServiceResponse::decode(response.body)
                    .expect("body should be a traces export response")
                    .partial_success
                    .is_some(),
            };
            assert!(has_partial_success, "{signal:?}");
        }

        servers.shutdown().await;
    }

    #[tokio::test]
    async fn http_json_request_gets_a_json_export_response() {
        let handler = RecordingHandler::default();
        let servers = TestServers::start("http-json-success", TestServers::configuration(), handler.clone()).await;

        for signal in Signal::ALL {
            let response = http_export(servers.http_port, signal, Encoding::Json, b"{}".to_vec()).await;
            assert_eq!(response.status, StatusCode::OK, "{signal:?}");
            assert_eq!(response.headers[header::CONTENT_TYPE], "application/json", "{signal:?}");
            assert_eq!(response.body.as_ref(), br#"{"partialSuccess":{}}"#, "{signal:?}");
            assert_eq!(handler.encodings(signal), [Encoding::Json], "{signal:?}");
        }

        servers.shutdown().await;
    }

    /// A handler that decodes each request as OTLP JSON, as the OTLP source does.
    struct JsonHandler;

    impl JsonHandler {
        fn decode<M: serde::de::DeserializeOwned + Default>(body: Bytes) -> Result<(), GenericError> {
            otlp_protos::serde::from_json_slice::<M>(&body).map_err(|source| BadRequestError::DecodeJson { source })?;
            Ok(())
        }
    }

    #[async_trait]
    impl OtlpHandler for JsonHandler {
        async fn handle_metrics(&self, body: Bytes, _encoding: Encoding) -> Result<(), GenericError> {
            Self::decode::<ExportMetricsServiceRequest>(body)
        }

        async fn handle_logs(&self, body: Bytes, _encoding: Encoding) -> Result<(), GenericError> {
            Self::decode::<ExportLogsServiceRequest>(body)
        }

        async fn handle_traces(
            &self, body: Bytes, _encoding: Encoding, _client_computed_stats: bool,
        ) -> Result<(), GenericError> {
            Self::decode::<ExportTraceServiceRequest>(body)
        }
    }

    #[tokio::test]
    async fn http_invalid_json_gets_bad_request_with_a_json_status() {
        let servers = TestServers::start("http-json-invalid", TestServers::configuration(), JsonHandler).await;

        for signal in Signal::ALL {
            let response = http_export(servers.http_port, signal, Encoding::Json, b"not json".to_vec()).await;
            assert_eq!(response.status, StatusCode::BAD_REQUEST, "{signal:?}");
            let status = status_in(response, Encoding::Json);
            assert_eq!(status.code, i32::from(tonic::Code::InvalidArgument), "{signal:?}");
            assert!(
                status.message.starts_with("The request body is not valid JSON: "),
                "{signal:?}: {}",
                status.message
            );
        }

        servers.shutdown().await;
    }

    #[tokio::test]
    async fn http_unsupported_media_type_gets_415_before_the_body_is_read() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let handler = RecordingHandler::default();
        let router = TestServers::configuration()
            .with_http_max_request_body_size(64)
            .http_router(
                Arc::new(handler.clone()),
                MemoryLimiter::noop(),
                Arc::new(build_metrics(&test_component_context())),
            )
            .expect("router should build");

        // The body is over the limit and isn't gzip, so reading or decoding it would answer 400.
        let cases = [
            vec![],
            vec![("content-type", "text/plain")],
            vec![("content-type", "application/protobuf")],
            vec![("content-type", "text/plain"), ("content-encoding", "gzip")],
        ];
        for signal in Signal::ALL {
            for headers in &cases {
                let (status, response_headers, body) = post_through(&router, signal, headers, vec![0; 65]).await;
                assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{signal:?}, {headers:?}");
                assert_eq!(
                    response_headers[header::CONTENT_TYPE],
                    "text/plain",
                    "{signal:?}, {headers:?}"
                );
                assert_eq!(
                    body, "415 unsupported media type, supported: [application/json, application/x-protobuf]",
                    "{signal:?}, {headers:?}"
                );
            }
            assert_eq!(handler.count(signal), 0, "{signal:?}");
        }
        assert_eq!(
            recorder.counter((
                "component_errors_total",
                &[
                    ("component_id", "otlp_test"),
                    ("component_type", "source"),
                    ("reason", "bad_request"),
                ]
            )),
            Some((Signal::ALL.len() * cases.len()) as u64)
        );
    }

    #[tokio::test]
    async fn grpc_export_passes_protobuf_to_the_handler() {
        let handler = RecordingHandler::default();
        let service = GrpcServiceImpl::new(
            Arc::new(handler.clone()),
            MemoryLimiter::noop(),
            Arc::new(Metrics::for_tests()),
        );

        MetricsService::export(&service, TonicRequest::new(Default::default()))
            .await
            .unwrap();
        LogsService::export(&service, TonicRequest::new(Default::default()))
            .await
            .unwrap();
        TraceService::export(&service, TonicRequest::new(Default::default()))
            .await
            .unwrap();

        for signal in Signal::ALL {
            assert_eq!(handler.encodings(signal), [Encoding::Protobuf], "{signal:?}");
        }
    }

    fn assert_bytes_received(recorder: &TestRecorder, expected_size: u64) {
        assert_eq!(
            recorder.counter((
                "component_bytes_received_total",
                &[
                    ("component_id", "otlp_test"),
                    ("component_type", "source"),
                    ("source", "otlp"),
                ]
            )),
            Some(expected_size)
        );
    }

    fn test_component_context() -> ComponentContext {
        ComponentContext::test_source("otlp_test")
    }

    #[tokio::test]
    async fn grpc_metrics_export_updates_bytes_received() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let metrics = Arc::new(build_metrics(&test_component_context()));
        let service = GrpcServiceImpl::new(Arc::new(NoopHandler), MemoryLimiter::noop(), metrics);
        let request = ExportMetricsServiceRequest {
            resource_metrics: vec![otlp_protos::opentelemetry::proto::metrics::v1::ResourceMetrics::default()],
        };
        let expected_size = request.encode_to_vec().len() as u64;

        MetricsService::export(&service, TonicRequest::new(request))
            .await
            .unwrap();

        assert_bytes_received(&recorder, expected_size);
    }

    #[tokio::test]
    async fn grpc_logs_export_updates_bytes_received() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let metrics = Arc::new(build_metrics(&test_component_context()));
        let service = GrpcServiceImpl::new(Arc::new(NoopHandler), MemoryLimiter::noop(), metrics);
        let request = ExportLogsServiceRequest {
            resource_logs: vec![otlp_protos::opentelemetry::proto::logs::v1::ResourceLogs::default()],
        };
        let expected_size = request.encode_to_vec().len() as u64;

        LogsService::export(&service, TonicRequest::new(request)).await.unwrap();

        assert_bytes_received(&recorder, expected_size);
    }

    #[tokio::test]
    async fn grpc_traces_export_updates_bytes_received() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let metrics = Arc::new(build_metrics(&test_component_context()));
        let service = GrpcServiceImpl::new(Arc::new(NoopHandler), MemoryLimiter::noop(), metrics);
        let request = ExportTraceServiceRequest {
            resource_spans: vec![otlp_protos::opentelemetry::proto::trace::v1::ResourceSpans::default()],
        };
        let expected_size = request.encode_to_vec().len() as u64;

        TraceService::export(&service, TonicRequest::new(request))
            .await
            .unwrap();

        assert_bytes_received(&recorder, expected_size);
    }

    #[test]
    fn origin_matcher_matches_rs_cors_patterns() {
        assert!(origin_matches("http://*.example.com", "http://foo.example.com"));
        assert!(origin_matches("http://*.example.com", "http://.example.com"));
        assert!(!origin_matches(
            "http://*.example.com",
            "http://foo.example.com.evil.com"
        ));
        assert!(origin_matches("http://*.example.com/*", "http://foo.example.com/*"));
        assert!(!origin_matches("http://*.example.com/*", "http://foo.example.com/bar"));
        assert!(origin_matches("http://example.com", "http://example.com"));
        assert!(!origin_matches("http://example.com", "http://other.com"));
    }

    #[tokio::test]
    async fn cors_layer_matches_partial_wildcard_origin() {
        let app = Router::new()
            .route("/", post(|| async { StatusCode::NO_CONTENT }))
            .layer(build_cors_layer(&CorsConfiguration {
                allowed_origins: vec!["HTTP://*.EXAMPLE.COM".to_string()],
                ..Default::default()
            }));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header(header::ORIGIN, "http://api.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some("http://api.example.com")
        );
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .and_then(|value| value.to_str().ok()),
            Some("true")
        );
    }

    #[tokio::test]
    async fn cors_layer_rejects_unrelated_partial_wildcard_origin() {
        let app = Router::new()
            .route("/", post(|| async { StatusCode::NO_CONTENT }))
            .layer(build_cors_layer(&CorsConfiguration {
                allowed_origins: vec!["http://*.example.com".to_string()],
                ..Default::default()
            }));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header(header::ORIGIN, "https://evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert!(response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
    }

    #[tokio::test]
    async fn cors_layer_allows_any_origin_for_bare_wildcard() {
        let app = Router::new()
            .route("/", post(|| async { StatusCode::NO_CONTENT }))
            .layer(build_cors_layer(&CorsConfiguration {
                allowed_origins: vec!["*".to_string()],
                ..Default::default()
            }));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header(header::ORIGIN, "https://evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some("*")
        );
        assert!(response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
            .is_none());
    }

    #[tokio::test]
    async fn cors_preflight_allows_post_method() {
        let app = Router::new()
            .route("/", post(|| async { StatusCode::NO_CONTENT }))
            .layer(build_cors_layer(&CorsConfiguration {
                allowed_origins: vec!["*".to_string()],
                ..Default::default()
            }));

        let response = app
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/")
                    .header(header::ORIGIN, "http://example.com")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let allowed_methods = response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_METHODS)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        assert!(allowed_methods.contains("POST"));
    }

    /// Waits for a Unix socket file to appear, retrying briefly to avoid races with async
    /// server startup.
    #[cfg(unix)]
    async fn wait_for_socket(path: &std::path::Path) {
        for _ in 0..100 {
            if path.exists() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("Unix socket at {} did not appear within 500ms", path.display());
    }

    #[tokio::test]
    async fn http_body_limit_rejects_oversized_request() {
        // Exercises the full OtlpServerConfiguration wiring: a configured `max_request_body_size` must
        // flow through the builder into the axum `DefaultBodyLimit` layer and reject oversized
        // requests. See issue #2068 and PR #2494 review.
        let supervisor = TestSupervisor::start("otlp-test").await;

        let http_server_id = "http-body-limit-rejects-oversized-request";
        let grpc_endpoint = ListenAddress::tcp_loopback(0);
        let http_endpoint = ListenAddress::tcp_loopback(0);

        // Build with a small body limit (64 bytes) through the builder.
        let max_body_size: usize = 64;
        supervisor
            .scope(
                OtlpServerConfiguration::new(Some(http_endpoint), Some(grpc_endpoint), 4 * 1024 * 1024)
                    .with_server_ids(http_server_id, "grpc-body-limit-rejects-oversized-request")
                    .with_http_max_request_body_size(max_body_size as u64)
                    .build(
                        NoopHandler,
                        MemoryLimiter::noop(),
                        Metrics::for_tests(),
                        &tokio::runtime::Handle::current(),
                    ),
            )
            .await
            .expect("build should succeed");

        let http_port = bound_port(&supervisor, http_server_id).await;
        wait_for_port(http_port).await;

        // Send an oversized request and verify it is rejected.
        let oversized_body = vec![0u8; max_body_size + 1];
        let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{http_port}"))
            .await
            .expect("should connect to HTTP server");

        let request = format!(
            "POST /v1/metrics HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/x-protobuf\r\nContent-Length: {}\r\n\r\n",
            oversized_body.len()
        );
        use tokio::io::AsyncWriteExt;
        stream.write_all(request.as_bytes()).await.expect("write request line");
        stream.write_all(&oversized_body).await.expect("write body");
        stream.flush().await.expect("flush");

        // Read the response status line.
        use tokio::io::AsyncReadExt;
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.expect("read response");
        let response_str = String::from_utf8_lossy(&response);
        assert!(
            response_str.starts_with("HTTP/1.1 400"),
            "expected 400 BAD_REQUEST, got: {}",
            response_str.lines().next().unwrap_or("<empty>")
        );

        supervisor
            .shutdown()
            .await
            .expect("supervisor should shut down cleanly");
    }

    #[tokio::test]
    async fn http_body_default_limit_rejects_oversized_request() {
        // When `max_request_body_size` is `0` (the default), the receiver applies a 20 MiB limit.
        // A request body exceeding 20 MiB must be rejected with 400.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let supervisor = TestSupervisor::start("otlp-test").await;

        let http_server_id = "http-body-default-limit-rejects-oversized-request";
        let grpc_endpoint = ListenAddress::tcp_loopback(0);
        let http_endpoint = ListenAddress::tcp_loopback(0);

        // Build with the default (`max_request_body_size=0` → 20 MiB limit) — no explicit limit set.
        supervisor
            .scope(
                OtlpServerConfiguration::new(Some(http_endpoint), Some(grpc_endpoint), 4 * 1024 * 1024)
                    .with_server_ids(http_server_id, "grpc-body-default-limit-rejects-oversized-request")
                    .build(
                        NoopHandler,
                        MemoryLimiter::noop(),
                        Metrics::for_tests(),
                        &tokio::runtime::Handle::current(),
                    ),
            )
            .await
            .expect("build should succeed");

        let http_port = bound_port(&supervisor, http_server_id).await;
        wait_for_port(http_port).await;

        // Send a body of 20 MiB + 1 byte — one byte over the default limit.
        let oversized_body = vec![0u8; HTTP_DEFAULT_MAX_REQUEST_BODY_SIZE + 1];
        let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{http_port}"))
            .await
            .expect("should connect to HTTP server");

        let request = format!(
            "POST /v1/metrics HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/x-protobuf\r\nContent-Length: {}\r\n\r\n",
            oversized_body.len()
        );
        stream.write_all(request.as_bytes()).await.expect("write request line");
        stream.write_all(&oversized_body).await.expect("write body");
        stream.flush().await.expect("flush");

        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.expect("read response");
        let response_str = String::from_utf8_lossy(&response);
        assert!(
            response_str.starts_with("HTTP/1.1 400"),
            "expected 400 BAD_REQUEST for body exceeding 20 MiB default, got: {}",
            response_str.lines().next().unwrap_or("<empty>")
        );

        supervisor
            .shutdown()
            .await
            .expect("supervisor should shut down cleanly");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn build_succeeds_with_unix_grpc_endpoint() {
        let dir = tempfile::tempdir().expect("temp dir should be created");
        let grpc_socket = dir.path().join("grpc.sock");
        let grpc_endpoint = ListenAddress::try_from(format!("unix://{}", grpc_socket.display()).as_str())
            .expect("Unix gRPC endpoint should parse");
        // Use an ephemeral TCP port for HTTP since we are only testing the gRPC path here.
        let http_endpoint = ListenAddress::Tcp("127.0.0.1:0".parse().expect("addr should parse"));

        let supervisor = TestSupervisor::start("otlp-test").await;

        // The servers spawn on the ambient supervisor, so the build has to run under the one they belong to.
        let result = supervisor
            .scope(
                OtlpServerConfiguration::new(Some(http_endpoint), Some(grpc_endpoint), 4 * 1024 * 1024).build(
                    NoopHandler,
                    MemoryLimiter::noop(),
                    Metrics::for_tests(),
                    &tokio::runtime::Handle::current(),
                ),
            )
            .await;

        assert!(
            result.is_ok(),
            "build should succeed with a Unix gRPC endpoint, got: {:?}",
            result.err()
        );

        supervisor
            .shutdown()
            .await
            .expect("supervisor should shut down cleanly");
    }

    #[tokio::test]
    async fn build_starts_only_the_servers_with_an_endpoint() {
        let supervisor = TestSupervisor::start("otlp-test").await;

        // A server with no endpoint doesn't load its TLS files, which here don't exist.
        let missing_tls = || OtlpTlsConfiguration::new("/missing/cert.pem".into(), "/missing/key.pem".into());

        // The HTTP server alone.
        supervisor
            .scope(
                OtlpServerConfiguration::new(Some(ListenAddress::tcp_loopback(0)), None, 4 * 1024 * 1024)
                    .with_server_ids("http-only-http", "http-only-grpc")
                    .with_grpc_tls(missing_tls())
                    .build(
                        NoopHandler,
                        MemoryLimiter::noop(),
                        Metrics::for_tests(),
                        &tokio::runtime::Handle::current(),
                    ),
            )
            .await
            .expect("build should succeed with only an HTTP endpoint");

        bound_port(&supervisor, "http-only-http").await;
        assert_eq!(supervisor.active_children(), 1);
        assert_not_bound(&supervisor, "http-only-grpc");

        // The gRPC server alone.
        supervisor
            .scope(
                OtlpServerConfiguration::new(None, Some(ListenAddress::tcp_loopback(0)), 4 * 1024 * 1024)
                    .with_server_ids("grpc-only-http", "grpc-only-grpc")
                    .with_http_tls(missing_tls())
                    .build(
                        NoopHandler,
                        MemoryLimiter::noop(),
                        Metrics::for_tests(),
                        &tokio::runtime::Handle::current(),
                    ),
            )
            .await
            .expect("build should succeed with only a gRPC endpoint");

        bound_port(&supervisor, "grpc-only-grpc").await;
        assert_eq!(supervisor.active_children(), 2);
        assert_not_bound(&supervisor, "grpc-only-http");

        supervisor
            .shutdown()
            .await
            .expect("supervisor should shut down cleanly");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grpc_export_works_over_unix_socket() {
        use otlp_protos::opentelemetry::proto::collector::metrics::v1::metrics_service_client::MetricsServiceClient;

        let dir = tempfile::tempdir().expect("temp dir should be created");
        let grpc_socket = dir.path().join("grpc.sock");
        let grpc_endpoint = ListenAddress::try_from(format!("unix://{}", grpc_socket.display()).as_str())
            .expect("Unix gRPC endpoint should parse");
        let http_endpoint = ListenAddress::Tcp("127.0.0.1:0".parse().expect("addr should parse"));

        let supervisor = TestSupervisor::start("otlp-test").await;

        supervisor
            .scope(
                OtlpServerConfiguration::new(Some(http_endpoint), Some(grpc_endpoint), 4 * 1024 * 1024).build(
                    NoopHandler,
                    MemoryLimiter::noop(),
                    Metrics::for_tests(),
                    &tokio::runtime::Handle::current(),
                ),
            )
            .await
            .expect("build should succeed");

        wait_for_socket(&grpc_socket).await;

        // Connect a tonic gRPC client over the Unix socket and send a metrics export request.
        let endpoint_str = format!("unix://{}", grpc_socket.display());
        let channel = tonic::transport::Endpoint::from_shared(endpoint_str)
            .expect("endpoint should parse")
            .connect()
            .await
            .expect("should connect to gRPC server over Unix socket");

        let mut client = MetricsServiceClient::new(channel);
        let request = ExportMetricsServiceRequest {
            resource_metrics: vec![otlp_protos::opentelemetry::proto::metrics::v1::ResourceMetrics::default()],
        };
        let response = client.export(request).await.expect("export should succeed");

        // A successful response has an empty partial_success (None).
        assert_eq!(response.into_inner().partial_success, None);

        supervisor
            .shutdown()
            .await
            .expect("supervisor should shut down cleanly");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn http_metrics_export_reaches_the_handler_over_unix_socket() {
        use std::sync::Mutex;
        use std::time::Duration;

        use otlp_protos::opentelemetry::proto::metrics::v1::{
            metric::Data, number_data_point::Value, Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics,
        };
        use saluki_core::runtime::state::DataspaceUpdate;
        use tokio::net::UnixStream;

        /// Records the name of each metric that the receiver hands to the handler.
        #[derive(Clone, Default)]
        struct MetricNameHandler {
            names: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl OtlpHandler for MetricNameHandler {
            async fn handle_metrics(&self, body: Bytes, _encoding: Encoding) -> Result<(), GenericError> {
                let request = ExportMetricsServiceRequest::decode(body)?;
                let names = request
                    .resource_metrics
                    .into_iter()
                    .flat_map(|resource| resource.scope_metrics)
                    .flat_map(|scope| scope.metrics)
                    .map(|metric| metric.name);
                self.names.lock().expect("lock should not be poisoned").extend(names);
                Ok(())
            }

            async fn handle_logs(&self, _body: Bytes, _encoding: Encoding) -> Result<(), GenericError> {
                Err(generic_error!("Unexpected logs request."))
            }

            async fn handle_traces(
                &self, _body: Bytes, _encoding: Encoding, _client_computed_stats: bool,
            ) -> Result<(), GenericError> {
                Err(generic_error!("Unexpected traces request."))
            }
        }

        let dir = tempfile::tempdir().expect("temp dir should be created");
        let http_socket = dir.path().join("http.sock");
        let http_server_id = "http-metrics-export-over-unix-socket";
        let handler = MetricNameHandler::default();

        let supervisor = TestSupervisor::start("otlp-test").await;

        // Only the HTTP receiver runs, so a response can only come from it.
        supervisor
            .scope(
                OtlpServerConfiguration::new(Some(ListenAddress::Unix(http_socket.clone())), None, 4 * 1024 * 1024)
                    .with_server_ids(http_server_id, "grpc-metrics-export-over-unix-socket")
                    .build(
                        handler.clone(),
                        MemoryLimiter::noop(),
                        Metrics::for_tests(),
                        &tokio::runtime::Handle::current(),
                    ),
            )
            .await
            .expect("build should succeed");

        // The receiver asserts its address once the listener is bound, so the connection below doesn't race the bind.
        let mut bound = supervisor
            .dataspace()
            .subscribe::<BoundListenAddress>(IdentifierFilter::exact(format!("http-server-{http_server_id}")));
        match tokio::time::timeout(Duration::from_secs(5), bound.recv()).await {
            Ok(Some(DataspaceUpdate::Asserted(_, BoundListenAddress::Unix(path)))) => assert_eq!(path, http_socket),
            update => panic!("expected the HTTP receiver to bind the Unix socket, got {update:?}"),
        }

        let metric_name = "otlp.http.unix.requests";
        let request = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![Metric {
                        name: metric_name.to_string(),
                        data: Some(Data::Gauge(Gauge {
                            data_points: vec![NumberDataPoint {
                                value: Some(Value::AsDouble(1.0)),
                                ..Default::default()
                            }],
                        })),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let body = request.encode_to_vec();

        // POST the export as protobuf, the way an OTLP HTTP exporter does.
        let mut stream = UnixStream::connect(&http_socket)
            .await
            .expect("should connect to the HTTP receiver over the Unix socket");
        let head = format!(
            "POST /v1/metrics HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/x-protobuf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream
            .write_all(head.as_bytes())
            .await
            .expect("request head should be written");
        stream.write_all(&body).await.expect("request body should be written");
        stream.flush().await.expect("request should be flushed");

        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
            .await
            .expect("response should arrive in time")
            .expect("response should be read");
        let response_str = String::from_utf8_lossy(&response);
        assert!(
            response_str.starts_with("HTTP/1.1 200"),
            "expected 200 OK, got: {}",
            response_str.lines().next().unwrap_or("<empty>")
        );

        // The receiver answers after the handler returns, so the handler has already seen the metric. A bound socket
        // or a 200 alone doesn't show that the export got through.
        assert_eq!(
            *handler.names.lock().expect("lock should not be poisoned"),
            [metric_name]
        );

        supervisor
            .shutdown()
            .await
            .expect("supervisor should shut down cleanly");
    }

    /// Builds a `rustls::ClientConfig` that trusts the self-signed certificate.
    fn self_signed_client_config(cert: &SelfSignedCert) -> rustls::ClientConfig {
        let mut root_store = rustls::RootCertStore::empty();
        root_store.add(cert.cert_chain().into_iter().next().unwrap()).unwrap();
        rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth()
    }

    /// Starts an `OtlpServerConfiguration` with TLS enabled on both HTTP and gRPC, returning the bound ports and
    /// the self-signed certificate (so callers can build a matching client config).
    async fn start_otlp_server_with_tls(server_id: &str) -> (u16, u16, SelfSignedCert, TestSupervisor) {
        let _ = saluki_tls::initialize_default_crypto_provider();
        let supervisor = TestSupervisor::start("otlp-tls-test").await;

        let cert = SelfSignedCert::localhost();
        let http_endpoint = ListenAddress::tcp_loopback(0);
        let grpc_endpoint = ListenAddress::tcp_loopback(0);

        // Write the cert and key to temp files so OtlpTlsConfiguration can load them.
        let tempdir = tempfile::tempdir().expect("temp dir should be created");
        let cert_path = tempdir.path().join("cert.pem");
        let key_path = tempdir.path().join("key.pem");
        cert.write_cert_pem(&cert_path);
        cert.write_key_pem(&key_path);

        let http_server_id = format!("otlp-http-test-{}", server_id);
        let grpc_server_id = format!("otlp-grpc-test-{}", server_id);

        let tls_config = OtlpTlsConfiguration::new(cert_path, key_path);
        let server_config = OtlpServerConfiguration::new(Some(http_endpoint), Some(grpc_endpoint), 4 * 1024 * 1024)
            .with_server_ids(&*http_server_id, &*grpc_server_id)
            .with_http_tls(tls_config.clone())
            .with_grpc_tls(tls_config);

        supervisor
            .scope(server_config.build(
                NoopHandler,
                MemoryLimiter::noop(),
                Metrics::for_tests(),
                &tokio::runtime::Handle::current(),
            ))
            .await
            .expect("OTLP server with TLS should start");

        let http_port = bound_port(&supervisor, &http_server_id).await;
        let grpc_port = bound_port(&supervisor, &grpc_server_id).await;
        wait_for_port(http_port).await;
        wait_for_port(grpc_port).await;

        (http_port, grpc_port, cert, supervisor)
    }

    /// Asserts that the server with identifier `id` has not bound a listen address.
    fn assert_not_bound(supervisor: &TestSupervisor, id: &str) {
        let id = format!("http-server-{}", id);
        let bound = supervisor
            .dataspace()
            .current_values::<BoundListenAddress>(IdentifierFilter::exact(id.clone()));

        assert!(
            bound.is_empty(),
            "'{id}' should not bind a listen address, got {bound:?}"
        );
    }

    #[tokio::test]
    async fn http_tls_handshake_succeeds_with_trusted_cert() {
        let (http_port, _grpc_port, cert, supervisor) = start_otlp_server_with_tls("http-tls-handshake-succeeds").await;

        // Connect a TLS client to the HTTP port and verify the handshake completes.
        let connector = TlsConnector::from(Arc::new(self_signed_client_config(&cert)));
        let stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{}", http_port))
            .await
            .expect("should connect to HTTP port");
        let server_name = ServerName::try_from("localhost").unwrap();
        let mut tls_stream = connector
            .connect(server_name, stream)
            .await
            .expect("TLS handshake should succeed with trusted self-signed cert");

        // Send a minimal HTTP request to confirm the server is serving over TLS.
        tls_stream
            .write_all(b"GET /v1/traces HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .expect("should write HTTP request over TLS");

        // Read the response — any HTTP response means TLS is working.
        let mut buf = [0u8; 1024];
        let n = tls_stream
            .read(&mut buf)
            .await
            .expect("should read HTTP response over TLS");
        let response = String::from_utf8_lossy(&buf[..n]);
        assert!(
            response.starts_with("HTTP/"),
            "expected an HTTP response, got: {response}"
        );

        // Close the connection before shutting down the supervisor so the server can drain cleanly.
        let _ = tls_stream.shutdown().await;

        supervisor
            .shutdown()
            .await
            .expect("supervisor should shut down cleanly");
    }

    #[tokio::test]
    async fn grpc_tls_handshake_succeeds_with_trusted_cert() {
        let (_http_port, grpc_port, cert, supervisor) = start_otlp_server_with_tls("grpc-tls-handshake-succeeds").await;

        // Connect a TLS client to the gRPC port and verify the handshake completes.
        // We use a raw TLS connection rather than a full gRPC client to keep the test simple — completing the
        // handshake proves the server is serving TLS.
        let connector = TlsConnector::from(Arc::new(self_signed_client_config(&cert)));
        let stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{}", grpc_port))
            .await
            .expect("should connect to gRPC port");
        let server_name = ServerName::try_from("localhost").unwrap();
        let mut tls_stream = connector
            .connect(server_name, stream)
            .await
            .expect("TLS handshake should succeed with trusted self-signed cert");

        // Send an HTTP/2 connection preface to confirm the gRPC server is speaking HTTP/2 over TLS.
        tls_stream
            .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
            .await
            .expect("should write HTTP/2 preface over TLS");

        // Read any response — the server may send a settings frame or close. Either way, the handshake succeeded.
        let mut buf = [0u8; 1024];
        let _ = tls_stream.read(&mut buf).await;

        // Close the connection before shutting down the supervisor so the server can drain cleanly.
        let _ = tls_stream.shutdown().await;

        supervisor
            .shutdown()
            .await
            .expect("supervisor should shut down cleanly");
    }

    #[tokio::test]
    async fn http_tls_handshake_fails_without_trusted_cert() {
        let (http_port, _grpc_port, _cert, supervisor) = start_otlp_server_with_tls("http-tls-handshake-fails").await;

        // Connect a TLS client with an empty root store — the handshake should fail because the self-signed cert
        // is not trusted.
        let client_config = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(client_config));
        let stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{}", http_port))
            .await
            .expect("should connect to HTTP port");
        let server_name = ServerName::try_from("localhost").unwrap();
        let result = connector.connect(server_name, stream).await;

        assert!(result.is_err(), "TLS handshake should fail without trusted cert");

        supervisor
            .shutdown()
            .await
            .expect("supervisor should shut down cleanly");
    }

    /// Sends an empty export request for `signal` over gRPC and returns the resulting status code.
    async fn grpc_export_code(port: u16, signal: Signal) -> tonic::Code {
        use otlp_protos::opentelemetry::proto::collector::logs::v1::logs_service_client::LogsServiceClient;
        use otlp_protos::opentelemetry::proto::collector::metrics::v1::metrics_service_client::MetricsServiceClient;
        use otlp_protos::opentelemetry::proto::collector::trace::v1::trace_service_client::TraceServiceClient;

        let channel = tonic::transport::Endpoint::from_shared(format!("http://127.0.0.1:{port}"))
            .expect("endpoint should parse")
            .connect()
            .await
            .expect("should connect to the gRPC server");
        let result = match signal {
            Signal::Metrics => MetricsServiceClient::new(channel)
                .export(ExportMetricsServiceRequest::default())
                .await
                .map(|_| ()),
            Signal::Logs => LogsServiceClient::new(channel)
                .export(ExportLogsServiceRequest::default())
                .await
                .map(|_| ()),
            Signal::Traces => TraceServiceClient::new(channel)
                .export(ExportTraceServiceRequest::default())
                .await
                .map(|_| ()),
        };
        match result {
            Ok(()) => tonic::Code::Ok,
            Err(status) => status.code(),
        }
    }

    /// Sends an export request for `signal` over HTTP, with a body in `encoding`, and returns the whole response.
    async fn http_export(port: u16, signal: Signal, encoding: Encoding, body: Vec<u8>) -> Received {
        TestClient::new(HttpProtocol::Http1)
            .send(
                "POST",
                &format!("http://127.0.0.1:{port}{}", signal.http_path()),
                &[("content-type", encoding.content_type())],
                body,
            )
            .await
            .expect("HTTP server should answer")
    }

    #[tokio::test]
    async fn each_signal_is_served_by_its_route() {
        // Each signal takes each route once over three runs, with the other signals on the other routes.
        const ROUTES: [OtlpRoute; 3] = [OtlpRoute::Disabled, OtlpRoute::Internal, OtlpRoute::Proxied];

        for rotation in 0..ROUTES.len() {
            let route_of = |signal: Signal| {
                let index = Signal::ALL
                    .iter()
                    .position(|s| *s == signal)
                    .expect("signal should be listed");
                ROUTES[(index + rotation) % ROUTES.len()]
            };
            let routes = OtlpRoutes {
                metrics: route_of(Signal::Metrics),
                logs: route_of(Signal::Logs),
                traces: route_of(Signal::Traces),
            };
            let grpc_upstream = FakeUpstream::tcp(grpc_ok).await;
            let http_upstream = FakeUpstream::tcp(http_ok).await;
            let handler = RecordingHandler::default();
            let servers = TestServers::start(
                &format!("routes-{rotation}"),
                TestServers::configuration()
                    .with_routes(routes)
                    .with_proxy(proxy_to(&grpc_upstream, &http_upstream)),
                handler.clone(),
            )
            .await;

            for signal in Signal::ALL {
                let route = route_of(signal);
                let (expected_code, expected_status) = match route {
                    OtlpRoute::Disabled => (tonic::Code::Unimplemented, StatusCode::NOT_FOUND),
                    OtlpRoute::Internal | OtlpRoute::Proxied => (tonic::Code::Ok, StatusCode::OK),
                };
                assert_eq!(
                    grpc_export_code(servers.grpc_port, signal).await,
                    expected_code,
                    "gRPC {signal:?} on {route:?}"
                );
                assert_eq!(
                    http_export(servers.http_port, signal, Encoding::Protobuf, Vec::new())
                        .await
                        .status,
                    expected_status,
                    "HTTP {signal:?} on {route:?}"
                );

                let grpc_path = format!("/{}/Export", signal.grpc_service_name());
                let proxied = |upstream: &FakeUpstream, path: &str| {
                    upstream
                        .requests()
                        .iter()
                        .filter(|request| request.path_and_query == path)
                        .count()
                };
                let (expected_handled, expected_proxied) = match route {
                    OtlpRoute::Disabled => (0, 0),
                    OtlpRoute::Internal => (2, 0),
                    OtlpRoute::Proxied => (0, 1),
                };
                assert_eq!(handler.count(signal), expected_handled, "{signal:?} on {route:?}");
                assert_eq!(
                    proxied(&grpc_upstream, &grpc_path),
                    expected_proxied,
                    "gRPC {signal:?} on {route:?}"
                );
                assert_eq!(
                    proxied(&http_upstream, signal.http_path()),
                    expected_proxied,
                    "HTTP {signal:?} on {route:?}"
                );
            }

            servers.shutdown().await;
        }
    }

    #[tokio::test]
    async fn grpc_logs_export_replaces_invalid_utf8() {
        let handler = RecordingHandler::default();
        let servers = TestServers::start("grpc-invalid-utf8", TestServers::configuration(), handler.clone()).await;

        // Each request holds a resource whose first attribute key is two bytes of invalid UTF-8.
        let message = [0x0a, 0x08, 0x0a, 0x06, 0x0a, 0x04, 0x0a, 0x02, 0xe0, 0xa0];
        let mut codes = Vec::new();
        for signal in [Signal::Logs, Signal::Metrics, Signal::Traces] {
            let response = TestClient::new(HttpProtocol::Http2)
                .send(
                    "POST",
                    &format!(
                        "http://127.0.0.1:{}/{}/Export",
                        servers.grpc_port,
                        signal.grpc_service_name()
                    ),
                    &[("content-type", "application/grpc"), ("te", "trailers")],
                    grpc_frame(&message),
                )
                .await
                .expect("gRPC server should answer");
            let status = response
                .trailers
                .as_ref()
                .and_then(|trailers| trailers.get("grpc-status"))
                .or_else(|| response.headers.get("grpc-status"))
                .expect("response should have a gRPC status");
            codes.push((signal, status.to_str().expect("status should be ASCII").to_string()));
        }

        // Logs replace the invalid UTF-8. Metrics and traces reject it, with `Internal`.
        assert_eq!(
            codes,
            [
                (Signal::Logs, "0".to_string()),
                (Signal::Metrics, "13".to_string()),
                (Signal::Traces, "13".to_string()),
            ]
        );
        assert_eq!(handler.count(Signal::Metrics) + handler.count(Signal::Traces), 0);
        let bodies = handler.bodies(Signal::Logs);
        assert_eq!(bodies.len(), 1);
        let request = ExportLogsServiceRequest::decode(bodies[0].clone()).expect("handler body should decode");
        let resource = request.resource_logs[0]
            .resource
            .as_ref()
            .expect("resource should be set");
        assert_eq!(resource.attributes[0].key, "\u{fffd}");

        servers.shutdown().await;
    }

    #[tokio::test]
    async fn grpc_export_answers_malformed_protobuf_with_internal() {
        let handler = RecordingHandler::default();
        let servers = TestServers::start("grpc-malformed", TestServers::configuration(), handler.clone()).await;

        for signal in Signal::ALL {
            // Field 1 claims more bytes than the message holds.
            let response = TestClient::new(HttpProtocol::Http2)
                .send(
                    "POST",
                    &format!(
                        "http://127.0.0.1:{}/{}/Export",
                        servers.grpc_port,
                        signal.grpc_service_name()
                    ),
                    &[("content-type", "application/grpc"), ("te", "trailers")],
                    grpc_frame(&[0x0a, 0x7f]),
                )
                .await
                .expect("gRPC server should answer");
            let status = response
                .trailers
                .as_ref()
                .and_then(|trailers| trailers.get("grpc-status"))
                .or_else(|| response.headers.get("grpc-status"));
            assert_eq!(status.map(|status| status.as_bytes()), Some(&b"13"[..]), "{signal:?}");
            assert_eq!(handler.count(signal), 0, "{signal:?}");
        }

        servers.shutdown().await;
    }

    #[tokio::test]
    async fn grpc_server_without_internal_signals_answers_misses_with_unimplemented() {
        // With no internal service, the gRPC server has no fallback of its own, so `build` sets one.
        for route in [OtlpRoute::Disabled, OtlpRoute::Proxied] {
            let upstream = FakeUpstream::tcp(grpc_ok).await;
            let servers = TestServers::start(
                &format!("grpc-misses-{route:?}"),
                TestServers::configuration()
                    .with_routes(OtlpRoutes {
                        metrics: route,
                        logs: route,
                        traces: route,
                    })
                    .with_proxy(proxy_to(&upstream, &upstream)),
                RecordingHandler::default(),
            )
            .await;

            let response = TestClient::new(HttpProtocol::Http2)
                .send(
                    "POST",
                    &format!("http://127.0.0.1:{}/unknown.v1.Service/Method", servers.grpc_port),
                    &[("content-type", "application/grpc"), ("te", "trailers")],
                    Bytes::new(),
                )
                .await
                .expect("gRPC server should answer");
            assert_eq!(response.status, StatusCode::OK, "{route:?}");
            assert_eq!(response.headers["grpc-status"], "12", "{route:?}");
            assert!(upstream.requests().is_empty(), "{route:?}");

            servers.shutdown().await;
        }
    }

    #[tokio::test]
    async fn http_body_limit_applies_to_internal_signals_only() {
        // The upstream receiver enforces its own limit on proxied requests.
        let upstream = FakeUpstream::tcp(http_ok).await;
        let servers = TestServers::start(
            "http-body-limit-internal-only",
            TestServers::configuration()
                .with_http_max_request_body_size(64)
                .with_routes(OtlpRoutes {
                    metrics: OtlpRoute::Proxied,
                    ..OtlpRoutes::ALL_INTERNAL
                })
                .with_proxy(proxy_to(&upstream, &upstream)),
            RecordingHandler::default(),
        )
        .await;

        let body = vec![7u8; 1024];
        assert_eq!(
            http_export(servers.http_port, Signal::Metrics, Encoding::Protobuf, body.clone())
                .await
                .status,
            StatusCode::OK
        );
        assert_eq!(
            http_export(servers.http_port, Signal::Logs, Encoding::Protobuf, body.clone())
                .await
                .status,
            StatusCode::BAD_REQUEST
        );
        let requests = upstream.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].body, body);

        servers.shutdown().await;
    }

    #[tokio::test]
    async fn cors_applies_to_internal_signals_only() {
        // The upstream answers CORS for a proxied signal, preflights included.
        let upstream = FakeUpstream::tcp(|_| {
            let mut response = axum::response::Response::new(Body::empty());
            *response.status_mut() = StatusCode::NO_CONTENT;
            response
                .headers_mut()
                .insert("x-upstream", header::HeaderValue::from_static("yes"));
            response
        })
        .await;
        let servers = TestServers::start(
            "cors-internal-only",
            TestServers::configuration()
                .with_cors(CorsConfiguration {
                    allowed_origins: vec!["http://example.com".to_string()],
                    ..Default::default()
                })
                .with_routes(OtlpRoutes {
                    metrics: OtlpRoute::Proxied,
                    ..OtlpRoutes::ALL_INTERNAL
                })
                .with_proxy(proxy_to(&upstream, &upstream)),
            RecordingHandler::default(),
        )
        .await;

        let mut client = TestClient::new(HttpProtocol::Http1);
        let preflight = [
            ("origin", "http://example.com"),
            ("access-control-request-method", "POST"),
        ];
        let uri = |signal: Signal| format!("http://127.0.0.1:{}{}", servers.http_port, signal.http_path());

        let proxied = client
            .send("OPTIONS", &uri(Signal::Metrics), &preflight, Bytes::new())
            .await
            .expect("proxy should answer");
        assert_eq!(proxied.status, StatusCode::NO_CONTENT);
        assert_eq!(proxied.headers["x-upstream"], "yes");
        assert!(!proxied.headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));

        let proxied = client
            .send(
                "POST",
                &uri(Signal::Metrics),
                &[("origin", "http://example.com")],
                Bytes::new(),
            )
            .await
            .expect("proxy should answer");
        assert!(!proxied.headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));

        let internal = client
            .send("OPTIONS", &uri(Signal::Logs), &preflight, Bytes::new())
            .await
            .expect("server should answer");
        assert_eq!(
            internal.headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "http://example.com"
        );
        assert!(!internal.headers.contains_key("x-upstream"));

        let methods: Vec<_> = upstream.requests().into_iter().map(|request| request.method).collect();
        assert_eq!(methods, [Method::OPTIONS, Method::POST]);

        servers.shutdown().await;
    }

    #[tokio::test]
    async fn build_fails_for_a_proxied_signal_without_a_proxy() {
        let supervisor = TestSupervisor::start("otlp-test").await;
        let result = supervisor
            .scope(
                TestServers::configuration()
                    .with_server_ids("http-proxied-without-proxy", "grpc-proxied-without-proxy")
                    .with_routes(OtlpRoutes {
                        logs: OtlpRoute::Proxied,
                        ..OtlpRoutes::ALL_INTERNAL
                    })
                    .build(
                        RecordingHandler::default(),
                        MemoryLimiter::noop(),
                        Metrics::for_tests(),
                        &tokio::runtime::Handle::current(),
                    ),
            )
            .await;

        let error = result.expect_err("build should fail");
        assert_eq!(
            error.to_string(),
            "An OTLP signal is proxied, but no OTLP proxy is set."
        );

        supervisor
            .shutdown()
            .await
            .expect("supervisor should shut down cleanly");
    }

    #[tokio::test]
    async fn build_fails_for_a_proxied_signal_without_a_destination_for_its_protocol() {
        let upstream = FakeUpstream::tcp(http_ok).await;
        init_crypto_provider();
        let proxy = OtlpProxy::new(
            &OtlpProxyDestinations {
                grpc: None,
                http: Some(upstream.destination.clone()),
            },
            MetricsBuilder::default(),
        )
        .expect("proxy should build");

        let supervisor = TestSupervisor::start("otlp-test").await;
        let result = supervisor
            .scope(
                TestServers::configuration()
                    .with_server_ids("http-proxied-without-destination", "grpc-proxied-without-destination")
                    .with_routes(OtlpRoutes {
                        logs: OtlpRoute::Proxied,
                        ..OtlpRoutes::ALL_INTERNAL
                    })
                    .with_proxy(proxy)
                    .build(
                        RecordingHandler::default(),
                        MemoryLimiter::noop(),
                        Metrics::for_tests(),
                        &tokio::runtime::Handle::current(),
                    ),
            )
            .await;

        let error = result.expect_err("build should fail");
        assert_eq!(
            error.to_string(),
            "An OTLP signal is proxied over gRPC, but the OTLP proxy has no gRPC destination."
        );

        supervisor
            .shutdown()
            .await
            .expect("supervisor should shut down cleanly");
    }

    /// Sends a POST request with `headers` and `body` to the path of `signal` through `router`.
    ///
    /// Returns the status, the headers and the body of the response.
    async fn post_through(
        router: &Router, signal: Signal, headers: &[(&'static str, &str)], body: Vec<u8>,
    ) -> (StatusCode, header::HeaderMap, Bytes) {
        let mut request = Request::post(signal.http_path())
            .body(Body::from(body))
            .expect("request should build");
        *request.headers_mut() = super::test_util::header_map(headers);
        let response = router.clone().oneshot(request).await.expect("router should answer");
        let status = response.status();
        let headers = response.headers().clone();
        let body = http_body_util::BodyExt::collect(response.into_body())
            .await
            .expect("response body should be readable")
            .to_bytes();
        (status, headers, body)
    }

    async fn gzip(data: &[u8]) -> Vec<u8> {
        use tokio::io::AsyncWriteExt as _;

        let mut encoder = async_compression::tokio::write::GzipEncoder::new(Vec::new());
        encoder.write_all(data).await.expect("gzip should encode");
        encoder.shutdown().await.expect("gzip should encode");
        encoder.into_inner()
    }

    #[tokio::test]
    async fn http_internal_signals_get_the_decoded_body() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let handler = RecordingHandler::default();
        let router = TestServers::configuration()
            .http_router(
                Arc::new(handler.clone()),
                MemoryLimiter::noop(),
                Arc::new(build_metrics(&test_component_context())),
            )
            .expect("router should build");

        let payload = b"an OTLP export request".repeat(8);
        for signal in Signal::ALL {
            let headers = [("content-type", "application/x-protobuf"), ("content-encoding", "gzip")];
            let (status, _, body) = post_through(&router, signal, &headers, gzip(&payload).await).await;
            assert_eq!(status, StatusCode::OK, "{signal:?}: {body:?}");
            assert_eq!(handler.bodies(signal), [payload.as_slice()], "{signal:?}");
        }
        assert_bytes_received(&recorder, 3 * payload.len() as u64);
    }

    #[tokio::test]
    async fn http_body_failures_get_bad_request() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let handler = RecordingHandler::default();
        let router = TestServers::configuration()
            .with_http_max_request_body_size(64)
            .http_router(
                Arc::new(handler.clone()),
                MemoryLimiter::noop(),
                Arc::new(build_metrics(&test_component_context())),
            )
            .expect("router should build");

        const PROTOBUF: (&str, &str) = ("content-type", "application/x-protobuf");
        let cases = [
            (vec![PROTOBUF], vec![0; 65], BODY_TOO_LARGE.to_string()),
            (
                vec![PROTOBUF, ("content-encoding", "gzip")],
                gzip(&[0; 65]).await,
                BODY_TOO_LARGE.to_string(),
            ),
            (
                vec![PROTOBUF, ("content-encoding", "br")],
                vec![0; 8],
                "unsupported Content-Encoding: br".to_string(),
            ),
        ];
        for (headers, body, expected) in &cases {
            let (status, _, body) = post_through(&router, Signal::Logs, headers, body.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{headers:?}");
            let status = otlp_protos::google::rpc::Status::decode(body).expect("body should be a status");
            assert_eq!(status.code, i32::from(tonic::Code::InvalidArgument), "{headers:?}");
            assert_eq!(&status.message, expected, "{headers:?}");
        }
        assert_eq!(handler.count(Signal::Logs), 0);
        assert_eq!(
            recorder.counter((
                "component_errors_total",
                &[
                    ("component_id", "otlp_test"),
                    ("component_type", "source"),
                    ("reason", "bad_request"),
                ]
            )),
            Some(cases.len() as u64)
        );
    }

    #[tokio::test]
    async fn http_non_post_methods_get_method_not_allowed_before_the_body_is_read() {
        let router = TestServers::configuration()
            .http_router(
                Arc::new(RecordingHandler::default()),
                MemoryLimiter::noop(),
                Arc::new(build_metrics(&test_component_context())),
            )
            .expect("router should build");

        let mut request = Request::put(Signal::Logs.http_path())
            .body(Body::from(vec![0; 8]))
            .expect("request should build");
        *request.headers_mut() = super::test_util::header_map(&[("content-encoding", "br")]);
        let response = router.oneshot(request).await.expect("router should answer");
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn http_proxied_signals_pass_the_encoded_body_through() {
        let upstream = FakeUpstream::tcp(http_ok).await;
        let handler = RecordingHandler::default();
        let router = TestServers::configuration()
            .with_routes(OtlpRoutes {
                metrics: OtlpRoute::Proxied,
                ..OtlpRoutes::ALL_INTERNAL
            })
            .with_proxy(proxy_to(&upstream, &upstream))
            .http_router(
                Arc::new(handler.clone()),
                MemoryLimiter::noop(),
                Arc::new(Metrics::for_tests()),
            )
            .expect("router should build");

        let body = b"not brotli, but the proxy doesn't look".to_vec();
        let (status, _, response) =
            post_through(&router, Signal::Metrics, &[("content-encoding", "br")], body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{response:?}");

        let requests = upstream.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].headers[header::CONTENT_ENCODING], "br");
        assert_eq!(requests[0].body, body);
        assert_eq!(handler.count(Signal::Metrics), 0);
    }
}
