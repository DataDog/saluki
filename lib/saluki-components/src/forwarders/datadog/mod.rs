use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use http::Uri;
use saluki_common::buf::FrozenChunkedBytesBuffer;
use saluki_common::sync::live::Live;
use saluki_core::accounting::{MemoryBounds, MemoryBoundsBuilder, UsageExpr};
use saluki_core::{
    components::{forwarders::*, BuildContext},
    data_model::payload::{PayloadMetadata, PayloadType},
    observability::ComponentMetricsExt as _,
};
use saluki_error::{ErrorContext as _, GenericError};
use saluki_metrics::MetricsBuilder;
use stringtheory::MetaString;
use tokio::select;
use tracing::debug;

use crate::common::datadog::{
    api_key::{ApiKeyView, LiveApiKeys},
    config::ForwarderConfiguration,
    endpoints::{EndpointResolution, EndpointRoute, SingleDestination},
    io::{LiveForwarderConfiguration, TransactionForwarder, ENDPOINT_CHANNEL_CAPACITY},
    protocol::MetricsPayloadInfo,
    routing::{MetricsRoutingTargets, RoutingTargetCatalog},
    sketch_shadow::SketchShadowMetadata,
    telemetry::ComponentTelemetry,
    transaction::{Metadata, Transaction},
    validation::ValidationReadiness,
    DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT, DEFAULT_SERIALIZER_COMPRESSED_SIZE_LIMIT, METRICS_SERIES_V3_BETA_PATH,
    METRICS_SERIES_V3_PATH, METRICS_SKETCHES_V3_PATH,
};

/// Datadog forwarder.
///
/// Forwards Datadog-specific payloads to the Datadog platform. Handles the standard Datadog Agent configuration,
/// in terms of specifying additional endpoints, adding the necessary HTTP request headers for authentication,
/// identification, and more.
pub struct DatadogForwarderConfiguration {
    /// Forwarder configuration settings.
    ///
    /// See [`ForwarderConfiguration`] for more information about the available settings.
    forwarder_config: ForwarderConfiguration,

    /// Live views the endpoints take their API keys from.
    api_keys: LiveApiKeys,

    /// Whether secret resolution might replace a rejected API key, which the retry policy's gate reads.
    secrets_in_use: Live<bool>,
}

impl DatadogForwarderConfiguration {
    /// Creates a new `DatadogForwarderConfiguration` that forwards to the endpoints of `forwarder`.
    ///
    /// `api_key` and `additional_endpoints` are the live views the endpoints take their API keys from, so that a key an
    /// operator rotates while the process runs reaches the next request. `secrets_in_use` is the live view the retry
    /// policy's gate reads to decide whether a rejected key is worth retrying.
    pub fn new(
        forwarder: ForwarderConfiguration, api_key: Live<String>,
        additional_endpoints: Live<HashMap<String, Vec<String>>>, secrets_in_use: Live<bool>,
    ) -> Self {
        Self {
            forwarder_config: forwarder,
            api_keys: LiveApiKeys {
                primary: Some(ApiKeyView::Required(api_key)),
                additional: Some(additional_endpoints),
            },
            secrets_in_use,
        }
    }

    /// Creates a new `DatadogForwarderConfiguration` that forwards to a single endpoint override.
    ///
    /// The override replaces the endpoints of `forwarder` entirely, and `api_key_view` is the live view its key comes
    /// from. Multi-Region Failover needs this: it has its own key, not the primary one, and configuration can leave
    /// that key unset. `secrets_in_use` serves the same purpose as in [`new`](Self::new): it decides whether the
    /// override's rejected key is worth retrying.
    pub fn for_endpoint_override(
        forwarder: ForwarderConfiguration, dd_url: String, api_key: String, api_key_view: Live<Option<String>>,
        secrets_in_use: Live<bool>,
    ) -> Self {
        let destination = SingleDestination {
            url: dd_url,
            api_key,
            accepts_v3_metrics: true,
            resolution: EndpointResolution::Datadog,
        };

        Self::for_single_destination(forwarder, &destination, api_key_view, secrets_in_use)
    }

