use std::{
    collections::BTreeSet,
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode},
    Router,
};
use bytes::Bytes as RawBytes;
use http::{Method, Request, Uri};
use saluki_common::{
    buf::FrozenChunkedBytesBuffer,
    sync::live::{self, Live},
};
use saluki_core::{
    accounting::ComponentRegistry,
    components::test_util::TestComponentDriver,
    data_model::payload::{HttpPayload, Payload, PayloadMetadata},
    diagnostic::{DiagnosticDetails, DiagnosticEvent},
    runtime::state::{DataspaceRegistry, DataspaceUpdate, IdentifierFilter},
    support::SubsystemIdentifier,
};
use saluki_metrics::test::TestRecorder;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
    sync::mpsc,
    task::JoinHandle,
    time::timeout,
};

use super::*;
use crate::common::datadog::{
    io::RB_BUFFER_CHUNK_SIZE,
    retry::SecretsGate,
    test_util::{forwarder_configuration, init_crypto_provider},
};

/// A request that the intake received.
#[derive(Clone, Debug)]
struct Received {
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
    at: Instant,
}

impl Received {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|value| value.to_str().unwrap())
    }

    fn current_timestamp(&self) -> u64 {
        self.header("dd-current-timestamp").unwrap().parse().unwrap()
    }
}

/// Decides the status of each request from its index and its headers.
type Responder = Arc<dyn Fn(usize, &HeaderMap) -> StatusCode + Send + Sync>;

/// A logs intake that records the requests it receives.
struct Intake {
    endpoint: String,
    received: Arc<Mutex<Vec<Received>>>,
    server: JoinHandle<()>,
}

impl Intake {
    /// Starts an intake that answers with what `respond` returns.
    async fn start(respond: impl Fn(usize, &HeaderMap) -> StatusCode + Send + Sync + 'static) -> Self {
        let respond: Responder = Arc::new(respond);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let received = Arc::new(Mutex::new(Vec::new()));

        let recorded = Arc::clone(&received);
        let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
            let recorded = Arc::clone(&recorded);
            let respond = Arc::clone(&respond);
            async move {
                let mut recorded = recorded.lock().unwrap();
                let index = recorded.len();
                let status = respond(index, &headers);
                recorded.push(Received {
                    uri,
                    headers,
                    body,
                    at: Instant::now(),
                });
                status
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        Self {
            endpoint,
            received,
            server,
        }
    }

    /// Starts an intake that answers `failure` to the first `failing` requests, and `200 OK` to the others.
    async fn failing(failure: StatusCode, failing: usize) -> Self {
        Self::start(move |index, _| if index < failing { failure } else { StatusCode::OK }).await
    }

    /// Starts an intake that answers `503 Service Unavailable` until `healthy` is `true`.
    async fn recovering(healthy: &Arc<AtomicBool>) -> Self {
        let healthy = Arc::clone(healthy);
        Self::start(move |_, _| {
            if healthy.load(SeqCst) {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            }
        })
        .await
    }

    /// Returns the distinct bodies that the intake received.
    fn bodies(&self) -> BTreeSet<Bytes> {
        self.received().into_iter().map(|request| request.body).collect()
    }

    fn count(&self) -> usize {
        self.received.lock().unwrap().len()
    }

    fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }
}

