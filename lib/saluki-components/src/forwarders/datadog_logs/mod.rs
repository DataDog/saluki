//! Datadog logs forwarder.
//!
//! Sends logs to the logs intakes with the Agent's rules for logs. A bounded queue in front of each destination lets
//! backpressure reach the encoder. Each destination keeps a fixed number of requests in flight. A reliable destination
//! retries a request until the intake accepts it or rejects it for good. An unreliable destination sends each request
//! once.
//!
//! The forwarder keeps no retry storage of its own. An accepted payload reaches the intake, is dropped where its retries
//! end, or is lost when the forwarder stops.
//!
//! Each payload goes to the primary intake, and to every additional destination. A payload that can go to the failover
//! region also goes there while the failover is active. The `worker` module describes when a destination holds up the
//! pipeline, and when it loses payloads instead.
//!
//! After its input closes, the forwarder keeps sending until it delivers or drops every payload that it accepted. It
//! has no stop grace period of its own: the shutdown timeout of the topology halts it, as for any component. The
//! Agent stops sending when `logs_config.stop_grace_period` ends instead. Issue #4077 tracks this difference.

use std::{pin::pin, time::Duration};

use async_trait::async_trait;
use futures::future::join_all;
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
use saluki_error::{ErrorContext as _, GenericError};
use saluki_metrics::MetricsBuilder;
use tokio::{select, sync::mpsc};
use tracing::{debug, warn};

use crate::common::datadog::{
    api_key::ApiKeyCell,
    config::{ForwarderConfiguration, ForwarderHttpProtocol},
    io::{intake_http_client_builder, payload_buffer_size, IntakeHttpClientSettings, InvalidApiKeyReporter},
    logs::MrfLogsPayload,
    middleware::system_clock,
    retry::{SecretsGate, SecretsGateRefresher, SecretsHttpClassifier},
    LOGS_V1_PATH, LOGS_V2_PATH,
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

mod worker;
use self::worker::{DestinationSender, Worker};

/// The logs destination of the failover region.
///
/// It is reliable, and gets the payloads that the logs encoder marked for the failover region. The primary logs intake
/// gets those payloads too.
pub struct LogsFailoverDestination {
    /// URL of the logs intake, without the intake path: the scheme, the authority, and an optional path prefix.
    pub endpoint: String,

    /// The API key that `endpoint` was resolved with.
    ///
    /// The forwarder builds with this key, so that a change of the configuration before the build can't make it fail.
    pub startup_api_key: String,

    /// The API key of the logs intake. A change reaches the next attempt, unless the new key is blank or can't go in an
    /// HTTP header.
    pub api_key: Live<String>,

    /// Whether the failover is active. A change reaches the next payload.
    pub state: Live<LogsFailoverState>,
}

/// Whether logs go to the failover region: only while both settings are on.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LogsFailoverState {
    /// Whether multi-region failover is enabled.
    pub enabled: bool,

    /// Whether logs fail over.
    ///
    /// While this is on, a payload that can't go to the failover region doesn't wait for a destination that is retrying,
    /// even if `enabled` is off. A destination that is retrying loses that payload if its queue is full. An unreliable
    /// destination can get the payload before a reliable destination accepts it.
    pub failover_logs: bool,
}

/// A destination that gets a copy of every logs payload, next to the primary logs intake.
pub struct AdditionalLogsDestination {
    /// URL of the logs intake, without the intake path: the scheme, the authority, and an optional path prefix.
    pub endpoint: String,

    /// The API key that `endpoint` was resolved with.
    ///
    /// The forwarder builds with this key, so that a change of the configuration before the build can't make it fail.
    pub startup_api_key: String,

    /// The API key of the logs intake. A change reaches the next attempt, unless the new key is blank or can't go in an
    /// HTTP header.
    pub api_key: Live<String>,

