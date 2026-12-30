//! Datadog forwarder I/O.
//!
//! # Supervision
//!
//! Every task here is a supervised child of the process that spawns the forwarder. In practice, that process is the
//! forwarder component. The tasks make a subtree below the component. The main I/O loop and the background refreshers
//! are children of the component. Each endpoint has an I/O loop below the main I/O loop. When sketch shadowing is
//! enabled, a separate endpoint loop owns shadow concurrency, backoff, and a bounded, memory-only retry queue. Shadow
//! dispatch never waits for queue capacity, so validation failures cannot block authoritative traffic.
//!
//! A drain can outlast the five-second default timeout of a closure-based task, so the main I/O loop and the endpoint
//! loops have no timeout of their own. Each endpoint loop bounds its own drain instead, and the component's shutdown
//! timeout halts it only if that drain overruns.
//!
//! Shutdown needs no explicit handshake between them, because the tasks are connected by channels and each stops at
//! its own terminal condition. Dropping [`Handle`] closes the transaction channel, so the main I/O loop finishes and
//! drops its per-endpoint senders, so each endpoint loop drains and flushes its retry queue. Each owner waits for its
//! children. Thus, the drain occurs in order, but no task needs to know the order. The refreshers have no terminal
//! condition at all and are therefore [`Brutal`][saluki_core::runtime::ShutdownStrategy::Brutal].
//!
//! When its input closes, an endpoint loop sends the transactions that wait in its high-priority queue for a first
//! attempt, for at most [`stop_timeout`][ForwarderConfiguration::stop_timeout]. Input still buffered in the channel
//! at close joins the high-priority queue even when it's full, because the channel bounds it and it's already in
//! memory. Transactions that overflowed into the retry queue are not sent. It does not retry, and it does not wait for
//! a backoff: a failed or blocked send goes to the retry queue. When the grace elapses, the loop cancels every request
//! in flight, requeues their transactions, and flushes its retry queue, which persists them if disk storage is enabled.
//! [`stop_wait_for_inflight`][ForwarderConfiguration::stop_wait_for_inflight] decides whether requests in flight at
//! close share the grace or are cancelled at once. A zero grace cancels them at once in both cases. A request that the
//! remote endpoint had already received may be sent again after a restart. If an owner halts the loop before it
//! flushes, nothing pending is persisted.
//!
//! The retry circuit breaker in the endpoint's service stack carries out the cancellation. It already holds a copy of
//! each request in flight in case it must be retried, and hands that copy back so that it can be requeued.
//!
//! In-flight requests remain an ordinary [`JoinSet`] owned by their endpoint loop rather than supervised children,
//! because the loop consumes each result to decide whether the transaction is done or needs re-enqueuing. Their
//! lifetime is already nested inside a supervised task, so they are torn down with it.
//!
//! # Missing
//!
//! - Avoid initializing the process-wide crypto provider from tests.

use std::{
    collections::VecDeque,
    error::Error as _,
    future::poll_fn,
    ops::ControlFlow,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use bytes::{Buf, Bytes};
use http::{Request, StatusCode, Uri};
use http_body::Body;
use http_body_util::BodyExt as _;
use hyper::{body::Incoming, Response};
use saluki_common::{collections::FastHashMap, hash::hash_single_stable, sync::live::Live, time::get_unix_timestamp};
use saluki_core::components::ComponentContext;
use saluki_core::diagnostic::{DiagnosticDetails, DiagnosticEvent, DiagnosticsEmitter};
use saluki_core::runtime::{self, get_sanitized_name};
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use saluki_io::net::{
    client::http::{into_client_body, HttpClient, HttpClientBuilder, TlsMinimumVersion},
    util::{
        middleware::{
            HttpInspectionLayer, RetryCircuitBreakerControl, RetryCircuitBreakerError, RetryCircuitBreakerLayer,
        },
        retry::{DiskUsageRetrieverImpl, PersistedQueueArgs, PushResult, RetryCauseTelemetry, RetryQueue, Retryable},
    },
};
use saluki_metrics::MetricsBuilder;
use stringtheory::MetaString;
use tokio::{
    select,
    sync::{
        mpsc::{self, error::SendError},
        Semaphore,
    },
    task::{JoinError, JoinSet},
    time::{sleep, Sleep},
};
use tokio_util::sync::CancellationToken;
use tower::{BoxError, Service, ServiceBuilder};
use tracing::{debug, error, warn};
use url::Url;

use super::{
    api_key::{ApiKeyRefresher, LiveApiKeys},
    config::{ForwarderConfiguration, ForwarderHttpProtocol},
    endpoints::{EndpointRoute, EndpointV3Settings, ResolvedEndpoint, RoutableEndpoint, V3EndpointConfig},
    middleware::{
        for_resolved_endpoint, system_clock, with_allow_arbitrary_tags, with_logs_current_timestamp, with_version_info,
        UnixMillisClock,
    },
    proxy::ProxyConfiguration,
    retry::{RetryConfiguration, SecretsGate, SecretsGateRefresher, SecretsHttpRetryPolicy},
    retry_capacity::{TrafficRateWindow, RETRY_QUEUE_CAPACITY_BUCKET_DURATION_SECS},
    routing::RoutingTargetId,
    telemetry::{
        ComponentTelemetry, SharedTransactionQueueTelemetry, TransactionInputTelemetry, TransactionQueueTelemetry,
        TransactionRetryCounters, TransactionRetryTelemetry,
    },
    transaction::{Metadata, Transaction, TransactionBody},
    validation::ApiKeyValidator,
    METRICS_SERIES_V3_PATH, METRIC_INTAKE_PATHS,
};

/// Maximum number of transactions waiting for an endpoint worker.
pub(crate) const ENDPOINT_CHANNEL_CAPACITY: usize = 8;

type EndpointNameFn = dyn Fn(&Uri) -> Option<MetaString> + Send + Sync;

type EndpointError<B> = RetryCircuitBreakerError<BoxError, Request<TransactionBody<B>>>;

/// The service stack that sends the requests of one endpoint. See [`build_endpoint_service`].
trait EndpointService<B>:
    Service<Request<TransactionBody<B>>, Response = Response<Incoming>, Error = EndpointError<B>, Future: Send + 'static>
{
}

impl<B, S> EndpointService<B> for S where
    S: Service<
        Request<TransactionBody<B>>,
        Response = Response<Incoming>,
        Error = EndpointError<B>,
        Future: Send + 'static,
    >
{
}

struct InFlightTransaction<R> {
    metadata: Metadata,
    body_size: u64,
    retry_counters: Option<TransactionRetryCounters>,
    result: R,
}

type InFlightTransactionResult<B> = InFlightTransaction<Result<EndpointResponse, EndpointError<B>>>;

/// The response to a request, read inside the request's task.
enum EndpointResponse {
    /// The body of a successful response is not read.
    Success(StatusCode),

    /// The body of a non-success response is read for the error log.
    Failure(StatusCode, ErrorBody),
}

enum ErrorBody {
    Received(Bytes),
    Unreadable(hyper::Error),

    /// The request was cancelled before the whole body arrived.
    Abandoned,

    /// The whole body didn't arrive within the request timeout.
    TimedOut,

    /// The body wasn't read, because the loop already reads as many error bodies as it allows.
    Skipped,
}

/// Reads `response`, and reads the body of a non-success response until `cancel` is cancelled or `body_timeout` expires.
///
/// The response releases its concurrency permit before this reads the body. A read takes a permit from `body_reads`
/// instead, and this drops the body unread if no permit is free, so stalled reads can't accumulate.
async fn read_endpoint_response(
    response: Response<Incoming>, body_reads: &Semaphore, cancel: &CancellationToken, body_timeout: Duration,
) -> EndpointResponse {
    let status = response.status();
    if status.is_success() {
        return EndpointResponse::Success(status);
    }
    let Ok(_permit) = body_reads.try_acquire() else {
        return EndpointResponse::Failure(status, ErrorBody::Skipped);
    };
    let body = select! {
        result = response.into_body().collect() => match result {
            Ok(body) => ErrorBody::Received(body.to_bytes()),
            Err(e) => ErrorBody::Unreadable(e),
        },
        () = cancel.cancelled() => ErrorBody::Abandoned,
        () = sleep(body_timeout) => ErrorBody::TimedOut,
    };
    EndpointResponse::Failure(status, body)
}

type InFlightTaskResult<B> = Result<InFlightTransactionResult<B>, JoinError>;

/// Size of buffer chunks for request builder buffers.
///
/// Used to influence the size of chunks in `ChunkedBytesBuffer`.
pub const RB_BUFFER_CHUNK_SIZE: usize = 32 * 1024; // 32 KB

/// Returns the memory that the body of a payload of up to `max_payload_size` bytes can take.
///
/// A request builder writes a body into buffer chunks, so a body takes whole chunks. One more chunk leaves room for the
/// bytes that compression can add to a body that doesn't compress.
pub(crate) fn payload_buffer_size(max_payload_size: usize) -> usize {
    max_payload_size
        .div_ceil(RB_BUFFER_CHUNK_SIZE)
        .saturating_add(1)
        .saturating_mul(RB_BUFFER_CHUNK_SIZE)
}

/// A handle to the transaction forwarder.
pub struct Handle<B>
where
    B: Buf + Clone,
{
    transactions_tx: mpsc::Sender<Transaction<B>>,
}

impl<B> Handle<B>
where
    B: Buf + Clone,
{
    /// Sends a transaction to the forwarder.
    ///
    /// # Errors
    ///
    /// If the endpoint I/O task has unexpectedly stopped and can no longer accept transactions, an error will be returned.
    pub async fn send_transaction(&self, transaction: Transaction<B>) -> Result<(), GenericError> {
        match self.transactions_tx.send(transaction).await {
            Ok(()) => Ok(()),
            Err(_) => Err(generic_error!("Failed to send request to I/O task: receiver dropped.")),
        }
    }

    /// Triggers the forwarder to shut down.
    ///
    /// Dropping the transaction channel starts the drain that the module documentation describes. This doesn't wait for
    /// the drain. The tasks of the forwarder are children of the process that spawned them, so that process waits for
    /// them, bounded by its own shutdown timeout.
    pub fn shutdown(self) {
        drop(self.transactions_tx);
    }
}

/// Minimum interval between successive `InvalidApiKey` diagnostic events emitted from the request I/O path for a single
/// endpoint.
///
/// We want to ensure there's a steady stream of these events while the invalid API key condition is still present, but
/// we want to avoid sending a deluge of events if there happens to be some bug that causes us to rapidly fire off
/// requests at a rate of more than one per second.
const INVALID_API_KEY_EMIT_INTERVAL: Duration = Duration::from_secs(1);

/// The live configuration a forwarder follows while it runs.
///
/// These are the inputs that can change after the topology is built, and they are not interchangeable.
#[derive(Clone)]
pub(crate) struct LiveForwarderConfiguration {
    /// The views the endpoints refresh their API keys from.
    pub(crate) api_keys: LiveApiKeys,

    /// Whether secret resolution might replace a rejected API key, which the retry policy's gate reads to decide
    /// whether the key is worth retrying.
    pub(crate) secrets_in_use: Live<bool>,
}

impl Default for LiveForwarderConfiguration {
    /// Returns configuration that never changes: no key is refreshed and no secret can replace a rejected key.
    fn default() -> Self {
        Self {
            api_keys: LiveApiKeys::default(),
            secrets_in_use: Live::new_fixed(false),
        }
    }
}

/// Transaction forwarder for Datadog endpoints.
pub struct TransactionForwarder<B> {
    config: ForwarderConfiguration,
    min_tls_version: TlsMinimumVersion,
    api_key_validation_interval: Duration,
    live: LiveForwarderConfiguration,
    metrics_builder: MetricsBuilder,
    endpoints: Vec<RoutableEndpoint>,
    api_key_refresher: Option<ApiKeyRefresher>,
    io: ForwarderIo<B>,
}

/// The forwarder-wide resources that the I/O loops share.
#[derive(Clone)]
struct ForwarderIo<B> {
    context: ComponentContext,
    retry_storage_path: PathBuf,
    client: HttpClient,
    telemetry: ComponentTelemetry,
    endpoint_name: Arc<EndpointNameFn>,
    endpoint_request_mapper_factory: EndpointRequestMapperFactory<B>,
    clock: UnixMillisClock,
    emitter: DiagnosticsEmitter,
}

/// Builds request mappers for resolved endpoints.
pub(crate) type EndpointRequestMapperFactory<B> =
    Arc<dyn Fn(ResolvedEndpoint) -> EndpointRequestMapper<B> + Send + Sync>;

/// Maps requests for a resolved endpoint before they are sent.
pub(crate) type EndpointRequestMapper<B> =
    Arc<dyn Fn(Request<TransactionBody<B>>) -> Request<TransactionBody<B>> + Send + Sync>;

fn default_endpoint_request_mapper<B: 'static>(endpoint: ResolvedEndpoint) -> EndpointRequestMapper<B> {
    let mapper = for_resolved_endpoint(endpoint);
    Arc::new(mapper)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TlsCertificateValidation {
    Enabled,
    Disabled,
}

impl TlsCertificateValidation {
    const fn from_forwarder_config(config: &ForwarderConfiguration) -> Self {
        if config.skip_ssl_validation {
            Self::Disabled
        } else {
            Self::Enabled
        }
    }

    fn apply_to(self, client_builder: HttpClientBuilder) -> HttpClientBuilder {
        match self {
            Self::Enabled => client_builder,
            Self::Disabled => {
                #[cfg(feature = "fips")]
                warn!(
                    config_key = "skip_ssl_validation",
                    "Disabling TLS certificate validation in a FIPS build means server certificates are no longer \
                     verified, even though the underlying TLS cipher suites and key exchange remain FIPS-compliant."
                );
                #[cfg(not(feature = "fips"))]
                warn!(
                    config_key = "skip_ssl_validation",
                    "TLS certificate validation is disabled for Datadog intake forwarding."
                );
                client_builder.with_tls_config(|builder| builder.danger_accept_invalid_certs())
            }
        }
    }
}

/// Value of the `purpose` tag on telemetry emitted by the API key validation client.
///
/// Validation requests are not forwarding transactions, so consumers of the HTTP client's telemetry use this tag to
/// tell the two apart.
pub(crate) const API_KEY_VALIDATION_PURPOSE: &str = "api_key_validation";

/// The `purpose` tag on API key validation telemetry, in `key:value` form.
///
/// Consumers of the HTTP client's telemetry reject this tag to exclude validation requests. It is the same tag that
/// `API_KEY_VALIDATION_PURPOSE` is applied as, so the two must stay in sync.
pub const API_KEY_VALIDATION_PURPOSE_TAG: &str = "purpose:api_key_validation";

/// Returns an HTTP client builder for Datadog intake traffic, emitting telemetry through `metrics_builder`.
fn http_client_builder(
    config: &ForwarderConfiguration, min_tls_version: TlsMinimumVersion, metrics_builder: MetricsBuilder,
    endpoint_name: Arc<EndpointNameFn>,
) -> Result<HttpClientBuilder, GenericError> {
    let settings = IntakeHttpClientSettings::from_forwarder_config(config, min_tls_version);
    Ok(intake_http_client_builder(&settings)?
        .with_max_idle_conns_per_host(config.max_idle_connections_per_host)
        .with_endpoint_telemetry(metrics_builder, Some(move |uri: &Uri| endpoint_name(uri))))
}

/// HTTP client settings for Datadog intake traffic.
///
/// The shared forwarder takes these from its [`ForwarderConfiguration`]. Other senders can replace the request timeout,
/// the HTTP protocol, and the connection reset interval with settings of their own.
#[derive(Clone)]
pub(crate) struct IntakeHttpClientSettings {
    /// Time limit of each request. `None` means no limit.
    pub(crate) request_timeout: Option<Duration>,

    /// HTTP protocol of the connections.
    pub(crate) http_protocol: ForwarderHttpProtocol,

    /// Age at which a connection closes. Zero keeps connections open.
    pub(crate) connection_reset_interval: Duration,

    /// TLS settings of the connections.
    pub(crate) tls: IntakeTlsSettings,

    /// Proxy settings of the connections.
    pub(crate) proxy: ProxyConfiguration,
}

/// TLS settings of the connections to the Datadog intake.
#[derive(Clone)]
pub(crate) struct IntakeTlsSettings {
    /// Lowest TLS version that a connection accepts.
    pub(crate) min_tls_version: TlsMinimumVersion,

    /// Time limit of the TLS handshake. Zero means no limit.
    pub(crate) handshake_timeout: Duration,

    /// File that receives the TLS key material, if any.
    pub(crate) key_log_file: Option<String>,

    /// Whether the client validates server certificates.
    pub(crate) certificate_validation: TlsCertificateValidation,
}

impl IntakeHttpClientSettings {
    /// Returns the HTTP client settings of the shared forwarder.
    ///
    /// `min_tls_version` is the minimum TLS version that the caller resolved from `config`. The caller resolves it once,
    /// because the resolution can log a warning.
    pub(crate) fn from_forwarder_config(config: &ForwarderConfiguration, min_tls_version: TlsMinimumVersion) -> Self {
        Self {
            request_timeout: Some(config.request_timeout()),
            http_protocol: config.http_protocol,
            connection_reset_interval: config.connection_reset_interval(),
            tls: IntakeTlsSettings {
                min_tls_version,
                handshake_timeout: config.tls_handshake_timeout,
                key_log_file: config.ssl_key_log_file_path().map(str::to_string),
                certificate_validation: TlsCertificateValidation::from_forwarder_config(config),
            },
            proxy: config.proxy.clone(),
        }
    }

    /// Returns the HTTP client settings of the shared forwarder, with the minimum TLS version resolved from `config`.
    ///
    /// The resolution can log a warning, so a caller that builds several clients resolves the version once and calls
    /// [`from_forwarder_config`](Self::from_forwarder_config) instead.
    pub(crate) fn from_forwarder_config_resolving_tls(config: &ForwarderConfiguration) -> Self {
        Self::from_forwarder_config(config, config.effective_min_tls_version())
    }
}

/// Returns an HTTP client builder for Datadog intake traffic, with the given HTTP client settings.
///
/// These are the request timeout, the TLS settings (minimum version, handshake timeout, key log file, and certificate
/// validation), the proxy, the HTTP protocol, and the connection reset interval.
///
/// Unlike the clients of the shared forwarder, it emits no endpoint telemetry. Components that send the odd request to
/// the intake use it, and so does the logs forwarder, which counts its requests itself.
///
/// # Errors
///
/// If the proxy settings are invalid, an error is returned.
pub(crate) fn intake_http_client_builder(
    settings: &IntakeHttpClientSettings,
) -> Result<HttpClientBuilder, GenericError> {
    let tls = &settings.tls;
    let mut client_builder = match settings.request_timeout {
        Some(timeout) => HttpClient::builder().with_request_timeout(timeout),
        None => HttpClient::builder().without_request_timeout(),
    }
    .with_min_tls_version(tls.min_tls_version)
    .with_tls_handshake_timeout(tls.handshake_timeout)
    .with_http_protocol(settings.http_protocol.into());
    if let Some(path) = tls.key_log_file.as_deref() {
        client_builder = client_builder.with_tls_config(|builder| builder.with_key_log_file(path));
    }
    client_builder = client_builder.with_proxies(settings.proxy.build()?);

    if settings.connection_reset_interval > Duration::ZERO {
        client_builder = client_builder.with_connection_age_limit(settings.connection_reset_interval);
    }

    Ok(tls.certificate_validation.apply_to(client_builder))
}

/// Returns an HTTP client builder for API key validation.
///
/// Like the Core Agent, validation uses its own client so that its requests are never counted as forwarding
/// transactions. Its telemetry is still emitted, tagged with `purpose` so that consumers can tell the two apart.
fn validation_http_client_builder(
    config: &ForwarderConfiguration, min_tls_version: TlsMinimumVersion, metrics_builder: MetricsBuilder,
    endpoint_name: Arc<EndpointNameFn>,
) -> Result<HttpClientBuilder, GenericError> {
    http_client_builder(
        config,
        min_tls_version,
        metrics_builder.add_default_tag(("purpose", API_KEY_VALIDATION_PURPOSE)),
        endpoint_name,
    )
}

impl<B> TransactionForwarder<B>
where
    B: Body + Buf + Clone + Unpin + Send + Sync + 'static,
    B::Data: Send,
    B::Error: std::error::Error + Send + Sync,
{
    /// Creates a new `TransactionForwarder` instance from the given configuration.
    ///
    /// `live` carries the configuration the forwarder follows while it runs; see
    /// [`LiveForwarderConfiguration`].
    ///
    /// # Errors
    ///
    /// Returns an error if an endpoint cannot be resolved, if the proxy or TLS settings cannot be applied to the HTTP
    /// client, or if the diagnostics emitter cannot be created.
    pub fn from_config<F>(
        context: ComponentContext, config: ForwarderConfiguration, live: LiveForwarderConfiguration, endpoint_name: F,
        telemetry: ComponentTelemetry, metrics_builder: MetricsBuilder,
    ) -> Result<Self, GenericError>
    where
        F: Fn(&Uri) -> Option<MetaString> + Send + Sync + 'static,
    {
        Self::from_config_with_endpoint_request_mapper(
            context,
            config,
            live,
            endpoint_name,
            telemetry,
            metrics_builder,
            Arc::new(default_endpoint_request_mapper::<B>),
        )
    }

    /// Creates a new `TransactionForwarder` with a custom endpoint request mapper.
    pub(crate) fn from_config_with_endpoint_request_mapper<F>(
        context: ComponentContext, config: ForwarderConfiguration, live: LiveForwarderConfiguration, endpoint_name: F,
        telemetry: ComponentTelemetry, metrics_builder: MetricsBuilder,
        endpoint_request_mapper_factory: EndpointRequestMapperFactory<B>,
    ) -> Result<Self, GenericError>
    where
        F: Fn(&Uri) -> Option<MetaString> + Send + Sync + 'static,
    {
        let endpoints = config.build_routable_endpoints()?;
        // Resolve settings that may log once per build, rather than once per endpoint or use.
        let min_tls_version = config.effective_min_tls_version();
        let retry_storage_path = config.retry.resolved_storage_path();
        let api_key_validation_interval = config.effective_api_key_validation_interval();
        let api_key_refresher = ApiKeyRefresher::new(&endpoints, &live.api_keys);
        let endpoint_name: Arc<EndpointNameFn> = Arc::new(endpoint_name);

        let client = http_client_builder(
            &config,
            min_tls_version,
            metrics_builder.clone(),
            Arc::clone(&endpoint_name),
        )?
        .build()?;

        let emitter = DiagnosticsEmitter::from_current(context.identity())
            .error_context("Failed to create diagnostics emitter for transaction forwarder.")?;

        Ok(Self {
            config,
            min_tls_version,
            api_key_validation_interval,
            live,
            metrics_builder,
            endpoints,
            api_key_refresher,
            io: ForwarderIo {
                context,
                retry_storage_path,
                client,
                telemetry,
                endpoint_name,
                endpoint_request_mapper_factory,
                clock: system_clock(),
                emitter,
            },
        })
    }

    /// Spawns the I/O task for the forwarder, and any associated endpoint I/O tasks.
    ///
    /// All of them are spawned as children of the ambient supervisor -- in practice, the supervisor of the forwarder
    /// component calling this -- which is what stops them, and bounds their drain, once the returned `Handle` is
    /// dropped. See the module documentation for how the drain is ordered.
    ///
    /// Returns a `Handle` that can be used to send transactions to the forwarder, as well as eventually shut it down in
    /// an orderly fashion.
    ///
    /// # Panics
    ///
    /// Panics if called outside of a supervision tree.
    pub fn spawn(self) -> Handle<B> {
        let (transactions_tx, transactions_rx) = mpsc::channel(8);

        let Self {
            config,
            min_tls_version: _,
            api_key_validation_interval: _,
            live,
            metrics_builder,
            endpoints,
            api_key_refresher,
            io,
        } = self;

        // The endpoints already hold the keys configuration reports, stored when the refresher was
        // built; this task carries the changes that come after that.
        if let Some(api_key_refresher) = api_key_refresher {
            api_key_refresher.spawn();
        }

        // The retry classifiers cannot await, so a task carries secrets changes into the gate they read.
        let secrets_refresher = SecretsGateRefresher::new(live.secrets_in_use);
        let secrets = secrets_refresher.gate.clone();
        secrets_refresher.spawn();

        runtime::worker("io_loop", async move {
            let spawner = EndpointSpawner::new(io, secrets, config, metrics_builder);
            ForwarderIoLoop::spawn_endpoints(spawner, endpoints)
                .run(transactions_rx)
                .await;
        })
        // The main I/O loop finishes only after its endpoint loops drain. See the module documentation.
        .with_shutdown_timeout(Duration::MAX)
        .spawn();

        Handle { transactions_tx }
    }

    /// Replaces the clock that stamps logs requests with their send time.
    #[cfg(test)]
    pub(crate) fn with_clock(mut self, clock: UnixMillisClock) -> Self {
        self.io.clock = clock;
        self
    }

    /// Returns API key validation for the startup endpoint set.
    ///
    /// The forwarder's diagnostics emitter (created by [`from_config`][Self::from_config]) is used to surface a
    /// diagnostic event when validation determines that every configured API key is invalid, allowing interested
    /// subscribers to react to the credentials being rejected.
    ///
    /// # Errors
    ///
    /// Returns an error if the validation HTTP client cannot be built.
    pub(crate) fn api_key_validator(&self) -> Result<ApiKeyValidator, GenericError> {
        // Built here rather than up front, since not every forwarder validates its API keys.
        let client = validation_http_client_builder(
            &self.config,
            self.min_tls_version,
            self.metrics_builder.clone(),
            Arc::clone(&self.io.endpoint_name),
        )?
        .build()?;

        Ok(ApiKeyValidator::new(
            self.endpoints.clone(),
            client,
            self.api_key_refresher.as_ref().map(ApiKeyRefresher::changes),
            self.api_key_validation_interval,
            self.io.emitter.clone(),
        ))
    }
}

/// The resources that the endpoint I/O loops of one kind of traffic share: authoritative traffic, or sketch shadow
/// traffic.
struct EndpointSpawner<B> {
    io: ForwarderIo<B>,
    secrets: SecretsGate,
    config: ForwarderConfiguration,
    metrics: MetricsBuilder,
    queue_telemetry: SharedTransactionQueueTelemetry,
}

impl<B> EndpointSpawner<B>
where
    B: Body + Buf + Clone + Send + Sync + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    fn new(io: ForwarderIo<B>, secrets: SecretsGate, config: ForwarderConfiguration, metrics: MetricsBuilder) -> Self {
        let queue_telemetry = SharedTransactionQueueTelemetry::from_builder(&metrics);
        Self {
            io,
            secrets,
            config,
            metrics,
            queue_telemetry,
        }
    }

    /// Returns the spawner for sketch shadow traffic, which has its own limits and telemetry.
    fn for_sketch_shadow(&self) -> Self {
        let config = self.config.for_sketch_shadow();
        let metrics = self.metrics.clone().add_default_tag("traffic:sketch_shadow");
        // Shadow transactions carry no event or data point counts. Their sent bytes, HTTP errors, and queue evictions
        // still count, so tag them as validation traffic.
        let mut io = self.io.clone();
        io.telemetry = ComponentTelemetry::from_builder(&metrics);
        let queue_telemetry = SharedTransactionQueueTelemetry::from_builder(&metrics);
        Self {
            io,
            secrets: self.secrets.clone(),
            config,
            metrics,
            queue_telemetry,
        }
    }

    /// Spawns the I/O loop of `endpoint` as a child of the current process, and returns the sender of its input.
    fn spawn(
        &self, task_name: String, route: EndpointRoute, endpoint: &ResolvedEndpoint,
    ) -> mpsc::Sender<Transaction<B>> {
        let telemetry = EndpointTelemetry::from_builder(
            &self.metrics,
            endpoint.endpoint().as_str(),
            &endpoint.endpoint().origin().ascii_serialization(),
            &self.queue_telemetry,
        );
        let (tx, input) = mpsc::channel(ENDPOINT_CHANNEL_CAPACITY);
        let worker = EndpointWorker {
            input,
            io: self.io.clone(),
            secrets: self.secrets.clone(),
            config: self.config.clone(),
            telemetry,
            route,
            endpoint: endpoint.clone(),
        };

        runtime::worker(task_name, worker.run())
            // The drain of an endpoint can take longer than the default timeout. See the module documentation.
            .with_shutdown_timeout(Duration::MAX)
            .spawn();
        tx
    }
}