    /// Creates a new `DatadogForwarderConfiguration` that forwards to a single endpoint override, used exactly as
    /// provided.
    ///
    /// This is the same as [`for_endpoint_override`](Self::for_endpoint_override), except for how requests reach
    /// `dd_url`. The forwarder doesn't add a version prefix to its host, or derive a signal-specific intake host from
    /// it. Every request goes to the host and base path of `dd_url`, as the trace-agent sends traces and APM stats.
    pub fn for_exact_endpoint_override(
        forwarder: ForwarderConfiguration, dd_url: String, api_key: String, api_key_view: Live<Option<String>>,
        secrets_in_use: Live<bool>,
    ) -> Self {
        let destination = SingleDestination {
            url: dd_url,
            api_key,
            accepts_v3_metrics: true,
            resolution: EndpointResolution::Exact,
        };

        Self::for_single_destination(forwarder, &destination, api_key_view, secrets_in_use)
    }

    fn for_single_destination(
        forwarder: ForwarderConfiguration, destination: &SingleDestination, api_key_view: Live<Option<String>>,
        secrets_in_use: Live<bool>,
    ) -> Self {
        Self {
            forwarder_config: forwarder.for_single_destination(destination),
            api_keys: LiveApiKeys {
                primary: Some(ApiKeyView::Optional(api_key_view)),
                additional: None,
            },
            secrets_in_use,
        }
    }

    /// Sets the routing targets that metrics payloads sent to this forwarder may be addressed to.
    ///
    /// Every encoder that addresses its payloads with [`MetricsRoutingTargets`] must share this catalog, and the catalog
    /// must be built from the same endpoint configuration as this forwarder. Without a catalog, a payload addressed to
    /// specific targets reaches no endpoint.
    pub fn with_routing_targets(mut self, routing_targets: Arc<RoutingTargetCatalog>) -> Self {
        self.forwarder_config.routing_targets = Some(routing_targets);
        self
    }
}

#[async_trait]
impl ForwarderBuilder for DatadogForwarderConfiguration {
    fn input_payload_type(&self) -> PayloadType {
        PayloadType::Http
    }

    async fn build(&self, context: BuildContext) -> Result<Box<dyn Forwarder + Send>, GenericError> {
        let metrics_builder = MetricsBuilder::from_component_context(context.component_context());
        let telemetry = ComponentTelemetry::from_builder(&metrics_builder);
        let forwarder = TransactionForwarder::from_config(
            context.component_context().clone(),
            self.forwarder_config.clone(),
            LiveForwarderConfiguration {
                api_keys: self.api_keys.clone(),
                secrets_in_use: self.secrets_in_use.clone(),
            },
            get_dd_endpoint_name,
            telemetry.clone(),
            metrics_builder,
        )?;

        Ok(Box::new(Datadog { forwarder }))
    }
}

