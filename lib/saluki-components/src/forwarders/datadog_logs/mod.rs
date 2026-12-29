//! Datadog logs forwarder.
//!
//! Sends logs to the logs intake with the Agent's rules for logs: a bounded queue in front of the destination, so that
//! backpressure reaches the encoder; a fixed number of requests in flight; and retries that go on until the intake
//! accepts a request or rejects it for good. The forwarder keeps no retry storage of its own, so an accepted payload
//! reaches the intake, is dropped where its retries end, or is lost when the forwarder stops.
//!
//! After its input closes, the forwarder keeps sending until it delivers or drops every payload that it accepted. It
//! has no stop grace period of its own: the shutdown timeout of the topology halts it, as for any component. The
//! Agent stops sending when `logs_config.stop_grace_period` ends instead. Issue #4077 tracks this difference.

use std::{
    pin::pin,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use http::Uri;
use saluki_common::sync::live::Live;
use saluki_core::{
    accounting::{MemoryBounds, MemoryBoundsBuilder, UsageExpr},
    components::{forwarders::*, BuildContext},
    data_model::payload::PayloadType,
    diagnostic::DiagnosticsEmitter,
    observability::ComponentMetricsExt as _,
    runtime::{self, ShutdownStrategy},
};
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use saluki_io::net::client::http::HttpClient;
use saluki_metrics::MetricsBuilder;
use tokio::{select, sync::mpsc};
use tracing::{debug, info, warn};

use crate::common::datadog::{
    api_key::ApiKeyCell,
    config::{ForwarderConfiguration, ForwarderHttpProtocol},
    io::{intake_http_client_builder, IntakeHttpClientSettings, InvalidApiKeyReporter, RB_BUFFER_CHUNK_SIZE},
    retry::{SecretsGateRefresher, SecretsHttpClassifier},
};

mod destination;
use self::destination::{
    HttpLogsDestination, HttpLogsDestinationConfig, LogsPayload, DESTINATION_QUEUE_CAPACITY, MAX_RESPONSE_BODY_BYTES,
};

mod retry;
pub use self::retry::LogsBackoffConfiguration;
use self::retry::RetryState;

mod telemetry;
use self::telemetry::LogsForwarderTelemetry;

/// Version 2 logs intake path.
const LOGS_V2_PATH: &str = "/api/v2/logs";

/// Version 1 logs intake path, the legacy logs intake path.
const LOGS_V1_PATH: &str = "/v1/input";

/// Name of the logs intake in the logs of the API key cell.
const LOGS_ENDPOINT_SOURCE: &str = "logs intake";

/// A source of the current time, in milliseconds since the Unix epoch.
type UnixMillisClock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Returns a clock that reads the system time.
fn system_clock() -> UnixMillisClock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or_default()
    })
}

/// Datadog logs forwarder configuration.
pub struct DatadogLogsForwarderConfiguration {
    /// Settings of the shared forwarder, for the TLS and proxy settings of the HTTP client.
    ///
    /// The logs forwarder replaces the request timeout, the HTTP protocol, and the connection reset interval with the
    /// fields of its own.
    pub forwarder: ForwarderConfiguration,

    /// URL of the logs intake, without the intake path: the scheme, the authority, and an optional path prefix.
    pub endpoint: String,

    /// The API key of the logs intake. A change reaches the next attempt.
    pub api_key: Live<String>,

    /// Whether secret resolution might replace a rejected API key, which makes a `403 Forbidden` worth a retry.
    pub secrets_in_use: Live<bool>,

    /// Number of requests in flight at the same time. Zero reads as one.
    pub max_concurrent_sends: usize,

    /// Whether requests go to Version 2 of the logs intake API.
    ///
    /// Version 2 is the `/api/v2/logs` path with the headers of the encoder. Version 1 is the `/v1/input` path without
    /// the `DD-PROTOCOL` and `DD-EVP-ORIGIN` headers.
    pub use_v2_api: bool,

    /// Time limit of each request. [`Duration::ZERO`] means no limit.
    pub request_timeout: Duration,

    /// HTTP protocol of the connections to the intake.
    pub http_protocol: ForwarderHttpProtocol,

    /// Age at which a connection to the intake closes. [`Duration::ZERO`] keeps connections open.
    pub connection_reset_interval: Duration,

    /// Backoff between attempts.
    pub backoff: LogsBackoffConfiguration,

    /// Largest payload, in bytes, that the encoder in front of the forwarder sends.
    ///
    /// The memory bounds hold this much for each payload that the forwarder holds, rounded up to whole buffer chunks,
    /// with one more chunk for the bytes that compression can add.
    pub max_payload_size: usize,
}

