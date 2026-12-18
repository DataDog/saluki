//! Shutdown tests for the final metrics flush through a whole topology.
//!
//! Each test runs a source, an aggregate transform, the Datadog metrics encoder, and the Datadog forwarder under
//! [`COMPONENT_STOP_TIMEOUTS`]. The aggregate transform flushes only at shutdown, so the final flush is the only data
//! that can reach the intake.
#![expect(clippy::disallowed_methods, reason = "Tests can use unbounded channels")]

use std::{
    collections::HashMap,
    num::NonZeroU64,
    path::Path,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use axum::{
    body::Bytes,
    http::{StatusCode, Uri},
    Router,
};
use saluki_common::sync::live::Live;
use saluki_core::{
    accounting::{ComponentRegistry, MemoryLimiter},
    components::{
        sources::{Source, SourceContext},
        test_util::PrebuiltSource,
    },
    data_model::event::{metric::Metric, Event, EventType},
    health::HealthRegistry,
    runtime::{state::ResourceRegistry, Supervisor, SupervisorError},
    topology::{OutputDefinition, TopologyBlueprint},
};
use saluki_error::GenericError;
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use super::DatadogForwarderConfiguration;
use crate::common::datadog::{
    endpoints::EndpointConfiguration,
    test_util::{
        datadog_metrics_configuration, forwarder_configuration, init_crypto_provider, COMPONENT_STOP_TIMEOUTS,
    },
};
use crate::transforms::{
    aggregate_context_snapshot_channel, AggregateConfiguration, AggregateContextSnapshotHandle, HistogramConfiguration,
};

const METRIC_NAME: &str = "adp.shutdown.final_flush";

/// Name of a metric that bypasses the aggregate transform, so that it reaches the intake before shutdown.
const WARMUP_NAME: &str = "adp.shutdown.warmup";

/// Synthetic key that skips API key validation.
fn api_key() -> String {
    "0".repeat(32)
}

#[tokio::test]
async fn final_flush_reaches_a_healthy_intake_before_shutdown_returns() {
    run_with_deadline(async {
        let mut intake = FakeIntake::start(IntakeMode::Accept).await;
        let topology = RunningTopology::start(&intake.url, None, vec![test_metric()], Vec::new()).await;
        topology.wait_for_metric().await;
        assert!(
            intake.take_series(METRIC_NAME).is_empty(),
            "only the final flush should send the metric"
        );

        let outcome = topology.shut_down().await;

        assert!(
            outcome.result.is_ok(),
            "no component should be halted: {:?}",
            outcome.result
        );
        // Neither the encoder's flush timeout nor the forwarder's grace should delay the delivery.
        let grace = forwarder_configuration().stop_timeout;
        assert!(outcome.elapsed < grace, "shutdown took {:?}", outcome.elapsed);
        assert_eq!(
            intake.take_series(METRIC_NAME),
            [IntakeMode::Accept],
            "the final flush should reach the intake before shutdown returns"
        );
    })
    .await;
}

#[tokio::test]
async fn final_flush_to_an_unresponsive_intake_is_persisted_and_replayed() {
    run_with_deadline(async {
        let storage = tempfile::tempdir().expect("temporary directory should be created");
        let mut intake = FakeIntake::start(IntakeMode::Hang).await;
        let topology = RunningTopology::start(&intake.url, Some(storage.path()), vec![test_metric()], Vec::new()).await;
        topology.wait_for_metric().await;

        let outcome = topology.shut_down().await;

        // The request stays in flight for the whole grace. The forwarder then cancels it and persists it.
        assert!(
            outcome.result.is_ok(),
            "no component should be halted: {:?}",
            outcome.result
        );
        let grace = forwarder_configuration().stop_timeout;
        assert!(outcome.elapsed >= grace, "shutdown took {:?}", outcome.elapsed);
        assert!(
            outcome.elapsed < COMPONENT_STOP_TIMEOUTS,
            "shutdown took {:?}",
            outcome.elapsed
        );
        assert_eq!(intake.take_series(METRIC_NAME), [IntakeMode::Hang]);

        assert_replayed(&mut intake, storage.path()).await;
    })
    .await;
}

#[tokio::test]
async fn final_flush_to_a_failing_intake_is_persisted_without_backoff_and_replayed() {
    run_with_deadline(async {
        let storage = tempfile::tempdir().expect("temporary directory should be created");
        let mut intake = FakeIntake::start(IntakeMode::Unavailable).await;
        let topology = RunningTopology::start(
            &intake.url,
            Some(storage.path()),
            vec![test_metric()],
            vec![Metric::counter(WARMUP_NAME, 1.0)],
        )
        .await;
        // The failed warm-up request opens the circuit breaker, with the default backoff of at least 2 seconds.
        intake.wait_for_series(WARMUP_NAME).await;
        // Lets the response reach the breaker before shutdown. The assertions below hold even if it doesn't.
        tokio::time::sleep(Duration::from_millis(200)).await;
        topology.wait_for_metric().await;

        let outcome = topology.shut_down().await;

        // The forwarder fails fast after input closes, so neither the backoff nor the grace delays it.
        assert!(
            outcome.result.is_ok(),
            "no component should be halted: {:?}",
            outcome.result
        );
        assert!(
            outcome.elapsed < Duration::from_secs(1),
            "shutdown took {:?}",
            outcome.elapsed
        );
        // The open breaker hands the final flush back unsent, unless the warm-up response was still on its way.
        let attempts = intake.take_series(METRIC_NAME);
        assert!(
            attempts.len() <= 1 && attempts.iter().all(|mode| *mode == IntakeMode::Unavailable),
            "{attempts:?}"
        );

        assert_replayed(&mut intake, storage.path()).await;
    })
    .await;
}

/// Runs a second topology on `storage_path` against a healthy intake, and asserts that it replays the persisted series.
async fn assert_replayed(intake: &mut FakeIntake, storage_path: &Path) {
    intake.set_mode(IntakeMode::Accept);
    let topology = RunningTopology::start(&intake.url, Some(storage_path), Vec::new(), Vec::new()).await;
    intake.wait_for_series(METRIC_NAME).await;

    let outcome = topology.shut_down().await;

    assert!(
        outcome.result.is_ok(),
        "no component should be halted: {:?}",
        outcome.result
    );
    assert_eq!(
        intake.take_series(METRIC_NAME),
        [IntakeMode::Accept],
        "the persisted series should be replayed once"
    );
}

async fn run_with_deadline(test: impl std::future::Future<Output = ()>) {
    tokio::time::timeout(Duration::from_secs(30), test)
        .await
        .expect("test should not hang");
}

fn test_metric() -> Metric {
    Metric::counter(METRIC_NAME, 1.0)
}

/// How the fake intake answers requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IntakeMode {
    Accept,
    Hang,
    Unavailable,
}