impl MemoryBounds for DatadogForwarderConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder
            .minimum()
            .with_single_value::<Datadog>("component struct")
            .with_array::<Transaction<FrozenChunkedBytesBuffer>>("requests channel", 8);

        builder
            .firm()
            // TODO: This is a little wonky because we're accounting for the firm bound portion of connected encoders here, as this
            // is the only place where we can calculate how many requests we'll hold on to in memory, which is what ultimately influences
            // the firm usage.
            //
            // We're also cheating by knowing what the largest possible payload is that we'll potentially see, based on the limits on the
            // Datadog encoders. This won't necessarily hold up for future sources/encoders, but is good enough for now.
            .with_expr(UsageExpr::sum(
                "in-flight requests",
                UsageExpr::config(
                    "forwarder_retry_queue_payloads_max_size",
                    self.forwarder_config.retry.queue_max_size_bytes as usize,
                ),
                UsageExpr::product(
                    "high priority queue",
                    UsageExpr::config(
                        "forwarder_high_prio_buffer_size",
                        self.forwarder_config.endpoint_buffer_size,
                    ),
                    // TODO: The default compressed size limit just so happens to be the biggest one we currently default with on our side,
                    // but it's not clear that this will always be the case.
                    UsageExpr::constant("maximum compressed payload size", DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT),
                ),
            ));

        // Count the same eligible workers used for dispatch, including separate additional API keys.
        let Ok(endpoints) = self.forwarder_config.build_routable_endpoints() else {
            return;
        };
        let has_metrics_primary = endpoints
            .iter()
            .any(|endpoint| endpoint.route() == EndpointRoute::MetricsPrimary);
        let shadow_endpoint_count = endpoints
            .iter()
            .filter(|endpoint| {
                self.forwarder_config
                    .endpoint_supports_sketch_shadow(endpoint, has_metrics_primary)
            })
            .count();
        if shadow_endpoint_count != 0 {
            // Shadow workers run with a reduced configuration, so size them from that configuration.
            let shadow_config = self.forwarder_config.for_sketch_shadow();
            let request_slots = shadow_config
                .endpoint_buffer_size
                .saturating_add(ENDPOINT_CHANNEL_CAPACITY)
                .saturating_add(shadow_config.effective_endpoint_concurrency());
            let per_endpoint_bytes = (shadow_config.retry.queue_max_size_bytes as usize)
                .saturating_add(request_slots.saturating_mul(DEFAULT_SERIALIZER_COMPRESSED_SIZE_LIMIT));
            builder.firm().with_fixed_amount(
                "sketch shadow queues and in-flight payloads",
                shadow_endpoint_count.saturating_mul(per_endpoint_bytes),
            );
        }
    }
}

pub struct Datadog {
    forwarder: TransactionForwarder<FrozenChunkedBytesBuffer>,
}

#[async_trait]
impl Forwarder for Datadog {
    async fn run(mut self: Box<Self>, mut context: ForwarderContext) -> Result<(), GenericError> {
        let Self { forwarder } = *self;

        let mut health = context.take_health_handle();

        // Both of these calls spawn supervised children of this component. When this run-future returns, the children
        // stop, and their drain has a time limit.
        let mut validation = forwarder
            .api_key_validator()
            .error_context("Failed to create API key validation client.")?
            .spawn();
        let forwarder = forwarder.spawn();

        debug!("Datadog forwarder started.");

        loop {
            select! {
                _ = health.live() => continue,
                readiness = validation.wait_for_change() => match readiness {
                    ValidationReadiness::Ready => health.mark_ready(),
                    ValidationReadiness::NotReady => health.mark_not_ready(),
                },
                maybe_payload = context.payloads().next() => match maybe_payload {
                    Some(payload) => if let Some(http_payload) = payload.try_into_http_payload() {
                        let (payload_meta, request) = http_payload.into_parts();
                        let transaction_meta = transaction_metadata_from_payload_metadata(&payload_meta);
                        let transaction = Transaction::from_original(transaction_meta, request);

                        forwarder.send_transaction(transaction).await?;
                    }
                    None => break,
                },
            }
        }

        // Start the forwarder's drain. Dropping `validation` stops API key validation the same way. This component does
        // not wait for either of them here. But this component does not finish until its children finish. The shutdown
        // timeout of the component bounds this wait.
        forwarder.shutdown();
        drop(validation);

        debug!("Datadog forwarder stopped.");

        Ok(())
    }
}

fn transaction_metadata_from_payload_metadata(payload_meta: &PayloadMetadata) -> Metadata {
    let mut transaction_meta =
        Metadata::from_event_and_data_point_count(payload_meta.event_count(), payload_meta.data_point_count());
    transaction_meta.sketch_shadow = payload_meta.get::<SketchShadowMetadata>().cloned();
    if transaction_meta
        .sketch_shadow
        .as_ref()
        .is_some_and(|shadow| shadow.is_shadow)
    {
        // Validation copies must not count as delivered or dropped metric data.
        transaction_meta.event_count = 0;
        transaction_meta.data_point_count = 0;
    }
    transaction_meta.payload_info = payload_meta.get::<MetricsPayloadInfo>().copied();
    transaction_meta.metrics_routing_targets = payload_meta.get::<Arc<MetricsRoutingTargets>>().cloned();
    transaction_meta
}