/// The main I/O loop, which sends a copy of each transaction to the endpoint I/O loops that serve it.
struct ForwarderIoLoop<B>
where
    B: Buf + Clone,
{
    endpoints: Vec<EndpointSender<B>>,
    has_metrics_primary: bool,
    telemetry: ComponentTelemetry,
    shadow_telemetry: ComponentTelemetry,
}

impl<B> ForwarderIoLoop<B>
where
    B: Body + Buf + Clone + Send + Sync + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    /// Spawns an I/O loop for each endpoint.
    ///
    /// Call this from the process of the main I/O loop, so that the endpoint loops are its children.
    fn spawn_endpoints(spawner: EndpointSpawner<B>, resolved_endpoints: Vec<RoutableEndpoint>) -> Self {
        let has_metrics_primary = resolved_endpoints
            .iter()
            .any(|endpoint| endpoint.route() == EndpointRoute::MetricsPrimary);
        let mut shadow_spawner = None;
        let mut endpoints = Vec::with_capacity(resolved_endpoints.len());

        for routable_endpoint in resolved_endpoints {
            let shadow_enabled = spawner
                .config
                .endpoint_supports_sketch_shadow(&routable_endpoint, has_metrics_primary);
            let (route, endpoint, target) = routable_endpoint.into_parts();
            let task_name = endpoint_io_loop_task_name(&endpoint);

            let tx = spawner.spawn(task_name.clone(), route, &endpoint);
            let shadow_tx = shadow_enabled.then(|| {
                shadow_spawner.get_or_insert_with(|| spawner.for_sketch_shadow()).spawn(
                    format!("{task_name}_sketch_shadow"),
                    route,
                    &endpoint,
                )
            });
            endpoints.push(EndpointSender {
                configured_endpoint: endpoint.configured_endpoint().to_string(),
                endpoint_url: endpoint.endpoint().to_string(),
                endpoint_domain: endpoint.endpoint().origin().ascii_serialization(),
                target,
                route,
                tx,
                shadow_tx,
            });
        }

        let telemetry = spawner.io.telemetry;
        let shadow_telemetry = shadow_spawner.map_or_else(|| telemetry.clone(), |shadow| shadow.io.telemetry);
        Self {
            endpoints,
            has_metrics_primary,
            telemetry,
            shadow_telemetry,
        }
    }

    async fn run(self, mut transactions_rx: mpsc::Receiver<Transaction<B>>) {
        while let Some(transaction) = transactions_rx.recv().await {
            self.route(transaction).await;
        }

        debug!("Requests channel for main I/O task complete. Stopping endpoint I/O tasks.");

        // Dropping the endpoint senders lets each endpoint loop drain and stop. This process does not wait for them
        // here: they are its children, so it does not finish until they do.
        drop(self);
    }

    /// Sends a copy of `transaction` to each endpoint I/O loop that serves it.
    async fn route(&self, transaction: Transaction<B>) {
        let is_metrics_request = transaction.metadata().payload_info.is_some()
            || is_metrics_request_uri(transaction.request_uri(), METRICS_SERIES_V3_PATH);
        let is_shadow = transaction
            .metadata()
            .sketch_shadow
            .as_ref()
            .is_some_and(|shadow| shadow.is_shadow);
        let telemetry = if is_shadow {
            &self.shadow_telemetry
        } else {
            &self.telemetry
        };
        for endpoint_sender in &self.endpoints {
            if !should_route_to_endpoint(is_metrics_request, self.has_metrics_primary, endpoint_sender.route) {
                continue;
            }
            if !matches_metrics_routing_targets(endpoint_sender.target, transaction.metadata()) {
                continue;
            }

            if endpoint_sender.send(transaction.clone()).await.is_err() {
                telemetry.track_permanently_failed_transaction(
                    transaction.metadata(),
                    None,
                    &endpoint_sender.endpoint_domain,
                );
                if is_shadow {
                    continue;
                }
                error!(
                    endpoint = %endpoint_sender.endpoint_url,
                    "Failed to send request to endpoint I/O task: receiver dropped."
                );
            }
        }
    }
}

struct EndpointSender<B>
where
    B: Buf + Clone,
{
    configured_endpoint: String,
    endpoint_url: String,
    endpoint_domain: String,
    target: Option<RoutingTargetId>,
    route: EndpointRoute,
    tx: mpsc::Sender<Transaction<B>>,
    shadow_tx: Option<mpsc::Sender<Transaction<B>>>,
}

impl<B: Buf + Clone> EndpointSender<B> {
    async fn send(&self, transaction: Transaction<B>) -> Result<(), SendError<Transaction<B>>> {
        if let Some(shadow) = transaction
            .metadata()
            .sketch_shadow
            .as_ref()
            .filter(|shadow| shadow.is_shadow)
        {
            if shadow.batch_id(&self.configured_endpoint).is_none() {
                return Ok(());
            }
            let Some(shadow_tx) = &self.shadow_tx else {
                return Ok(());
            };
            shadow_tx
                .try_send(transaction)
                .map_err(|error| SendError(error.into_inner()))
        } else {
            self.tx.send(transaction).await
        }
    }
}

fn is_metrics_request_uri(uri: &Uri, v3_beta_series_route: &str) -> bool {
    METRIC_INTAKE_PATHS.contains(&uri.path()) || uri.path() == v3_beta_series_route
}

fn should_route_to_endpoint(is_metrics_request: bool, has_metrics_primary: bool, route: EndpointRoute) -> bool {
    match (is_metrics_request, has_metrics_primary, route) {
        (true, true, EndpointRoute::Primary) => false,
        (true, true, EndpointRoute::MetricsPrimary) => true,
        (true, false, EndpointRoute::Primary) => true,
        (true, false, EndpointRoute::MetricsPrimary) => false,
        (true, _, EndpointRoute::Additional) => true,
        (false, _, EndpointRoute::Primary | EndpointRoute::Additional) => true,
        (false, _, EndpointRoute::MetricsPrimary) => false,
    }
}

fn track_transaction_input_for_endpoint(
    telemetry_by_endpoint: &mut FastHashMap<MetaString, TransactionInputTelemetry>, telemetry: &ComponentTelemetry,
    endpoint_domain: &str, endpoint_name: &str, transaction_size: u64,
) {
    if let Some(transaction_input_telemetry) = telemetry_by_endpoint.get(endpoint_name) {
        transaction_input_telemetry.track(transaction_size);
        return;
    }

    let endpoint_name = MetaString::from(endpoint_name);
    let transaction_input_telemetry = telemetry.register_transaction_input_telemetry(endpoint_domain, &endpoint_name);
    transaction_input_telemetry.track(transaction_size);
    telemetry_by_endpoint.insert(endpoint_name, transaction_input_telemetry);
}

/// Returns whether a transaction's routing targets allow delivery to the endpoint serving `target`.
///
/// A transaction that is not addressed to specific targets reaches every endpoint. One that is reaches only the
/// endpoints serving a target it names, so an endpoint that serves no target receives none of them.
fn matches_metrics_routing_targets(target: Option<RoutingTargetId>, metadata: &Metadata) -> bool {
    match metadata.metrics_routing_targets.as_ref() {
        None => true,
        Some(targets) => target.is_some_and(|target| targets.includes(target)),
    }
}

// Expand batch metadata before queueing so retries persist the original correlation headers.
fn prepare_metrics_transaction<B: Buf + Clone>(
    txn: Transaction<B>, configured_endpoint: &str, settings: &EndpointV3Settings, disables_v3: bool,
) -> Option<Transaction<B>> {
    let (mut metadata, mut request) = txn.into_parts();
    let shadow = metadata.sketch_shadow.take();
    let is_shadow = shadow.as_ref().is_some_and(|shadow| shadow.is_shadow);
    if let Some(shadow) = shadow {
        let batch_id = shadow.batch_id(configured_endpoint);
        if is_shadow && (batch_id.is_none() || settings.use_v3_sketches || disables_v3) {
            return None;
        }
        if let Some(batch_id) = batch_id {
            request.headers_mut().insert("X-Metrics-Request-ID", batch_id.clone());
            request
                .headers_mut()
                .insert("X-Metrics-Request-Seq", shadow.request_index.into());
            request
                .headers_mut()
                .insert("X-Metrics-Request-Len", shadow.request_count.into());
        }
    }
    if !is_shadow && !settings.should_receive_payload(metadata.payload_info) {
        return None;
    }
    Some(Transaction::reassemble(metadata, request))
}

/// Returns the process name for the endpoint I/O loop serving `endpoint`.
///
/// Two things shape the name beyond the endpoint itself.
///
/// The host comes from the *configured* endpoint rather than the resolved one. The resolved URL carries the data plane
/// version as a host prefix, so naming the task from it would rename the task on every release -- and a process name
/// is a dimension of the per-task runtime telemetry, which makes it worth keeping stable. This is also why the name
/// doesn't line up with the `domain` label on the forwarder's own metrics, which is version-prefixed.
///
/// The host is then folded into a single segment with [`get_sanitized_name`] rather than interpolated directly. A
/// period separates segments of a process name, so `app.datadoghq.com` interpolated as-is would spread one task across
/// three levels of the process tree instead of naming it.
fn endpoint_io_loop_task_name(endpoint: &ResolvedEndpoint) -> String {
    // An additional endpoint is configured as a bare host rather than a URL, which is why this falls back to the
    // configured string as a whole instead of requiring it to parse.
    let configured = endpoint.configured_endpoint();
    let host = Url::parse(configured)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| configured.to_owned());

    format!("endpoint_io_loop_{}", get_sanitized_name(&host))
}

/// The telemetry of one endpoint I/O loop.
struct EndpointTelemetry {
    queue: TransactionQueueTelemetry,
    retry: TransactionRetryTelemetry,
    retry_cause: RetryCauseTelemetry,
}

impl EndpointTelemetry {
    fn from_builder(
        builder: &MetricsBuilder, endpoint_url: &str, endpoint_domain: &str,
        shared_queue_telemetry: &SharedTransactionQueueTelemetry,
    ) -> Self {
        Self {
            queue: TransactionQueueTelemetry::from_builder(builder, endpoint_url, shared_queue_telemetry.clone()),
            retry: TransactionRetryTelemetry::from_builder(builder, endpoint_domain),
            retry_cause: RetryCauseTelemetry::from_builder(builder, endpoint_domain),
        }
    }
}

/// One endpoint I/O loop, before it starts.
///
/// [`run`][Self::run] takes the loop through its phases, and each transition consumes the loop and returns it in the
/// next phase. [`Running`] ends when input closes, in [`Draining`] if there is a delivery grace or in [`Settling`] if
/// there is not. `Draining` ends in `Settling` when the grace elapses, or in [`Stopped`] once nothing is left to send or
/// settle. `Settling` ends in `Stopped`. A readiness error in `Running` or `Draining` goes straight to `Stopped`.
struct EndpointWorker<B>
where
    B: Buf + Clone,
{
    input: mpsc::Receiver<Transaction<B>>,
    io: ForwarderIo<B>,
    secrets: SecretsGate,
    config: ForwarderConfiguration,
    telemetry: EndpointTelemetry,
    route: EndpointRoute,
    endpoint: ResolvedEndpoint,
}

impl<B> EndpointWorker<B>
where
    B: Body + Buf + Clone + Send + Sync + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    async fn run(self) {
        let stopped = match self.start().await.serve().await {
            ControlFlow::Break(stopped) => stopped,
            ControlFlow::Continue(Closed::Settling(settling)) => settling.settle().await,
            ControlFlow::Continue(Closed::Draining(draining)) => match draining.drain().await {
                ControlFlow::Break(stopped) => stopped,
                ControlFlow::Continue(settling) => settling.settle().await,
            },
        };
        stopped.finish().await;
    }

    async fn start(self) -> EndpointIoLoop<B, impl EndpointService<B>, Running<B>> {
        let Self {
            input,
            io,
            secrets,
            config,
            telemetry,
            route,
            endpoint,
        } = self;

        let queue_id = generate_retry_queue_id(io.context.clone(), &endpoint);
        let endpoint_url = endpoint.endpoint().to_string();
        let configured_endpoint = endpoint.configured_endpoint().to_string();
        let endpoint_domain = endpoint.endpoint().origin().ascii_serialization();

        // Match against the endpoint string from configuration, not the version-prefixed URL used for requests.
        let disables_v3 = config.compressor_disables_metrics_v3();
        let v3_api = &config.v3_api;
        let metrics_primary_v3_override = (route == EndpointRoute::MetricsPrimary)
            .then(|| config.opw_metrics_v3_series_override())
            .flatten();
        let v3_settings = if disables_v3 {
            EndpointV3Settings::disabled()
        } else {
            EndpointV3Settings::from_v3_config(V3EndpointConfig {
                configured_endpoint: &configured_endpoint,
                series_config: &config.use_v3_api.series,
                metrics_primary_v3_override,
                serializer_v3_sketches_endpoints: &v3_api.sketches.endpoints,
            })
        };
        debug!(
            endpoint_url,
            endpoint_concurrency = config.effective_endpoint_concurrency(),
            configured_endpoint,
            endpoint_v3_settings = ?v3_settings,
            "Starting endpoint I/O task."
        );
        let endpoint_request_mapper = (io.endpoint_request_mapper_factory)(endpoint);

        // Cancelling `grace` cancels every request. Requests sent before input closes capture `before_close`, so they can
        // be cancelled on their own. See the module documentation.
        let grace = CancellationToken::new();
        let before_close = grace.child_token();
        let breaker = RetryCircuitBreakerControl::default();
        breaker.set_cancellation(before_close.clone());
        let retry_policy = config
            .retry
            .to_default_http_retry_policy(secrets, telemetry.retry_cause);
        let service = build_endpoint_service(
            &io,
            &config,
            retry_policy,
            endpoint_request_mapper,
            endpoint_url.clone(),
            breaker.clone(),
        );

        let retry = &config.retry;
        let retry_queue = build_retry_queue(retry, queue_id, io.retry_storage_path, &endpoint_url).await;
        let queue_domain = MetaString::from(endpoint_domain.as_str());
        let in_flight_telemetry = telemetry.queue.clone();
        let pending = PendingTransactions::new(
            config.endpoint_buffer_size,
            retry_queue,
            telemetry.queue,
            queue_domain.clone(),
            retry.effective_capacity_time_interval_secs(),
        );
        let in_flight = InFlight::new(in_flight_telemetry, queue_domain);

        EndpointIoLoop {
            core: EndpointCore {
                in_flight,
                service,
                request_timeout: config.request_timeout(),
                error_body_reads: Arc::new(Semaphore::new(config.effective_endpoint_concurrency())),
                queue: EndpointQueue {
                    pending,
                    telemetry: io.telemetry,
                    retry_telemetry: telemetry.retry,
                    endpoint_name: io.endpoint_name,
                    endpoint_url,
                    endpoint_domain,
                },
            },
            phase: Running {
                txns_rx: input,
                configured_endpoint,
                v3_settings,
                disables_v3,
                input_telemetry: FastHashMap::default(),
                breaker,
                grace,
                before_close,
                stop_timeout: config.stop_timeout,
                stop_wait_for_inflight: config.stop_wait_for_inflight,
            },
        }
    }
}

/// An endpoint I/O loop in phase `P`.
#[must_use = "only `Stopped` flushes the pending transactions"]
struct EndpointIoLoop<B, S, P>
where
    B: Buf + Clone,
{
    core: EndpointCore<B, S>,
    phase: P,
}

/// Input is open. Every pending transaction can be sent.
struct Running<B>
where
    B: Buf + Clone,
{
    txns_rx: mpsc::Receiver<Transaction<B>>,
    configured_endpoint: String,
    v3_settings: EndpointV3Settings,
    disables_v3: bool,
    input_telemetry: FastHashMap<MetaString, TransactionInputTelemetry>,
    breaker: RetryCircuitBreakerControl,
    grace: CancellationToken,
    before_close: CancellationToken,
    stop_timeout: Duration,
    stop_wait_for_inflight: bool,
}

/// Input is closed and the delivery grace is running. Only transactions that were never sent can be sent.
struct Draining {
    grace: CancellationToken,
    timer: Pin<Box<Sleep>>,
}

impl Draining {
    fn elapsed(&self) -> bool {
        self.timer.deadline() <= tokio::time::Instant::now()
    }
}

/// Nothing more is sent. Cancelled requests resolve and are requeued.
///
/// A request that the retry policy cannot copy cannot be cancelled, so it holds this phase until it completes. The
/// production retry policies copy every request.
struct Settling;

/// Nothing more is sent. Only the flush remains.
struct Stopped<B>
where
    B: Buf + Clone,
{
    /// The input of a loop that stops before its input closes. It stays open until the flush ends.
    _input: Option<mpsc::Receiver<Transaction<B>>>,
}

/// The phase that follows the close of input. A zero grace skips `Draining`.
enum Closed<B, S>
where
    B: Buf + Clone,
{
    Draining(EndpointIoLoop<B, S, Draining>),
    Settling(EndpointIoLoop<B, S, Settling>),
}

impl<B, S> EndpointIoLoop<B, S, Running<B>>
where
    B: Buf + Clone + Send + 'static,
    S: EndpointService<B>,
{
    async fn serve(mut self) -> ControlFlow<EndpointIoLoop<B, S, Stopped<B>>, Closed<B, S>> {
        loop {
            // Once input closes, nothing is sent until the loop takes in the close. A transaction sent in between would
            // capture `before_close` and miss the grace.
            let may_dispatch = !self.core.queue.pending.is_empty() && !self.phase.txns_rx.is_closed();

            select! {
                maybe_txn = self.phase.txns_rx.recv() => match maybe_txn {
                    Some(txn) => self.accept(txn).await,
                    None => return ControlFlow::Continue(self.close()),
                },

                ready = poll_fn(|cx| self.core.service.poll_ready(cx)), if may_dispatch => match ready {
                    // Input can close while the loop waits for a send slot. The service keeps the slot.
                    Ok(()) if self.phase.txns_rx.is_closed() => {}
                    Ok(()) => {
                        // Dequeuing can read from disk, and requests can finish while it does, so dequeue first. Input
                        // can also close during the read. A retry is not sent after input closes.
                        match self.core.queue.pending.pop().await {
                            Some(PendingTransaction::LowPriority(txn)) if self.phase.txns_rx.is_closed() => {
                                let (metadata, request) = txn.into_parts();
                                self.core.queue.requeue("unsent", metadata, request, None).await;
                            }
                            next => self.core.dispatch(next, &self.phase.before_close).await,
                        }
                    }
                    Err(e) => {
                        self.core.report_readiness_error(e);
                        return ControlFlow::Break(self.stop());
                    }
                },

                Some(task_result) = self.core.in_flight.tasks.join_next(), if !self.core.in_flight.is_empty() => {
                    self.core.complete(task_result).await;
                },
            }
        }
    }

    async fn accept(&mut self, txn: Transaction<B>) {
        let Running {
            txns_rx,
            configured_endpoint,
            v3_settings,
            disables_v3,
            input_telemetry,
            ..
        } = &mut self.phase;
        // Endpoint targeting was checked before dispatch to this task. Filter by protocol before queuing.
        let Some(txn) = prepare_metrics_transaction(txn, configured_endpoint, v3_settings, *disables_v3) else {
            return;
        };
        let closed = txns_rx.is_closed();
        self.core.queue.enqueue(txn, input_telemetry, closed).await;
    }

    /// Takes in the close of input. See the module documentation.
    fn close(self) -> Closed<B, S> {
        let Self {
            core,
            phase:
                Running {
                    breaker,
                    grace,
                    before_close,
                    stop_timeout,
                    stop_wait_for_inflight,
                    ..
                },
        } = self;
        let endpoint_url = core.queue.endpoint_url.as_str();

        breaker.set_cancellation(grace.clone());
        if stop_timeout.is_zero() {
            debug!(
                endpoint_url,
                "Requests channel for endpoint I/O task complete. Cancelling any in-flight requests..."
            );
            grace.cancel();
            return Closed::Settling(EndpointIoLoop { core, phase: Settling });
        }

        debug!(
            endpoint_url,
            ?stop_timeout,
            "Requests channel for endpoint I/O task complete. Sending queued transactions..."
        );
        if !stop_wait_for_inflight {
            before_close.cancel();
        }
        breaker.set_fail_fast(true);
        let timer = Box::pin(sleep(stop_timeout));
        Closed::Draining(EndpointIoLoop {
            core,
            phase: Draining { grace, timer },
        })
    }

    fn stop(self) -> EndpointIoLoop<B, S, Stopped<B>> {
        EndpointIoLoop {
            core: self.core,
            phase: Stopped {
                _input: Some(self.phase.txns_rx),
            },
        }
    }
}