impl IntakeMode {
    const ALL: [Self; 3] = [Self::Accept, Self::Hang, Self::Unavailable];

    fn from_index(index: u8) -> Self {
        Self::ALL[usize::from(index)]
    }
}

/// An HTTP intake that records each request, with the mode that it was in when the request arrived.
///
/// The URL stays the same across modes, so a second forwarder finds the retry queue that the first one persisted.
struct FakeIntake {
    url: String,
    mode: Arc<AtomicU8>,
    requests: mpsc::UnboundedReceiver<(IntakeMode, Uri, Bytes)>,
    /// The mode at arrival, and the metric name, of each series request taken from `requests`.
    series: Vec<(IntakeMode, &'static str)>,
    server: JoinHandle<()>,
}

impl FakeIntake {
    async fn start(mode: IntakeMode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener should bind");
        let url = format!(
            "http://{}",
            listener.local_addr().expect("listener should have an address")
        );
        let mode = Arc::new(AtomicU8::new(mode as u8));
        let (requests_tx, requests) = mpsc::unbounded_channel();

        let handler_mode = Arc::clone(&mode);
        let app = Router::new().fallback(move |uri: Uri, body: Bytes| {
            let mode = IntakeMode::from_index(handler_mode.load(Ordering::SeqCst));
            let _ = requests_tx.send((mode, uri, body));
            async move {
                match mode {
                    IntakeMode::Accept => StatusCode::OK,
                    IntakeMode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
                    IntakeMode::Hang => std::future::pending().await,
                }
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.expect("server should run") });

        Self {
            url,
            mode,
            requests,
            series: Vec::new(),
            server,
        }
    }

    fn set_mode(&self, mode: IntakeMode) {
        self.mode.store(mode as u8, Ordering::SeqCst);
    }

    /// Returns the mode of each series request that carries `name`, received since the last call.
    fn take_series(&mut self, name: &str) -> Vec<IntakeMode> {
        while let Ok(request) = self.requests.try_recv() {
            self.record(request);
        }
        let (taken, kept) = std::mem::take(&mut self.series)
            .into_iter()
            .partition::<Vec<_>, _>(|(_, series_name)| *series_name == name);
        self.series = kept;
        taken.into_iter().map(|(mode, _)| mode).collect()
    }

    /// Waits until a series request that carries `name` arrives.
    async fn wait_for_series(&mut self, name: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !self.series.iter().any(|(_, series_name)| *series_name == name) {
                let request = self.requests.recv().await.expect("server should run");
                self.record(request);
            }
        })
        .await
        .unwrap_or_else(|_| panic!("a series request for {name} should reach the intake"));
    }