fn get_dd_endpoint_name(uri: &Uri) -> Option<MetaString> {
    match uri.path() {
        "/api/v2/logs" => Some(MetaString::from_static("logs_v2")),
        "/api/v1/series" => Some(MetaString::from_static("series_v1")),
        "/api/v2/series" => Some(MetaString::from_static("series_v2")),
        METRICS_SERIES_V3_PATH => Some(MetaString::from_static("series_v3")),
        METRICS_SERIES_V3_BETA_PATH => Some(MetaString::from_static("series_v3beta")),
        "/api/beta/sketches" => Some(MetaString::from_static("sketches_v2")),
        METRICS_SKETCHES_V3_PATH => Some(MetaString::from_static("sketches_v3")),
        "/api/intake/metrics/v3beta/sketches" => Some(MetaString::from_static("sketches_v3beta")),
        "/api/v1/check_run" => Some(MetaString::from_static("check_run_v1")),
        "/api/v1/events_batch" => Some(MetaString::from_static("events_batch_v1")),
        "/api/v0.2/traces" => Some(MetaString::from_static("traces_v0.2")),
        "/api/v0.2/stats" => Some(MetaString::from_static("stats_v0.2")),
        _ => None,
    }
}

#[cfg(test)]
mod shutdown_tests;

#[cfg(test)]
mod tests {
    use saluki_core::runtime::test_util::TestSupervisor;

    use super::*;
    use crate::common::datadog::{
        api_key::ApiKeyRefresher,
        sketch_shadow::SketchShadowDestination,
        test_util::{forwarder_configuration, LiveConfiguration, LiveRoot},
    };

    #[test]
    fn dd_endpoint_names_map_from_request_path() {
        // Each intake path maps to the telemetry endpoint name the forwarder tags transactions with; the query and
        // authority are ignored (only the path matters), and unknown paths map to `None`.
        let cases: [(Uri, Option<&str>); 13] = [
            (Uri::from_static("/api/v2/logs"), Some("logs_v2")),
            (Uri::from_static("/api/v1/series"), Some("series_v1")),
            (Uri::from_static("/api/v2/series"), Some("series_v2")),
            (Uri::from_static(METRICS_SERIES_V3_PATH), Some("series_v3")),
            (Uri::from_static(METRICS_SERIES_V3_BETA_PATH), Some("series_v3beta")),
            (Uri::from_static("/api/beta/sketches"), Some("sketches_v2")),
            (Uri::from_static(METRICS_SKETCHES_V3_PATH), Some("sketches_v3")),
            (Uri::from_static("/api/v1/check_run"), Some("check_run_v1")),
            (Uri::from_static("/api/v1/events_batch"), Some("events_batch_v1")),
            (Uri::from_static("/api/v0.2/traces"), Some("traces_v0.2")),
            (Uri::from_static("/api/v0.2/stats"), Some("stats_v0.2")),
            (
                Uri::from_static("https://app.datadoghq.com/api/v2/series"),
                Some("series_v2"),
            ),
            (Uri::from_static("/api/v1/unknown"), None),
        ];

        for (uri, expected) in cases {
            assert_eq!(
                expected,
                get_dd_endpoint_name(&uri).as_deref(),
                "get_dd_endpoint_name({})",
                uri.path()
            );
        }
    }