impl Drop for Intake {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// Builds the request that the logs encoder builds: a `POST` to the v2 logs path, with the envelope headers.
fn logs_payload(body: &str) -> Payload {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/v2/logs")
        .header("dd-protocol", "agent-json")
        .header("dd-evp-origin", "agent-data-plane")
        .header("dd-evp-origin-version", "1.2.3")
        .header("content-type", "application/json")
        .body(FrozenChunkedBytesBuffer::from(RawBytes::from(body.to_string())))
        .unwrap();

    Payload::Http(HttpPayload::new(
        PayloadMetadata::from_event_and_data_point_count(1, 0),
        request,
    ))
}

/// A backoff short enough for tests: up to 10 ms after the first error, and at most 40 ms.
fn fast_backoff() -> LogsBackoffConfiguration {
    LogsBackoffConfiguration {
        base: Duration::from_millis(5),
        factor: 2.0,
        max: Duration::from_millis(40),
        recovery_interval: 2,
        recovery_reset: false,
    }
}

fn logs_configuration(endpoint: String) -> DatadogLogsForwarderConfiguration {
    init_crypto_provider();
    // The intakes of these tests are plain HTTP, so the client needs no root certificates.
    let forwarder = ForwarderConfiguration {
        skip_ssl_validation: true,
        ..forwarder_configuration()
    };

    DatadogLogsForwarderConfiguration {
        forwarder,
        endpoint,
        api_key: Live::new_fixed("logs-api-key".to_string()),
        additional_destinations: Vec::new(),
        failover_destination: None,
        secrets_in_use: Live::new_fixed(false),
        max_concurrent_sends: 2,
        use_v2_api: true,
        request_timeout: Duration::from_secs(5),
        http_protocol: ForwarderHttpProtocol::Auto,
        connection_reset_interval: Duration::ZERO,
        backoff: fast_backoff(),
        max_payload_size: 1_000_000,
    }
}

/// Returns a destination that sends to `endpoint`, with an API key that differs from the one of the primary intake.
fn additional_destination(endpoint: &str, is_reliable: bool) -> AdditionalLogsDestination {
    AdditionalLogsDestination {
        endpoint: endpoint.to_string(),
        startup_api_key: "additional-api-key".to_string(),
        api_key: Live::new_fixed("additional-api-key".to_string()),
        is_reliable,
        connection_reset_interval: Duration::ZERO,
    }
}

/// Returns the destination of a failover region at `endpoint`.
fn failover_destination(endpoint: &str, state: Live<LogsFailoverState>) -> LogsFailoverDestination {
    LogsFailoverDestination {
        endpoint: endpoint.to_string(),
        startup_api_key: "failover-api-key".to_string(),
        api_key: Live::new_fixed("failover-api-key".to_string()),
        state,
    }
}

/// Builds a payload that the logs encoder marked for the failover region.
fn mrf_payload(body: &str) -> Payload {
    let Payload::Http(payload) = logs_payload(body) else {
        unreachable!()
    };
    let (meta, request) = payload.into_parts();
    Payload::Http(HttpPayload::new(meta.with(MrfLogsPayload), request))
}

/// Returns the body of the payload with this number.
fn numbered_body(number: usize) -> String {
    format!("[{{\"message\":\"{number:03}\"}}]")
}

/// Sends one payload, waits for `requests` requests, then stops the forwarder and returns what the intake received.
async fn send_and_collect(
    config: DatadogLogsForwarderConfiguration, intake: &Intake, requests: usize,
) -> Vec<Received> {
    let forwarder = TestComponentDriver::forwarder(config).await.unwrap();
    forwarder.send(logs_payload("[{\"message\":\"hello\"}]")).await;
    forwarder
        .wait_until(
            || intake.count() >= requests,
            || format!("{requests} logs requests, got {}", intake.count()),
        )
        .await;
    forwarder.shutdown().await.unwrap();
    intake.received()
}

#[tokio::test]
async fn a_v2_payload_reaches_the_intake_under_the_path_prefix() {
    let intake = Intake::failing(StatusCode::OK, 0).await;
    let config = logs_configuration(format!("{}/prefix", intake.endpoint));

    let received = send_and_collect(config, &intake, 1).await;

    assert_eq!(1, received.len());
    let request = &received[0];
    assert_eq!("/prefix/api/v2/logs", request.uri.path());
    assert_eq!(Some("logs-api-key"), request.header("dd-api-key"));
    assert_eq!(Some("agent-json"), request.header("dd-protocol"));
    assert_eq!(Some("agent-data-plane"), request.header("dd-evp-origin"));
    assert_eq!(Some("1.2.3"), request.header("dd-evp-origin-version"));
    assert!(request.header("dd-agent-version").is_some(), "the version is sent");
    assert!(request.current_timestamp() > 0, "the attempt is stamped");
    assert_eq!(b"[{\"message\":\"hello\"}]", request.body.as_ref());
}

#[tokio::test]
async fn a_v1_payload_goes_to_the_v1_path_without_the_v2_headers() {
    let intake = Intake::failing(StatusCode::OK, 0).await;
    let config = DatadogLogsForwarderConfiguration {
        use_v2_api: false,
        ..logs_configuration(format!("{}/prefix", intake.endpoint))
    };

    let received = send_and_collect(config, &intake, 1).await;

    assert_eq!(1, received.len());
    let request = &received[0];
    assert_eq!("/prefix/v1/input", request.uri.path());
    assert_eq!(Some("logs-api-key"), request.header("dd-api-key"));
    assert_eq!(Some("application/json"), request.header("content-type"));
    for header in ["dd-protocol", "dd-evp-origin", "dd-evp-origin-version"] {
        assert!(request.header(header).is_none(), "{header}");
    }
    assert_eq!(b"[{\"message\":\"hello\"}]", request.body.as_ref());
}

/// The statuses that the intake answers decide whether a payload is retried, and each attempt carries the
/// time of that attempt.
#[tokio::test]
async fn retries_follow_the_agent_status_classification() {
    for status in [404, 408, 429, 500, 502, 503, 600] {
        let status = StatusCode::from_u16(status).unwrap();
        let intake = Intake::failing(status, 1).await;
        // Hold the second attempt in a later millisecond than the first one.
        let config = DatadogLogsForwarderConfiguration {
            backoff: LogsBackoffConfiguration {
                base: Duration::from_millis(10),
                factor: 1.0,
                ..fast_backoff()
            },
            ..logs_configuration(intake.endpoint.clone())
        };

        let received = send_and_collect(config, &intake, 2).await;

        assert_eq!(2, received.len(), "{status}: retried once, then accepted");
        assert_eq!(received[0].body, received[1].body, "{status}");
        assert_eq!(received[0].uri, received[1].uri, "{status}");
        assert!(
            received[1].current_timestamp() > received[0].current_timestamp(),
            "{status}: each attempt carries its own time"
        );
    }

    // Like the Agent, a status below 400 counts as delivered, and 400, 401, 403 and 413 drop the payload.
    for status in [200, 202, 302, 400, 401, 403, 413] {
        let status = StatusCode::from_u16(status).unwrap();
        let intake = Intake::failing(status, usize::MAX).await;
        let forwarder = TestComponentDriver::forwarder(logs_configuration(intake.endpoint.clone()))
            .await
            .unwrap();

        forwarder.send(logs_payload("[{\"message\":\"once\"}]")).await;
        forwarder
            .wait_until(|| intake.count() == 1, || format!("{status}: one logs request"))
            .await;
        // A payload that the forwarder retries would keep it from stopping, and the shutdown would fail.
        forwarder.shutdown().await.unwrap();

        assert_eq!(1, intake.count(), "{status}: not retried");
    }
}

#[tokio::test]
async fn a_forbidden_payload_is_retried_while_secrets_might_replace_the_key() {
    let intake = Intake::failing(StatusCode::FORBIDDEN, 1).await;
    let config = DatadogLogsForwarderConfiguration {
        secrets_in_use: Live::new_fixed(true),
        ..logs_configuration(intake.endpoint.clone())
    };

    let received = send_and_collect(config, &intake, 2).await;

    assert_eq!(2, received.len());
}

/// A `403 Forbidden` response emits the diagnostic that makes the Agent refresh a key that comes from a secret.
#[tokio::test]
async fn a_forbidden_response_reports_the_api_key_as_invalid() {
    let intake = Intake::failing(StatusCode::FORBIDDEN, usize::MAX).await;
    let forwarder = TestComponentDriver::forwarder(logs_configuration(intake.endpoint.clone()))
        .await
        .unwrap();
    let mut events = forwarder
        .topology_context()
        .dataspace()
        .subscribe::<DiagnosticEvent>(IdentifierFilter::all());

    forwarder.send(logs_payload("[{\"message\":\"rejected\"}]")).await;

    match timeout(Duration::from_secs(5), events.recv()).await {
        Ok(Some(DataspaceUpdate::Message(_, event))) => {
            assert_eq!(&DiagnosticDetails::InvalidApiKey, event.details());
        }
        other => panic!("expected an InvalidApiKey diagnostic event, got: {other:?}"),
    }
    forwarder.shutdown().await.unwrap();
}

/// The request timeout also limits the time to read the response body, as the timeout of the Agent's HTTP client
/// does.
#[tokio::test]
async fn the_request_timeout_covers_a_stalled_response_body() {
    // An intake that answers with the headers of a 10-byte body, and never sends the body.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut connections = Vec::new();
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 64 * 1024];
            let _ = socket.read(&mut request).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\n")
                .await
                .unwrap();
            connections.push(socket);
        }
    });

    let config = DatadogLogsForwarderConfiguration {
        request_timeout: Duration::from_millis(300),
        ..logs_configuration(endpoint)
    };
    let forwarder = TestComponentDriver::options()
        .with_shutdown_timeout(Duration::from_secs(15))
        .forwarder(config)
        .await
        .unwrap();

    forwarder.send(logs_payload("[{\"message\":\"stalled body\"}]")).await;
    let shutdown_at = Instant::now();
    forwarder.shutdown().await.unwrap();

    // The status arrived, so the attempt ends when the request timeout cuts the read of the body, long before the
    // shutdown timeout ends.
    assert!(
        shutdown_at.elapsed() < Duration::from_secs(3),
        "{:?}",
        shutdown_at.elapsed()
    );
    server.abort();
}