impl DatadogLogsForwarderConfiguration {
    /// Returns the URL of the intake path.
    fn intake_uri(&self) -> Result<Uri, GenericError> {
        let path = if self.use_v2_api { LOGS_V2_PATH } else { LOGS_V1_PATH };
        format!("{}{}", self.endpoint, path)
            .parse()
            .with_error_context(|| format!("Invalid logs intake URL '{}'.", self.endpoint))
    }

    /// Returns the time limit of each request, or `None` for no limit.
    fn effective_request_timeout(&self) -> Option<Duration> {
        (!self.request_timeout.is_zero()).then_some(self.request_timeout)
    }

    /// Returns the memory that a held payload can take.
    ///
    /// The encoder writes a payload body into buffer chunks, so a payload takes whole chunks. One more chunk leaves room
    /// for the bytes that compression can add to a payload that doesn't compress.
    pub(crate) fn held_payload_size(&self) -> usize {
        self.max_payload_size
            .div_ceil(RB_BUFFER_CHUNK_SIZE)
            .saturating_add(1)
            .saturating_mul(RB_BUFFER_CHUNK_SIZE)
    }

    /// Returns the settings of the HTTP client.
    fn http_client_settings(&self) -> IntakeHttpClientSettings {
        let mut settings = IntakeHttpClientSettings::from_forwarder_config_resolving_tls(&self.forwarder);
        settings.request_timeout = self.effective_request_timeout();
        settings.http_protocol = self.http_protocol;
        settings.connection_reset_interval = self.connection_reset_interval;
        settings
    }
}

impl MemoryBounds for DatadogLogsForwarderConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder
            .minimum()
            .with_single_value::<DatadogLogsForwarder>("component struct");

        // A payload is held from when the forwarder takes it from its input until its last attempt ends: while the
        // forwarder waits for room in the destination queue, in the destination queue, and in a send slot. A retry
        // clones the request of a payload, but the clone shares its body. The payloads in the input channel of the
        // forwarder aren't counted: the topology doesn't count payload channels yet (#4154).
        //
        // Each send slot also keeps the start of a response body.
        let send_slots = UsageExpr::config(
            "logs_config.batch_max_concurrent_send",
            self.max_concurrent_sends.max(1),
        );
        builder
            .firm()
            .with_expr(UsageExpr::product(
                "held logs payloads",
                UsageExpr::sum(
                    "held payload slots",
                    UsageExpr::constant("input and destination queue", 1 + DESTINATION_QUEUE_CAPACITY),
                    send_slots.clone(),
                ),
                UsageExpr::config("maximum logs payload size", self.held_payload_size()),
            ))
            .with_expr(UsageExpr::product(
                "kept response bodies",
                send_slots,
                UsageExpr::constant("kept response body size", MAX_RESPONSE_BODY_BYTES),
            ));
    }
}

#[async_trait]
impl ForwarderBuilder for DatadogLogsForwarderConfiguration {
    fn input_payload_type(&self) -> PayloadType {
        PayloadType::Http
    }

    async fn build(&self, context: BuildContext) -> Result<Box<dyn Forwarder + Send>, GenericError> {
        let metrics_builder = MetricsBuilder::from_component_context(context.component_context());
        let client = intake_http_client_builder(&self.http_client_settings())?
            .build()
            .error_context("Failed to build the logs HTTP client.")?;
        // A view only refreshes its snapshot when it waits for a change, so read the current key through a new view.
        let api_key_cell =
            ApiKeyCell::new(self.api_key.project(|key| key).as_str()).error_context("Invalid logs intake API key.")?;
        let uri = self.intake_uri()?;
        let emitter = DiagnosticsEmitter::from_current(context.identity())
            .error_context("Failed to create the diagnostics emitter of the logs forwarder.")?;
        let invalid_api_key = InvalidApiKeyReporter::new(emitter, uri.to_string());

        Ok(Box::new(DatadogLogsForwarder {
            client,
            uri,
            invalid_api_key,
            use_v2_api: self.use_v2_api,
            api_key: self.api_key.clone(),
            api_key_cell,
            secrets_in_use: self.secrets_in_use.clone(),
            max_concurrent_sends: self.max_concurrent_sends,
            request_timeout: self.effective_request_timeout(),
            backoff: self.backoff.clone(),
            clock: system_clock(),
            telemetry: LogsForwarderTelemetry::from_builder(&metrics_builder),
        }))
    }
}

/// Datadog logs forwarder.
struct DatadogLogsForwarder {
    client: HttpClient,
    uri: Uri,
    invalid_api_key: InvalidApiKeyReporter,
    use_v2_api: bool,
    api_key: Live<String>,
    api_key_cell: ApiKeyCell,
    secrets_in_use: Live<bool>,
    max_concurrent_sends: usize,
    request_timeout: Option<Duration>,
    backoff: LogsBackoffConfiguration,
    clock: UnixMillisClock,
    telemetry: LogsForwarderTelemetry,
}