    #[test]
    fn transaction_metadata_carries_counts_and_metrics_payload_info() {
        // A non-metrics payload propagates the counts and leaves metrics metadata unset.
        let payload_meta = PayloadMetadata::from_event_and_data_point_count(3, 11);
        let transaction_meta = transaction_metadata_from_payload_metadata(&payload_meta);
        assert_eq!(3, transaction_meta.event_count);
        assert_eq!(11, transaction_meta.data_point_count);
        assert_eq!(None, transaction_meta.payload_info);
        assert_eq!(None, transaction_meta.metrics_routing_targets);

        // A metrics payload preserves protocol info and shares routing through dispatch and transaction clones.
        let catalog = RoutingTargetCatalog::new("https://primary.example.com", &HashMap::new()).unwrap();
        let routing_targets = Arc::new(MetricsRoutingTargets::new(catalog.select(|_| true)));
        let payload_meta = PayloadMetadata::from_event_and_data_point_count(2, 7)
            .with(MetricsPayloadInfo::v3_series())
            .with(Arc::clone(&routing_targets));
        let transaction_meta = transaction_metadata_from_payload_metadata(&payload_meta);
        assert_eq!(2, transaction_meta.event_count);
        assert_eq!(7, transaction_meta.data_point_count);
        assert_eq!(Some(MetricsPayloadInfo::v3_series()), transaction_meta.payload_info);
        assert!(Arc::ptr_eq(
            transaction_meta.metrics_routing_targets.as_ref().unwrap(),
            &routing_targets
        ));
        let cloned_meta = transaction_meta.clone();
        assert!(Arc::ptr_eq(
            cloned_meta.metrics_routing_targets.as_ref().unwrap(),
            &routing_targets
        ));

        for is_shadow in [false, true] {
            let payload_meta = PayloadMetadata::from_event_and_data_point_count(2, 7).with(SketchShadowMetadata {
                sampled_destinations: vec![SketchShadowDestination {
                    configured_endpoint: Arc::from("https://primary.example.com"),
                    batch_id: "batch-id".parse().unwrap(),
                }]
                .into(),
                request_index: 1,
                request_count: 3,
                is_shadow,
            });
            let transaction_meta = transaction_metadata_from_payload_metadata(&payload_meta);
            assert_eq!(
                (transaction_meta.event_count, transaction_meta.data_point_count),
                if is_shadow { (0, 0) } else { (2, 7) },
            );
            assert_eq!((payload_meta.event_count(), payload_meta.data_point_count()), (2, 7));
            let shadow = transaction_meta.sketch_shadow.unwrap();
            assert_eq!(
                (shadow.is_shadow, shadow.request_index, shadow.request_count),
                (is_shadow, 1, 3)
            );
            assert_eq!(shadow.batch_id("https://primary.example.com").unwrap(), "batch-id");
        }
    }