/// A request timeout too long for the clock sets no deadline, and doesn't stop the forwarder.
#[tokio::test]
async fn a_request_timeout_beyond_the_clock_sets_no_deadline() {
    let intake = Intake::failing(StatusCode::OK, 0).await;
    let config = DatadogLogsForwarderConfiguration {
        request_timeout: Duration::MAX,
        ..logs_configuration(intake.endpoint.clone())
    };

    let received = send_and_collect(config, &intake, 1).await;

    assert_eq!(1, received.len());
}

/// A failing intake gets attempts that back off exponentially, and gets the payload once it recovers.
#[tokio::test]
async fn retries_back_off_exponentially_until_the_intake_recovers() {
    let intake = Intake::failing(StatusCode::SERVICE_UNAVAILABLE, 4).await;
    let base = Duration::from_millis(20);
    let config = DatadogLogsForwarderConfiguration {
        backoff: LogsBackoffConfiguration {
            base,
            factor: 2.0,
            max: Duration::from_secs(10),
            recovery_interval: 2,
            recovery_reset: false,
        },
        ..logs_configuration(intake.endpoint.clone())
    };

    let received = send_and_collect(config, &intake, 5).await;

    assert_eq!(5, received.len(), "four failures and one success");
    for (errors, attempts) in received.windows(2).enumerate() {
        // After `n` errors, the backoff is at least `base * 2^n / 2`.
        let errors = errors as u32 + 1;
        let min_backoff = base * 2u32.pow(errors) / 2;
        let delta = attempts[1].at - attempts[0].at;
        assert!(
            delta >= min_backoff,
            "after {errors} errors: {delta:?} < {min_backoff:?}"
        );
        assert!(attempts[1].current_timestamp() >= attempts[0].current_timestamp());
    }
}