impl<B, S> EndpointIoLoop<B, S, Draining>
where
    B: Buf + Clone + Send + 'static,
    S: EndpointService<B>,
{
    async fn drain(mut self) -> ControlFlow<EndpointIoLoop<B, S, Stopped<B>>, EndpointIoLoop<B, S, Settling>> {
        loop {
            let has_unsent = self.core.queue.pending.has_high_priority();
            // Once nothing is left to send or settle, the drain ends without waiting for the rest of the grace.
            let grace_pending = has_unsent || !self.core.in_flight.is_empty();
            // The timer can be due before it fires, and `select!` picks among ready branches at random.
            if grace_pending && self.phase.elapsed() {
                return ControlFlow::Continue(self.expire());
            }

            select! {
                ready = poll_fn(|cx| self.core.service.poll_ready(cx)), if has_unsent => match ready {
                    Ok(()) => {
                        // Requeuing a finished request can write to disk, so the grace can elapse meanwhile.
                        self.core.collect_finished().await;
                        if self.phase.elapsed() {
                            return ControlFlow::Continue(self.expire());
                        }
                        // Nothing awaits between the deadline check and the send.
                        let next = self.core.queue.pending.pop_high_priority().map(PendingTransaction::HighPriority);
                        self.core.send(next, &self.phase.grace);
                    }
                    Err(e) => {
                        self.core.report_readiness_error(e);
                        return ControlFlow::Break(self.stop());
                    }
                },

                Some(task_result) = self.core.in_flight.tasks.join_next(), if !self.core.in_flight.is_empty() => {
                    self.core.complete(task_result).await;
                },

                () = self.phase.timer.as_mut(), if grace_pending => return ControlFlow::Continue(self.expire()),

                else => return ControlFlow::Break(self.stop()),
            }
        }
    }

    /// Ends the grace, and cancels every request in flight.
    fn expire(self) -> EndpointIoLoop<B, S, Settling> {
        warn!(
            endpoint_url = self.core.queue.endpoint_url.as_str(),
            in_flight = self.core.in_flight.len(),
            "Forwarder stop timeout elapsed. Cancelling requests in flight."
        );
        self.phase.grace.cancel();
        EndpointIoLoop {
            core: self.core,
            phase: Settling,
        }
    }

    fn stop(self) -> EndpointIoLoop<B, S, Stopped<B>> {
        EndpointIoLoop {
            core: self.core,
            phase: Stopped { _input: None },
        }
    }
}

impl<B, S> EndpointIoLoop<B, S, Settling>
where
    B: Buf + Clone + Send + 'static,
{
    async fn settle(mut self) -> EndpointIoLoop<B, S, Stopped<B>> {
        while let Some(task_result) = self.core.in_flight.tasks.join_next().await {
            self.core.complete(task_result).await;
        }
        EndpointIoLoop {
            core: self.core,
            phase: Stopped { _input: None },
        }
    }
}

impl<B, S> EndpointIoLoop<B, S, Stopped<B>>
where
    B: Buf + Clone + Send + 'static,
{
    /// Flushes the pending transactions, which persists them if disk storage is enabled.
    async fn finish(self) {
        let Self { core, phase } = self;
        core.finish().await;
        drop(phase);
    }
}

/// The state that every phase of an endpoint I/O loop shares.
struct EndpointCore<B, S>
where
    B: Buf + Clone,
{
    in_flight: InFlight<B>,
    service: S,
    queue: EndpointQueue<B>,
    request_timeout: Duration,
    /// Bounds the error-body reads in progress, which hold no concurrency permit.
    error_body_reads: Arc<Semaphore>,
}

impl<B, S> EndpointCore<B, S>
where
    B: Buf + Clone + Send + 'static,
{
    async fn complete(&mut self, task_result: InFlightTaskResult<B>) {
        self.in_flight.record();
        self.queue.complete(task_result).await;
    }

    fn report_readiness_error(&self, error: EndpointError<B>) {
        match error {
            RetryCircuitBreakerError::Service(e) => {
                self.queue.telemetry.track_sent_request_error();
                error!(
                    endpoint_url = self.queue.endpoint_url.as_str(),
                    error = %e,
                    error_source = ?e.source(),
                    "Unexpected error when querying service for readiness."
                );
            }
            RetryCircuitBreakerError::Retry(_)
            | RetryCircuitBreakerError::Open(_)
            | RetryCircuitBreakerError::Cancelled(_) => {
                unreachable!("should not get retry, open, or cancelled error when querying service for readiness")
            }
        }
    }

    async fn finish(self) {
        let Self { in_flight, queue, .. } = self;
        let EndpointQueue {
            pending,
            telemetry,
            endpoint_url,
            endpoint_domain,
            ..
        } = queue;

        match pending.flush().await {
            Ok(flush_result) => {
                debug!(
                    items_dropped = flush_result.items_dropped,
                    events_dropped = flush_result.events_dropped,
                    "Flushed pending transactions prior to shutdown."
                );
                track_queue_drops(&telemetry, &endpoint_domain, flush_result);
            }
            Err(e) => {
                error!(endpoint_url, error = %e, "Failed to flush pending transactions. Events may be permanently lost.")
            }
        }

        // Any request still in flight here is aborted, so none remain once this task stops.
        in_flight.abort();

        debug!(endpoint_url, "Endpoint I/O task stopped.");
    }
}

impl<B, S> EndpointCore<B, S>
where
    B: Buf + Clone + Send + 'static,
    S: EndpointService<B>,
{
    /// Handles the requests that have finished, without waiting for any other.
    ///
    /// A finished request releases its concurrency permit before its task is joined, so call this before a send, or the
    /// in-flight count would include them. The count is recorded once, after the send.
    async fn collect_finished(&mut self) {
        while let Some(task_result) = self.in_flight.tasks.try_join_next() {
            self.queue.complete(task_result).await;
        }
    }

    /// Collects finished requests, and then sends `next`.
    ///
    /// Call this once the service is ready, and take `next` from the queue before calling it.
    async fn dispatch(&mut self, next: Option<PendingTransaction<Transaction<B>>>, cancel: &CancellationToken) {
        self.collect_finished().await;
        self.send(next, cancel);
    }

    /// Sends `next`.
    ///
    /// Call this once the service is ready, right after [`collect_finished`][Self::collect_finished].
    fn send(&mut self, next: Option<PendingTransaction<Transaction<B>>>, cancel: &CancellationToken) {
        if let Some(next) = next {
            let (metadata, request, retry_counters) = self.queue.prepare(next);
            let body_size = request.body().remaining() as u64;
            // The task also reads the response, so that a stalled body cannot block the loop. It stops reading when the
            // request's token is cancelled.
            let cancel = cancel.clone();
            let request_timeout = self.request_timeout;
            let body_reads = Arc::clone(&self.error_body_reads);
            let call = self.service.call(request);
            self.in_flight.tasks.spawn(async move {
                let result = match call.await {
                    Ok(response) => Ok(read_endpoint_response(response, &body_reads, &cancel, request_timeout).await),
                    Err(e) => Err(e),
                };
                InFlightTransaction {
                    metadata,
                    body_size,
                    retry_counters,
                    result,
                }
            });

            debug!(endpoint_url = self.queue.endpoint_url.as_str(), "Request sent.");
        }
        self.in_flight.record();
    }
}

/// The requests of one endpoint that are in flight, and the gauge that counts them.
struct InFlight<B> {
    tasks: JoinSet<InFlightTransactionResult<B>>,
    telemetry: TransactionQueueTelemetry,
    domain: MetaString,
}

impl<B> InFlight<B> {
    /// Creates an empty set.
    ///
    /// `telemetry` must be a clone of the queue telemetry of the same endpoint, so that both report under one endpoint.
    fn new(telemetry: TransactionQueueTelemetry, domain: MetaString) -> Self {
        let in_flight = Self {
            tasks: JoinSet::new(),
            telemetry,
            domain,
        };
        in_flight.record();
        in_flight
    }

    fn len(&self) -> usize {
        self.tasks.len()
    }

    fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    fn record(&self) {
        self.telemetry.record_in_flight_requests(&self.domain, self.tasks.len());
    }

    fn abort(self) {
        drop(self.tasks);
        self.telemetry.record_in_flight_requests(&self.domain, 0);
    }
}

/// The pending transactions of one endpoint, and the accounting of what happens to each one.
struct EndpointQueue<B>
where
    B: Buf + Clone,
{
    pending: PendingTransactions<Transaction<B>>,
    telemetry: ComponentTelemetry,
    retry_telemetry: TransactionRetryTelemetry,
    endpoint_name: Arc<EndpointNameFn>,
    endpoint_url: String,
    endpoint_domain: String,
}

impl<B> EndpointQueue<B>
where
    B: Buf + Clone,
{
    /// Queues a transaction for its first attempt.
    ///
    /// When `closed` is `true`, the transaction goes to the high-priority queue even if that queue is full.
    async fn enqueue(
        &mut self, txn: Transaction<B>, input_telemetry: &mut FastHashMap<MetaString, TransactionInputTelemetry>,
        closed: bool,
    ) {
        let transaction_size = txn.size_bytes();
        let resolved = (self.endpoint_name)(txn.request_uri());
        let logical = resolved.as_deref().unwrap_or_else(|| txn.request_uri().path());
        track_transaction_input_for_endpoint(
            input_telemetry,
            &self.telemetry,
            &self.endpoint_domain,
            logical,
            transaction_size,
        );

        if closed {
            self.pending.push_high_priority_past_capacity(txn).await;
            return;
        }
        match self.pending.push_high_priority(txn).await {
            Ok(push_result) => track_queue_drops(&self.telemetry, &self.endpoint_domain, push_result),
            Err(e) => error!(
                endpoint_url = self.endpoint_url.as_str(),
                error = %e,
                "Failed to enqueue transaction. Events may be permanently lost."
            ),
        }
    }

    /// Splits a transaction taken from the queue into the parts that a request task needs.
    fn prepare(
        &mut self, pending_txn: PendingTransaction<Transaction<B>>,
    ) -> (Metadata, Request<TransactionBody<B>>, Option<TransactionRetryCounters>) {
        let (txn, retry_counters) = match pending_txn {
            PendingTransaction::HighPriority(txn) => (txn, None),
            PendingTransaction::LowPriority(txn) => {
                // Low-priority provenance drives Core Agent-compatible retry accounting, including input overflow.
                let resolved = (self.endpoint_name)(txn.request_uri());
                let logical = resolved.as_deref().unwrap_or_else(|| txn.request_uri().path());
                let counters = self.retry_telemetry.counters_for(logical);
                (txn, Some(counters))
            }
        };
        let (metadata, request) = txn.into_parts();

        (metadata, request, retry_counters)
    }

    /// Handles the result of a request task.
    async fn complete(&mut self, task_result: InFlightTaskResult<B>) {
        let InFlightTransaction {
            metadata,
            body_size,
            retry_counters,
            result,
        } = match task_result {
            Ok(in_flight_txn) => in_flight_txn,
            Err(e) => {
                error!(endpoint_url = self.endpoint_url.as_str(), error = %e, error_source = ?e.source(), "Request task failed to run to completion.");
                return;
            }
        };

        // Any low-priority transaction that reached the inner service counts as a retry on success,
        // final Service error, Cancelled, or Retry; Open means no dispatch.
        let reached_inner_service = !matches!(&result, Err(RetryCircuitBreakerError::Open(_)));
        if reached_inner_service {
            if let Some(counters) = retry_counters.as_ref() {
                counters.increment_retries();
            }
        }

        match result {
            // We got a response -- maybe successful, maybe not -- so just process that. A rejected API key (HTTP 403) is
            // surfaced by the inspection layer in the service stack rather than here, since a retriable 403 becomes a
            // `Retry` result and never reaches this arm.
            Ok(response) => self.record_response(response, metadata, body_size),

            // The service itself encountered an error while sending the request or receiving the response:
            // connection reset by peer, I/O error, etc.
            Err(RetryCircuitBreakerError::Service(e)) => {
                self.telemetry
                    .track_permanently_failed_transaction(&metadata, None, &self.endpoint_domain);
                error!(endpoint_url = self.endpoint_url.as_str(), error = %e, error_source = ?e.source(), "Failed to send request.");
            }

            // The request completed and needs to be retried, so re-enqueue it to the low-priority queue.
            Err(RetryCircuitBreakerError::Retry(req)) => self.requeue("failed", metadata, req, None).await,

            // The request was rejected before inward dispatch, so re-enqueue it without counting another retry.
            Err(RetryCircuitBreakerError::Open(req)) => {
                self.requeue("failed", metadata, req, retry_counters.as_ref()).await
            }

            // The request was aborted by shutdown before it completed. The remote endpoint may already have
            // received it, but we can't know, so requeue it to have it persisted with the rest.
            Err(RetryCircuitBreakerError::Cancelled(req)) => {
                self.requeue("aborted", metadata, req, retry_counters.as_ref()).await
            }
        }
    }

    async fn requeue(
        &mut self, status: &str, metadata: Metadata, request: Request<TransactionBody<B>>,
        requeued_counters: Option<&TransactionRetryCounters>,
    ) {
        match self
            .pending
            .push_low_priority(Transaction::reassemble(metadata, request))
            .await
        {
            Ok(push_result) => {
                if let Some(counters) = requeued_counters {
                    counters.increment_requeued();
                }
                track_queue_drops(&self.telemetry, &self.endpoint_domain, push_result);
            }
            Err(e) => {
                error!(endpoint_url = self.endpoint_url.as_str(), error = %e, "Failed to re-enqueue {} transaction. Events may be permanently lost.", status)
            }
        }
    }

    /// Updates telemetry and logs for the response to a request.
    fn record_response(&self, response: EndpointResponse, metadata: Metadata, body_size: u64) {
        let endpoint_url = self.endpoint_url.as_str();
        let domain = self.endpoint_domain.as_str();
        match response {
            EndpointResponse::Success(status) => {
                debug!(endpoint_url, %status, "Request completed.");

                // Reaching a successful intake response means the whole pipeline
                // ran. This is a useful signal for process health but also
                // acts as a checkpoint anchor for Antithesis replay: at this point
                // there is a nominally functional system.
                //
                // No-op outside the `antithesis` feature build.
                saluki_antithesis::sometimes!(
                    true,
                    "ADP forwarded a payload to the intake",
                    { "domain": domain }
                );

                self.telemetry
                    .track_successful_transaction(&metadata, body_size, domain);
            }
            EndpointResponse::Failure(status, error_body) => {
                self.telemetry
                    .track_permanently_failed_transaction(&metadata, Some(status), domain);

                match error_body {
                    ErrorBody::Received(body) => {
                        let body_str = String::from_utf8_lossy(&body[..]);
                        error!(endpoint_url, %status, "Received non-success response. Body: {}", body_str);
                    }
                    ErrorBody::Unreadable(e) => {
                        error!(endpoint_url, %status, error = %e, "Failed to read response body of non-success response.");
                    }
                    ErrorBody::Abandoned => {
                        error!(endpoint_url, %status, "Received non-success response. Stopped reading its body at shutdown.");
                    }
                    ErrorBody::TimedOut => {
                        error!(endpoint_url, %status, "Received non-success response. Timed out reading its body.");
                    }
                    ErrorBody::Skipped => {
                        error!(endpoint_url, %status, "Received non-success response. Too many error bodies in progress to read its body.");
                    }
                }
            }
        }
    }
}

/// Builds the service stack that sends the requests of one endpoint.
///
/// This is where we'll modify the incoming transaction for our specific endpoint, such as setting the host portion of
/// the URI, adding the API key as a header, and so on.
///
/// The body type conversion from `TransactionBody<B>` to `ClientBody` happens as the innermost layer, after the retry
/// circuit breaker. This ensures that retry, open, and cancelled errors return the original `Request<TransactionBody<B>>`
/// so we can reassemble it into a `Transaction<B>` for re-enqueuing.
///
/// The invalid API key inspection layer sits *below* the retry circuit breaker so that it observes the raw response from
/// the client. When secrets management is enabled, a 403 is classified as retriable and the circuit breaker converts it
/// into a `RetryCircuitBreakerError::Retry` error that only re-enqueues the transaction. The response never reaches the
/// endpoint I/O loop, so this layer is the only place that reliably sees the rejection.
fn build_endpoint_service<B>(
    io: &ForwarderIo<B>, config: &ForwarderConfiguration, retry_policy: SecretsHttpRetryPolicy<Incoming>,
    endpoint_request_mapper: EndpointRequestMapper<B>, endpoint_url: String, breaker: RetryCircuitBreakerControl,
) -> impl EndpointService<B>
where
    B: Body + Buf + Clone + Send + Sync + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let retry_circuit_breaker = RetryCircuitBreakerLayer::new(retry_policy).with_control(breaker);

    ServiceBuilder::new()
        // Signal backend support for arbitrary tag values when configured.
        .map_request(with_allow_arbitrary_tags(config.allow_arbitrary_tags))
        // Set the User-Agent and DD-Agent-Version headers indicating the version of the data plane sending the request.
        .map_request(with_version_info())
        .concurrency_limit(config.effective_endpoint_concurrency())
        .layer(retry_circuit_breaker)
        // Stamp logs requests with the send time, after any wait for a concurrency permit or the circuit breaker. This
        // runs on every attempt, so retries carry a fresh value. It runs before the endpoint mapper, which can add the
        // endpoint's base path to the request path.
        .map_request(with_logs_current_timestamp(Arc::clone(&io.clock)))
        // Set the request's URI and endpoint-specific headers.
        //
        // This layer sits below the retry circuit breaker, so it maps each attempt from the original request. The circuit
        // breaker keeps the unmapped request for a retry or a requeue, so a retried request, or one persisted to disk,
        // keeps its relative path. Above the circuit breaker, a retried request would be mapped again, and the mapper
        // would add the endpoint's base path a second time.
        .map_request(move |request| endpoint_request_mapper(request))
        .layer(build_diagnostics_layer(io.emitter.clone(), endpoint_url))
        .map_request(|req: Request<TransactionBody<B>>| req.map(into_client_body))
        .service(io.client.clone())
}

/// Builds the retry queue of one endpoint, persisting it to disk when retry storage is enabled.
///
/// If disk persistence can't be initialized, the queue falls back to memory only.
async fn build_retry_queue<T: Retryable>(
    retry: &RetryConfiguration, queue_id: String, retry_storage_path: PathBuf, endpoint_url: &str,
) -> RetryQueue<T> {
    let retry_queue = RetryQueue::new(queue_id.clone(), retry.queue_max_size_bytes)
        .with_flush_to_disk_mem_ratio(retry.flush_to_disk_mem_ratio);
    if retry.storage_max_size_bytes == 0 {
        return retry_queue;
    }

    retry_queue
        .with_disk_persistence(PersistedQueueArgs {
            root_path: retry_storage_path.clone(),
            max_on_disk_bytes: retry.storage_max_size_bytes,
            storage_max_disk_ratio: retry.storage_max_disk_ratio,
            disk_usage_retriever: Arc::new(DiskUsageRetrieverImpl::new(retry_storage_path)),
            max_age_days: retry.outdated_file_in_days,
        })
        .await
        .unwrap_or_else(|e| {
            error!(endpoint_url, error = %e, "Failed to initialize disk persistence for retry queue. Transactions will not be persisted.");
            RetryQueue::new(queue_id, retry.queue_max_size_bytes)
                .with_flush_to_disk_mem_ratio(retry.flush_to_disk_mem_ratio)
        })
}

fn generate_retry_queue_id(context: ComponentContext, endpoint: &ResolvedEndpoint) -> String {
    // For additional endpoints we hash over the api_key_index (the stable position of this key in
    // the additional_endpoints config list) rather than the raw API key value. This means the queue
    // ID survives API key rotations pushed via the config stream — previously-persisted transactions
    // are still retried even after the key changes.
    //
    // For primary and OPW endpoints we omit the key entirely; a single primary endpoint per
    // component instance is sufficient to guarantee uniqueness.
    let hash = if let Some((raw_url, index)) = endpoint.additional_endpoint_queue_key() {
        hash_single_stable((context.component_id(), raw_url, index))
    } else {
        hash_single_stable((context.component_id(), endpoint.endpoint()))
    };

    let endpoint_host = endpoint
        .endpoint()
        .host_str()
        .expect("resolved endpoint must have a host");
    format!("{}/{}/{:x}", context.component_id(), endpoint_host, hash)
}

fn track_queue_drops(telemetry: &ComponentTelemetry, domain: &str, push_result: PushResult) {
    if push_result.had_drops() {
        saluki_antithesis::sometimes!(
            true,
            "ADP dropped transactions",
            {
                "domain": domain,
                "items_dropped": push_result.items_dropped,
                "events_dropped": push_result.events_dropped,
                "data_points_dropped": push_result.data_points_dropped
            }
        );
    }

    telemetry.track_dropped_items(push_result.items_dropped);
    telemetry.track_dropped_events(push_result.events_dropped);
    telemetry.track_data_points_dropped(domain, push_result.data_points_dropped);
    telemetry.track_dropped_bytes(domain, push_result.bytes_dropped);
}

/// Reports the API key of one endpoint as invalid, with an `InvalidApiKey` diagnostic event.
///
/// The Datadog Agent refreshes its secrets when it gets this event, so a rejected key that comes from a secret can be
/// replaced. The reporter emits at most one event per [`INVALID_API_KEY_EMIT_INTERVAL`].
pub(crate) struct InvalidApiKeyReporter {
    emitter: DiagnosticsEmitter,
    endpoint_url: String,
    last_emit: Mutex<Option<Instant>>,
}

impl InvalidApiKeyReporter {
    /// Creates a reporter for the endpoint at `endpoint_url`.
    pub(crate) fn new(emitter: DiagnosticsEmitter, endpoint_url: String) -> Self {
        Self {
            emitter,
            endpoint_url,
            last_emit: Mutex::new(None),
        }
    }

    /// Reports that the endpoint rejected the API key.
    ///
    /// Returns `false` without an event if the last event is more recent than [`INVALID_API_KEY_EMIT_INTERVAL`].
    pub(crate) fn report(&self) -> bool {
        let now = Instant::now();
        {
            let mut last_emit = self.last_emit.lock().expect("invalid API key emit mutex poisoned");
            if last_emit.is_some_and(|last| now.duration_since(last) < INVALID_API_KEY_EMIT_INTERVAL) {
                return false;
            }
            *last_emit = Some(now);
        }

        self.emitter.emit(DiagnosticEvent::new(
            format!(
                "Datadog API key rejected as invalid (HTTP 403) when forwarding to '{}'.",
                self.endpoint_url
            ),
            DiagnosticDetails::InvalidApiKey,
        ));
        true
    }
}

fn build_diagnostics_layer(emitter: DiagnosticsEmitter, endpoint_url: String) -> HttpInspectionLayer {
    let reporter = InvalidApiKeyReporter::new(emitter, endpoint_url.clone());
    let forbidden_inspector = move || {
        if !reporter.report() {
            return;
        }

        // The message text here is kept in sync with an equivalent log emitted by another implementation of
        // this forwarder, so that log-based alerting on this condition matches regardless of which implementation
        // is deployed.
        error!(
            endpoint_url,
            "API Key invalid (403 response), dropping transaction for {endpoint_url}."
        );
    };

    HttpInspectionLayer::new().with_inspector(StatusCode::FORBIDDEN, forbidden_inspector)
}

enum PendingTransaction<T> {
    HighPriority(T),
    LowPriority(T),
}

/// A queue of pending transactions waiting to be sent.
///
/// This queue is split into two parts: a high-priority queue and a low-priority queue. The high-priority queue is used
/// for brand-new transactions that are waiting to be processed for the first time. The low-priority queue contains
/// transactions that have either been requeued to be retried again at a later time, or that couldn't fit in the
/// high-priority queue due to it being full.
///
/// Ultimately, we use this construction to provide a fast path for new transactions, while limiting the overall number
/// of outstanding transactions that are waiting to be processed, with a bias towards preserving the most recent
/// transactions so that fresh data can be sent as soon as any temporary networking issues are resolved.
struct PendingTransactions<T> {
    high_priority: VecDeque<T>,
    low_priority: RetryQueue<T>,
    telemetry: TransactionQueueTelemetry,
    domain: MetaString,
    traffic_rate: TrafficRateWindow,
}

impl<T: Retryable> PendingTransactions<T> {
    /// Creates a new `PendingTransactions` instance.
    ///
    /// The high-priority queue will have a maximum capacity of `max_enqueued`, and the retry queue will be used as the
    /// low-priority queue.
    pub fn new(
        max_enqueued: usize, retry_queue: RetryQueue<T>, telemetry: TransactionQueueTelemetry, domain: MetaString,
        capacity_history_duration_secs: u64,
    ) -> Self {
        let pending = Self {
            high_priority: VecDeque::with_capacity(max_enqueued),
            low_priority: retry_queue,
            telemetry,
            domain,
            traffic_rate: TrafficRateWindow::new(
                capacity_history_duration_secs,
                RETRY_QUEUE_CAPACITY_BUCKET_DURATION_SECS,
            ),
        };

        // Admission to the high-priority queue is bounded by the capacity actually allocated, so report that.
        pending
            .telemetry
            .record_high_prio_queue_capacity(&pending.domain, pending.high_priority.capacity());
        pending.record_high_prio_queue_size();

        pending
    }

    /// Returns `true` if there are no pending transactions.
    ///
    /// This includes both the high-priority and low-priority queues.
    pub fn is_empty(&self) -> bool {
        self.high_priority.is_empty() && self.low_priority.is_empty()
    }

    /// Returns `true` if transactions are waiting for their first send attempt.
    fn has_high_priority(&self) -> bool {
        !self.high_priority.is_empty()
    }

    /// Pops the next transaction from the high-priority queue, without reading the retry queue.
    fn pop_high_priority(&mut self) -> Option<T> {
        let transaction = self.high_priority.pop_front()?;
        self.telemetry.high_prio_queue_removals().increment(1);
        self.record_high_prio_queue_size();

        debug!(
            high_prio_queue_len = self.high_priority.len(),
            "Dequeued pending transaction from high-priority queue."
        );
        Some(transaction)
    }