    /// Whether the destination is reliable.
    ///
    /// A reliable destination retries. It holds up the pipeline while its queue is full and it isn't retrying, or while
    /// every reliable destination is retrying. An unreliable destination sends each payload once, and only after a
    /// reliable destination accepted it. [`LogsFailoverState::failover_logs`] describes the exception.
    pub is_reliable: bool,

    /// Age at which a connection to the intake closes. [`Duration::ZERO`] keeps connections open.
    pub connection_reset_interval: Duration,
}

/// Datadog logs forwarder configuration.
pub struct DatadogLogsForwarderConfiguration {
    /// Settings of the shared forwarder, for the TLS and proxy settings of the HTTP client.
    ///
    /// The logs forwarder replaces the request timeout, the HTTP protocol, and the connection reset interval with the
    /// fields of its own.
    pub forwarder: ForwarderConfiguration,

    /// URL of the primary logs intake, without the intake path: the scheme, the authority, and an optional path prefix.
    ///
    /// The primary logs intake is a reliable destination.
    pub endpoint: String,

    /// The API key of the primary logs intake. A change reaches the next attempt.
    pub api_key: Live<String>,

    /// The other destinations, in order.
    pub additional_destinations: Vec<AdditionalLogsDestination>,

    /// The destination of the failover region, if there is one.
    pub failover_destination: Option<LogsFailoverDestination>,

    /// Whether secret resolution might replace a rejected API key, which makes a `403 Forbidden` worth a retry.
    pub secrets_in_use: Live<bool>,

    /// Number of requests in flight at the same time for each destination. Zero reads as one.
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

    /// Age at which a connection to the primary intake, or to the failover region, closes. [`Duration::ZERO`] keeps
    /// connections open.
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
    /// Returns the URL of the intake path of `endpoint`.
    fn intake_uri(&self, endpoint: &str) -> Result<Uri, GenericError> {
        let path = if self.use_v2_api { LOGS_V2_PATH } else { LOGS_V1_PATH };
        format!("{endpoint}{path}")
            .parse()
            .with_error_context(|| format!("Invalid logs intake URL '{endpoint}'."))
    }

    /// Returns the time limit of each request, or `None` for no limit.
    fn effective_request_timeout(&self) -> Option<Duration> {
        (!self.request_timeout.is_zero()).then_some(self.request_timeout)
    }

    /// Returns the settings of the HTTP client of a destination.
    fn http_client_settings(&self, connection_reset_interval: Duration) -> IntakeHttpClientSettings {
        let mut settings = IntakeHttpClientSettings::from_forwarder_config_resolving_tls(&self.forwarder);
        settings.request_timeout = self.effective_request_timeout();
        settings.http_protocol = self.http_protocol;
        settings.connection_reset_interval = connection_reset_interval;
        settings
    }

    /// Builds a destination that sends to `endpoint`.
    fn build_destination(
        &self, endpoint: &str, startup_api_key: &str, api_key: &Live<String>, is_reliable: bool,
        connection_reset_interval: Duration, shared: &DestinationContext,
    ) -> Result<Destination, GenericError> {
        let uri = self.intake_uri(endpoint)?;
        let client = intake_http_client_builder(&self.http_client_settings(connection_reset_interval))?
            .build()
            .error_context("Failed to build the logs HTTP client.")?;
        let api_key_cell = ApiKeyCell::new(startup_api_key)
            .with_error_context(|| format!("Invalid API key for the logs intake '{endpoint}'."))?;

        Ok(Destination {
            endpoint: endpoint.to_string(),
            api_key: api_key.clone(),
            api_key_cell: api_key_cell.clone(),
            is_reliable,
            failover: None,
            http: HttpLogsDestination::new(HttpLogsDestinationConfig {
                client,
                invalid_api_key: InvalidApiKeyReporter::new(shared.emitter.clone(), uri.to_string()),
                uri,
                use_v2_api: self.use_v2_api,
                api_key: api_key_cell,
                classifier: SecretsHttpClassifier::new(shared.secrets.clone()),
                retry: RetryState::new(&self.backoff),
                should_retry: is_reliable,
                clock: system_clock(),
                request_timeout: self.effective_request_timeout(),
                max_concurrent_sends: self.max_concurrent_sends,
                telemetry: shared.telemetry.clone(),
            }),
        })
    }
}