/// Builds an HTTP destination that sends to `endpoint`, for tests that drive a destination directly.
fn http_destination(
    endpoint: &str, backoff: LogsBackoffConfiguration, max_concurrent_sends: usize,
) -> HttpLogsDestination {
    let config = logs_configuration(endpoint.to_string());
    let client = intake_http_client_builder(&config.http_client_settings(Duration::ZERO))
        .unwrap()
        .build()
        .unwrap();
    let metrics_builder = MetricsBuilder::default();

    HttpLogsDestination::new(HttpLogsDestinationConfig {
        client,
        uri: config.intake_uri(endpoint).unwrap(),
        use_v2_api: true,
        api_key: ApiKeyCell::new("logs-api-key").unwrap(),
        classifier: SecretsHttpClassifier::new(SecretsGate::new_fixed(false)),
        retry: RetryState::new(&backoff),
        should_retry: true,
        clock: system_clock(),
        invalid_api_key: InvalidApiKeyReporter::new(
            DiagnosticsEmitter::from_dataspace(SubsystemIdentifier::from_dotted("test"), DataspaceRegistry::default()),
            endpoint.to_string(),
        ),
        request_timeout: config.effective_request_timeout(),
        max_concurrent_sends,
        telemetry: LogsForwarderTelemetry::from_builder(&metrics_builder),
    })
}

fn destination_payload() -> Arc<LogsPayload> {
    let Payload::Http(payload) = logs_payload("[{\"message\":\"hello\"}]") else {
        unreachable!()
    };
    let (meta, request) = payload.into_parts();
    Arc::new(LogsPayload {
        request,
        event_count: meta.event_count(),
        is_mrf: false,
    })
}

#[tokio::test]
async fn the_destination_reports_when_it_starts_and_stops_retrying() {
    let intake = Intake::failing(StatusCode::INTERNAL_SERVER_ERROR, 2).await;
    let destination = http_destination(&intake.endpoint, fast_backoff(), 1);
    let mut is_retrying = destination.is_retrying();
    let (payloads_tx, payloads_rx) = mpsc::channel(1);
    let run = tokio::spawn(destination.run(payloads_rx));

    assert!(!*is_retrying.borrow_and_update());
    payloads_tx.send(destination_payload()).await.unwrap();

    // The first failure starts the retrying state, and the success after the second retry ends it.
    is_retrying.wait_for(|retrying| *retrying).await.unwrap();
    is_retrying.wait_for(|retrying| !*retrying).await.unwrap();
    assert_eq!(3, intake.count());

    drop(payloads_tx);
    run.await.unwrap();
}