    /// Pushes a high-priority transaction into the queue.
    ///
    /// If the high-priority queue is full, the transaction will be pushed into the low-priority queue.
    pub async fn push_high_priority(&mut self, transaction: T) -> Result<PushResult, GenericError> {
        self.record_incoming_transaction_size(transaction.size_bytes()).await;

        if self.high_priority.len() < self.high_priority.capacity() {
            self.admit_high_priority(transaction);
            Ok(PushResult::default())
        } else {
            let push_result = self.low_priority.push(transaction).await?;
            self.telemetry.low_prio_queue_insertions().increment(1);
            self.record_retry_queue_size();

            debug!(
                low_prio_queue_len = self.low_priority.len(),
                "Enqueued pending transaction to low-priority queue."
            );

            Ok(push_result)
        }
    }

    /// Pushes a transaction into the high-priority queue, even if the queue is full.
    async fn push_high_priority_past_capacity(&mut self, transaction: T) {
        self.record_incoming_transaction_size(transaction.size_bytes()).await;
        self.high_priority.reserve_exact(1);
        self.admit_high_priority(transaction);
    }

    fn admit_high_priority(&mut self, transaction: T) {
        self.high_priority.push_back(transaction);
        self.telemetry.high_prio_queue_insertions().increment(1);
        self.record_high_prio_queue_size();

        debug!(
            high_prio_queue_len = self.high_priority.len(),
            "Enqueued pending transaction to high-priority queue."
        );
    }

    /// Pushes a low-priority transaction into the queue.
    pub async fn push_low_priority(&mut self, transaction: T) -> Result<PushResult, GenericError> {
        let push_result = self.low_priority.push(transaction).await?;
        self.telemetry.low_prio_queue_insertions().increment(1);
        self.record_retry_queue_size();

        debug!(
            low_prio_queue_len = self.low_priority.len(),
            "Enqueued pending transaction to low-priority queue."
        );

        Ok(push_result)
    }

    /// Pops the next transaction from the queue.
    ///
    /// The high-priority queue is drained first before attempting to pop from the low-priority queue. The returned
    /// variant identifies the queue that contained the transaction.
    pub async fn pop(&mut self) -> Option<PendingTransaction<T>> {
        // We bias towards handling enqueued transactions first, since those are our "high priority" transactions, and we
        // want to keep them flowing as fast as possible.
        loop {
            if let Some(transaction) = self.pop_high_priority() {
                return Some(PendingTransaction::HighPriority(transaction));
            }

            let pop_result = self.low_priority.pop().await;

            let entries_dropped = self.low_priority.take_persisted_entries_dropped();
            if entries_dropped > 0 {
                self.telemetry
                    .low_prio_queue_entries_dropped()
                    .increment(entries_dropped);
            }

            match pop_result {
                Ok(Some(transaction)) => {
                    self.telemetry.low_prio_queue_removals().increment(1);
                    self.record_retry_queue_size();

                    debug!(
                        low_prio_queue_len = self.low_priority.len(),
                        "Dequeued pending transaction from low-priority queue."
                    );
                    return Some(PendingTransaction::LowPriority(transaction));
                }
                Ok(None) => {
                    self.record_retry_queue_size();
                    return None;
                }
                Err(e) => {
                    error!(error = %e, "Failed to pop transaction from low-priority queue.");
                    continue;
                }
            }
        }
    }

    /// Flushes all transactions and finalizes the queue.
    ///
    /// This will flush any pending high-priority transactions to the low-priority queue, and then flush the
    /// low-priority queue, which will persist any transactions that are still in the queue to disk if the retry queue
    /// has disk persistence enabled.
    ///
    /// If disk persistence isn't enabled, all pending transactions will be dropped.
    ///
    /// # Errors
    ///
    /// If an error occurs flushing transactions to the low-priority queue, or occurs while flushing the low-priority
    /// queue itself, an error will be returned.
    pub async fn flush(mut self) -> Result<PushResult, GenericError> {
        let mut push_result = PushResult::default();

        // Push all high-priority transactions into the low-priority queue.
        while let Some(transaction) = self.high_priority.pop_front() {
            self.telemetry.high_prio_queue_removals().increment(1);
            self.record_high_prio_queue_size();

            let subpush_result = self.low_priority.push(transaction).await?;
            self.telemetry.low_prio_queue_insertions().increment(1);
            self.record_retry_queue_size();

            push_result.merge(subpush_result);
        }

        // Flush the low-priority queue.
        let flush_result = self.low_priority.flush().await?;
        push_result.merge(flush_result);

        Ok(push_result)
    }

    fn record_retry_queue_size(&self) {
        self.telemetry
            .record_retry_queue_size(&self.domain, self.low_priority.len());
    }

    fn record_high_prio_queue_size(&self) {
        self.telemetry
            .record_high_prio_queue_size(&self.domain, self.high_priority.len());
    }

    async fn record_incoming_transaction_size(&mut self, bytes: u64) {
        self.record_incoming_transaction_size_at(bytes, get_unix_timestamp())
            .await;
    }

    async fn record_incoming_transaction_size_at(&mut self, bytes: u64, now_secs: u64) {
        let bytes_per_sec = self.traffic_rate.record(now_secs, bytes);
        self.telemetry.record_retry_queue_bytes_per_sec(bytes_per_sec);

        let disk_available_capacity_bytes = match self.low_priority.available_on_disk_capacity_bytes().await {
            Ok(available_capacity_bytes) => available_capacity_bytes,
            Err(e) => {
                warn!(error = %e, "Failed to calculate retry queue disk capacity for telemetry.");
                0
            }
        };

        self.telemetry.record_retry_queue_capacity_stats(
            &self.domain,
            bytes_per_sec,
            self.low_priority.available_in_memory_capacity_bytes(),
            disk_available_capacity_bytes,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::{
        future::{pending, Pending},
        sync::{
            atomic::{AtomicU64, AtomicUsize, Ordering},
            Arc, OnceLock,
        },
    };

    use bytes::Bytes;
    use futures::FutureExt as _;
    use http::StatusCode;
    use http_body_util::Empty;
    use rustls::{version::TLS12, RootCertStore, ServerConfig};
    use saluki_common::buf::FrozenChunkedBytesBuffer;
    use saluki_core::{
        observability::ComponentMetricsExt as _,
        runtime::{
            state::{DataspaceRegistry, DataspaceUpdate, IdentifierFilter},
            test_util::TestSupervisor,
        },
    };
    use saluki_metrics::test::TestRecorder;
    use saluki_tls::test_util::SelfSignedCert;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::{mpsc, oneshot},
        time::{timeout, Duration},
    };
    use tokio_rustls::TlsAcceptor;
    use tower::{retry::Policy, service_fn};

    use super::*;
    use crate::common::datadog::transaction::{Metadata as TxnMetadata, Transaction};
    use crate::common::datadog::{
        config::OpwMetricsSettings,
        endpoints::{resolve_additional_endpoints, EndpointConfiguration},
        protocol::MetricsPayloadInfo,
        routing::{MetricsRoutingTargets, RoutingTargetCatalog, RoutingTargetKind, RoutingTargetSet},
        sketch_shadow::{SketchShadowDestination, SketchShadowMetadata},
        test_util::{
            forwarder_configuration, LiveConfiguration, LiveRoot, COMPONENT_STOP_TIMEOUTS, DEFAULT_PRIMARY_ENDPOINT,
            TEST_API_KEY,
        },
    };
    use crate::common::datadog::{
        METRICS_SERIES_V1_PATH, METRICS_SERIES_V2_PATH, METRICS_SERIES_V3_BETA_PATH, METRICS_SERIES_V3_PATH,
        METRICS_SKETCHES_PATH, METRICS_SKETCHES_V3_PATH,
    };

    fn test_component_context() -> ComponentContext {
        ComponentContext::test_forwarder("test_forwarder")
    }

    fn uri(path: &'static str) -> Uri {
        Uri::from_static(path)
    }

    #[test]
    fn alternate_metrics_intakes_inherit_the_primary_target_for_dispatch() {
        const ALTERNATE: &str = "https://alternate.example.com";
        for use_vector in [false, true] {
            // An additional endpoint at the same URL must still be its own target.
            let additional_endpoints = HashMap::from([(ALTERNATE.to_string(), vec!["key".to_string()])]);
            let catalog = Arc::new(RoutingTargetCatalog::new(DEFAULT_PRIMARY_ENDPOINT, &additional_endpoints).unwrap());
            let mut config = forwarder_config_with_additional(additional_endpoints);
            let alternate = OpwMetricsSettings {
                enabled: true,
                url: ALTERNATE.to_string(),
                use_v3_series: false,
            };
            if use_vector {
                config.opw_metrics.vector = alternate;
            } else {
                config.opw_metrics.observability_pipelines_worker = alternate;
            }
            config.routing_targets = Some(Arc::clone(&catalog));
            let endpoints = config.build_routable_endpoints().unwrap();
            assert!(endpoints
                .iter()
                .any(|endpoint| endpoint.route() == EndpointRoute::MetricsPrimary));
            let primary_only = TxnMetadata {
                metrics_routing_targets: Some(Arc::new(MetricsRoutingTargets::new(
                    [catalog.primary()].into_iter().collect(),
                ))),
                ..TxnMetadata::from_event_and_data_point_count(1, 1)
            };
            let all_but_primary = TxnMetadata {
                metrics_routing_targets: Some(Arc::new(MetricsRoutingTargets::new(
                    catalog.select(|target| target.id() != catalog.primary()),
                ))),
                ..TxnMetadata::from_event_and_data_point_count(1, 1)
            };
            for endpoint in endpoints {
                // Without routing targets, payloads retain ordinary delivery.
                let untargeted = TxnMetadata::from_event_and_data_point_count(1, 1);
                assert!(matches_metrics_routing_targets(endpoint.target(), &untargeted));
                assert_eq!(
                    matches_metrics_routing_targets(endpoint.target(), &all_but_primary),
                    endpoint.route() == EndpointRoute::Additional
                );
                assert_eq!(
                    matches_metrics_routing_targets(endpoint.target(), &primary_only),
                    endpoint.route() != EndpointRoute::Additional
                );
                if endpoint.route() == EndpointRoute::MetricsPrimary {
                    assert_eq!(endpoint.endpoint().configured_endpoint(), ALTERNATE);
                }
            }
        }
    }

    #[test]
    fn routing_targets_select_whole_payloads_before_dispatch() {
        let catalog = RoutingTargetCatalog::new(DEFAULT_PRIMARY_ENDPOINT, &HashMap::new()).unwrap();
        let primary = Some(catalog.primary());

        let untargeted = TxnMetadata::from_event_and_data_point_count(2, 2);
        assert!(matches_metrics_routing_targets(primary, &untargeted));
        assert!(matches_metrics_routing_targets(None, &untargeted));

        let mut targeted = TxnMetadata::from_event_and_data_point_count(1, 1);
        targeted.metrics_routing_targets = Some(Arc::new(MetricsRoutingTargets::new(catalog.select(|_| true))));
        assert!(matches_metrics_routing_targets(primary, &targeted));
        // An endpoint that serves no target never receives addressed payloads.
        assert!(!matches_metrics_routing_targets(None, &targeted));

        targeted.metrics_routing_targets = Some(Arc::new(MetricsRoutingTargets::new(RoutingTargetSet::new())));
        assert!(!matches_metrics_routing_targets(primary, &targeted));
    }

    #[test]
    fn endpoints_are_labeled_with_targets_only_when_a_catalog_is_set() {
        let additional_endpoints = HashMap::from([(
            "https://additional.example.com".to_string(),
            vec!["key-a".to_string(), "key-b".to_string()],
        )]);
        let mut config = forwarder_config_with_additional(additional_endpoints.clone());
        assert!(config
            .build_routable_endpoints()
            .unwrap()
            .iter()
            .all(|endpoint| endpoint.target().is_none()));

        let catalog = Arc::new(RoutingTargetCatalog::new(DEFAULT_PRIMARY_ENDPOINT, &additional_endpoints).unwrap());
        config.routing_targets = Some(Arc::clone(&catalog));
        let endpoints = config.build_routable_endpoints().unwrap();
        // Each endpoint must serve the target for its own URL and key position, not merely some target: two keys on
        // one URL swapping targets would otherwise go unnoticed.
        for endpoint in &endpoints {
            let target = endpoint
                .target()
                .and_then(|id| catalog.get(id))
                .expect("every endpoint should serve a cataloged target");
            match endpoint.endpoint().additional_endpoint_queue_key() {
                Some((url, index)) => {
                    assert_eq!(target.kind(), RoutingTargetKind::Additional);
                    assert_eq!(target.configured_endpoint(), url);
                    assert_eq!(target.api_key_index(), Some(index));
                }
                None => assert_eq!(target.kind(), RoutingTargetKind::Primary),
            }
        }
        let targets = endpoints
            .iter()
            .filter_map(RoutableEndpoint::target)
            .collect::<RoutingTargetSet>();
        assert_eq!(targets, catalog.select(|_| true));
    }

    fn is_metrics_request_path(path: &'static str) -> bool {
        is_metrics_request_uri(&uri(path), METRICS_SERIES_V3_BETA_PATH)
    }

    /// Returns a forwarder configuration that also ships to `additional_endpoints`.
    fn forwarder_config_with_additional(additional_endpoints: HashMap<String, Vec<String>>) -> ForwarderConfiguration {
        ForwarderConfiguration {
            endpoint: EndpointConfiguration::new(
                TEST_API_KEY.to_string(),
                DEFAULT_PRIMARY_ENDPOINT.to_string(),
                additional_endpoints,
            ),
            ..forwarder_configuration()
        }
    }

    #[test]
    fn identifies_metrics_request_paths() {
        assert!(is_metrics_request_path(METRICS_SERIES_V1_PATH));
        assert!(is_metrics_request_path(METRICS_SERIES_V2_PATH));
        assert!(is_metrics_request_path(METRICS_SERIES_V3_PATH));
        assert!(is_metrics_request_path(METRICS_SERIES_V3_BETA_PATH));
        assert!(is_metrics_request_path(METRICS_SKETCHES_PATH));
        assert!(is_metrics_request_path(METRICS_SKETCHES_V3_PATH));
        assert!(!is_metrics_request_path("/api/v2/logs"));
        assert!(!is_metrics_request_path("/api/v0.2/traces"));
    }

    #[test]
    fn identifies_configured_v3_beta_series_route_as_metrics_path() {
        assert!(is_metrics_request_uri(
            &uri("/custom/v3beta/series"),
            "/custom/v3beta/series"
        ));
        assert!(!is_metrics_request_uri(
            &uri("/custom/v3beta/series"),
            METRICS_SERIES_V3_BETA_PATH
        ));
    }

    #[test]
    fn routes_metric_payload_to_opw_and_additional_when_opw_exists() {
        assert!(!should_route_to_endpoint(true, true, EndpointRoute::Primary));
        assert!(should_route_to_endpoint(true, true, EndpointRoute::MetricsPrimary));
        assert!(should_route_to_endpoint(true, true, EndpointRoute::Additional));
    }

    #[test]
    fn routes_metric_payload_to_primary_and_additional_without_opw() {
        assert!(should_route_to_endpoint(true, false, EndpointRoute::Primary));
        assert!(!should_route_to_endpoint(true, false, EndpointRoute::MetricsPrimary));
        assert!(should_route_to_endpoint(true, false, EndpointRoute::Additional));
    }

    #[test]
    fn routes_non_metric_payload_to_primary_and_additional_only() {
        assert!(should_route_to_endpoint(false, true, EndpointRoute::Primary));
        assert!(!should_route_to_endpoint(false, true, EndpointRoute::MetricsPrimary));
        assert!(should_route_to_endpoint(false, true, EndpointRoute::Additional));
    }

    #[test]
    fn retry_queue_id_uses_raw_additional_endpoint_url() {
        let context = test_component_context();
        let additional = HashMap::from([
            ("app.datadoghq.com".to_string(), vec!["key-a".to_string()]),
            ("https://app.datadoghq.com".to_string(), vec!["key-b".to_string()]),
        ]);
        let mut endpoints = resolve_additional_endpoints(&additional).expect("endpoints should resolve");
        // The configured endpoints are a map, so fix an order to compare queue IDs against.
        endpoints.sort_by(|left, right| left.configured_endpoint().cmp(right.configured_endpoint()));

        assert_eq!(endpoints.len(), 2);
        assert_eq!(endpoints[0].endpoint(), endpoints[1].endpoint());

        let first_queue_id = generate_retry_queue_id(context.clone(), &endpoints[0]);
        let second_queue_id = generate_retry_queue_id(context, &endpoints[1]);

        assert_ne!(first_queue_id, second_queue_id);
    }

    #[test]
    fn retry_queue_id_uses_additional_endpoint_api_key_index() {
        let context = test_component_context();
        let additional = HashMap::from([(
            "app.datadoghq.com".to_string(),
            vec!["key-a".to_string(), "key-b".to_string()],
        )]);
        let endpoints = resolve_additional_endpoints(&additional).expect("endpoints should resolve");

        assert_eq!(endpoints.len(), 2);
        assert_eq!(endpoints[0].endpoint(), endpoints[1].endpoint());
        assert_eq!(
            endpoints[0].additional_endpoint_queue_key(),
            Some(("app.datadoghq.com", 0))
        );
        assert_eq!(
            endpoints[1].additional_endpoint_queue_key(),
            Some(("app.datadoghq.com", 1))
        );

        let first_queue_id = generate_retry_queue_id(context.clone(), &endpoints[0]);
        let second_queue_id = generate_retry_queue_id(context, &endpoints[1]);

        assert_ne!(first_queue_id, second_queue_id);
    }

    fn init_tls_crypto_provider() {
        // TODO: Figure out a better pattern for testing that doesn't involve initializing
        // the process-wide crypto provider.
        static INIT: OnceLock<()> = OnceLock::new();
        INIT.get_or_init(|| {
            let _ = saluki_tls::initialize_default_crypto_provider();
        });
    }

    fn http_client_for_tls_validation(validation: TlsCertificateValidation) -> HttpClient {
        http_client_for_tls_validation_with_min_tls_version(validation, TlsMinimumVersion::Tls12)
    }

    fn http_client_for_tls_validation_with_min_tls_version(
        validation: TlsCertificateValidation, min_tls_version: TlsMinimumVersion,
    ) -> HttpClient {
        let client_builder = HttpClient::builder()
            .with_min_tls_version(min_tls_version)
            .with_tls_config(|builder| builder.with_root_cert_store(RootCertStore::empty()));

        validation
            .apply_to(client_builder)
            .build()
            .expect("HTTP client should build")
    }

    async fn start_self_signed_https_server() -> (String, mpsc::Receiver<String>) {
        start_self_signed_https_server_with_versions(TestServerTlsVersions::Default).await
    }

    #[derive(Clone, Copy)]
    enum TestServerTlsVersions {
        Default,
        Tls12Only,
    }

    async fn start_self_signed_https_server_with_versions(
        versions: TestServerTlsVersions,
    ) -> (String, mpsc::Receiver<String>) {
        init_tls_crypto_provider();

        let cert = SelfSignedCert::localhost();
        let server_config_builder = match versions {
            TestServerTlsVersions::Default => ServerConfig::builder(),
            TestServerTlsVersions::Tls12Only => ServerConfig::builder_with_protocol_versions(&[&TLS12]),
        };
        let server_config = server_config_builder
            .with_no_client_auth()
            .with_single_cert(cert.cert_chain(), cert.private_key())
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (request_tx, request_rx) = mpsc::channel(4);

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let request_tx = request_tx.clone();

                tokio::spawn(async move {
                    let mut stream = match acceptor.accept(stream).await {
                        Ok(stream) => stream,
                        Err(_) => return,
                    };

                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    loop {
                        match stream.read(&mut buf).await {
                            Ok(0) => return,
                            Ok(n) => {
                                request.extend_from_slice(&buf[..n]);
                                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            Err(_) => return,
                        }
                    }

                    let request = String::from_utf8_lossy(&request).into_owned();
                    let _ = request_tx.send(request).await;
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        (format!("https://127.0.0.1:{port}/"), request_rx)
    }

    fn transaction_queue_telemetry() -> (TransactionQueueTelemetry, MetaString) {
        let builder = MetricsBuilder::default();
        let shared = SharedTransactionQueueTelemetry::from_builder(&builder);
        let telemetry = TransactionQueueTelemetry::from_builder(&builder, "https://example.com", shared.clone());
        let domain = MetaString::from_static("https://example.com");

        (telemetry, domain)
    }

    fn test_logical_endpoint(uri: &Uri) -> Option<MetaString> {
        (uri.path() == "/api/v2/series").then(|| MetaString::from_static("series_v2"))
    }

    fn test_endpoint_queue(domain: &str) -> EndpointQueue<FrozenChunkedBytesBuffer> {
        let (queue_telemetry, queue_domain) = transaction_queue_telemetry();
        let retry_queue = RetryQueue::new("test".to_string(), 1024);
        EndpointQueue {
            pending: PendingTransactions::new(1, retry_queue, queue_telemetry, queue_domain, 900),
            telemetry: ComponentTelemetry::from_builder(&MetricsBuilder::default()),
            retry_telemetry: transaction_retry_telemetry(domain),
            endpoint_name: Arc::new(test_logical_endpoint),
            endpoint_url: domain.to_owned(),
            endpoint_domain: domain.to_owned(),
        }
    }

    fn retry_metric_tags(domain: &str) -> [(&str, &str); 2] {
        [("domain", domain), ("endpoint", "series_v2")]
    }

    fn transaction_retry_telemetry(domain: &str) -> TransactionRetryTelemetry {
        TransactionRetryTelemetry::from_builder(&MetricsBuilder::default(), domain)
    }

    #[test]
    fn input_telemetry_reuses_cached_handles_for_a_long_unknown_path() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let telemetry = ComponentTelemetry::from_builder(&MetricsBuilder::default());
        let mut telemetry_by_endpoint = FastHashMap::default();
        let endpoint_domain = "https://example.com";
        let unknown_uri: Uri = format!("/{}", "unknown/".repeat(128))
            .parse()
            .expect("long unknown path should parse");
        let resolved = test_logical_endpoint(&unknown_uri);
        let logical = resolved.as_deref().unwrap_or_else(|| unknown_uri.path());

        track_transaction_input_for_endpoint(&mut telemetry_by_endpoint, &telemetry, endpoint_domain, logical, 12);
        track_transaction_input_for_endpoint(&mut telemetry_by_endpoint, &telemetry, endpoint_domain, logical, 30);

        assert_eq!(telemetry_by_endpoint.len(), 1);
        let metric_key = |name| {
            metrics::Key::from_parts(
                name,
                vec![
                    metrics::Label::new("domain", endpoint_domain.to_string()),
                    metrics::Label::new("endpoint", logical.to_string()),
                ],
            )
        };
        assert_eq!(
            recorder.counter(metric_key("network_http_requests_input_total")),
            Some(2)
        );
        assert_eq!(
            recorder.counter(metric_key("network_http_requests_input_bytes_total")),
            Some(42)
        );
    }

    #[tokio::test]
    async fn high_priority_overflow_is_counted_when_later_dispatched_as_retry() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let domain = "https://example.com";
        let mut queue = test_endpoint_queue(domain);
        let push_result = queue
            .pending
            .push_high_priority(build_test_transaction())
            .await
            .expect("first push should succeed");
        assert!(!push_result.had_drops());
        let push_result = queue
            .pending
            .push_high_priority(build_test_transaction())
            .await
            .expect("overflow push should succeed");
        assert!(!push_result.had_drops());

        let first = queue
            .pending
            .pop()
            .await
            .expect("high-priority transaction should be queued");
        let (metadata, _request, retry_counters) = queue.prepare(first);
        assert!(retry_counters.is_none());
        queue
            .complete(Ok(InFlightTransaction {
                metadata,
                body_size: 0,
                retry_counters,
                result: Err(RetryCircuitBreakerError::Service(
                    Box::new(std::io::Error::other("request failed")) as BoxError,
                )),
            }))
            .await;
        assert_eq!(
            recorder.counter(("network_http_requests_retries_total", &retry_metric_tags(domain))),
            None
        );

        let overflow = queue
            .pending
            .pop()
            .await
            .expect("overflow transaction should be queued");
        let (metadata, _request, retry_counters) = queue.prepare(overflow);
        assert!(retry_counters.is_some());
        queue
            .complete(Ok(InFlightTransaction {
                metadata,
                body_size: 0,
                retry_counters,
                result: Err(RetryCircuitBreakerError::Service(
                    Box::new(std::io::Error::other("request failed")) as BoxError,
                )),
            }))
            .await;
        assert_eq!(
            recorder.counter(("network_http_requests_retries_total", &retry_metric_tags(domain))),
            Some(1)
        );
    }

    #[derive(Clone)]
    struct OpenOnErrorPolicy;

    impl<B> Policy<Request<TransactionBody<B>>, Response<Incoming>, BoxError> for OpenOnErrorPolicy {
        type Future = Pending<()>;

        fn retry(
            &mut self, _req: &mut Request<TransactionBody<B>>, result: &mut Result<Response<Incoming>, BoxError>,
        ) -> Option<Self::Future> {
            result.is_err().then(pending)
        }

        fn clone_request(&mut self, req: &Request<TransactionBody<B>>) -> Option<Request<TransactionBody<B>>> {
            Some(
                Request::builder()
                    .uri(req.uri().clone())
                    .body(TransactionBody::Rehydrated(None))
                    .expect("request should build"),
            )
        }
    }

    #[tokio::test]
    async fn circuit_breaker_blocked_retry_is_requeued_without_retry_dispatch() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let domain = "https://example.com";
        let mut queue = test_endpoint_queue(domain);
        let inner_calls = Arc::new(AtomicUsize::new(0));
        let mut service = ServiceBuilder::new()
            .layer(RetryCircuitBreakerLayer::new(OpenOnErrorPolicy))
            .service(service_fn({
                let inner_calls = Arc::clone(&inner_calls);
                move |_request: Request<TransactionBody<FrozenChunkedBytesBuffer>>| {
                    inner_calls.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(Err::<Response<Incoming>, BoxError>(Box::new(std::io::Error::other(
                        "request failed",
                    ))))
                }
            }));

        let (_, initial_request) = build_test_transaction().into_parts();
        assert!(matches!(
            service.call(initial_request).await,
            Err(RetryCircuitBreakerError::Retry(_))
        ));
        let inner_calls_before_blocked_retry = inner_calls.load(Ordering::SeqCst);
        assert_eq!(inner_calls_before_blocked_retry, 1);

        let push_result = queue
            .pending
            .push_low_priority(build_test_transaction())
            .await
            .expect("retry queue push should succeed");
        assert!(!push_result.had_drops());
        let pending_txn = queue.pending.pop().await.expect("retry should be queued");
        let (metadata, request, retry_counters) = queue.prepare(pending_txn);
        let result = service
            .call(request)
            .await
            .map(|_| EndpointResponse::Success(StatusCode::OK));
        assert!(matches!(&result, Err(RetryCircuitBreakerError::Open(_))));

        queue
            .complete(Ok(InFlightTransaction {
                metadata,
                body_size: 0,
                retry_counters,
                result,
            }))
            .await;

        assert_eq!(inner_calls.load(Ordering::SeqCst), inner_calls_before_blocked_retry);
        assert_eq!(queue.pending.low_priority.len(), 1);
        assert_eq!(
            recorder.counter(("network_http_requests_retries_total", &retry_metric_tags(domain))),
            Some(0)
        );
        assert_eq!(
            recorder.counter(("network_http_requests_requeued_total", &retry_metric_tags(domain))),
            Some(1)
        );
    }

    #[tokio::test]
    async fn retry_sourced_service_completion_is_counted_without_requeue() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let domain = "https://example.com";
        let mut queue = test_endpoint_queue(domain);
        let push_result = queue
            .pending
            .push_low_priority(build_test_transaction())
            .await
            .expect("retry queue push should succeed");
        assert!(!push_result.had_drops());
        let pending_txn = queue.pending.pop().await.expect("retry should be queued");
        let (metadata, _request, retry_counters) = queue.prepare(pending_txn);

        queue
            .complete(Ok(InFlightTransaction {
                metadata,
                body_size: 0,
                retry_counters,
                result: Err(RetryCircuitBreakerError::Service(
                    Box::new(std::io::Error::other("request failed")) as BoxError,
                )),
            }))
            .await;
        assert!(queue.pending.is_empty());
        assert_eq!(
            recorder.counter(("network_http_requests_retries_total", &retry_metric_tags(domain))),
            Some(1)
        );
        assert_eq!(
            recorder.counter(("network_http_requests_requeued_total", &retry_metric_tags(domain))),
            Some(0)
        );
    }