impl MemoryBounds for DatadogLogsForwarderConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder
            .minimum()
            .with_single_value::<DatadogLogsForwarder>("component struct");

        // A payload is held from when the forwarder takes it from its input until its last attempt ends: while the
        // worker waits for a destination to accept it, in the queue of a destination, and in a send slot. A retry
        // clones the request of a payload, but the clone shares its body. The payloads in the input channel of the
        // forwarder aren't counted: the topology doesn't count payload channels yet (#4154).
        //
        // The destinations share a payload, but one that is stalled holds other payloads than one that isn't. So the
        // bound counts the queue and the send slots of each destination in full.
        //
        // Each send slot also keeps the start of a response body.
        let destinations = UsageExpr::constant(
            "logs destinations",
            1 + self.additional_destinations.len() + usize::from(self.failover_destination.is_some()),
        );
        let send_slots = UsageExpr::product(
            "send slots",
            destinations.clone(),
            UsageExpr::config(
                "logs_config.batch_max_concurrent_send",
                self.max_concurrent_sends.max(1),
            ),
        );
        let queue_slots = UsageExpr::product(
            "destination queue slots",
            destinations,
            UsageExpr::constant("destination queue", DESTINATION_QUEUE_CAPACITY),
        );
        builder
            .firm()
            .with_expr(UsageExpr::product(
                "held logs payloads",
                UsageExpr::sum(
                    "held payload slots",
                    UsageExpr::sum(
                        "worker and destination queues",
                        UsageExpr::constant("worker", 1),
                        queue_slots,
                    ),
                    send_slots.clone(),
                ),
                UsageExpr::config("maximum logs payload size", payload_buffer_size(self.max_payload_size)),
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
        let telemetry = LogsForwarderTelemetry::from_builder(&metrics_builder);
        let secrets_refresher = SecretsGateRefresher::new(self.secrets_in_use.clone());
        let shared = DestinationContext {
            emitter: DiagnosticsEmitter::from_current(context.identity())
                .error_context("Failed to create the diagnostics emitter of the logs forwarder.")?,
            secrets: secrets_refresher.gate.clone(),
            telemetry: telemetry.clone(),
        };

        let mut destinations = vec![self.build_destination(
            &self.endpoint,
            // A view only refreshes its snapshot when it waits for a change, so read the current key through a new view.
            self.api_key.project(|key| key).as_str(),
            &self.api_key,
            true,
            self.connection_reset_interval,
            &shared,
        )?];
        for additional in &self.additional_destinations {
            destinations.push(self.build_destination(
                &additional.endpoint,
                &additional.startup_api_key,
                &additional.api_key,
                additional.is_reliable,
                additional.connection_reset_interval,
                &shared,
            )?);
        }
        if let Some(failover) = &self.failover_destination {
            let mut destination = self.build_destination(
                &failover.endpoint,
                &failover.startup_api_key,
                &failover.api_key,
                true,
                self.connection_reset_interval,
                &shared,
            )?;
            destination.failover = Some(failover.state.clone());
            destinations.push(destination);
        }

        Ok(Box::new(DatadogLogsForwarder {
            destinations,
            secrets_refresher,
            telemetry,
        }))
    }
}

/// What the destinations of a forwarder share.
struct DestinationContext {
    emitter: DiagnosticsEmitter,
    secrets: SecretsGate,
    telemetry: LogsForwarderTelemetry,
}

/// A destination of the forwarder, before it runs.
struct Destination {
    /// URL of the intake, which names the destination in the logs of its API key.
    endpoint: String,
    api_key: Live<String>,
    api_key_cell: ApiKeyCell,
    is_reliable: bool,

    /// Whether the failover is active, for the destination of the failover region.
    failover: Option<Live<LogsFailoverState>>,
    http: HttpLogsDestination,
}