#[tokio::test]
async fn the_api_key_follows_its_live_view() {
    // The intake rejects every request until one carries the new key, so the forwarder retries until the key change
    // reaches it, however long that takes.
    let intake = Intake::start(|_, headers| {
        if headers.get("dd-api-key").is_some_and(|key| key == "second-key") {
            StatusCode::OK
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    })
    .await;
    let (mut publisher, source) = live::channel("first-key".to_string());
    let config = DatadogLogsForwarderConfiguration {
        api_key: source.live(|key| key),
        ..logs_configuration(intake.endpoint.clone())
    };
    let forwarder = TestComponentDriver::forwarder(config).await.unwrap();

    forwarder.send(logs_payload("[{\"message\":\"rotate\"}]")).await;
    forwarder
        .wait_until(|| intake.count() >= 1, || "one logs request".into())
        .await;
    publisher.publish("second-key".to_string());
    // The forwarder stops on its own only once the intake accepts the payload.
    forwarder.shutdown().await.unwrap();

    let received = intake.received();
    assert_eq!(Some("first-key"), received[0].header("dd-api-key"));
    assert_eq!(Some("second-key"), received.last().unwrap().header("dd-api-key"));
}

/// The configuration can change after the endpoint is resolved and before the forwarder builds.
#[tokio::test]
async fn an_additional_intake_keeps_its_startup_key_when_the_live_key_is_unusable() {
    for unusable in ["", "two\nlines"] {
        let primary = Intake::failing(StatusCode::OK, 0).await;
        let additional = Intake::failing(StatusCode::OK, 0).await;
        let config = DatadogLogsForwarderConfiguration {
            additional_destinations: vec![AdditionalLogsDestination {
                startup_api_key: "startup-key".to_string(),
                api_key: Live::new_fixed(unusable.to_string()),
                ..additional_destination(&additional.endpoint, true)
            }],
            ..logs_configuration(primary.endpoint.clone())
        };
        let forwarder = TestComponentDriver::forwarder(config).await.unwrap();

        forwarder.send(logs_payload("[{\"message\":\"startup\"}]")).await;
        forwarder.shutdown().await.unwrap();

        let received = additional.received();
        assert_eq!(1, received.len(), "{unusable:?}");
        assert_eq!(Some("startup-key"), received[0].header("dd-api-key"), "{unusable:?}");
    }
}

/// A bad live key must not fail the build, which would also stop the primary intake.
#[tokio::test]
async fn the_failover_region_keeps_its_startup_key_when_the_live_key_is_unusable() {
    let primary = Intake::failing(StatusCode::OK, 0).await;
    let failover = Intake::failing(StatusCode::OK, 0).await;
    let state = LogsFailoverState {
        enabled: true,
        failover_logs: true,
    };
    let config = DatadogLogsForwarderConfiguration {
        failover_destination: Some(LogsFailoverDestination {
            startup_api_key: "startup-key".to_string(),
            api_key: Live::new_fixed("two\nlines".to_string()),
            ..failover_destination(&failover.endpoint, Live::new_fixed(state))
        }),
        ..logs_configuration(primary.endpoint.clone())
    };
    let forwarder = TestComponentDriver::forwarder(config).await.unwrap();

    forwarder.send(mrf_payload("[{\"message\":\"startup\"}]")).await;
    forwarder.shutdown().await.unwrap();

    let received = failover.received();
    assert_eq!(1, received.len());
    assert_eq!(Some("startup-key"), received[0].header("dd-api-key"));
}

/// A payload that the forwarder accepted before the shutdown is delivered.
#[tokio::test]
async fn accepted_payloads_are_delivered_at_shutdown() {
    let intake = Intake::failing(StatusCode::OK, 0).await;
    let forwarder = TestComponentDriver::forwarder(logs_configuration(intake.endpoint.clone()))
        .await
        .unwrap();

    for _ in 0..5 {
        forwarder.send(logs_payload("[{\"message\":\"flush me\"}]")).await;
    }
    forwarder.shutdown().await.unwrap();

    assert_eq!(5, intake.count());
}

/// While the intake fails, the forwarder keeps retrying after its input closes, until the shutdown timeout of the
/// topology halts it. The Agent stops when `logs_config.stop_grace_period` ends instead, so this test pins a
/// difference from the Agent.
#[tokio::test]
async fn retries_go_on_after_the_input_closes_until_the_shutdown_timeout() {
    let intake = Intake::failing(StatusCode::SERVICE_UNAVAILABLE, usize::MAX).await;
    let shutdown_timeout = Duration::from_millis(600);
    let config = DatadogLogsForwarderConfiguration {
        backoff: LogsBackoffConfiguration {
            base: Duration::from_millis(50),
            factor: 1.0,
            max: Duration::from_millis(100),
            ..fast_backoff()
        },
        ..logs_configuration(intake.endpoint.clone())
    };
    let forwarder = TestComponentDriver::options()
        .with_shutdown_timeout(shutdown_timeout)
        .forwarder(config)
        .await
        .unwrap();

    forwarder.send(logs_payload("[{\"message\":\"stalled\"}]")).await;
    forwarder
        .wait_until(|| intake.count() >= 1, || "one logs request".into())
        .await;
    let shutdown_at = Instant::now();
    let result = forwarder.shutdown().await;
    let shutdown_took = shutdown_at.elapsed();

    assert!(result.is_err(), "the forwarder stopped on its own");
    assert!(shutdown_took >= shutdown_timeout, "{shutdown_took:?}");
    let retries_after_shutdown = intake
        .received()
        .iter()
        .filter(|request| request.at > shutdown_at)
        .count();
    assert!(
        retries_after_shutdown >= 2,
        "{retries_after_shutdown} retries after the shutdown started"
    );
}

/// An outage of the primary intake doesn't hold up the other reliable intake, and the primary intake gets only the
/// payloads that its destination could hold.
#[tokio::test]
async fn a_reliable_intake_gets_every_payload_during_an_outage_of_the_primary_intake() {
    const PAYLOADS: usize = 40;

    let primary_healthy = Arc::new(AtomicBool::new(false));
    let primary = Intake::recovering(&primary_healthy).await;
    let secondary = Intake::failing(StatusCode::OK, 0).await;
    let config = DatadogLogsForwarderConfiguration {
        additional_destinations: vec![additional_destination(&secondary.endpoint, true)],
        ..logs_configuration(primary.endpoint.clone())
    };
    let send_slots = config.max_concurrent_sends;
    let forwarder = TestComponentDriver::forwarder(config).await.unwrap();

    // A second attempt shows that the primary destination is retrying.
    forwarder.send(logs_payload(&numbered_body(0))).await;
    forwarder
        .wait_until(|| primary.count() >= 2, || "a retry to the primary intake".into())
        .await;
    for number in 1..PAYLOADS {
        forwarder.send(logs_payload(&numbered_body(number))).await;
    }
    forwarder
        .wait_until(
            || secondary.count() == PAYLOADS,
            || format!("{PAYLOADS} requests to the secondary intake, got {}", secondary.count()),
        )
        .await;

    primary_healthy.store(true, SeqCst);
    forwarder.shutdown().await.unwrap();

    let sent = (0..PAYLOADS)
        .map(|number| Bytes::from(numbered_body(number)))
        .collect::<BTreeSet<_>>();
    assert_eq!(sent, secondary.bodies());
    assert_eq!(PAYLOADS, secondary.count(), "each payload is sent once");
    let primary_bodies = primary.bodies();
    assert!(primary_bodies.is_subset(&sent));
    assert!(primary_bodies.contains(numbered_body(0).as_bytes()));
    let held = DESTINATION_QUEUE_CAPACITY..=DESTINATION_QUEUE_CAPACITY + send_slots;
    assert!(
        held.contains(&primary_bodies.len()),
        "{} payloads",
        primary_bodies.len()
    );

    for request in primary.received() {
        assert_eq!(Some("logs-api-key"), request.header("dd-api-key"));
    }
    for request in secondary.received() {
        assert_eq!(Some("additional-api-key"), request.header("dd-api-key"));
    }
}

/// A failing unreliable intake gets each payload once, and doesn't hold up the primary intake.
#[tokio::test]
async fn an_unreliable_intake_gets_no_retries() {
    const PAYLOADS: usize = 5;

    let recorder = TestRecorder::default();
    let _recorder_guard = metrics::set_default_local_recorder(&recorder);
    let primary = Intake::failing(StatusCode::OK, 0).await;
    let unreliable = Intake::failing(StatusCode::SERVICE_UNAVAILABLE, usize::MAX).await;
    let config = DatadogLogsForwarderConfiguration {
        additional_destinations: vec![additional_destination(&unreliable.endpoint, false)],
        ..logs_configuration(primary.endpoint.clone())
    };
    let forwarder = TestComponentDriver::forwarder(config).await.unwrap();

    // These payloads fit in the queue of the unreliable destination, so it loses none before it sends them.
    for number in 0..PAYLOADS {
        forwarder.send(logs_payload(&numbered_body(number))).await;
    }
    // A retry would keep the forwarder from stopping, because the intake never recovers.
    forwarder.shutdown().await.unwrap();

    assert_eq!(PAYLOADS, primary.count());
    assert_eq!(PAYLOADS, unreliable.count(), "one attempt for each payload");
    assert_eq!(PAYLOADS, unreliable.bodies().len());
    let dropped = recorder.counter((
        "component_events_dropped_total",
        &[
            ("component_id", "test"),
            ("component_type", "forwarder"),
            ("intentional", "false"),
            ("drop_reason", "http_failure"),
        ],
    ));
    assert_eq!(Some(PAYLOADS as u64), dropped);
}

/// While the only reliable intake fails, the forwarder stops taking payloads, and an unreliable intake that works gets
/// none of the payloads that wait.
#[tokio::test]
async fn an_outage_of_the_only_reliable_intake_also_holds_up_an_unreliable_intake() {
    let primary_healthy = Arc::new(AtomicBool::new(false));
    let primary = Intake::recovering(&primary_healthy).await;
    let unreliable = Intake::failing(StatusCode::OK, 0).await;
    let config = DatadogLogsForwarderConfiguration {
        additional_destinations: vec![additional_destination(&unreliable.endpoint, false)],
        ..logs_configuration(primary.endpoint.clone())
    };
    let forwarder = TestComponentDriver::forwarder(config).await.unwrap();

    // The primary destination accepts the first payload before it knows about the outage.
    forwarder.send(logs_payload(&numbered_body(0))).await;
    forwarder
        .wait_until(
            || primary.count() >= 2 && unreliable.count() == 1,
            || "a retry to the primary intake, and a request to the unreliable one".into(),
        )
        .await;

    forwarder.send(logs_payload(&numbered_body(1))).await;
    let attempts = primary.count();
    forwarder
        .wait_until(|| primary.count() >= attempts + 3, || "more retries".into())
        .await;
    assert_eq!(1, unreliable.count(), "the second payload waits for the primary intake");
    assert_eq!(1, primary.bodies().len());

    primary_healthy.store(true, SeqCst);
    forwarder.shutdown().await.unwrap();
    assert_eq!(2, unreliable.count());
    assert_eq!(2, primary.bodies().len());
}

/// The failover region gets the payloads marked for it, and only while the failover is active.
#[tokio::test]
async fn the_failover_region_follows_the_live_failover_settings() {
    let primary = Intake::failing(StatusCode::OK, 0).await;
    let failover = Intake::failing(StatusCode::OK, 0).await;
    let active = LogsFailoverState {
        enabled: true,
        failover_logs: true,
    };
    let inactive = LogsFailoverState {
        enabled: true,
        failover_logs: false,
    };
    let (mut publisher, source) = live::channel(inactive.clone());
    let config = DatadogLogsForwarderConfiguration {
        failover_destination: Some(failover_destination(&failover.endpoint, source.live(|state| state))),
        ..logs_configuration(primary.endpoint.clone())
    };
    let forwarder = TestComponentDriver::forwarder(config).await.unwrap();

    // The worker is done with the first payload when the primary intake gets the second one.
    forwarder.send(mrf_payload(&numbered_body(0))).await;
    forwarder.send(logs_payload(&numbered_body(1))).await;
    forwarder
        .wait_until(|| primary.count() == 2, || "two requests to the primary intake".into())
        .await;

    publisher.publish(active);
    forwarder.send(logs_payload(&numbered_body(2))).await;
    forwarder.send(mrf_payload(&numbered_body(3))).await;
    forwarder
        .wait_until(|| failover.count() == 1, || "a request to the failover region".into())
        .await;

    publisher.publish(inactive);
    forwarder.send(mrf_payload(&numbered_body(4))).await;
    forwarder.shutdown().await.unwrap();

    assert_eq!(5, primary.bodies().len());
    let expected = Bytes::from(numbered_body(3));
    assert_eq!(BTreeSet::from([expected]), failover.bodies());
    for request in failover.received() {
        assert_eq!(Some("failover-api-key"), request.header("dd-api-key"));
    }
}

/// During an active failover, an outage of the primary region doesn't hold up the logs of the failover region, even
/// when payloads that can't go there are ahead of them.
#[tokio::test]
async fn the_failover_region_gets_logs_during_an_outage_of_the_primary_region() {
    let primary_healthy = Arc::new(AtomicBool::new(false));
    let primary = Intake::recovering(&primary_healthy).await;
    let failover = Intake::failing(StatusCode::OK, 0).await;
    let (mut publisher, source) = live::channel(LogsFailoverState {
        enabled: true,
        failover_logs: false,
    });
    let config = DatadogLogsForwarderConfiguration {
        failover_destination: Some(failover_destination(&failover.endpoint, source.live(|state| state))),
        ..logs_configuration(primary.endpoint.clone())
    };
    let forwarder = TestComponentDriver::forwarder(config).await.unwrap();

    forwarder.send(logs_payload(&numbered_body(0))).await;
    forwarder
        .wait_until(|| primary.count() >= 2, || "a retry to the primary intake".into())
        .await;
    // The worker holds the first of these payloads until the failover starts.
    forwarder.send(logs_payload(&numbered_body(1))).await;
    forwarder.send(mrf_payload(&numbered_body(2))).await;
    let attempts = primary.count();
    forwarder
        .wait_until(|| primary.count() >= attempts + 3, || "more retries".into())
        .await;
    assert_eq!(0, failover.count());

    publisher.publish(LogsFailoverState {
        enabled: true,
        failover_logs: true,
    });
    forwarder
        .wait_until(|| failover.count() == 1, || "a request to the failover region".into())
        .await;
    assert_eq!(numbered_body(2).as_bytes(), failover.received()[0].body.as_ref());

    primary_healthy.store(true, SeqCst);
    forwarder.shutdown().await.unwrap();
    assert_eq!(3, primary.bodies().len(), "the queue of the primary intake had room");
    assert_eq!(1, failover.count());
}

#[tokio::test]
async fn an_invalid_additional_destination_fails_the_build() {
    let config = DatadogLogsForwarderConfiguration {
        additional_destinations: vec![additional_destination("https://logs example.com", true)],
        ..logs_configuration("http://127.0.0.1:1".to_string())
    };

    assert!(TestComponentDriver::forwarder(config).await.is_err());
}

#[test]
fn memory_bounds_count_the_payloads_that_the_forwarder_holds() {
    for (additional, failover) in [(0, false), (1, false), (2, false), (0, true), (1, true)] {
        let config = DatadogLogsForwarderConfiguration {
            max_concurrent_sends: 3,
            max_payload_size: 2_000_000,
            additional_destinations: (0..additional)
                .map(|_| additional_destination("https://other.example.com", true))
                .collect(),
            failover_destination: failover
                .then(|| failover_destination("https://mrf.example.com", Live::new_fixed(Default::default()))),
            ..logs_configuration("https://logs.example.com".to_string())
        };

        let registry = ComponentRegistry::default();
        config.specify_bounds(&mut registry.bounds_builder(&SubsystemIdentifier::from_dotted("test")));
        let bounds = registry.as_bounds();

        // One payload that waits for a destination, and for each destination eight in the queue and three in flight,
        // each in flight with the start of its response body.
        let destinations = 1 + additional + usize::from(failover);
        let held = (1 + destinations * (DESTINATION_QUEUE_CAPACITY + 3)) * payload_buffer_size(config.max_payload_size)
            + destinations * 3 * MAX_RESPONSE_BODY_BYTES;
        assert_eq!(
            bounds.total_minimum_required_bytes() + held,
            bounds.total_firm_limit_bytes(),
            "{additional} additional destinations, failover region: {failover}"
        );
    }
}

#[test]
fn a_held_payload_takes_whole_buffer_chunks_and_one_more() {
    let chunks = |max_payload_size| payload_buffer_size(max_payload_size) / RB_BUFFER_CHUNK_SIZE;

    assert_eq!(1, chunks(0));
    assert_eq!(2, chunks(1011));
    assert_eq!(2, chunks(RB_BUFFER_CHUNK_SIZE));
    assert_eq!(3, chunks(RB_BUFFER_CHUNK_SIZE + 1));
}

#[test]
fn the_intake_uri_follows_the_api_version() {
    let v2 = logs_configuration("https://logs.example.com:8443/prefix".to_string());
    assert_eq!(
        "https://logs.example.com:8443/prefix/api/v2/logs",
        v2.intake_uri(&v2.endpoint).unwrap().to_string()
    );

    let v1 = DatadogLogsForwarderConfiguration {
        use_v2_api: false,
        ..logs_configuration("http://logs.example.com".to_string())
    };
    assert_eq!(
        "http://logs.example.com/v1/input",
        v1.intake_uri(&v1.endpoint).unwrap().to_string()
    );

    // Like the Agent, ADP adds the intake path to a prefix that ends with a slash as it is.
    let trailing_slash = logs_configuration("https://logs.example.com/prefix/".to_string());
    assert_eq!(
        "https://logs.example.com/prefix//api/v2/logs",
        trailing_slash.intake_uri(&trailing_slash.endpoint).unwrap().to_string()
    );

    let invalid = logs_configuration("https://logs example.com".to_string());
    assert!(invalid.intake_uri(&invalid.endpoint).is_err());
}

#[test]
fn the_http_client_uses_the_logs_transport_settings() {
    let config = DatadogLogsForwarderConfiguration {
        request_timeout: Duration::from_secs(3),
        http_protocol: ForwarderHttpProtocol::Http1,
        connection_reset_interval: Duration::from_secs(60),
        ..logs_configuration("https://logs.example.com".to_string())
    };

    let settings = config.http_client_settings(config.connection_reset_interval);
    assert_eq!(Some(Duration::from_secs(3)), settings.request_timeout);
    assert_eq!(ForwarderHttpProtocol::Http1, settings.http_protocol);
    assert_eq!(Duration::from_secs(60), settings.connection_reset_interval);

    // A zero timeout means no timeout, as in the Agent.
    let config = DatadogLogsForwarderConfiguration {
        request_timeout: Duration::ZERO,
        ..config
    };
    assert_eq!(None, config.http_client_settings(Duration::ZERO).request_timeout);
}