    #[tokio::test]
    async fn retry_queue_bytes_per_sec_tracks_incoming_transaction_payloads() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let (telemetry, domain) = transaction_queue_telemetry();
        let retry_queue = RetryQueue::new("test".to_string(), 1024);
        let mut pending_txns = PendingTransactions::new(4, retry_queue, telemetry, domain, 900);

        let push_result = pending_txns.push_high_priority("payload".to_string()).await.unwrap();

        assert!(!push_result.had_drops());
        assert_eq!(recorder.gauge("network_http_retry_queue_bytes_per_sec"), Some(7.0));
        assert_eq!(recorder.gauge("network_http_retry_queue_size"), Some(0.0));
        assert_eq!(
            recorder.gauge((
                "network_http_retry_queue_bytes_per_sec",
                &[("domain", "https://example.com")],
            )),
            Some(7.0)
        );
        assert_eq!(
            recorder.gauge((
                "network_http_retry_queue_capacity_secs",
                &[("domain", "https://example.com")],
            )),
            Some(1024.0 / 7.0)
        );
        assert_eq!(
            recorder.gauge((
                "network_http_retry_queue_capacity_bytes",
                &[("domain", "https://example.com")],
            )),
            Some(1024.0)
        );
    }

    #[tokio::test]
    async fn retry_queue_bytes_per_sec_does_not_track_retry_drains_or_empty_queue() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let (telemetry, domain) = transaction_queue_telemetry();
        let retry_queue = RetryQueue::new("test".to_string(), 1024);
        let mut pending_txns = PendingTransactions::new(4, retry_queue, telemetry, domain, 900);

        pending_txns.record_incoming_transaction_size_at(20, 1).await;
        let push_result = pending_txns.push_low_priority("retry".to_string()).await.unwrap();

        assert!(!push_result.had_drops());
        assert_eq!(recorder.gauge("network_http_retry_queue_size"), Some(1.0));
        assert_eq!(
            recorder.gauge(("network_http_retry_queue_size", &[("domain", "https://example.com")])),
            Some(1.0)
        );
        assert_eq!(recorder.gauge("network_http_retry_queue_bytes_per_sec"), Some(20.0));
        assert!(matches!(
            pending_txns.pop().await,
            Some(PendingTransaction::LowPriority(transaction)) if transaction == "retry"
        ));
        assert_eq!(recorder.gauge("network_http_retry_queue_size"), Some(0.0));
        assert_eq!(recorder.gauge("network_http_retry_queue_bytes_per_sec"), Some(20.0));

        assert!(pending_txns.pop().await.is_none());
        assert_eq!(recorder.gauge("network_http_retry_queue_size"), Some(0.0));
        assert_eq!(recorder.gauge("network_http_retry_queue_bytes_per_sec"), Some(20.0));
    }

    #[tokio::test]
    async fn retry_queue_capacity_uses_remaining_in_memory_capacity() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let (telemetry, domain) = transaction_queue_telemetry();
        let retry_queue = RetryQueue::new("test".to_string(), 1024);
        let mut pending_txns = PendingTransactions::new(4, retry_queue, telemetry, domain, 900);

        let push_result = pending_txns
            .push_low_priority("retry".to_string())
            .await
            .expect("push should succeed");
        assert!(!push_result.had_drops());
        pending_txns.record_incoming_transaction_size_at(20, 1).await;

        assert_eq!(
            recorder.gauge((
                "network_http_retry_queue_capacity_bytes",
                &[("domain", "https://example.com")],
            )),
            Some(1019.0)
        );
        assert_eq!(
            recorder.gauge((
                "network_http_retry_queue_capacity_secs",
                &[("domain", "https://example.com")],
            )),
            Some(1019.0 / 20.0)
        );
    }

    async fn persisted_retry_queue<T: Retryable>(
        root_path: &std::path::Path, queue_id: &str, max_on_disk_bytes: u64,
    ) -> RetryQueue<T> {
        RetryQueue::new(queue_id.to_string(), 1024)
            .with_disk_persistence(PersistedQueueArgs {
                root_path: root_path.to_path_buf(),
                max_on_disk_bytes,
                storage_max_disk_ratio: 1.0,
                disk_usage_retriever: Arc::new(DiskUsageRetrieverImpl::new(root_path.to_path_buf())),
                max_age_days: 10,
            })
            .await
            .expect("disk persistence should initialize")
    }

    #[tokio::test]
    async fn flush_without_disk_persistence_drops_pending_transactions() {
        // Documented shutdown behavior: flush moves high-priority transactions into the low-priority queue
        // and then flushes it. With no disk persistence configured, all pending transactions are dropped,
        // and the returned `PushResult` accounts for every dropped item and event.
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let (telemetry, domain) = transaction_queue_telemetry();
        let retry_queue = RetryQueue::new("test".to_string(), 1024);
        let mut pending_txns = PendingTransactions::new(4, retry_queue, telemetry, domain, 900);

        let _ = pending_txns
            .push_high_priority("high".to_string())
            .await
            .expect("high-priority push should succeed");
        let _ = pending_txns
            .push_low_priority("low".to_string())
            .await
            .expect("low-priority push should succeed");

        let push_result = pending_txns.flush().await.expect("flush should succeed");

        assert!(push_result.had_drops());
        assert_eq!(push_result.items_dropped, 2);
        assert_eq!(push_result.events_dropped, 2);
        assert_eq!(push_result.bytes_dropped, ("high".len() + "low".len()) as u64);
    }

    #[test]
    fn track_queue_drops_counts_dropped_bytes_by_domain() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let telemetry = ComponentTelemetry::from_builder(&MetricsBuilder::default());

        let push_result = PushResult {
            items_dropped: 2,
            events_dropped: 3,
            data_points_dropped: 0,
            bytes_dropped: 42,
        };
        track_queue_drops(&telemetry, "https://example.com", push_result);

        assert_eq!(recorder.counter("component_items_dropped_total"), Some(2));
        assert_eq!(
            recorder.counter(("component_bytes_dropped_total", &[("domain", "https://example.com")])),
            Some(42)
        );
    }

    #[tokio::test]
    async fn high_prio_queue_fill_tracks_pushes_pops_and_flush() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let (telemetry, domain) = transaction_queue_telemetry();
        let retry_queue = RetryQueue::new("test".to_string(), 1024);
        let mut pending_txns = PendingTransactions::new(2, retry_queue, telemetry, domain, 900);
        let capacity = pending_txns.high_priority.capacity() as f64;
        let size = |recorder: &TestRecorder| {
            let total = recorder.gauge("network_http_high_prio_queue_size");
            let by_domain = recorder.gauge((
                "network_http_high_prio_queue_size",
                &[("domain", "https://example.com")],
            ));
            assert_eq!(total, by_domain);
            total
        };

        assert_eq!(recorder.gauge("network_http_high_prio_queue_capacity"), Some(capacity));
        assert_eq!(
            recorder.gauge((
                "network_http_high_prio_queue_capacity",
                &[("domain", "https://example.com")],
            )),
            Some(capacity)
        );
        assert_eq!(size(&recorder), Some(0.0));

        for txn in ["first", "second", "third"] {
            let _ = pending_txns
                .push_high_priority(txn.to_string())
                .await
                .expect("push should succeed");
        }
        // The third transaction overflows into the retry queue, so the high-priority queue stays full.
        assert_eq!(size(&recorder), Some(2.0));
        assert_eq!(recorder.gauge("network_http_retry_queue_size"), Some(1.0));

        assert!(matches!(
            pending_txns.pop().await,
            Some(PendingTransaction::HighPriority(txn)) if txn == "first"
        ));
        assert_eq!(size(&recorder), Some(1.0));

        let _ = pending_txns.flush().await.expect("flush should succeed");
        assert_eq!(size(&recorder), Some(0.0));
    }

    #[tokio::test]
    async fn flush_with_disk_persistence_persists_pending_transactions() {
        // Documented shutdown behavior: when disk persistence is enabled, flush persists all pending
        // transactions (high- and low-priority) to disk instead of dropping them.
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let (telemetry, domain) = transaction_queue_telemetry();

        let temp_dir = tempfile::tempdir().expect("temporary directory should be created");
        let root_path = temp_dir.path().to_path_buf();
        let retry_queue = persisted_retry_queue(&root_path, "test", 4096).await;
        let mut pending_txns = PendingTransactions::new(4, retry_queue, telemetry, domain, 900);

        let _ = pending_txns
            .push_high_priority("high".to_string())
            .await
            .expect("high-priority push should succeed");
        let _ = pending_txns
            .push_low_priority("low".to_string())
            .await
            .expect("low-priority push should succeed");

        let push_result = pending_txns.flush().await.expect("flush should succeed");

        assert!(
            !push_result.had_drops(),
            "disk persistence should retain transactions on flush, not drop them"
        );

        let mut persisted: Vec<String> = read_persisted_transactions(&root_path, "test", 4096).await;
        persisted.sort();

        assert_eq!(persisted, ["high", "low"]);
    }

    #[tokio::test]
    async fn flush_propagates_high_priority_transfer_errors() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let (telemetry, domain) = transaction_queue_telemetry();
        let retry_queue = RetryQueue::new("test".to_string(), 1);
        let mut pending_txns = PendingTransactions::new(1, retry_queue, telemetry, domain, 900);

        let _ = pending_txns
            .push_high_priority("too large".to_string())
            .await
            .expect("high-priority queue should accept the transaction");

        let error = match pending_txns.flush().await {
            Ok(_) => panic!("flush should propagate the low-priority queue size error"),
            Err(error) => error,
        };

        assert!(
            error.to_string().contains("Entry too large to fit into retry queue"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn flush_propagates_disk_persistence_errors() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let (telemetry, domain) = transaction_queue_telemetry();
        let temp_dir = tempfile::tempdir().expect("temporary directory should be created");
        let retry_queue = persisted_retry_queue(temp_dir.path(), "test", 1).await;
        let mut pending_txns = PendingTransactions::new(1, retry_queue, telemetry, domain, 900);

        let _ = pending_txns
            .push_low_priority("too large".to_string())
            .await
            .expect("in-memory low-priority queue should accept the transaction");

        let error = match pending_txns.flush().await {
            Ok(_) => panic!("flush should propagate the disk persistence size error"),
            Err(error) => error,
        };

        assert!(
            error.to_string().contains("Entry is too large to persist"),
            "unexpected error: {error}"
        );
    }

    /// Starts a plain HTTP server that answers every request with a 500.
    async fn start_http_server_returning_500() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener should bind");
        let port = listener.local_addr().expect("listener should have an address").port();

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        port
    }

    fn validation_request(port: u16) -> Request<Empty<Bytes>> {
        Request::builder()
            .method("GET")
            .uri(format!("http://127.0.0.1:{port}/api/v1/validate"))
            .body(Empty::<Bytes>::new())
            .expect("request should build")
    }

    fn error_counter(recorder: &TestRecorder, tags: &[(&'static str, &'static str)]) -> Option<u64> {
        recorder.counter(("network_http_requests_errors_total", tags))
    }

    #[tokio::test]
    async fn validation_client_errors_are_tagged_and_kept_out_of_forwarder_counters() {
        init_tls_crypto_provider();

        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let config = forwarder_configuration();
        let endpoint_name: Arc<EndpointNameFn> = Arc::new(|_: &Uri| None);

        // The tests don't use TLS, so skip loading the process-wide root certificate store.
        let build = |builder: Result<HttpClientBuilder, GenericError>| {
            builder
                .expect("client builder")
                .with_tls_config(|builder| builder.with_root_cert_store(RootCertStore::empty()))
                .build()
                .expect("client should build")
        };
        let min_tls_version = config.effective_min_tls_version();
        let _forwarder_client = build(http_client_builder(
            &config,
            min_tls_version,
            MetricsBuilder::default(),
            Arc::clone(&endpoint_name),
        ));
        let mut validation_client = build(validation_http_client_builder(
            &config,
            min_tls_version,
            MetricsBuilder::default(),
            Arc::clone(&endpoint_name),
        ));

        // An HTTP 500 from the validation endpoint.
        let port = start_http_server_returning_500().await;
        let response = validation_client
            .send(validation_request(port))
            .await
            .expect("validation request should get a response");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // A connection failure: nothing is listening on this port anymore.
        let closed_port = {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener should bind");
            listener.local_addr().expect("listener should have an address").port()
        };
        validation_client
            .send(validation_request(closed_port))
            .await
            .expect_err("connecting to a closed port should fail");

        let validation = |error_type: &'static str, scope: &'static str| {
            error_counter(
                &recorder,
                &[
                    ("purpose", API_KEY_VALIDATION_PURPOSE),
                    ("error_type", error_type),
                    ("error_scope", scope),
                ],
            )
        };
        let forwarding = |error_type: &'static str, scope: &'static str| {
            error_counter(&recorder, &[("error_type", error_type), ("error_scope", scope)])
        };

        // Transaction-scoped and phase-scoped errors from validation land on the tagged series...
        assert_eq!(validation("gt_400", "transaction"), Some(1));
        assert_eq!(validation("cant_send", "transaction"), Some(1));
        assert_eq!(validation("connection_error", "phase"), Some(1));

        // ...and the forwarder's own series, registered by its own client, never see them.
        assert_eq!(forwarding("gt_400", "transaction"), Some(0));
        assert_eq!(forwarding("cant_send", "transaction"), Some(0));
        assert_eq!(forwarding("connection_error", "phase"), Some(0));
    }

    /// Starts a keep-alive HTTP/1.1 server that answers every request with an empty `200 OK`.
    ///
    /// Returns its port and the number of connections it has accepted.
    async fn start_keep_alive_http_server() -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener should bind");
        let port = listener.local_addr().expect("listener should have an address").port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepted_by_server = Arc::clone(&accepted);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                accepted_by_server.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    loop {
                        let Ok(n) = stream.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        request.extend_from_slice(&buf[..n]);
                        // The test requests have no body, so the header terminator ends each request.
                        while let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                            request.drain(..end + 4);
                            if stream
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                });
            }
        });

        (port, accepted)
    }

    #[tokio::test]
    async fn the_idle_connection_pool_is_sized_by_max_idle_connections_per_host() {
        init_tls_crypto_provider();

        // The concurrency multiplier differs from the pool size in each case, so a pool sized by the multiplier
        // fails the test.
        let cases = [
            ("no idle connections are kept", 0usize, 4usize, 2usize),
            ("an idle connection is reused", 1, 0, 1),
        ];

        for (name, max_idle_connections_per_host, endpoint_concurrency_multiplier, expected_connections) in cases {
            let config = ForwarderConfiguration {
                max_idle_connections_per_host,
                endpoint_concurrency_multiplier,
                ..forwarder_configuration()
            };
            let mut client = http_client_builder(
                &config,
                config.effective_min_tls_version(),
                MetricsBuilder::default(),
                Arc::new(|_: &Uri| None),
            )
            .expect("client builder")
            .with_tls_config(|builder| builder.with_root_cert_store(RootCertStore::empty()))
            .build()
            .expect("client should build");
            let (port, accepted) = start_keep_alive_http_server().await;

            // Two requests, one after the other. The second reuses the first connection only if the pool keeps it.
            for _ in 0..2 {
                let response = client
                    .send(validation_request(port))
                    .await
                    .expect("request should get a response");
                assert_eq!(response.status(), StatusCode::OK, "{name}");
                response.into_body().collect().await.expect("body should be read");
                // Let the client return the connection to its pool.
                tokio::task::yield_now().await;
            }

            assert_eq!(expected_connections, accepted.load(Ordering::SeqCst), "{name}");
        }
    }

    #[tokio::test]
    async fn invalid_min_tls_version_warns_once_when_building_both_clients() {
        // Building the validation client used to parse min_tls_version again and repeat its warning.
        let logs = tempfile::NamedTempFile::new().expect("log file should be created");
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.reopen().expect("log file should reopen"))
            .with_ansi(false)
            .without_time()
            .finish();
        let _subscriber_guard = tracing::subscriber::set_default(subscriber);

        let (_dataspace, forwarder) = build_test_forwarder_configured(
            DEFAULT_PRIMARY_ENDPOINT,
            LiveForwarderConfiguration::default(),
            |config| config.min_tls_version = "invalid".to_string(),
        )
        .await;
        let warning_count = || {
            std::fs::read_to_string(logs.path())
                .expect("logs should be readable")
                .matches("Invalid configured TLS minimum version; using tlsv1.2.")
                .count()
        };
        assert_eq!(warning_count(), 1);

        forwarder.api_key_validator().expect("API key validator should build");
        assert_eq!(warning_count(), 1);
    }

    #[tokio::test]
    async fn tls_certificate_validation_enabled_by_default() {
        let config = forwarder_configuration();

        assert_eq!(
            TlsCertificateValidation::from_forwarder_config(&config),
            TlsCertificateValidation::Enabled
        );
    }

    #[tokio::test]
    async fn tls_certificate_validation_disabled_when_skip_ssl_validation_enabled() {
        let config = ForwarderConfiguration {
            skip_ssl_validation: true,
            ..forwarder_configuration()
        };

        assert_eq!(
            TlsCertificateValidation::from_forwarder_config(&config),
            TlsCertificateValidation::Disabled
        );
    }

    #[test]
    fn intake_http_client_settings_follow_the_forwarder_configuration() {
        let config = ForwarderConfiguration {
            request_timeout_secs: 7,
            http_protocol: ForwarderHttpProtocol::Http1,
            connection_reset_interval_secs: 11,
            tls_handshake_timeout: Duration::from_secs(13),
            sslkeylogfile: " /tmp/keys.log ".to_string(),
            skip_ssl_validation: true,
            ..forwarder_configuration()
        };

        let settings = IntakeHttpClientSettings::from_forwarder_config(&config, TlsMinimumVersion::Tls13);

        assert_eq!(settings.request_timeout, Some(Duration::from_secs(7)));
        assert_eq!(settings.http_protocol, ForwarderHttpProtocol::Http1);
        assert_eq!(settings.connection_reset_interval, Duration::from_secs(11));
        assert_eq!(settings.tls.min_tls_version, TlsMinimumVersion::Tls13);
        assert_eq!(settings.tls.handshake_timeout, Duration::from_secs(13));
        assert_eq!(settings.tls.key_log_file.as_deref(), Some("/tmp/keys.log"));
        assert_eq!(settings.tls.certificate_validation, TlsCertificateValidation::Disabled);
        assert_eq!(settings.proxy, config.proxy);
    }

    #[cfg(feature = "fips")]
    #[test]
    fn skip_ssl_validation_allowed_in_fips_mode() {
        init_tls_crypto_provider();

        let client_builder =
            HttpClient::builder().with_tls_config(|builder| builder.with_root_cert_store(RootCertStore::empty()));

        TlsCertificateValidation::Disabled
            .apply_to(client_builder)
            .build()
            .expect("HTTP client should build with skip_ssl_validation enabled in FIPS mode");
    }

    #[tokio::test]
    async fn skip_ssl_validation_rejects_self_signed_https_endpoint_by_default() {
        let (uri, mut request_rx) = start_self_signed_https_server().await;
        let mut client = http_client_for_tls_validation(TlsCertificateValidation::Enabled);
        let request = http::Request::builder().uri(uri).body(Empty::<Bytes>::new()).unwrap();

        let result = client.send(request).await;

        assert!(result.is_err(), "self-signed certificate should be rejected");
        assert!(
            timeout(Duration::from_millis(200), request_rx.recv()).await.is_err(),
            "server should not receive an HTTP request when certificate validation fails"
        );
    }

    #[tokio::test]
    async fn skip_ssl_validation_allows_self_signed_https_endpoint_when_enabled() {
        let (uri, mut request_rx) = start_self_signed_https_server().await;
        let mut client = http_client_for_tls_validation(TlsCertificateValidation::Disabled);
        let request = http::Request::builder().uri(uri).body(Empty::<Bytes>::new()).unwrap();

        let response = client.send(request).await.expect("request should succeed");

        assert_eq!(response.status(), http::StatusCode::OK);
        let received_request = timeout(Duration::from_secs(2), request_rx.recv())
            .await
            .expect("timed out waiting for HTTPS request")
            .expect("HTTPS request channel closed");
        assert!(received_request.starts_with("GET / HTTP/1.1"));
    }

    #[tokio::test]
    async fn min_tls_version_tls13_rejects_tls12_only_endpoint() {
        let (uri, mut request_rx) =
            start_self_signed_https_server_with_versions(TestServerTlsVersions::Tls12Only).await;
        let request = http::Request::builder()
            .uri(uri.clone())
            .body(Empty::<Bytes>::new())
            .unwrap();
        let mut tls13_client = http_client_for_tls_validation_with_min_tls_version(
            TlsCertificateValidation::Disabled,
            TlsMinimumVersion::Tls13,
        );

        let result = tls13_client.send(request).await;

        assert!(
            result.is_err(),
            "TLS 1.3-only client should reject TLS 1.2-only endpoint"
        );
        assert!(
            timeout(Duration::from_millis(200), request_rx.recv()).await.is_err(),
            "server should not receive an HTTP request when TLS negotiation fails"
        );

        let request = http::Request::builder().uri(uri).body(Empty::<Bytes>::new()).unwrap();
        let mut tls12_client = http_client_for_tls_validation_with_min_tls_version(
            TlsCertificateValidation::Disabled,
            TlsMinimumVersion::Tls12,
        );

        let response = tls12_client.send(request).await.expect("request should succeed");

        assert_eq!(response.status(), http::StatusCode::OK);
        let received_request = timeout(Duration::from_secs(2), request_rx.recv())
            .await
            .expect("timed out waiting for HTTPS request")
            .expect("HTTPS request channel closed");
        assert!(received_request.starts_with("GET / HTTP/1.1"));
    }

    /// Starts a minimal HTTP server on `127.0.0.1:0` that records each request and cycles through
    /// `statuses` in order, replying with the last entry forever once the sequence is exhausted.
    ///
    /// Returns the server's `http://127.0.0.1:PORT/` URL and a counter that increments once per
    /// accepted/processed connection (one connection per request, since the server replies with
    /// `Connection: close`).
    async fn start_recording_http_server(statuses: Vec<StatusCode>) -> (String, Arc<AtomicUsize>) {
        let (url, counter, _requests) = start_recording_http_server_with_requests(statuses).await;

        (url, counter)
    }

    /// Starts the same server as [`start_recording_http_server`], additionally handing back the text
    /// of each request it accepted, for a test that has to inspect what the forwarder sent.
    async fn start_recording_http_server_with_requests(
        statuses: Vec<StatusCode>,
    ) -> (String, Arc<AtomicUsize>, mpsc::Receiver<String>) {
        start_recording_http_server_with_delay(statuses, Duration::ZERO).await
    }

    /// Starts the same server as [`start_recording_http_server_with_requests`], which waits for `delay` after it hands
    /// back a request and before it answers that request.
    async fn start_recording_http_server_with_delay(
        statuses: Vec<StatusCode>, delay: Duration,
    ) -> (String, Arc<AtomicUsize>, mpsc::Receiver<String>) {
        start_recording_http_server_with_gate(statuses, delay, None).await
    }

    /// Starts the same server as [`start_recording_http_server_with_delay`], which also holds its first response until
    /// `first_response_gate` opens. If the gate closes instead, the first request is never answered.
    async fn start_recording_http_server_with_gate(
        statuses: Vec<StatusCode>, delay: Duration, mut first_response_gate: Option<oneshot::Receiver<()>>,
    ) -> (String, Arc<AtomicUsize>, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let counter = Arc::new(AtomicUsize::new(0));

        let statuses = Arc::new(statuses);
        let counter_for_task = Arc::clone(&counter);
        let (request_tx, request_rx) = mpsc::channel(16);
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => return,
                };
                let statuses = Arc::clone(&statuses);
                let counter = Arc::clone(&counter_for_task);
                let request_tx = request_tx.clone();
                let response_gate = first_response_gate.take();

                tokio::spawn(async move {
                    let Some(request_str) = read_test_request(&mut stream).await else {
                        return;
                    };

                    // A test that does not read the requests drops the receiver, so never block here.
                    let _ = request_tx.try_send(request_str);
                    if let Some(gate) = response_gate {
                        if gate.await.is_err() {
                            return;
                        }
                    }
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }

                    let nth = counter.fetch_add(1, Ordering::SeqCst);
                    let idx = nth.min(statuses.len() - 1);
                    let status = statuses[idx];

                    let response = format!(
                        "HTTP/1.1 {} {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        status.as_u16(),
                        status.canonical_reason().unwrap_or(""),
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        (format!("http://127.0.0.1:{port}/"), counter, request_rx)
    }

    /// Reads one request from `stream`, and returns its text without the body.
    ///
    /// The body is consumed, so that the client doesn't get a connection reset before it reads the response.
    async fn read_test_request(stream: &mut tokio::net::TcpStream) -> Option<String> {
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => {
                    request.extend_from_slice(&buf[..n]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
            }
        }

        let request_str = String::from_utf8_lossy(&request).into_owned();
        let content_length = parse_content_length(&request_str).unwrap_or(0);
        let header_end = request
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map_or(request.len(), |idx| idx + 4);
        let mut already_read_body = request.len().saturating_sub(header_end);
        while already_read_body < content_length {
            match stream.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => already_read_body += n,
                Err(_) => return None,
            }
        }
        Some(request_str)
    }

    /// Starts a server that answers its first request with HTTP 400 and a body that never arrives, and never answers
    /// any later request. The counter counts the first answer.
    async fn start_stalled_error_body_server() -> (String, Arc<AtomicUsize>, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let answered = Arc::new(AtomicUsize::new(0));
        let (request_tx, request_rx) = mpsc::channel(16);
        let answered_for_task = Arc::clone(&answered);
        tokio::spawn(async move {
            let mut connections = 0;
            while let Ok((mut stream, _)) = listener.accept().await {
                let first = connections == 0;
                connections += 1;
                let answered = Arc::clone(&answered_for_task);
                let request_tx = request_tx.clone();
                tokio::spawn(async move {
                    let Some(request) = read_test_request(&mut stream).await else {
                        return;
                    };
                    let _ = request_tx.try_send(request);
                    if first {
                        let head = "HTTP/1.1 400 Bad Request\r\nContent-Length: 16\r\n\r\n";
                        let _ = stream.write_all(head.as_bytes()).await;
                        answered.fetch_add(1, Ordering::SeqCst);
                    }
                    pending::<()>().await;
                });
            }
        });

        (format!("http://127.0.0.1:{port}/"), answered, request_rx)
    }

    fn parse_content_length(request: &str) -> Option<usize> {
        for line in request.lines() {
            if let Some(value) = line
                .strip_prefix("Content-Length:")
                .or_else(|| line.strip_prefix("content-length:"))
            {
                return value.trim().parse().ok();
            }
        }
        None
    }

    async fn build_test_forwarder(
        forwarder_url: &str, secrets_in_use: Live<bool>,
    ) -> (DataspaceRegistry, TransactionForwarder<FrozenChunkedBytesBuffer>) {
        let live = LiveForwarderConfiguration {
            secrets_in_use,
            ..Default::default()
        };

        build_test_forwarder_following(forwarder_url, live).await
    }

    /// Builds a forwarder pointed at `forwarder_url` that follows `live` while it runs.
    async fn build_test_forwarder_following(
        forwarder_url: &str, live: LiveForwarderConfiguration,
    ) -> (DataspaceRegistry, TransactionForwarder<FrozenChunkedBytesBuffer>) {
        // A tight timeout keeps the test under a couple seconds even with retries.
        build_test_forwarder_with_request_timeout(forwarder_url, live, 1).await
    }

    /// Builds a forwarder pointed at `forwarder_url` that follows `live`, and whose requests time out after
    /// `request_timeout_secs`.
    async fn build_test_forwarder_with_request_timeout(
        forwarder_url: &str, live: LiveForwarderConfiguration, request_timeout_secs: u64,
    ) -> (DataspaceRegistry, TransactionForwarder<FrozenChunkedBytesBuffer>) {
        build_test_forwarder_configured(forwarder_url, live, |config| {
            config.request_timeout_secs = request_timeout_secs;
        })
        .await
    }

    /// Builds a forwarder pointed at `forwarder_url` that follows `live`, after `configure` has adjusted the test
    /// configuration.
    async fn build_test_forwarder_configured(
        forwarder_url: &str, live: LiveForwarderConfiguration, configure: impl FnOnce(&mut ForwarderConfiguration),
    ) -> (DataspaceRegistry, TransactionForwarder<FrozenChunkedBytesBuffer>) {
        // The HTTP client builder requires the process-wide TLS crypto provider to be initialized, even when the
        // forwarder is pointed at a plain HTTP endpoint.
        init_tls_crypto_provider();

        // Small backoffs keep the test short even with retries.
        let mut forwarder_config = forwarder_configuration();
        forwarder_config.endpoint =
            EndpointConfiguration::new(TEST_API_KEY.to_string(), forwarder_url.to_string(), HashMap::new());
        forwarder_config.request_timeout_secs = 1;
        forwarder_config.endpoint_concurrency = 1;
        forwarder_config.endpoint_buffer_size = 4;
        forwarder_config.retry.backoff_base = 0.001;
        forwarder_config.retry.backoff_max = 0.01;
        forwarder_config.retry.backoff_factor = 2.0;
        forwarder_config.retry.recovery_error_decrease_factor = 1;
        forwarder_config.retry.recovery_reset = false;
        // The HTTP client builder otherwise requires the process-wide default root certificate store to be
        // populated. We are talking to a plain HTTP endpoint anyway, so disable validation to skip that path.
        forwarder_config.skip_ssl_validation = true;
        configure(&mut forwarder_config);
        let context = test_component_context();
        let metrics_builder = MetricsBuilder::from_component_context(&context);
        let telemetry = ComponentTelemetry::from_builder(&metrics_builder);

        let dataspace = DataspaceRegistry::new();
        let forwarder = dataspace
            .with_current(|| {
                TransactionForwarder::<FrozenChunkedBytesBuffer>::from_config(
                    context,
                    forwarder_config,
                    live,
                    test_logical_endpoint,
                    telemetry,
                    metrics_builder,
                )
            })
            .expect("forwarder should build");

        (dataspace, forwarder)
    }

    /// Starts `forwarder` under a running component supervisor, the way the topology starts one.
    ///
    /// The forwarder spawns on the ambient supervisor, so it has to be started inside the supervisor's scope; outside
    /// one it would panic for want of an ambient supervisor.
    async fn spawn_test_forwarder(
        supervisor: &TestSupervisor, forwarder: TransactionForwarder<FrozenChunkedBytesBuffer>,
    ) -> Handle<FrozenChunkedBytesBuffer> {
        supervisor.scope(async move { forwarder.spawn() }).await
    }

    /// Drains the forwarder and asserts that it did so on its own.
    ///
    /// `ShutdownTimedOut` would mean a task ignored shutdown and had to be aborted, which for the endpoint loops would
    /// mean the retry queue never finished flushing.
    async fn drain_test_forwarder(supervisor: TestSupervisor, handle: Handle<FrozenChunkedBytesBuffer>) {
        handle.shutdown();

        let result = supervisor.shutdown().await;
        assert!(
            result.is_ok(),
            "the forwarder's tasks should have drained on their own: {result:?}"
        );
    }

    fn build_test_transaction() -> Transaction<FrozenChunkedBytesBuffer> {
        // The endpoint middleware rewrites the authority to point at our `dd_url`, but preserves the path. Use a path
        // that is not the special-cased `/api/v2/logs` or `/api/v0.2/{traces,stats}` routes, so the request is
        // dispatched to the configured `dd_url` host directly.
        build_test_transaction_for("http://placeholder/api/v2/series")
    }

    fn build_test_transaction_for(uri: &'static str) -> Transaction<FrozenChunkedBytesBuffer> {
        let body = FrozenChunkedBytesBuffer::from(Bytes::from_static(b"test-payload"));
        let request = http::Request::builder()
            .method("POST")
            .uri(uri)
            .body(body)
            .expect("request should build");
        Transaction::from_original(TxnMetadata::from_event_and_data_point_count(1, 0), request)
    }

    fn build_test_shadow_transaction(endpoint: &str) -> Transaction<FrozenChunkedBytesBuffer> {
        let (mut metadata, mut request) = build_test_transaction().into_parts();
        metadata.payload_info = Some(MetricsPayloadInfo::v3_sketches());
        metadata.sketch_shadow = Some(SketchShadowMetadata {
            sampled_destinations: vec![SketchShadowDestination {
                configured_endpoint: Arc::from(endpoint),
                batch_id: "test-batch".parse().unwrap(),
            }]
            .into(),
            request_index: 0,
            request_count: 1,
            is_shadow: true,
        });
        *request.uri_mut() = uri("/api/intake/metrics/v3beta/sketches");
        Transaction::reassemble(metadata, request)
    }

    /// Returns a live view reporting that secret resolution can replace a rejected API key.
    fn secrets_in_use() -> Live<bool> {
        LiveConfiguration::new(LiveRoot {
            secrets_in_use: true,
            ..LiveRoot::default()
        })
        .source
        .live(|root| &root.secrets_in_use)
    }

    /// Returns live values whose primary API key is `api_key`.
    fn config_with_api_key(api_key: &str) -> LiveRoot {
        LiveRoot {
            api_key: api_key.to_string(),
            ..LiveRoot::default()
        }
    }

    /// Returns the API key a recorded request presented.
    fn recorded_api_key(request: &str) -> Option<&str> {
        recorded_header(request, "dd-api-key")
    }

    /// Returns the value of the header `name` in the text of a recorded request.
    fn recorded_header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
        request.lines().find_map(|line| {
            let (header, value) = line.split_once(':')?;
            header.trim().eq_ignore_ascii_case(name).then_some(value.trim())
        })
    }

    async fn wait_for_count_at_least(counter: &Arc<AtomicUsize>, target: usize, deadline: Duration) -> usize {
        let start = std::time::Instant::now();
        loop {
            let current = counter.load(Ordering::SeqCst);
            if current >= target {
                return current;
            }
            if start.elapsed() > deadline {
                return current;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn endpoint_io_loop_task_names_name_the_endpoint_in_one_segment() {
        // Two properties at once. A period separates segments of a process name, so a host interpolated as-is would
        // spread one task across levels of the process tree -- `..._io_loop_app`, `datadoghq`, `com` -- rather than
        // naming it. And the host must be the configured one: the resolved URL is version-prefixed, so naming the task
        // from it would rename the task on every release.
        let endpoints = forwarder_config_with_additional(HashMap::from([(
            "app.datadoghq.eu".to_string(),
            vec!["extra-key".to_string()],
        )]))
        .build_routable_endpoints()
        .expect("endpoints should resolve");

        let mut task_names = endpoints
            .iter()
            .map(|routable| endpoint_io_loop_task_name(routable.endpoint()))
            .collect::<Vec<_>>();
        task_names.sort();

        assert_eq!(
            vec![
                // Configured as a URL.
                "endpoint_io_loop_app_datadoghq_com".to_string(),
                // Configured as a bare host, which doesn't parse as a URL.
                "endpoint_io_loop_app_datadoghq_eu".to_string(),
            ],
            task_names
        );

        for task_name in &task_names {
            assert!(
                !task_name.contains('.'),
                "the name must be a single segment: {task_name}"
            );
        }
    }

    #[tokio::test]
    async fn forwarder_io_runs_as_supervised_children() {
        // The main I/O loop, the per-endpoint I/O loop, and the secrets gate refresher are supervised children rather
        // than detached tasks, so all of them are accounted for while the forwarder runs.
        let (server_url, _counter) = start_recording_http_server(vec![StatusCode::OK]).await;
        let (_, forwarder) = build_test_forwarder(&server_url, Live::new_fixed(false)).await;

        let supervisor = TestSupervisor::start("test_forwarder").await;
        let handle = spawn_test_forwarder(&supervisor, forwarder).await;

        // The running descendants are one main I/O loop, one endpoint I/O loop for the single configured endpoint, and
        // the secrets gate refresher. The endpoint I/O loop is a child of the main loop, which spawns it. There is no
        // API key refresher, because this forwarder follows no keys configuration.
        supervisor.wait_for_running_descendants(3).await;

        // Closing the transaction channel is the whole shutdown protocol. The main I/O loop finishes and drops its
        // endpoint sender. Then the endpoint loop drains and flushes, and both loops stop. This test does not wait for
        // either loop.
        handle.shutdown();
        supervisor.wait_for_running_descendants(1).await;

        // The refresher is what remains, deliberately: it has no terminal condition of its own, so it is brutally
        // stopped when the supervisor drops it rather than being waited on.
        let result = supervisor.shutdown().await;
        assert!(result.is_ok(), "every child should have stopped on its own: {result:?}");
    }

    #[tokio::test]
    async fn forwarder_drain_inside_a_component_outlasts_the_default_child_timeout() {
        // The endpoint answers after six seconds: past the five-second default timeout of a closure-based task, but
        // within the component's thirty. The drain must wait for the answer, and nothing must be halted.
        const RESPONSE_DELAY: Duration = Duration::from_secs(6);

        let (server_url, counter, mut requests) =
            start_recording_http_server_with_delay(vec![StatusCode::OK], RESPONSE_DELAY).await;
        let live = LiveForwarderConfiguration {
            secrets_in_use: Live::new_fixed(false),
            ..Default::default()
        };
        let (_, forwarder) = build_test_forwarder_configured(&server_url, live, |config| {
            config.request_timeout_secs = 30;
            config.stop_wait_for_inflight = true;
            config.stop_timeout = Duration::from_secs(10);
        })
        .await;

        let supervisor = TestSupervisor::start_with_worker_timeout("test_forwarder", Duration::from_secs(30)).await;
        supervisor.spawn_worker("forwarder", move |shutdown| async move {
            let handle = forwarder.spawn();
            handle
                .send_transaction(build_test_transaction())
                .await
                .expect("send should succeed");

            // A forwarder component starts the drain when it stops, and then returns.
            shutdown.await;
            handle.shutdown();
        });
        requests.recv().await.expect("the endpoint should receive the request");

        // The request is in flight, and nothing remains to do but wait for timers. From here, time moves only when
        // every task waits, and it moves to the next timer. Thus, a five-second shutdown timeout would expire before the
        // answer arrives, without this test waiting six seconds.
        tokio::time::pause();
        let result = supervisor.shutdown().await;
        assert!(
            result.is_ok(),
            "the drain should have waited for the in-flight request: {result:?}"
        );
        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "the endpoint should have answered the request"
        );
    }

    #[tokio::test]
    async fn forwarder_shutdown_aborts_and_persists_in_flight_requests_when_not_waiting() {
        // With `stop_wait_for_inflight` disabled, shutdown must not wait for the endpoint to answer. The in-flight
        // request is aborted and its transaction requeued, so the flush that follows persists it to disk.
        let outcome = timeout(
            Duration::from_secs(10),
            shut_down_with_request_in_flight(false, Duration::from_secs(60), Duration::from_secs(60)),
        )
        .await
        .expect("shutdown should not wait for the in-flight request");

        assert!(
            outcome.result.is_ok(),
            "the forwarder's tasks should have drained on their own: {:?}",
            outcome.result
        );
        assert_eq!(outcome.answered, 0, "the endpoint should not have answered the request");
        let [persisted] = outcome.persisted.as_slice() else {
            panic!(
                "exactly the aborted transaction should have been persisted, but {} were",
                outcome.persisted.len()
            );
        };
        // The persisted request is the circuit breaker's copy, which the endpoint's request mapper has already
        // pointed at the endpoint, as for any request that is retried.
        let original = build_test_transaction();
        assert_eq!(persisted.request_uri().path(), original.request_uri().path());
        let (_, request) = persisted.clone().into_parts();
        let mut body = request.into_body();
        assert_eq!(body.copy_to_bytes(body.remaining()), "test-payload");
    }

    #[tokio::test]
    async fn forwarder_shutdown_waits_for_in_flight_requests_when_waiting() {
        // With `stop_wait_for_inflight` enabled, shutdown must wait for the endpoint to answer the in-flight request.
        // The request then completes successfully, so there is nothing left to persist.
        let outcome = shut_down_with_request_in_flight(true, Duration::from_secs(2), Duration::from_secs(10)).await;

        assert!(
            outcome.result.is_ok(),
            "the forwarder's tasks should have drained on their own: {:?}",
            outcome.result
        );
        assert_eq!(outcome.answered, 1, "the endpoint should have answered the request");
        assert!(
            outcome.persisted.is_empty(),
            "the completed transaction should not have been persisted"
        );
    }

    #[tokio::test]
    async fn forwarder_shutdown_cancels_in_flight_requests_at_the_stop_timeout_when_waiting() {
        // With `stop_wait_for_inflight` enabled, the in-flight request shares the delivery grace. The grace elapses
        // before the endpoint answers, so the request is cancelled and its transaction persisted.
        let outcome = shut_down_with_request_in_flight(true, Duration::from_secs(60), Duration::from_secs(1)).await;

        assert!(
            outcome.result.is_ok(),
            "the forwarder's tasks should have drained on their own: {:?}",
            outcome.result
        );
        assert_eq!(outcome.answered, 0, "the endpoint should not have answered the request");
        assert_eq!(
            outcome.persisted.len(),
            1,
            "the cancelled transaction should have been persisted"
        );
    }

    struct InFlightShutdownOutcome {
        result: Result<(), runtime::SupervisorError>,
        answered: usize,
        persisted: Vec<Transaction<FrozenChunkedBytesBuffer>>,
    }

    /// Shuts down a forwarder, with disk persistence enabled and a delivery grace of `stop_timeout`, while one request
    /// is in flight to an endpoint that answers `response_delay` after receiving it.
    async fn shut_down_with_request_in_flight(
        stop_wait_for_inflight: bool, response_delay: Duration, stop_timeout: Duration,
    ) -> InFlightShutdownOutcome {
        let temp_dir = tempfile::tempdir().expect("temporary directory should be created");
        let storage_path = temp_dir.path().to_path_buf();
        let (server_url, counter, mut requests) =
            start_recording_http_server_with_delay(vec![StatusCode::OK], response_delay).await;
        let live = LiveForwarderConfiguration {
            secrets_in_use: Live::new_fixed(false),
            ..Default::default()
        };
        let (_, forwarder) = build_test_forwarder_configured(&server_url, live, |config| {
            // Longer than the worker timeout, so that only the grace or a cancellation at close can end the request.
            config.request_timeout_secs = 120;
            config.stop_wait_for_inflight = stop_wait_for_inflight;
            config.stop_timeout = stop_timeout;
            config.retry.storage_path = storage_path.clone();
            config.retry.storage_max_size_bytes = 10 * 1024 * 1024;
            config.retry.storage_max_disk_ratio = 1.0;
        })
        .await;
        let [endpoint] = forwarder.endpoints.as_slice() else {
            panic!("the forwarder should have a single endpoint");
        };
        let queue_id = generate_retry_queue_id(forwarder.io.context.clone(), endpoint.endpoint());

        let supervisor = TestSupervisor::start_with_worker_timeout("test_forwarder", Duration::from_secs(30)).await;
        supervisor.spawn_worker("forwarder", move |shutdown| async move {
            let handle = forwarder.spawn();
            handle
                .send_transaction(build_test_transaction())
                .await
                .expect("send should succeed");

            shutdown.await;
            handle.shutdown();
        });
        requests.recv().await.expect("the endpoint should receive the request");

        // When waiting, the request is in flight and nothing remains to do but wait for timers. From here, time moves
        // only when every task waits, and it moves to the next timer, so the drain doesn't wait for the response delay
        // in real time. When not waiting, time must keep running: moving it past the response delay would have the
        // endpoint answer the request before it's aborted.
        if stop_wait_for_inflight {
            tokio::time::pause();
        }
        let result = supervisor.shutdown().await;

        InFlightShutdownOutcome {
            result,
            answered: counter.load(Ordering::SeqCst),
            persisted: read_persisted_transactions(&storage_path, &queue_id, 10 * 1024 * 1024).await,
        }
    }

    async fn read_persisted_transactions<T: Retryable>(
        storage_path: &std::path::Path, queue_id: &str, max_on_disk_bytes: u64,
    ) -> Vec<T> {
        let mut retry_queue = persisted_retry_queue(storage_path, queue_id, max_on_disk_bytes).await;

        let mut persisted = Vec::new();
        while let Some(txn) = retry_queue
            .pop()
            .await
            .expect("persisted transaction should be readable")
        {
            persisted.push(txn);
        }
        persisted
    }

    struct ComponentTimeoutsOutcome {
        result: Result<(), runtime::SupervisorError>,
        /// Time from the shutdown signal until the forwarder's worker stopped.
        elapsed: Duration,
        answered: usize,
        persisted: usize,
    }

    /// Runs a forwarder with the Agent's default settings and disk persistence, as a worker that
    /// [`COMPONENT_STOP_TIMEOUTS`] bounds.
    ///
    /// The forwarder first sends `first`. When `then` is not empty, it waits until the endpoint has answered `first`,
    /// and then sends `then`. It shuts down once the endpoint has received `in_flight_at_shutdown` requests.
    async fn shut_down_within_the_component_timeouts(
        statuses: Vec<StatusCode>, response_delay: Duration, stop_wait_for_inflight: bool, first: &[&'static str],
        then: &[&'static str], in_flight_at_shutdown: usize,
    ) -> ComponentTimeoutsOutcome {
        let temp_dir = tempfile::tempdir().expect("temporary directory should be created");
        let storage_path = temp_dir.path().to_path_buf();
        let (server_url, answered, mut requests) =
            start_recording_http_server_with_delay(statuses, response_delay).await;
        let live = LiveForwarderConfiguration {
            secrets_in_use: Live::new_fixed(false),
            ..Default::default()
        };
        let (_, forwarder) = build_test_forwarder_configured(&server_url, live, |config| {
            let defaults = forwarder_configuration();
            config.request_timeout_secs = defaults.request_timeout_secs;
            config.endpoint_concurrency = defaults.endpoint_concurrency;
            config.endpoint_buffer_size = defaults.endpoint_buffer_size;
            config.retry = RetryConfiguration {
                storage_path: storage_path.clone(),
                storage_max_size_bytes: PERSIST_MAX_BYTES,
                storage_max_disk_ratio: 1.0,
                ..defaults.retry
            };
            config.stop_wait_for_inflight = stop_wait_for_inflight;
            config.stop_timeout = defaults.stop_timeout;
        })
        .await;
        let [endpoint] = forwarder.endpoints.as_slice() else {
            panic!("the forwarder should have a single endpoint");
        };
        let queue_id = generate_retry_queue_id(forwarder.io.context.clone(), endpoint.endpoint());

        let (txn_tx, mut txn_rx) = mpsc::channel::<Transaction<FrozenChunkedBytesBuffer>>(16);
        let supervisor = TestSupervisor::start_with_worker_timeout("test_forwarder", COMPONENT_STOP_TIMEOUTS).await;
        supervisor.spawn_worker("forwarder", move |shutdown| async move {
            let handle = forwarder.spawn();
            tokio::pin!(shutdown);
            loop {
                select! {
                    Some(txn) = txn_rx.recv() => handle.send_transaction(txn).await.expect("send should succeed"),
                    _ = &mut shutdown => break,
                }
            }
            handle.shutdown();
        });

        let mut received = 0;
        for uri in first {
            txn_tx
                .send(build_test_transaction_for(uri))
                .await
                .expect("worker should run");
        }
        if !then.is_empty() {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while answered.load(Ordering::SeqCst) < first.len() {
                assert!(std::time::Instant::now() < deadline, "the endpoint should answer");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Let the answer reach the endpoint loop, which opens the circuit breaker.
            tokio::time::sleep(Duration::from_millis(200)).await;
            for uri in then {
                txn_tx
                    .send(build_test_transaction_for(uri))
                    .await
                    .expect("worker should run");
            }
            // Let the transactions reach the endpoint loop before shutdown starts.
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        while received < in_flight_at_shutdown {
            timeout(Duration::from_secs(5), requests.recv())
                .await
                .expect("request should reach the endpoint")
                .expect("server should be running");
            received += 1;
        }

        let started = std::time::Instant::now();
        let result = supervisor.shutdown().await;
        let elapsed = started.elapsed();
        ComponentTimeoutsOutcome {
            result,
            elapsed,
            answered: answered.load(Ordering::SeqCst),
            persisted: read_persisted_transactions::<Transaction<FrozenChunkedBytesBuffer>>(
                &storage_path,
                &queue_id,
                PERSIST_MAX_BYTES,
            )
            .await
            .len(),
        }
    }

    #[tokio::test]
    async fn shutdown_against_an_unresponsive_endpoint_persists_within_the_component_timeouts() {
        // Requests in flight share the grace, which elapses before the endpoint answers. The forwarder then cancels
        // them and persists their transactions, before the topology timeout halts it.
        let finals = [FINAL_SERIES_URI, FINAL_SKETCHES_URI, FINAL_EVENTS_URI];
        let outcome = shut_down_within_the_component_timeouts(
            vec![StatusCode::OK],
            Duration::from_secs(60),
            true,
            &finals,
            &[],
            3,
        )
        .await;

        assert!(
            outcome.result.is_ok(),
            "the forwarder should not be halted: {:?}",
            outcome.result
        );
        let grace = forwarder_configuration().stop_timeout;
        assert!(outcome.elapsed >= grace, "{:?}", outcome.elapsed);
        assert!(outcome.elapsed < COMPONENT_STOP_TIMEOUTS, "{:?}", outcome.elapsed);
        assert_eq!(outcome.answered, 0);
        assert_eq!(outcome.persisted, 3);
    }

    #[tokio::test]
    async fn shutdown_against_a_failing_endpoint_persists_without_waiting_for_backoff() {
        // The first request fails and opens the circuit breaker with the Agent's default backoff of at least two
        // seconds. The final flush is queued behind it.
        for stop_wait_for_inflight in [false, true] {
            let outcome = shut_down_within_the_component_timeouts(
                vec![StatusCode::SERVICE_UNAVAILABLE],
                Duration::ZERO,
                stop_wait_for_inflight,
                &[SERIES_URI],
                &[FINAL_SERIES_URI, FINAL_SKETCHES_URI, FINAL_EVENTS_URI],
                1,
            )
            .await;

            let context = format!("stop_wait_for_inflight = {stop_wait_for_inflight}");
            assert!(outcome.result.is_ok(), "{context}: {:?}", outcome.result);
            assert!(
                outcome.elapsed < Duration::from_secs(1),
                "{context}: {:?}",
                outcome.elapsed
            );
            assert_eq!(outcome.answered, 1, "{context}");
            assert_eq!(outcome.persisted, 4, "{context}");
        }
    }

    #[tokio::test]
    async fn shutdown_against_a_healthy_endpoint_delivers_requests_in_flight() {
        // Three requests are in flight at shutdown. When waiting, they are answered within the grace. When not
        // waiting, they are cancelled at once and persisted.
        let finals = [FINAL_SERIES_URI, FINAL_SKETCHES_URI, FINAL_EVENTS_URI];
        for stop_wait_for_inflight in [false, true] {
            let outcome = shut_down_within_the_component_timeouts(
                vec![StatusCode::OK],
                Duration::from_millis(300),
                stop_wait_for_inflight,
                &finals,
                &[],
                3,
            )
            .await;

            let context = format!("stop_wait_for_inflight = {stop_wait_for_inflight}");
            assert!(outcome.result.is_ok(), "{context}: {:?}", outcome.result);
            assert!(
                outcome.elapsed < Duration::from_secs(1),
                "{context}: {:?}",
                outcome.elapsed
            );
            let delivered = if stop_wait_for_inflight { 3 } else { 0 };
            assert_eq!(outcome.answered, delivered, "{context}");
            assert_eq!(outcome.persisted, 3 - delivered, "{context}");
        }
    }

    const PERSIST_MAX_BYTES: u64 = 10 * 1024 * 1024;
    const SERIES_URI: &str = "http://placeholder/api/v2/series";
    const FINAL_SERIES_URI: &str = "http://placeholder/final-flush/series";
    const FINAL_SKETCHES_URI: &str = "http://placeholder/final-flush/sketches";
    const FINAL_EVENTS_URI: &str = "http://placeholder/final-flush/events";

    /// Runs one endpoint I/O loop directly, so that a test controls when its input closes.
    struct EndpointLoopHarness {
        tx: Option<mpsc::Sender<Transaction<FrozenChunkedBytesBuffer>>>,
        run: std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>,
        answered: Arc<AtomicUsize>,
        requests: mpsc::Receiver<String>,
        storage: Option<(tempfile::TempDir, String)>,
        closed_at: Option<std::time::Instant>,
    }

    struct EndpointLoopOutcome {
        /// Time from when the input closed until the loop stopped.
        elapsed: Duration,
        /// Requests that the endpoint answered.
        answered: usize,
        /// Paths of the requests that reached the endpoint and that the test has not read yet.
        later_requests: Vec<String>,
        /// Number of transactions persisted to disk.
        persisted: usize,
    }

    impl EndpointLoopHarness {
        /// Starts an endpoint loop with a single send slot, against a server that answers with `statuses` after
        /// `delay`. The first answer also waits for `first_response_gate`. With `persist`, the retry queue persists to a
        /// temporary directory.
        async fn start(
            statuses: Vec<StatusCode>, delay: Duration, first_response_gate: Option<oneshot::Receiver<()>>,
            persist: bool, configure: impl FnOnce(&mut ForwarderConfiguration),
        ) -> Self {
            let server = start_recording_http_server_with_gate(statuses, delay, first_response_gate).await;
            Self::start_with_server(server, persist, configure).await
        }

        /// Starts an endpoint loop like [`start`][Self::start], against a server that the test started.
        async fn start_with_server(
            server: (String, Arc<AtomicUsize>, mpsc::Receiver<String>), persist: bool,
            configure: impl FnOnce(&mut ForwarderConfiguration),
        ) -> Self {
            let (server_url, answered, requests) = server;
            let temp_dir = tempfile::tempdir().expect("temporary directory should be created");
            let storage_path = temp_dir.path().to_path_buf();
            let live = LiveForwarderConfiguration {
                secrets_in_use: Live::new_fixed(false),
                ..Default::default()
            };
            let (_, mut forwarder) = build_test_forwarder_configured(&server_url, live, |config| {
                config.request_timeout_secs = 120;
                if persist {
                    config.retry.storage_path = storage_path;
                    config.retry.storage_max_size_bytes = PERSIST_MAX_BYTES;
                    config.retry.storage_max_disk_ratio = 1.0;
                }
                configure(config);
            })
            .await;
            assert_eq!(forwarder.config.effective_endpoint_concurrency(), 1);

            let (route, endpoint, _) = forwarder.endpoints.pop().expect("endpoint should exist").into_parts();
            let queue_id = generate_retry_queue_id(forwarder.io.context.clone(), &endpoint);
            let shared_telemetry = SharedTransactionQueueTelemetry::from_builder(&forwarder.metrics_builder);
            let telemetry = EndpointTelemetry::from_builder(
                &forwarder.metrics_builder,
                endpoint.endpoint().as_str(),
                &endpoint.endpoint().origin().ascii_serialization(),
                &shared_telemetry,
            );
            let (tx, rx) = mpsc::channel(ENDPOINT_CHANNEL_CAPACITY);
            let run = EndpointWorker {
                input: rx,
                io: forwarder.io,
                secrets: SecretsGate::new_fixed(false),
                config: forwarder.config,
                telemetry,
                route,
                endpoint,
            }
            .run();

            Self {
                tx: Some(tx),
                run: Box::pin(run),
                answered,
                requests,
                storage: persist.then_some((temp_dir, queue_id)),
                closed_at: None,
            }
        }

        async fn send(&self, uri: &'static str) {
            self.tx
                .as_ref()
                .expect("input should be open")
                .send(build_test_transaction_for(uri))
                .await
                .expect("transaction should enqueue");
        }

        /// Drives the loop until the endpoint receives the next request.
        async fn next_request(&mut self) {
            let Self { run, requests, .. } = self;
            let next = async {
                select! {
                    _ = run => panic!("endpoint loop should run while input is open"),
                    request = requests.recv() => request.expect("server should be running"),
                }
            };
            timeout(Duration::from_secs(5), next)
                .await
                .expect("request should reach the endpoint");
        }

        /// Drives the loop until the endpoint has answered `count` requests, and then for `settle` more.
        async fn drive_until_answered(&mut self, count: usize, settle: Duration) {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while self.answered.load(Ordering::SeqCst) < count {
                assert!(
                    std::time::Instant::now() < deadline,
                    "endpoint should answer {count} requests"
                );
                self.drive_for(Duration::from_millis(10)).await;
            }
            self.drive_for(settle).await;
        }

        /// Drives the loop for `duration`.
        async fn drive_for(&mut self, duration: Duration) {
            select! {
                _ = &mut self.run => panic!("endpoint loop should run while input is open"),
                _ = tokio::time::sleep(duration) => {}
            }
        }

        /// Closes the input and polls the loop once without yielding, so that the loop takes in its queued input and
        /// the close before a request in flight can finish. This relies on the current-thread test runtime.
        async fn close_without_yielding(&mut self) {
            self.close();
            assert!(
                tokio::task::unconstrained(&mut self.run).now_or_never().is_none(),
                "a request should still be in flight"
            );
        }

        fn close(&mut self) {
            if self.tx.take().is_some() {
                self.closed_at = Some(std::time::Instant::now());
            }
        }

        /// Closes the input if it is still open, and waits for the loop to stop.
        async fn finish(mut self) -> EndpointLoopOutcome {
            self.close();
            timeout(Duration::from_secs(10), &mut self.run)
                .await
                .expect("endpoint loop should stop");
            let elapsed = self.closed_at.expect("input should be closed").elapsed();

            let mut later_requests = Vec::new();
            while let Ok(request) = self.requests.try_recv() {
                let path = request
                    .split_whitespace()
                    .nth(1)
                    .expect("request line should have a path");
                later_requests.push(path.to_string());
            }
            let persisted = match &self.storage {
                Some((dir, queue_id)) => read_persisted_transactions::<Transaction<FrozenChunkedBytesBuffer>>(
                    dir.path(),
                    queue_id,
                    PERSIST_MAX_BYTES,
                )
                .await
                .len(),
                None => 0,
            };
            EndpointLoopOutcome {
                elapsed,
                answered: self.answered.load(Ordering::SeqCst),
                later_requests,
                persisted,
            }
        }
    }

    #[tokio::test]
    async fn shutdown_sends_fresh_transactions_queued_behind_a_busy_slot() {
        for stop_wait_for_inflight in [false, true] {
            let (release_first, first_response_gate) = oneshot::channel();
            let mut harness = EndpointLoopHarness::start(
                vec![StatusCode::OK],
                Duration::ZERO,
                Some(first_response_gate),
                false,
                |config| {
                    config.stop_wait_for_inflight = stop_wait_for_inflight;
                    config.stop_timeout = Duration::from_secs(10);
                },
            )
            .await;
            harness.send(SERIES_URI).await;
            harness.next_request().await;

            // The only send slot is busy, so the final flush waits in the queue until input closes.
            harness.send(FINAL_SERIES_URI).await;
            harness.send(FINAL_SKETCHES_URI).await;
            harness.close_without_yielding().await;
            if stop_wait_for_inflight {
                release_first.send(()).expect("first response should be held");
            }

            let outcome = harness.finish().await;
            assert_eq!(
                outcome.later_requests,
                ["/final-flush/series", "/final-flush/sketches"],
                "stop_wait_for_inflight = {stop_wait_for_inflight}"
            );
            // When not waiting, the request in flight at close is cancelled and never answered.
            assert_eq!(outcome.answered, 2 + usize::from(stop_wait_for_inflight));
        }
    }

    #[tokio::test]
    async fn shutdown_sends_input_buffered_beyond_the_high_priority_queue() {
        let harness = EndpointLoopHarness::start(vec![StatusCode::OK], Duration::ZERO, None, false, |config| {
            config.endpoint_buffer_size = 1;
            config.stop_timeout = Duration::from_secs(10);
        })
        .await;
        // The loop has not run yet, so both transactions wait in the input channel when it closes.
        harness.send(FINAL_SERIES_URI).await;
        harness.send(FINAL_SKETCHES_URI).await;

        let outcome = harness.finish().await;
        assert_eq!(outcome.later_requests, ["/final-flush/series", "/final-flush/sketches"]);
        assert_eq!(outcome.answered, 2);
    }

    #[tokio::test]
    async fn shutdown_does_not_wait_for_backoff() {
        for stop_wait_for_inflight in [false, true] {
            let mut harness = EndpointLoopHarness::start(
                vec![StatusCode::SERVICE_UNAVAILABLE],
                Duration::ZERO,
                None,
                true,
                |config| {
                    config.retry.backoff_base = 30.0;
                    config.retry.backoff_max = 60.0;
                    config.stop_wait_for_inflight = stop_wait_for_inflight;
                    config.stop_timeout = Duration::from_secs(10);
                },
            )
            .await;
            harness.send(SERIES_URI).await;
            harness.next_request().await;
            // Let the failure come back and open the circuit breaker, then queue the final flush behind its backoff.
            harness.drive_until_answered(1, Duration::from_millis(200)).await;
            for uri in [FINAL_SERIES_URI, FINAL_SKETCHES_URI, FINAL_EVENTS_URI] {
                harness.send(uri).await;
            }
            harness.drive_for(Duration::from_millis(50)).await;

            let outcome = harness.finish().await;
            let context = format!("stop_wait_for_inflight = {stop_wait_for_inflight}");
            assert!(
                outcome.elapsed < Duration::from_secs(1),
                "{context}: {:?}",
                outcome.elapsed
            );
            assert_eq!(outcome.answered, 1, "{context}");
            assert!(
                outcome.later_requests.is_empty(),
                "{context}: {:?}",
                outcome.later_requests
            );
            assert_eq!(outcome.persisted, 4, "{context}");
        }
    }

    #[tokio::test]
    async fn drain_send_that_opens_the_breaker_requeues_the_rest() {
        // The first request is never answered, and is cancelled at close. The first fresh transaction then fails and
        // opens the circuit breaker, so the others are requeued without being sent.
        let (_hold_first, first_response_gate) = oneshot::channel::<()>();
        let mut harness = EndpointLoopHarness::start(
            vec![StatusCode::SERVICE_UNAVAILABLE],
            Duration::ZERO,
            Some(first_response_gate),
            true,
            |config| {
                config.retry.backoff_base = 30.0;
                config.retry.backoff_max = 60.0;
                config.stop_timeout = Duration::from_secs(10);
            },
        )
        .await;
        harness.send(SERIES_URI).await;
        harness.next_request().await;
        for uri in [FINAL_SERIES_URI, FINAL_SKETCHES_URI, FINAL_EVENTS_URI] {
            harness.send(uri).await;
        }
        harness.close_without_yielding().await;

        let outcome = harness.finish().await;
        assert!(outcome.elapsed < Duration::from_secs(1), "{:?}", outcome.elapsed);
        assert_eq!(outcome.answered, 1);
        assert_eq!(outcome.later_requests, ["/final-flush/series"]);
        assert_eq!(outcome.persisted, 4);
    }

    #[tokio::test]
    async fn grace_expiry_cancels_and_persists_drain_requests() {
        const STOP_TIMEOUT: Duration = Duration::from_secs(1);

        let mut harness =
            EndpointLoopHarness::start(vec![StatusCode::OK], Duration::from_secs(60), None, true, |config| {
                config.stop_timeout = STOP_TIMEOUT;
            })
            .await;
        harness.send(SERIES_URI).await;
        harness.next_request().await;
        harness.send(FINAL_SERIES_URI).await;
        harness.close_without_yielding().await;

        let outcome = harness.finish().await;
        assert!(outcome.elapsed >= STOP_TIMEOUT, "{:?}", outcome.elapsed);
        assert!(outcome.elapsed < Duration::from_secs(5), "{:?}", outcome.elapsed);
        assert_eq!(outcome.answered, 0);
        assert_eq!(outcome.later_requests, ["/final-flush/series"]);
        assert_eq!(outcome.persisted, 2);
    }

    #[tokio::test]
    async fn zero_grace_cancels_in_flight_requests_even_when_waiting() {
        let mut harness =
            EndpointLoopHarness::start(vec![StatusCode::OK], Duration::from_secs(60), None, true, |config| {
                config.stop_wait_for_inflight = true;
                config.stop_timeout = Duration::ZERO;
            })
            .await;
        harness.send(SERIES_URI).await;
        harness.next_request().await;
        harness.send(FINAL_SERIES_URI).await;
        harness.close_without_yielding().await;

        let outcome = harness.finish().await;
        assert!(outcome.elapsed < Duration::from_secs(1), "{:?}", outcome.elapsed);
        assert_eq!(outcome.answered, 0);
        assert!(outcome.later_requests.is_empty(), "{:?}", outcome.later_requests);
        assert_eq!(outcome.persisted, 2);
    }

    #[tokio::test]
    async fn shutdown_does_not_wait_for_an_unused_grace() {
        let configure = |config: &mut ForwarderConfiguration| {
            config.stop_wait_for_inflight = true;
            config.stop_timeout = Duration::from_secs(60);
        };

        // Nothing to send.
        let harness = EndpointLoopHarness::start(vec![StatusCode::OK], Duration::ZERO, None, false, configure).await;
        let outcome = harness.finish().await;
        assert!(outcome.elapsed < Duration::from_secs(1), "{:?}", outcome.elapsed);

        // Only transactions queued at close.
        let harness = EndpointLoopHarness::start(vec![StatusCode::OK], Duration::ZERO, None, false, configure).await;
        harness.send(FINAL_SERIES_URI).await;
        harness.send(FINAL_SKETCHES_URI).await;
        let outcome = harness.finish().await;
        assert!(outcome.elapsed < Duration::from_secs(1), "{:?}", outcome.elapsed);
        assert_eq!(outcome.answered, 2);

        // A request in flight at close, which finishes during the grace.
        let (release_first, first_response_gate) = oneshot::channel();
        let mut harness = EndpointLoopHarness::start(
            vec![StatusCode::OK],
            Duration::ZERO,
            Some(first_response_gate),
            false,
            configure,
        )
        .await;
        harness.send(SERIES_URI).await;
        harness.next_request().await;
        harness.close_without_yielding().await;
        release_first.send(()).expect("first response should be held");
        let outcome = harness.finish().await;
        assert!(outcome.elapsed < Duration::from_secs(1), "{:?}", outcome.elapsed);
        assert_eq!(outcome.answered, 1);
    }

    #[tokio::test]
    async fn transactions_queued_with_the_close_get_the_grace() {
        // Input closes before the loop first runs, so the loop could send the transaction before it takes in the
        // close. A sent request would then be cancelled at close. `select!` picks between them at random, so repeat.
        for attempt in 0..16 {
            let mut harness = EndpointLoopHarness::start(vec![StatusCode::OK], Duration::ZERO, None, true, |config| {
                config.stop_wait_for_inflight = false;
                config.stop_timeout = Duration::from_secs(5);
            })
            .await;
            harness.send(FINAL_SERIES_URI).await;
            harness.close();
            let outcome = harness.finish().await;
            assert_eq!(outcome.answered, 1, "attempt {attempt}");
            assert_eq!(outcome.persisted, 0, "attempt {attempt}");
        }
    }

    /// A service that is always ready, and whose requests never finish. It counts the requests it gets.
    struct CountingService(Arc<AtomicUsize>);

    impl Service<Request<TransactionBody<FrozenChunkedBytesBuffer>>> for CountingService {
        type Response = Response<Incoming>;
        type Error = EndpointError<FrozenChunkedBytesBuffer>;
        type Future = futures::future::Pending<Result<Response<Incoming>, Self::Error>>;

        fn poll_ready(&mut self, _: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: Request<TransactionBody<FrozenChunkedBytesBuffer>>) -> Self::Future {
            self.0.fetch_add(1, Ordering::SeqCst);
            futures::future::pending()
        }
    }

    /// Builds a draining endpoint loop with `queued` unsent transactions, against a [`CountingService`].
    async fn draining_loop_with_counting_service(
        queued: usize, stop_timeout: Duration,
    ) -> (
        EndpointIoLoop<FrozenChunkedBytesBuffer, CountingService, Draining>,
        Arc<AtomicUsize>,
    ) {
        let (server_url, _, _) =
            start_recording_http_server_with_gate(vec![StatusCode::OK], Duration::ZERO, None).await;
        let live = LiveForwarderConfiguration {
            secrets_in_use: Live::new_fixed(false),
            ..Default::default()
        };
        let (_, mut forwarder) = build_test_forwarder_configured(&server_url, live, |config| {
            config.stop_timeout = stop_timeout;
        })
        .await;
        let (route, endpoint, _) = forwarder.endpoints.pop().expect("endpoint should exist").into_parts();
        let shared_telemetry = SharedTransactionQueueTelemetry::from_builder(&forwarder.metrics_builder);
        let telemetry = EndpointTelemetry::from_builder(
            &forwarder.metrics_builder,
            endpoint.endpoint().as_str(),
            &endpoint.endpoint().origin().ascii_serialization(),
            &shared_telemetry,
        );
        let (_tx, rx) = mpsc::channel(ENDPOINT_CHANNEL_CAPACITY);
        let running = EndpointWorker {
            input: rx,
            io: forwarder.io,
            secrets: SecretsGate::new_fixed(false),
            config: forwarder.config,
            telemetry,
            route,
            endpoint,
        }
        .start()
        .await;

        let calls = Arc::new(AtomicUsize::new(0));
        let EndpointIoLoop {
            core:
                EndpointCore {
                    in_flight,
                    queue,
                    request_timeout,
                    error_body_reads,
                    ..
                },
            phase,
        } = running;
        let mut running = EndpointIoLoop {
            core: EndpointCore {
                in_flight,
                service: CountingService(Arc::clone(&calls)),
                queue,
                request_timeout,
                error_body_reads,
            },
            phase,
        };
        for _ in 0..queued {
            let _ = running
                .core
                .queue
                .pending
                .push_high_priority(build_test_transaction_for(FINAL_SERIES_URI))
                .await
                .expect("transaction should enqueue");
        }
        match running.close() {
            Closed::Draining(draining) => (draining, calls),
            Closed::Settling(_) => panic!("a nonzero grace should drain"),
        }
    }

    #[tokio::test]
    async fn drain_sends_nothing_once_the_grace_has_elapsed_when_both_are_ready() {
        // The grace elapses before the drain first runs, so both the timer and a send are ready at the first poll.
        let mut sent_late = 0;
        for _ in 0..32 {
            let (draining, calls) = draining_loop_with_counting_service(8, Duration::from_millis(10)).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = draining.drain().await;
            sent_late += calls.load(Ordering::SeqCst);
        }
        assert_eq!(sent_late, 0, "requests sent after the grace elapsed");
    }

    #[tokio::test]
    async fn drain_sends_nothing_once_the_grace_has_elapsed_before_the_timer_fires() {
        // The timer is registered, then the grace elapses while the runtime cannot turn its timer driver, as when the
        // loop awaits a retry-queue write.
        let (mut draining, calls) = draining_loop_with_counting_service(8, Duration::from_millis(10)).await;
        assert!(draining.phase.timer.as_mut().now_or_never().is_none());
        std::thread::sleep(Duration::from_millis(50));
        let mut drain = std::pin::pin!(draining.drain());
        let _ = tokio::task::unconstrained(&mut drain).now_or_never();
        assert_eq!(calls.load(Ordering::SeqCst), 0, "requests sent after the grace elapsed");
    }

    fn count_persisted_files(dir: &std::path::Path) -> usize {
        let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
        entries
            .flatten()
            .map(|entry| {
                let path = entry.path();
                if path.is_dir() {
                    count_persisted_files(&path)
                } else {
                    usize::from(path.extension().is_some_and(|ext| ext == "json"))
                }
            })
            .sum()
    }

    #[tokio::test]
    async fn a_retry_read_from_disk_when_input_closes_is_not_sent() {
        // The loop reads a persisted retry from disk, and input closes during the read. The retry must not be sent: it
        // stays in the retry queue and is persisted again. Close after a growing number of polls to hit the read.
        for polls in 1..32 {
            let mut harness = EndpointLoopHarness::start(vec![StatusCode::OK], Duration::ZERO, None, true, |config| {
                config.stop_wait_for_inflight = true;
                config.stop_timeout = Duration::from_secs(5);
            })
            .await;
            let (dir, queue_id) = harness.storage.as_ref().expect("storage should be set");
            let dir = dir.path().to_path_buf();
            let mut seed = persisted_retry_queue(&dir, queue_id, PERSIST_MAX_BYTES).await;
            let _ = seed
                .push(build_test_transaction_for(SERIES_URI))
                .await
                .expect("push should succeed");
            let _ = seed.flush().await.expect("flush should persist");
            assert_eq!(count_persisted_files(&dir), 1);

            for _ in 0..polls {
                assert!(
                    (&mut harness.run).now_or_never().is_none(),
                    "loop should run while input is open"
                );
                // Let blocking file I/O finish without polling the loop.
                std::thread::sleep(Duration::from_millis(2));
            }

            // The read removes the file just before it returns, so a file that still exists has not been sent.
            let unsent = count_persisted_files(&dir) == 1;
            harness.close();
            let outcome = harness.finish().await;
            if !unsent {
                continue;
            }
            assert_eq!(outcome.answered, 0, "polls = {polls}");
            assert_eq!(outcome.persisted, 1, "polls = {polls}");
        }
    }

    #[tokio::test]
    async fn a_stalled_error_body_does_not_hold_back_the_flush() {
        // The first request gets HTTP 400 and a body that never arrives. The second request is never answered, so the
        // grace expires and cancels it.
        let grace = Duration::from_secs(1);
        let server = start_stalled_error_body_server().await;
        let harness = EndpointLoopHarness::start_with_server(server, true, |config| {
            config.stop_wait_for_inflight = true;
            config.stop_timeout = grace;
        })
        .await;
        harness.send(FINAL_SERIES_URI).await;
        harness.send(FINAL_SKETCHES_URI).await;
        let outcome = harness.finish().await;

        assert!(
            outcome.elapsed >= grace && outcome.elapsed < grace * 3,
            "{:?}",
            outcome.elapsed
        );
        assert_eq!(outcome.answered, 1);
        assert_eq!(outcome.later_requests, ["/final-flush/series", "/final-flush/sketches"]);
        assert_eq!(outcome.persisted, 1);
    }

    /// Starts a server that answers every request with HTTP 400 and a body that never arrives. The first counter counts
    /// the answers, and the second counts the answered connections that the client has not closed.
    async fn start_always_stalled_error_body_server(
    ) -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let answered = Arc::new(AtomicUsize::new(0));
        let open = Arc::new(AtomicUsize::new(0));
        let (request_tx, request_rx) = mpsc::channel(16);
        let (answered_for_task, open_for_task) = (Arc::clone(&answered), Arc::clone(&open));
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let answered = Arc::clone(&answered_for_task);
                let open = Arc::clone(&open_for_task);
                let request_tx = request_tx.clone();
                tokio::spawn(async move {
                    let Some(request) = read_test_request(&mut stream).await else {
                        return;
                    };
                    let _ = request_tx.try_send(request);
                    let head = "HTTP/1.1 400 Bad Request\r\nContent-Length: 16\r\n\r\n";
                    let _ = stream.write_all(head.as_bytes()).await;
                    open.fetch_add(1, Ordering::SeqCst);
                    answered.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 64];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                    }
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });

        (format!("http://127.0.0.1:{port}/"), answered, open, request_rx)
    }

    #[tokio::test]
    async fn stalled_error_body_reads_are_bounded() {
        let (url, answered, open, requests) = start_always_stalled_error_body_server().await;
        let mut harness = EndpointLoopHarness::start_with_server((url, answered, requests), false, |config| {
            config.request_timeout_secs = 2;
        })
        .await;
        for _ in 0..4 {
            harness.send(FINAL_SERIES_URI).await;
        }

        // Each answer releases its concurrency permit before its body is read. The concurrency limit is 1, so one body
        // is read, and the client drops the other bodies and their connections.
        harness.drive_until_answered(4, Duration::ZERO).await;
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while open.load(Ordering::SeqCst) > 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "only one error body should be read at a time"
            );
            harness.drive_for(Duration::from_millis(10)).await;
        }

        harness.drive_for(Duration::from_millis(2500)).await;
        assert_eq!(
            open.load(Ordering::SeqCst),
            0,
            "stalled error-body reads should stop after the request timeout"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn forwarder_counts_successful_body_bytes_once_after_retries() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let (server_url, counter) = start_recording_http_server(vec![
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::OK,
        ])
        .await;
        let (_, forwarder) = build_test_forwarder(&server_url, Live::new_fixed(false)).await;

        let supervisor = TestSupervisor::start("test_forwarder").await;
        let handle = spawn_test_forwarder(&supervisor, forwarder).await;
        handle
            .send_transaction(build_test_transaction())
            .await
            .expect("send should succeed");

        let observed = wait_for_count_at_least(&counter, 3, Duration::from_secs(3)).await;

        // The per-transaction telemetry asserted below is recorded by the endpoint I/O loop, so the drain has to finish
        // before any of it can be read back.
        drain_test_forwarder(supervisor, handle).await;
        assert!(
            observed >= 3,
            "forwarder should dispatch two retries (saw {observed} requests)"
        );

        let retry_metric_key = |name| {
            metrics::Key::from_parts(
                name,
                vec![
                    metrics::Label::new("component_id", "test_forwarder"),
                    metrics::Label::new("component_type", "forwarder"),
                    metrics::Label::new("domain", server_url.trim_end_matches('/').to_string()),
                    metrics::Label::new("endpoint", "series_v2"),
                ],
            )
        };
        assert_eq!(
            recorder.counter(retry_metric_key("network_http_requests_retries_total")),
            Some(2)
        );
        assert_eq!(
            recorder.counter(retry_metric_key("network_http_requests_requeued_total")),
            Some(0)
        );

        let component_metric_key = |name: &str| {
            metrics::Key::from_parts(
                name.to_string(),
                vec![
                    metrics::Label::new("component_id", "test_forwarder"),
                    metrics::Label::new("component_type", "forwarder"),
                ],
            )
        };
        assert_eq!(
            recorder.counter(component_metric_key("component_events_sent_total")),
            Some(1)
        );
        // Regression: socket-write accounting counted every retry. Successful bytes must count the request body once.
        assert_eq!(
            recorder.counter(component_metric_key("component_bytes_sent_total")),
            Some(12)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn forwarder_prepends_endpoint_base_path_once_across_retries() {
        // Regression: the endpoint mapper sat above the retry circuit breaker, so a retried request went through it again
        // and gained the base path a second time.
        let (server_url, counter, mut requests) = start_recording_http_server_with_requests(vec![
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::OK,
        ])
        .await;
        let endpoint_url = format!("{}/prefix", server_url.trim_end_matches('/'));
        let (_, forwarder) = build_test_forwarder(&endpoint_url, Live::new_fixed(false)).await;

        let supervisor = TestSupervisor::start("test_forwarder").await;
        let handle = spawn_test_forwarder(&supervisor, forwarder).await;
        handle
            .send_transaction(build_test_transaction())
            .await
            .expect("send should succeed");

        let observed = wait_for_count_at_least(&counter, 3, Duration::from_secs(3)).await;
        drain_test_forwarder(supervisor, handle).await;
        assert!(
            observed >= 3,
            "forwarder should dispatch two retries (saw {observed} requests)"
        );

        let mut request_lines = Vec::new();
        while let Ok(request) = requests.try_recv() {
            request_lines.push(request.lines().next().unwrap_or_default().to_string());
        }
        assert_eq!(request_lines.len(), observed);
        for request_line in request_lines {
            assert_eq!(request_line, "POST /prefix/api/v2/series HTTP/1.1");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn forwarder_reports_in_flight_requests() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let (server_url, _, mut requests) =
            start_recording_http_server_with_delay(vec![StatusCode::OK], Duration::from_millis(200)).await;
        let live = LiveForwarderConfiguration {
            secrets_in_use: Live::new_fixed(false),
            ..Default::default()
        };
        let (_, forwarder) = build_test_forwarder_configured(&server_url, live, |config| {
            config.request_timeout_secs = 10;
            config.stop_wait_for_inflight = true;
        })
        .await;
        let in_flight_key = || {
            metrics::Key::from_parts(
                "network_http_in_flight_requests",
                vec![
                    metrics::Label::new("component_id", "test_forwarder"),
                    metrics::Label::new("component_type", "forwarder"),
                    metrics::Label::new("domain", server_url.trim_end_matches('/').to_string()),
                ],
            )
        };

        let supervisor = TestSupervisor::start("test_forwarder").await;
        let handle = spawn_test_forwarder(&supervisor, forwarder).await;
        handle
            .send_transaction(build_test_transaction())
            .await
            .expect("send should succeed");

        // The endpoint holds its answer back, so the request is still in flight once the endpoint has received it.
        requests.recv().await.expect("the endpoint should receive the request");
        assert_eq!(recorder.gauge(in_flight_key()), Some(1.0));

        drain_test_forwarder(supervisor, handle).await;
        assert_eq!(recorder.gauge(in_flight_key()), Some(0.0));
    }

    #[tokio::test]
    async fn forwarder_refreshes_logs_current_timestamp_on_each_retry() {
        let (server_url, _counter, mut requests) = start_recording_http_server_with_requests(vec![
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::OK,
        ])
        .await;
        let (_, forwarder) = build_test_forwarder(&server_url, Live::new_fixed(false)).await;
        // Each read of the clock moves it forward by a millisecond.
        let now_ms = Arc::new(AtomicU64::new(1_700_000_000_000));
        let forwarder = forwarder.with_clock(Arc::new(move || now_ms.fetch_add(1, Ordering::SeqCst)));

        let supervisor = TestSupervisor::start("test_forwarder").await;
        let handle = spawn_test_forwarder(&supervisor, forwarder).await;
        // A custom `dd_url` has no logs intake host, so logs requests also go to the test server.
        handle
            .send_transaction(build_test_transaction_for("http://placeholder/api/v2/logs"))
            .await
            .expect("send should succeed");

        let mut timestamps = Vec::new();
        for _ in 0..3 {
            let request = timeout(Duration::from_secs(3), requests.recv())
                .await
                .expect("the server should record the request")
                .expect("the server should be running");
            let timestamp = recorded_header(&request, "dd-current-timestamp")
                .expect("logs requests should carry dd-current-timestamp")
                .to_string();
            timestamps.push(timestamp);
        }
        drain_test_forwarder(supervisor, handle).await;

        // One read per attempt: a value taken once and reused, or read more than once per send, breaks the sequence.
        assert_eq!(timestamps, ["1700000000000", "1700000000001", "1700000000002"]);
    }

    #[tokio::test]
    async fn forwarder_sets_logs_current_timestamp_with_an_endpoint_base_path() {
        let (server_url, _counter, mut requests) =
            start_recording_http_server_with_requests(vec![StatusCode::OK]).await;
        let endpoint_url = format!("{}/prefix", server_url.trim_end_matches('/'));
        let (_, forwarder) = build_test_forwarder(&endpoint_url, Live::new_fixed(false)).await;
        let forwarder = forwarder.with_clock(Arc::new(|| 1_700_000_000_000));

        let supervisor = TestSupervisor::start("test_forwarder").await;
        let handle = spawn_test_forwarder(&supervisor, forwarder).await;
        handle
            .send_transaction(build_test_transaction_for("http://placeholder/api/v2/logs"))
            .await
            .expect("send should succeed");

        let request = timeout(Duration::from_secs(3), requests.recv())
            .await
            .expect("the server should record the request")
            .expect("the server should be running");
        drain_test_forwarder(supervisor, handle).await;

        assert_eq!(request.lines().next(), Some("POST /prefix/api/v2/logs HTTP/1.1"));
        assert_eq!(recorded_header(&request, "dd-current-timestamp"), Some("1700000000000"));
    }

    #[tokio::test]
    async fn a_rotated_api_key_reaches_the_requests_a_spawned_forwarder_sends() {
        let (server_url, _counter, mut requests) =
            start_recording_http_server_with_requests(vec![StatusCode::OK]).await;
        let mut live = LiveConfiguration::new(config_with_api_key(TEST_API_KEY));
        let following = LiveForwarderConfiguration {
            api_keys: live.api_keys(),
            ..Default::default()
        };
        let (_, forwarder) = build_test_forwarder_following(&server_url, following).await;

        // Spawning the forwarder is what starts key refreshing in production.
        let supervisor = TestSupervisor::start("test_forwarder").await;
        let handle = spawn_test_forwarder(&supervisor, forwarder).await;
        handle
            .send_transaction(build_test_transaction())
            .await
            .expect("send should succeed");
        let request = timeout(Duration::from_secs(3), requests.recv())
            .await
            .expect("the server should record the request")
            .expect("the server should be running");
        assert_eq!(Some(TEST_API_KEY), recorded_api_key(&request));

        live.publisher.publish(config_with_api_key("rotated-api-key"));

        // A key is installed by a task of its own, so keep sending until a request carries the new one.
        let rotated = timeout(Duration::from_secs(3), async {
            loop {
                handle
                    .send_transaction(build_test_transaction())
                    .await
                    .expect("send should succeed");
                let request = requests.recv().await.expect("the server should be running");
                if recorded_api_key(&request) == Some("rotated-api-key") {
                    return;
                }
            }
        })
        .await;

        drain_test_forwarder(supervisor, handle).await;
        assert!(rotated.is_ok(), "a rotated API key should reach the request path");
    }

    #[tokio::test]
    async fn sketch_shadow_backoff_does_not_delay_authoritative_requests() {
        const ENDPOINT: &str = "http://app.datadoghq.com";
        for status in [StatusCode::SERVICE_UNAVAILABLE, StatusCode::TOO_MANY_REQUESTS] {
            let recorder = TestRecorder::default();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let (server_url, _, mut requests) =
                start_recording_http_server_with_requests(vec![status, StatusCode::OK]).await;
            let (_, forwarder) = build_test_forwarder_configured(ENDPOINT, Default::default(), |config| {
                config.proxy.http = server_url;
                config.v3_api.sketches.shadow_sample_rate = 1.0;
                config.retry.backoff_base = 60.0;
                config.retry.backoff_max = 60.0;
            })
            .await;
            let supervisor = TestSupervisor::start("test_forwarder").await;
            let handle = spawn_test_forwarder(&supervisor, forwarder).await;
            handle
                .send_transaction(build_test_shadow_transaction(ENDPOINT))
                .await
                .unwrap();

            // Wait until the failed shadow is queued for retry, so its circuit breaker is already open.
            timeout(Duration::from_secs(3), async {
                let shadow = requests.recv().await.unwrap();
                assert!(shadow
                    .lines()
                    .next()
                    .unwrap()
                    .contains("/api/intake/metrics/v3beta/sketches "));
                while recorder.gauge((
                    "network_http_retry_queue_size",
                    &[
                        ("component_id", "test_forwarder"),
                        ("component_type", "forwarder"),
                        ("traffic", "sketch_shadow"),
                    ],
                )) != Some(1.0)
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("shadow should enter its retry queue");

            let (mut metadata, mut request) = build_test_transaction().into_parts();
            metadata.payload_info = Some(MetricsPayloadInfo::v2_sketches());
            *request.uri_mut() = uri(METRICS_SKETCHES_PATH);
            handle
                .send_transaction(Transaction::reassemble(metadata, request))
                .await
                .unwrap();
            let baseline = timeout(Duration::from_secs(3), requests.recv())
                .await
                .expect("authoritative delivery must not wait for shadow backoff")
                .unwrap();
            assert!(baseline.lines().next().unwrap().contains("/api/beta/sketches "));
            drain_test_forwarder(supervisor, handle).await;
        }
    }

    #[tokio::test]
    async fn a_full_shadow_channel_does_not_block_authoritative_dispatch() {
        let (tx, mut rx) = mpsc::channel(1);
        let (shadow_tx, _shadow_rx) = mpsc::channel(1);
        let mut sender = EndpointSender {
            configured_endpoint: "sampled".to_string(),
            endpoint_url: String::new(),
            endpoint_domain: String::new(),
            target: None,
            route: EndpointRoute::Primary,
            tx,
            shadow_tx: Some(shadow_tx),
        };
        // Unrelated shadows used to fill this channel and drop samples intended for this destination.
        sender.send(build_test_shadow_transaction("other")).await.unwrap();
        sender.send(build_test_shadow_transaction("sampled")).await.unwrap();
        sender.send(build_test_shadow_transaction("other")).await.unwrap();
        assert!(sender
            .send(build_test_shadow_transaction("sampled"))
            .now_or_never()
            .unwrap()
            .is_err());
        assert!(sender.send(build_test_transaction()).now_or_never().unwrap().is_ok());
        assert!(sender.send(build_test_transaction()).now_or_never().is_none());
        rx.recv().await.unwrap();
        sender.shadow_tx = None;
        sender.send(build_test_shadow_transaction("sampled")).await.unwrap();
        assert!(
            rx.try_recv().is_err(),
            "disabled shadows must not use the authoritative channel"
        );
    }

    #[tokio::test]
    async fn forwarder_retries_403_when_secrets_in_use() {
        // The server returns 403 to the first request and 200 to every subsequent request; the forwarder must drive
        // at least one retry to observe the second request.
        let (server_url, counter) = start_recording_http_server(vec![StatusCode::FORBIDDEN, StatusCode::OK]).await;
        let (_, forwarder) = build_test_forwarder(&server_url, secrets_in_use()).await;

        let supervisor = TestSupervisor::start("test_forwarder").await;
        let handle = spawn_test_forwarder(&supervisor, forwarder).await;
        handle
            .send_transaction(build_test_transaction())
            .await
            .expect("send should succeed");

        let observed = wait_for_count_at_least(&counter, 2, Duration::from_secs(3)).await;
        drain_test_forwarder(supervisor, handle).await;

        assert!(
            observed >= 2,
            "with secrets configured, 403 must be retried at least once (saw {} requests)",
            observed
        );
    }

    #[tokio::test]
    async fn forwarder_emits_invalid_api_key_diagnostic_on_403() {
        // The intake server rejects every request with a 403. Without secrets configured, a 403 is not retried, so the
        // single forwarded request flows straight through to response handling.
        let (server_url, _counter) = start_recording_http_server(vec![StatusCode::FORBIDDEN]).await;

        // Build a forwarder and then subscribe to diagnostic events from the dataspace it's attached to.
        let (dataspace, forwarder) = build_test_forwarder(&server_url, Live::new_fixed(false)).await;
        let mut events = dataspace.subscribe::<DiagnosticEvent>(IdentifierFilter::all());

        let supervisor = TestSupervisor::start("test_forwarder").await;
        let handle = spawn_test_forwarder(&supervisor, forwarder).await;
        handle
            .send_transaction(build_test_transaction())
            .await
            .expect("send should succeed");

        // The 403 response to the real request must produce an `InvalidApiKey` diagnostic event.
        match timeout(Duration::from_secs(3), events.recv()).await {
            Ok(Some(DataspaceUpdate::Message(_, event))) => {
                assert_eq!(event.details(), &DiagnosticDetails::InvalidApiKey);
            }
            other => panic!("expected an InvalidApiKey diagnostic event, got: {other:?}"),
        }

        drain_test_forwarder(supervisor, handle).await;
    }

    #[tokio::test]
    async fn forwarder_emits_invalid_api_key_diagnostic_on_403_when_secrets_in_use() {
        // With secrets management enabled, a 403 is classified as retriable, so the retry circuit breaker converts it
        // into a `Retry` error that never reaches the response-handling arm of the I/O loop. The diagnostic must still
        // be emitted, because it is produced by the inspection layer sitting below the retry circuit breaker. Without
        // that layer, the rejected key would be retried indefinitely without ever notifying anyone.
        let (server_url, _counter) = start_recording_http_server(vec![StatusCode::FORBIDDEN]).await;
        let secrets = secrets_in_use();

        // Build a forwarder and then subscribe to diagnostic events from the dataspace it's attached to.
        let (dataspace, forwarder) = build_test_forwarder(&server_url, secrets).await;
        let mut events = dataspace.subscribe::<DiagnosticEvent>(IdentifierFilter::all());

        let supervisor = TestSupervisor::start("test_forwarder").await;
        let handle = spawn_test_forwarder(&supervisor, forwarder).await;
        handle
            .send_transaction(build_test_transaction())
            .await
            .expect("send should succeed");

        match timeout(Duration::from_secs(3), events.recv()).await {
            Ok(Some(DataspaceUpdate::Message(_, event))) => {
                assert_eq!(event.details(), &DiagnosticDetails::InvalidApiKey);
            }
            other => panic!("expected an InvalidApiKey diagnostic event, got: {other:?}"),
        }

        drain_test_forwarder(supervisor, handle).await;
    }

    #[test]
    fn api_key_validation_tag_matches_the_purpose_the_client_applies() {
        assert_eq!(
            API_KEY_VALIDATION_PURPOSE_TAG,
            format!("purpose:{API_KEY_VALIDATION_PURPOSE}")
        );
    }
}

#[cfg(test)]
mod sketch_shadow_tests {
    use bytes::Bytes;
    use http::HeaderValue;

    use super::*;
    use crate::common::datadog::{
        protocol::MetricsPayloadInfo,
        sketch_shadow::{SketchShadowDestination, SketchShadowMetadata},
    };

    #[test]
    fn sketch_shadow_headers_are_destination_specific_and_persist_on_retry() {
        const SAMPLED: &str = "https://app.datadoghq.com";
        const UNSAMPLED: &str = "https://app.us3.datadoghq.com";
        const BATCH_ID: &str = "019a0000-0000-7000-8000-000000000001";
        let sampled_destinations = Arc::from([SketchShadowDestination {
            configured_endpoint: Arc::from(SAMPLED),
            batch_id: HeaderValue::from_static(BATCH_ID),
        }]);
        let make_transaction = |is_shadow| {
            let mut metadata = Metadata::from_event_and_data_point_count(1, 1);
            metadata.payload_info = Some(if is_shadow {
                MetricsPayloadInfo::v3_sketches()
            } else {
                MetricsPayloadInfo::v2_sketches()
            });
            metadata.sketch_shadow = Some(SketchShadowMetadata {
                sampled_destinations: Arc::clone(&sampled_destinations),
                request_index: 1,
                request_count: 3,
                is_shadow,
            });
            Transaction::from_original(
                metadata,
                Request::builder()
                    .uri("/custom/sketches")
                    .body(Bytes::from_static(b"payload"))
                    .unwrap(),
            )
        };
        let settings = EndpointV3Settings::disabled();
        for is_shadow in [false, true] {
            let txn = prepare_metrics_transaction(make_transaction(is_shadow), SAMPLED, &settings, false).unwrap();
            assert!(txn.metadata().sketch_shadow.is_none());
            let serialized = serde_json::to_vec(&txn).unwrap();
            let restored: Transaction<Bytes> = serde_json::from_slice(&serialized).unwrap();
            let (_, request) = restored.into_parts();
            assert_eq!(request.headers()["X-Metrics-Request-ID"], BATCH_ID);
            assert_eq!(request.headers()["X-Metrics-Request-Seq"], "1");
            assert_eq!(request.headers()["X-Metrics-Request-Len"], "3");
        }
        assert!(prepare_metrics_transaction(make_transaction(true), UNSAMPLED, &settings, false).is_none());
        assert!(prepare_metrics_transaction(make_transaction(true), SAMPLED, &settings, true).is_none());
        let authoritative = EndpointV3Settings {
            use_v3_sketches: true,
            ..settings.clone()
        };
        assert!(prepare_metrics_transaction(make_transaction(true), SAMPLED, &authoritative, false).is_none());
        let baseline = prepare_metrics_transaction(make_transaction(false), UNSAMPLED, &settings, false).unwrap();
        assert!(!baseline.into_parts().1.headers().contains_key("X-Metrics-Request-ID"));
    }
}