    fn record(&mut self, (mode, uri, body): (IntakeMode, Uri, Bytes)) {
        if !uri.path().contains("series") {
            return;
        }
        let body = zstd::stream::decode_all(body.as_ref()).expect("series body should decompress");
        for name in [METRIC_NAME, WARMUP_NAME] {
            if body.windows(name.len()).any(|window| window == name.as_bytes()) {
                self.series.push((mode, name));
            }
        }
    }
}

impl Drop for FakeIntake {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// A source that dispatches its metrics to the default output, and its warm-up metrics to the `warmup` output, and then
/// waits for shutdown.
struct MetricsSource {
    metrics: Vec<Metric>,
    warmup: Vec<Metric>,
}

#[async_trait]
impl Source for MetricsSource {
    async fn run(self: Box<Self>, mut context: SourceContext) -> Result<(), GenericError> {
        let shutdown = context.take_shutdown_handle();
        for metric in self.metrics {
            context.dispatcher().dispatch_one(Event::Metric(metric)).await?;
        }
        for metric in self.warmup {
            context
                .dispatcher()
                .dispatch_one_named("warmup", Event::Metric(metric))
                .await?;
        }
        shutdown.await;
        Ok(())
    }
}

struct ShutdownOutcome {
    result: Result<(), SupervisorError>,
    /// Time from the shutdown signal until the topology stopped.
    elapsed: Duration,
}

/// A topology of source, aggregate, Datadog metrics encoder, and Datadog forwarder.
///
/// A second encoder, with a short flush timeout, sends the warm-up metrics of the source to the same forwarder.
struct RunningTopology {
    shutdown_tx: oneshot::Sender<()>,
    task: JoinHandle<Result<(), SupervisorError>>,
    snapshots: AggregateContextSnapshotHandle,
}

impl RunningTopology {
    /// Starts a topology whose source dispatches `metrics` and `warmup`. The forwarder sends to `intake_url`. With a
    /// `storage_path`, it persists its retry queue there.
    async fn start(intake_url: &str, storage_path: Option<&Path>, metrics: Vec<Metric>, warmup: Vec<Metric>) -> Self {
        init_crypto_provider();

        let source = PrebuiltSource::new(
            Box::new(MetricsSource { metrics, warmup }),
            vec![
                OutputDefinition::default_output(EventType::Metric),
                OutputDefinition::named_output("warmup", EventType::Metric),
            ],
        );

        let (snapshots, context_snapshot_receiver) = aggregate_context_snapshot_channel();
        let aggregate = AggregateConfiguration {
            window_duration_seconds: NonZeroU64::new(10).expect("not zero"),
            // Longer than any test, so that only the final flush sends data.
            primary_flush_interval: Duration::from_secs(60),
            context_limit: 1_000,
            flush_open_windows: true,
            counter_expiry_seconds: None,
            hist_config: HistogramConfiguration::default(),
            origin_telemetry_enabled: false,
            context_snapshot_receiver,
        };

        let mut encoder = datadog_metrics_configuration();
        encoder.primary_endpoint = intake_url.to_string();
        let mut warmup_encoder = datadog_metrics_configuration();
        warmup_encoder.primary_endpoint = intake_url.to_string();
        warmup_encoder.flush_timeout = Duration::from_millis(10);

        let mut forwarder = forwarder_configuration();
        forwarder.endpoint = EndpointConfiguration::new(api_key(), intake_url.to_string(), HashMap::new());
        forwarder.skip_ssl_validation = true;
        // Requests in flight share the stop grace.
        forwarder.stop_wait_for_inflight = true;
        if let Some(storage_path) = storage_path {
            forwarder.retry.storage_path = storage_path.to_path_buf();
            forwarder.retry.storage_max_size_bytes = 10 * 1024 * 1024;
            forwarder.retry.storage_max_disk_ratio = 1.0;
        }
        let forwarder = DatadogForwarderConfiguration::new(
            forwarder,
            Live::new_fixed(api_key()),
            Live::new_fixed(HashMap::new()),
            Live::new_fixed(false),
        );

        let component_registry = ComponentRegistry::default();
        let mut blueprint = TopologyBlueprint::new("final_flush", &component_registry);
        blueprint
            .add_source("source", source)
            .expect("source should be accepted")
            .add_transform("aggregate", aggregate)
            .expect("aggregate should be accepted")
            .add_encoder("encoder", encoder)
            .expect("encoder should be accepted")
            .add_encoder("warmup_encoder", warmup_encoder)
            .expect("warm-up encoder should be accepted")
            .add_forwarder("forwarder", forwarder)
            .expect("forwarder should be accepted")
            .connect_components_in_order(["source", "aggregate", "encoder", "forwarder"])
            .expect("topology should connect")
            .connect_components_in_order(["source.warmup", "warmup_encoder", "forwarder"])
            .expect("warm-up path should connect");
        blueprint
            .with_shutdown_timeout(COMPONENT_STOP_TIMEOUTS)
            .with_health_registry(HealthRegistry::new())
            .with_memory_limiter(MemoryLimiter::noop())
            .with_resource_registry(ResourceRegistry::new())
            .with_ambient_worker_pool();

        let mut supervisor = Supervisor::new("final-flush").expect("supervisor should be created");
        supervisor.add_worker(blueprint);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let task = tokio::spawn(async move { supervisor.run_with_shutdown(shutdown_rx).await });

        Self {
            shutdown_tx,
            task,
            snapshots,
        }
    }

    /// Waits until the aggregate transform holds the test metric.
    async fn wait_for_metric(&self) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let snapshot = self.snapshots.snapshot().await.expect("aggregate should answer");
                if snapshot.iter().any(|entry| entry.context().name() == METRIC_NAME) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the aggregate transform should receive the metric");
    }

    async fn shut_down(self) -> ShutdownOutcome {
        let Self {
            shutdown_tx,
            task,
            snapshots,
        } = self;
        drop(snapshots);

        let started = Instant::now();
        shutdown_tx.send(()).expect("topology should still be running");
        let result = task.await.expect("topology task should not panic");
        ShutdownOutcome {
            result,
            elapsed: started.elapsed(),
        }
    }
}