    #[tokio::test]
    async fn primary_v3_sketches_and_additional_shadow_pairs_reach_only_their_destinations() {
        use axum::{
            body::Bytes,
            http::{HeaderMap, StatusCode},
            routing::post,
            Router,
        };
        use saluki_core::{
            components::test_util::TestComponentDriver,
            data_model::event::{metric::Metric, Event},
        };
        use tokio::{net::TcpListener, sync::mpsc};

        use crate::common::datadog::{
            endpoints::EndpointConfiguration, protocol::V3Mode, test_util::datadog_metrics_configuration,
            METRICS_SKETCHES_PATH,
        };

        const PRIMARY: &str = "http://app.datadoghq.com";
        const ADDITIONAL: &str = "http://app.datadoghq.eu";
        const BETA: &str = "/api/intake/metrics/v3beta/sketches";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let (requests_tx, mut requests_rx) = mpsc::unbounded_channel();
        let app = Router::new().fallback(post(move |uri: Uri, headers: HeaderMap, _: Bytes| {
            requests_tx.send((uri, headers)).unwrap();
            async { StatusCode::OK }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let _ = saluki_tls::initialize_default_crypto_provider();
        let live = LiveConfiguration::new(LiveRoot {
            api_key: "0".repeat(32), // Synthetic key skips API-key validation.
            additional_endpoints: HashMap::from([(ADDITIONAL.into(), vec!["0".repeat(32)])]),
            ..Default::default()
        });
        let mut metrics = datadog_metrics_configuration();
        metrics.primary_endpoint = PRIMARY.into();
        metrics.additional_endpoints = live.source.load().additional_endpoints.clone();
        metrics.use_v3_api.sketches.enabled = V3Mode::Disabled;
        let sketches = &mut metrics.v3_api.sketches;
        sketches.endpoints = vec![PRIMARY.into()];
        sketches.shadow_sites = vec!["datadoghq.com".into(), "datadoghq.eu".into()];
        sketches.shadow_sample_rate = 1.0;
        sketches.beta_route = BETA.into();
        let mut forwarder = forwarder_configuration();
        forwarder.endpoint =
            EndpointConfiguration::new("0".repeat(32), PRIMARY.into(), metrics.additional_endpoints.clone());
        forwarder.proxy.http = proxy;
        forwarder.skip_ssl_validation = true;
        forwarder.v3_api = metrics.v3_api.clone();
        forwarder.use_v3_api = metrics.use_v3_api.clone();
        let forwarder_config = DatadogForwarderConfiguration::new(
            forwarder,
            live.source.live(|root| &root.api_key),
            live.source.live(|root| &root.additional_endpoints),
            live.source.live(|root| &root.secrets_in_use),
        );
        let (encoder, mut output) = TestComponentDriver::encoder(metrics).await.unwrap();
        encoder
            .send_events([Event::Metric(Metric::distribution("mixed.sketch", [(123, 4.0)]))])
            .await;
        let (result, payloads) = tokio::join!(encoder.shutdown(), output.collect());
        result.unwrap();
        let forwarder = TestComponentDriver::forwarder(forwarder_config).await.unwrap();
        for payload in payloads {
            forwarder.send(payload).await;
        }
        forwarder
            .wait_until(|| requests_rx.len() >= 3, || "three sketch requests".into())
            .await;
        forwarder.shutdown().await.unwrap();
        server.abort();
        let mut received: Vec<_> = std::iter::from_fn(|| requests_rx.try_recv().ok()).collect();
        assert_eq!(received.len(), 3, "no extra requests");
        received.sort_by(|a, b| a.0.path().cmp(b.0.path()));

        let correlation = |headers: &HeaderMap| {
            ["X-Metrics-Request-ID", "X-Metrics-Request-Seq", "X-Metrics-Request-Len"]
                .map(|key| headers.get(key).cloned())
        };
        let baseline = correlation(&received[0].1);
        assert!(baseline.iter().all(Option::is_some));
        // Primary gets only authoritative V3; the additional endpoint gets the correlated V2/V3beta pair.
        for ((uri, headers), (path, site, expected)) in received.iter().zip([
            (METRICS_SKETCHES_PATH, ".datadoghq.eu", baseline.clone()),
            (METRICS_SKETCHES_V3_PATH, ".datadoghq.com", [None, None, None]),
            (BETA, ".datadoghq.eu", baseline),
        ]) {
            assert_eq!(uri.path(), path);
            assert!(uri.host().unwrap().ends_with(site));
            assert_eq!(correlation(headers), expected);
        }
    }

    #[tokio::test]
    async fn an_endpoint_override_follows_the_failover_key_and_not_the_primary_one() {
        let mut live_config = LiveRoot {
            api_key: "primary-api-key".to_string(),
            override_api_key: Some("mrf-api-key".to_string()),
            ..LiveRoot::default()
        };
        let mut live = LiveConfiguration::new(live_config.clone());

        let config = DatadogForwarderConfiguration::for_endpoint_override(
            forwarder_configuration(),
            "http://mrf.example.test".to_string(),
            "mrf-api-key".to_string(),
            live.source.live(|root| &root.override_api_key),
            live.source.live(|root| &root.secrets_in_use),
        );

        let endpoints = config
            .forwarder_config
            .build_routable_endpoints()
            .expect("endpoint should resolve");
        assert_eq!(endpoints.len(), 1);
        assert_eq!("mrf-api-key", &*endpoints[0].endpoint().api_key());

        let refresher = ApiKeyRefresher::new(&endpoints, &config.api_keys)
            .expect("the destination should follow the failover view");

        // The refresher spawns on the ambient supervisor, and the supervisor is what keeps it running for the rest of
        // the test.
        let supervisor = TestSupervisor::start("test_forwarder").await;
        supervisor.scope(async move { refresher.spawn() }).await;

        // Rotate the primary key first: the override does not follow it.
        live_config.api_key = "rotated-primary-api-key".to_string();
        live.publisher.publish(live_config.clone());

        live_config.override_api_key = Some("rotated-mrf-api-key".to_string());
        live.publisher.publish(live_config);

        let endpoint = endpoints[0].endpoint();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while &*endpoint.api_key() != "rotated-mrf-api-key" {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the endpoint override should follow the failover key");
    }

    #[tokio::test]
    async fn an_exact_endpoint_override_sends_traces_and_stats_to_the_url_as_provided() {
        use axum::{
            body::Bytes,
            http::{HeaderMap, StatusCode},
            routing::post,
            Router,
        };
        use saluki_common::buf::FrozenChunkedBytesBuffer;
        use saluki_core::{
            components::test_util::TestComponentDriver,
            data_model::payload::{HttpPayload, Payload},
        };
        use tokio::{net::TcpListener, sync::mpsc};

        use crate::common::datadog::endpoints::EndpointConfiguration;

        // The fake key skips API key validation, so the forwarder sends only the payloads.
        let mrf_api_key = "0".repeat(32);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let (requests_tx, mut requests_rx) = mpsc::unbounded_channel();
        let app = Router::new().fallback(post(move |uri: Uri, headers: HeaderMap, _: Bytes| {
            requests_tx.send((uri, headers)).unwrap();
            async { StatusCode::OK }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let _ = saluki_tls::initialize_default_crypto_provider();

        // The forwarder sends to each URL exactly as given. The `app.mrf` URL with a base path tells the exact handling
        // apart from the Datadog resolution, which would send it to a derived intake host and drop the base path. The
        // other two URLs would reach the same place under either resolution.
        for (dd_url, expected_base) in [
            (
                "http://trace.agent.mrf.datadoghq.eu",
                "http://trace.agent.mrf.datadoghq.eu",
            ),
            (
                "http://app.mrf.datadoghq.eu/prefix/",
                "http://app.mrf.datadoghq.eu/prefix",
            ),
            ("http://proxy.example.com:8443", "http://proxy.example.com:8443"),
        ] {
            let live = LiveConfiguration::new(LiveRoot {
                api_key: "primary-api-key".to_string(),
                override_api_key: Some(mrf_api_key.clone()),
                ..LiveRoot::default()
            });
            let mut forwarder = forwarder_configuration();
            forwarder.endpoint = EndpointConfiguration::new(
                "primary-api-key".to_string(),
                "http://trace.agent.datadoghq.com".to_string(),
                HashMap::from([(
                    "http://trace.agent.datadoghq.eu".to_string(),
                    vec!["additional-api-key".to_string()],
                )]),
            );
            forwarder.proxy.http = proxy.clone();
            forwarder.skip_ssl_validation = true;
            let config = DatadogForwarderConfiguration::for_exact_endpoint_override(
                forwarder,
                dd_url.to_string(),
                mrf_api_key.clone(),
                live.source.live(|root| &root.override_api_key),
                live.source.live(|root| &root.secrets_in_use),
            );

            let forwarder = TestComponentDriver::forwarder(config).await.unwrap();
            for path in ["/api/v0.2/traces", "/api/v0.2/stats"] {
                let request = http::Request::builder()
                    .method("POST")
                    .uri(path)
                    .body(FrozenChunkedBytesBuffer::from(Bytes::from_static(b"payload")))
                    .unwrap();
                let payload = HttpPayload::new(PayloadMetadata::from_event_count(1), request);
                forwarder.send(Payload::Http(payload)).await;
            }
            forwarder
                .wait_until(|| requests_rx.len() >= 2, || format!("two requests for {dd_url}"))
                .await;
            forwarder.shutdown().await.unwrap();

            let mut received: Vec<_> = std::iter::from_fn(|| requests_rx.try_recv().ok()).collect();
            received.sort_by(|a, b| a.0.path().cmp(b.0.path()));
            let received: Vec<_> = received
                .iter()
                .map(|(uri, headers)| (uri.to_string(), headers.get("dd-api-key").cloned()))
                .collect();
            let expected: Vec<_> = ["/api/v0.2/stats", "/api/v0.2/traces"]
                .map(|path| (format!("{expected_base}{path}"), Some(mrf_api_key.parse().unwrap())))
                .into();
            assert_eq!(expected, received, "{dd_url}");
        }

        server.abort();
    }
}