#[async_trait]
impl Forwarder for DatadogLogsForwarder {
    async fn run(self: Box<Self>, mut context: ForwarderContext) -> Result<(), GenericError> {
        let Self {
            client,
            uri,
            invalid_api_key,
            use_v2_api,
            api_key,
            api_key_cell,
            secrets_in_use,
            max_concurrent_sends,
            request_timeout,
            backoff,
            clock,
            telemetry,
        } = *self;

        let mut health = context.take_health_handle();

        // Both refreshers are supervised children of this component, and stop when it returns.
        spawn_api_key_refresher(api_key, api_key_cell.clone());
        // Start the gate from the current setting, not from the snapshot of the view.
        let secrets_refresher = SecretsGateRefresher::new(secrets_in_use.project(|in_use| in_use));
        let classifier = SecretsHttpClassifier::new(secrets_refresher.gate.clone());
        secrets_refresher.spawn();

        let destination = HttpLogsDestination::new(HttpLogsDestinationConfig {
            client,
            uri,
            use_v2_api,
            api_key: api_key_cell,
            classifier,
            retry: RetryState::new(&backoff),
            clock,
            invalid_api_key,
            request_timeout,
            max_concurrent_sends,
            telemetry,
        });
        let mut is_retrying = destination.is_retrying();
        let (payloads_tx, payloads_rx) = mpsc::channel(DESTINATION_QUEUE_CAPACITY);

        // Nothing gates readiness: the intake checks the key on each request, and the forwarder doesn't check it at
        // startup.
        health.mark_ready();
        debug!("Datadog logs forwarder started.");

        let mut input = pin!(forward_payloads(&mut context, payloads_tx));
        let mut destination = pin!(destination.run(payloads_rx));
        let mut input_open = true;

        loop {
            select! {
                _ = health.live() => {}
                Ok(()) = is_retrying.changed() => {
                    if *is_retrying.borrow_and_update() {
                        warn!("The logs intake is failing. Logs requests are retrying with a backoff.");
                    } else {
                        info!("The logs destination no longer reports that it retries.");
                    }
                }
                // When the input closes, the destination delivers the payloads that it holds, then returns.
                result = &mut input, if input_open => {
                    result?;
                    input_open = false;
                }
                () = &mut destination => break,
            }
        }

        debug!("Datadog logs forwarder stopped.");
        Ok(())
    }
}

/// Moves the payloads of the forwarder's input to the destination queue until the input closes.
async fn forward_payloads(
    context: &mut ForwarderContext, payloads_tx: mpsc::Sender<LogsPayload>,
) -> Result<(), GenericError> {
    while let Some(payload) = context.payloads().next().await {
        let Some(http_payload) = payload.try_into_http_payload() else {
            warn!("Dropping a logs payload that is not an HTTP payload.");
            continue;
        };

        let (payload_meta, request) = http_payload.into_parts();
        let payload = LogsPayload {
            request,
            event_count: payload_meta.event_count(),
        };
        payloads_tx
            .send(payload)
            .await
            .map_err(|_| generic_error!("The logs destination stopped before its input closed."))?;
    }

    Ok(())
}

/// Copies the current API key into `cell`, then spawns the supervised child that copies each new API key into `cell`.
///
/// The first copy happens before the spawn, so that the first request carries the key that is current when the
/// forwarder starts, as with `ApiKeyRefresher::new`.
///
/// The child follows its view forever and has no terminal condition, so it is spawned as a
/// [`Brutal`][ShutdownStrategy::Brutal] child: waiting for it at shutdown would hold the drain open until the
/// supervisor's budget elapsed, and there is nothing in flight to preserve.
///
/// # Panics
///
/// Panics if called outside of a supervision tree.
fn spawn_api_key_refresher(api_key: Live<String>, cell: ApiKeyCell) {
    // A view only refreshes its snapshot when it waits for a change, so read the current key through a new view.
    let api_key = api_key.project(|key| key);
    cell.refresh(LOGS_ENDPOINT_SOURCE, api_key.as_str());
    runtime::worker("logs_api_key_refresher", follow_api_key(api_key, cell))
        .with_shutdown_strategy(ShutdownStrategy::Brutal)
        .spawn();
}

/// Copies what `api_key` holds into `cell` for as long as the view keeps reporting changes.
async fn follow_api_key(mut api_key: Live<String>, cell: ApiKeyCell) {
    loop {
        cell.refresh(LOGS_ENDPOINT_SOURCE, api_key.as_str());
        api_key.changed().await;
    }
}

#[cfg(test)]
mod tests;