/// Datadog logs forwarder.
struct DatadogLogsForwarder {
    destinations: Vec<Destination>,
    secrets_refresher: SecretsGateRefresher,
    telemetry: LogsForwarderTelemetry,
}

#[async_trait]
impl Forwarder for DatadogLogsForwarder {
    async fn run(self: Box<Self>, mut context: ForwarderContext) -> Result<(), GenericError> {
        let Self {
            destinations,
            secrets_refresher,
            telemetry,
        } = *self;

        let mut health = context.take_health_handle();

        // The refreshers are supervised children of this component, and stop when it returns.
        //
        // The secrets gate can hold an old setting until its refresher runs for the first time. Issue #4200 tracks this.
        secrets_refresher.spawn();

        let mut reliable = Vec::new();
        let mut unreliable = Vec::new();
        let mut runs = Vec::with_capacity(destinations.len());
        for destination in destinations {
            spawn_api_key_refresher(destination.endpoint, destination.api_key, destination.api_key_cell);

            let (payloads_tx, payloads_rx) = mpsc::channel(DESTINATION_QUEUE_CAPACITY);
            let mut sender = DestinationSender::new(payloads_tx, destination.http.is_retrying());
            if let Some(state) = destination.failover {
                sender = sender.with_failover(state);
            }
            if destination.is_reliable {
                reliable.push(sender);
            } else {
                unreliable.push(sender);
            }
            runs.push(destination.http.run(payloads_rx));
        }
        let worker = Worker::new(reliable, unreliable, telemetry);

        // Nothing gates readiness: the intake checks the key on each request, and the forwarder doesn't check it at
        // startup.
        health.mark_ready();
        debug!("Datadog logs forwarder started.");

        let mut input = pin!(forward_payloads(&mut context, worker));
        let mut destinations = pin!(join_all(runs));
        let mut input_open = true;

        loop {
            select! {
                _ = health.live() => {}
                // When the input closes, the destinations deliver the payloads that they hold, then return.
                result = &mut input, if input_open => {
                    result?;
                    input_open = false;
                }
                _ = &mut destinations => break,
            }
        }

        debug!("Datadog logs forwarder stopped.");
        Ok(())
    }
}

/// Moves the payloads of the forwarder's input to the destinations until the input closes.
async fn forward_payloads(context: &mut ForwarderContext, mut worker: Worker) -> Result<(), GenericError> {
    while let Some(payload) = context.payloads().next().await {
        let Some(http_payload) = payload.try_into_http_payload() else {
            warn!("Dropping a logs payload that is not an HTTP payload.");
            continue;
        };

        let (payload_meta, request) = http_payload.into_parts();
        worker
            .dispatch(LogsPayload {
                request,
                event_count: payload_meta.event_count(),
                is_mrf: payload_meta.get::<MrfLogsPayload>().is_some(),
            })
            .await?;
    }

    Ok(())
}

/// Copies the current API key into `cell`, then spawns the supervised child that copies each new API key into `cell`.
///
/// `endpoint` names what the key is for in the logs.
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
fn spawn_api_key_refresher(endpoint: String, api_key: Live<String>, cell: ApiKeyCell) {
    // A view only refreshes its snapshot when it waits for a change, so read the current key through a new view.
    let api_key = api_key.project(|key| key);
    cell.refresh(&endpoint, api_key.as_str());
    runtime::worker("logs_api_key_refresher", follow_api_key(endpoint, api_key, cell))
        .with_shutdown_strategy(ShutdownStrategy::Brutal)
        .spawn();
}

/// Copies what `api_key` holds into `cell` for as long as the view keeps reporting changes.
async fn follow_api_key(endpoint: String, mut api_key: Live<String>, cell: ApiKeyCell) {
    loop {
        cell.refresh(&endpoint, api_key.as_str());
        api_key.changed().await;
    }
}

#[cfg(test)]
mod tests;
