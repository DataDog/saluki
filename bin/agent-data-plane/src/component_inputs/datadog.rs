//! Inputs of the Datadog forwarders and metrics encoders.

use agent_data_plane_config::{
    domains::multi_region_failover,
    shared::{self, Secrets, SharedConfiguration},
    SalukiConfiguration,
};
use saluki_common::sync::live::{Live, LiveSource};
use saluki_components::{
    config::MrfConfiguration,
    encoders::{
        DatadogMetricsConfiguration, UseV3ApiConfig, UseV3ApiSeriesConfig, V3ApiConfig, V3ApiSettings, V3SeriesMode,
    },
    forwarders::{
        DatadogForwarderConfiguration, EndpointConfiguration, ForwarderConfiguration, ForwarderHttpProtocol,
        OpwMetricsConfiguration, OpwMetricsSettings, ProxyConfiguration, RetryConfiguration,
    },
};

/// Builds the forwarder settings shared by every Datadog intake forwarder.
pub(crate) fn forwarder_configuration(shared: &SharedConfiguration) -> ForwarderConfiguration {
    let endpoints = &shared.endpoints;
    let forwarder = &endpoints.forwarder;
    let proxy = &endpoints.proxy;
    let tls = &endpoints.tls;

    ForwarderConfiguration {
        endpoint_concurrency: forwarder.max_concurrent_requests,
        endpoint_concurrency_multiplier: forwarder.num_workers,
        request_timeout_secs: forwarder.timeout,
        endpoint_buffer_size: forwarder.high_prio_buffer_size,
        endpoint: EndpointConfiguration::new(
            endpoints.api_key.clone(),
            endpoints.primary_endpoint(),
            endpoints.additional_endpoints.clone(),
        ),
        retry: RetryConfiguration {
            backoff_factor: forwarder.backoff_factor,
            backoff_base: forwarder.backoff_base,
            backoff_max: forwarder.backoff_max,
            recovery_error_decrease_factor: forwarder.recovery_interval,
            recovery_reset: forwarder.recovery_reset,
            queue_max_size_bytes: forwarder.effective_retry_queue_max_size_bytes(),
            storage_max_size_bytes: forwarder.storage_max_size_in_bytes,
            flush_to_disk_mem_ratio: forwarder.flush_to_disk_mem_ratio,
            storage_path: forwarder.storage_path.clone(),
            run_path: shared.run_path.clone(),
            storage_max_disk_ratio: forwarder.storage_max_disk_ratio,
            outdated_file_in_days: forwarder.outdated_file_in_days,
            capacity_time_interval_secs: forwarder.retry_queue_capacity_time_interval_sec,
        },
        proxy: ProxyConfiguration {
            http: proxy.http.clone(),
            https: proxy.https.clone(),
            no_proxy: proxy.no_proxy.clone(),
            no_proxy_nonexact_match: proxy.no_proxy_nonexact_match,
            use_proxy_for_cloud_metadata: proxy.use_proxy_for_cloud_metadata,
        },
        opw_metrics: opw_metrics(endpoints),
        http_protocol: match forwarder.http_protocol {
            shared::ForwarderHttpProtocol::Auto => ForwarderHttpProtocol::Auto,
            shared::ForwarderHttpProtocol::Http1 => ForwarderHttpProtocol::Http1,
        },
        connection_reset_interval_secs: forwarder.connection_reset_interval,
        stop_wait_for_inflight: forwarder.stop_wait_for_inflight,
        v3_api: v3_api(&shared.metrics_encoding.v3_api),
        use_v3_api: use_v3_api(&shared.metrics_encoding),
        serializer_compressor_kind: endpoints.compression.compressor_kind.clone(),
        skip_ssl_validation: tls.skip_ssl_validation,
        sslkeylogfile: tls.sslkeylogfile.clone(),
        min_tls_version: tls.min_tls_version.clone(),
        tls_handshake_timeout: tls.handshake_timeout,
        allow_arbitrary_tags: endpoints.allow_arbitrary_tags,
        api_key_validation_interval_mins: forwarder.apikey_validation_interval,
        routing_targets: None,
    }
}

/// Builds the forwarder settings for the Datadog traces forwarder.
///
/// Traces and APM stats are routed independently of everything else the data plane sends: they go to
/// the trace intake and the additional endpoints configured for traces, and the metrics
/// alternate intakes don't apply to them. A configured `apm_config.api_key` replaces the primary traces endpoint's key
/// here, and never reaches the shared forwarder.
pub(crate) fn traces_forwarder_configuration(shared: &SharedConfiguration) -> ForwarderConfiguration {
    let endpoints = &shared.endpoints;

    let mut endpoint = EndpointConfiguration::new(
        endpoints.traces_api_key().to_string(),
        endpoints.traces_primary_endpoint(),
        endpoints.traces.additional_endpoints.clone(),
    );
    if endpoints.traces.api_key_override.is_some() {
        // An invalid key then names the setting to fix.
        endpoint = endpoint.with_api_key_setting("apm_config.api_key");
    }

    let mut config = ForwarderConfiguration {
        endpoint: if endpoints.traces.skip_main_endpoint {
            endpoint.without_primary()
        } else {
            endpoint
        },
        opw_metrics: OpwMetricsConfiguration::default(),
        ..forwarder_configuration(shared)
    };
    // The trace-agent resets its connections on `apm_config.connection_reset_interval` alone, so the shared
    // `forwarder_connection_reset_interval` doesn't apply to traces.
    config.connection_reset_interval_secs = endpoints.traces.connection_reset_interval.as_secs();
    // Sketch shadowing validates metrics payloads, which never reach this forwarder. Its workers would only add to the
    // forwarder's declared memory bounds.
    config.v3_api.sketches.shadow_sample_rate = 0.0;
    config
}

/// Returns the live key that traces and APM stats are sent under.
///
/// The traces forwarder, and the APM source's tracer flare and org propagation marker, follow this view in place of
/// `api_key`. While `apm_config.api_key` holds a usable key, the view holds that key, so a change to `api_key` doesn't
/// reach it. When the override goes away, the view holds `api_key` again at once. The other forwarders keep following
/// `api_key`.
pub(crate) fn traces_api_key(config: &LiveSource<SalukiConfiguration>) -> Live<String> {
    config
        .live(|config| &config.shared.endpoints)
        .map(|endpoints| endpoints.traces_api_key().to_string())
}

/// Builds the traces forwarder from the live configuration: its settings, and the live views its keys follow.
pub(crate) fn traces_datadog_forwarder(config: &LiveSource<SalukiConfiguration>) -> DatadogForwarderConfiguration {
    DatadogForwarderConfiguration::new(
        traces_forwarder_configuration(&config.load().shared),
        traces_api_key(config),
        config.live(|config| &config.shared.endpoints.traces.additional_endpoints),
        config.live(|config| &config.shared.secrets).map(Secrets::in_use),
    )
}

/// Builds the settings shared by every Datadog metrics encoder.
pub(crate) fn datadog_metrics_configuration(shared: &SharedConfiguration) -> DatadogMetricsConfiguration {
    let endpoints = &shared.endpoints;
    let metrics = &shared.metrics_encoding;

    DatadogMetricsConfiguration {
        max_metrics_per_payload: metrics.max_metrics_per_payload,
        max_payload_size: metrics.max_payload_size,
        max_uncompressed_payload_size: metrics.max_uncompressed_payload_size,
        max_series_payload_size: metrics.max_series_payload_size,
        max_series_uncompressed_payload_size: metrics.max_series_uncompressed_payload_size,
        max_series_points_per_payload: metrics.max_series_points_per_payload,
        flush_timeout: metrics.flush_timeout,
        compressor_kind: endpoints.compression.compressor_kind.clone(),
        zstd_compressor_level: endpoints.compression.effective_zstd_level(),
        use_v2_series_api: metrics.use_v2_series_api,
        log_payloads: metrics.log_payloads,
        additional_tags: None,
        v3_api: v3_api(&metrics.v3_api),
        use_v3_api: use_v3_api(metrics),
        opw_metrics: opw_metrics(endpoints),
        primary_endpoint: endpoints.primary_endpoint(),
        additional_endpoints: endpoints.additional_endpoints.clone(),
        routing: None,
    }
}

/// Builds the Multi-Region Failover settings.
pub(crate) fn mrf_configuration(mrf: &multi_region_failover::Domain) -> MrfConfiguration {
    MrfConfiguration::new(mrf.enabled, mrf.api_key.clone(), mrf.metrics_endpoint_url())
}

fn opw_metrics(endpoints: &shared::Endpoints) -> OpwMetricsConfiguration {
    OpwMetricsConfiguration {
        observability_pipelines_worker: alternate_metrics_intake(&endpoints.opw_intake),
        vector: alternate_metrics_intake(&endpoints.vector_intake),
    }
}

fn alternate_metrics_intake(intake: &shared::AltMetricsIntake) -> OpwMetricsSettings {
    OpwMetricsSettings {
        enabled: intake.enabled,
        url: intake.url.clone(),
        use_v3_series: intake.use_v3_series,
    }
}

fn v3_api(v3_api: &shared::V3ApiEncoding) -> V3ApiConfig {
    V3ApiConfig {
        sketches: V3ApiSettings {
            endpoints: v3_api.sketches.endpoints.clone(),
            max_compressed_payload_size: v3_api.sketches.max_compressed_payload_size,
            max_uncompressed_payload_size: v3_api.sketches.max_uncompressed_payload_size,
            max_points_per_payload: v3_api.sketches.max_points_per_payload,
            beta_route: v3_api.sketches.beta_route.clone(),
            shadow_sample_rate: v3_api.sketches.shadow_sample_rate,
            shadow_sites: v3_api.sketches.shadow_sites.clone(),
        },
        compression_level: v3_api.compression_level,
    }
}

fn use_v3_api(metrics: &shared::MetricsEncoding) -> UseV3ApiConfig {
    UseV3ApiConfig {
        series: UseV3ApiSeriesConfig {
            enabled: v3_series_mode(metrics.v3_series_mode),
            endpoints: metrics
                .v3_series_endpoint_modes
                .iter()
                .map(|(endpoint, mode)| (endpoint.clone(), v3_series_mode(*mode)))
                .collect(),
        },
    }
}

fn v3_series_mode(mode: shared::V3SeriesMode) -> V3SeriesMode {
    match mode {
        shared::V3SeriesMode::Enabled => V3SeriesMode::Enabled,
        shared::V3SeriesMode::Disabled => V3SeriesMode::Disabled,
        shared::V3SeriesMode::DatadogOnly => V3SeriesMode::DatadogOnly,
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, path::PathBuf, time::Duration};

    use agent_data_plane_config::{
        shared::{
            AltMetricsIntake, AltTracesIntake, Compression, Endpoints, Forwarder, MetricsEncoding, Proxy,
            RedactedApiKey, Tls, TracesIntake, V3ApiEncoding, V3ApiSettings as ModelV3ApiSettings,
        },
        ConfigValue, SalukiConfiguration,
    };
    use saluki_common::sync::live::{channel, LivePublisher, LiveSource};

    use super::*;

    /// Returns shared configuration in which every value the adapters copy is distinct from its default and from the
    /// other values of its type.
    fn distinct_shared_configuration() -> SharedConfiguration {
        SharedConfiguration {
            endpoints: Endpoints {
                api_key: "primary-key".to_string(),
                site: ConfigValue::explicit("datadoghq.eu".to_string()),
                dd_url: ConfigValue::defaulted("https://app.datadoghq.com".to_string()),
                additional_endpoints: HashMap::from([(
                    "https://additional.example.com".to_string(),
                    vec!["additional-key".to_string()],
                )]),
                allow_arbitrary_tags: true,
                proxy: Proxy {
                    http: "http://http-proxy.example.com".to_string(),
                    https: "http://https-proxy.example.com".to_string(),
                    no_proxy: vec!["no-proxy.example.com".to_string()],
                    no_proxy_nonexact_match: true,
                    use_proxy_for_cloud_metadata: false,
                },
                tls: Tls {
                    skip_ssl_validation: true,
                    min_tls_version: "tlsv1.3".to_string(),
                    sslkeylogfile: "/keys.log".to_string(),
                    handshake_timeout: Duration::from_secs(21),
                },
                compression: Compression {
                    compressor_kind: "gzip".to_string(),
                    adp_zstd_level: ConfigValue::defaulted(3),
                    agent_zstd_level: ConfigValue::explicit(9),
                },
                forwarder: Forwarder {
                    apikey_validation_interval: 22,
                    backoff_base: 1.5,
                    backoff_factor: 2.5,
                    backoff_max: 3.5,
                    connection_reset_interval: 23,
                    flush_to_disk_mem_ratio: 0.25,
                    high_prio_buffer_size: 24,
                    http_protocol: shared::ForwarderHttpProtocol::Http1,
                    max_concurrent_requests: 25,
                    num_workers: 26,
                    outdated_file_in_days: 27,
                    recovery_interval: 28,
                    recovery_reset: true,
                    retry_queue_capacity_time_interval_sec: 29,
                    retry_queue_max_size: ConfigValue::explicit(30),
                    retry_queue_payloads_max_size: ConfigValue::defaulted(31),
                    stop_timeout: Duration::from_secs(32),
                    stop_wait_for_inflight: true,
                    storage_max_disk_ratio: 0.75,
                    storage_max_size_in_bytes: 33,
                    storage_path: PathBuf::from("/storage"),
                    timeout: 34,
                },
                opw_intake: AltMetricsIntake {
                    enabled: true,
                    url: "https://opw.example.com".to_string(),
                    use_v3_series: true,
                },
                vector_intake: AltMetricsIntake {
                    enabled: false,
                    url: "https://vector.example.com".to_string(),
                    use_v3_series: false,
                },
                traces: TracesIntake {
                    apm_dd_url: "https://apm.example.com".to_string(),
                    api_key_override: Some(RedactedApiKey::new("apm-key".to_string())),
                    additional_endpoints: HashMap::from([(
                        "https://apm-additional.example.com".to_string(),
                        vec!["apm-additional-key".to_string()],
                    )]),
                    opw_intake: AltTracesIntake {
                        enabled: false,
                        url: "https://traces-opw.example.com".to_string(),
                    },
                    vector_intake: AltTracesIntake {
                        enabled: false,
                        url: "https://traces-vector.example.com".to_string(),
                    },
                    skip_main_endpoint: false,
                    connection_reset_interval: Duration::from_secs(57),
                },
            },
            metrics_encoding: MetricsEncoding {
                flush_timeout: Duration::from_millis(41),
                max_metrics_per_payload: 42,
                max_payload_size: 43,
                max_series_payload_size: 44,
                max_series_points_per_payload: 45,
                max_series_uncompressed_payload_size: 46,
                max_uncompressed_payload_size: 47,
                use_v2_series_api: true,
                log_payloads: true,
                v3_api: V3ApiEncoding {
                    sketches: ModelV3ApiSettings {
                        endpoints: vec!["https://sketches.example.com".to_string()],
                        max_compressed_payload_size: 49,
                        max_uncompressed_payload_size: 50,
                        max_points_per_payload: 51,
                        beta_route: "/custom/sketches".to_string(),
                        shadow_sample_rate: 0.52,
                        shadow_sites: vec!["us3.datadoghq.com".to_string()],
                    },
                    compression_level: 48,
                },
                v3_series_mode: shared::V3SeriesMode::Enabled,
                v3_series_endpoint_modes: HashMap::from([
                    ("https://v2.example.com".to_string(), shared::V3SeriesMode::Disabled),
                    (
                        "https://datadog.example.com".to_string(),
                        shared::V3SeriesMode::DatadogOnly,
                    ),
                ]),
                ..Default::default()
            },
            run_path: Some(PathBuf::from("/run")),
            ..Default::default()
        }
    }

    fn expected_opw_metrics() -> OpwMetricsConfiguration {
        OpwMetricsConfiguration {
            observability_pipelines_worker: OpwMetricsSettings {
                enabled: true,
                url: "https://opw.example.com".to_string(),
                use_v3_series: true,
            },
            vector: OpwMetricsSettings {
                enabled: false,
                url: "https://vector.example.com".to_string(),
                use_v3_series: false,
            },
        }
    }

    fn expected_v3_api() -> V3ApiConfig {
        V3ApiConfig {
            sketches: V3ApiSettings {
                endpoints: vec!["https://sketches.example.com".to_string()],
                max_compressed_payload_size: 49,
                max_uncompressed_payload_size: 50,
                max_points_per_payload: 51,
                beta_route: "/custom/sketches".to_string(),
                shadow_sample_rate: 0.52,
                shadow_sites: vec!["us3.datadoghq.com".to_string()],
            },
            compression_level: 48,
        }
    }

    fn expected_use_v3_api() -> UseV3ApiConfig {
        UseV3ApiConfig {
            series: UseV3ApiSeriesConfig {
                enabled: V3SeriesMode::Enabled,
                endpoints: HashMap::from([
                    ("https://v2.example.com".to_string(), V3SeriesMode::Disabled),
                    ("https://datadog.example.com".to_string(), V3SeriesMode::DatadogOnly),
                ]),
            },
        }
    }

    #[test]
    fn forwarder_configuration_comes_from_resolved_configuration() {
        let config = forwarder_configuration(&distinct_shared_configuration());

        assert_eq!(25, config.endpoint_concurrency);
        assert_eq!(26, config.endpoint_concurrency_multiplier);
        assert_eq!(34, config.request_timeout_secs);
        assert_eq!(24, config.endpoint_buffer_size);
        // The primary endpoint comes from the explicit site, because `dd_url` is only at its default.
        assert_eq!(
            EndpointConfiguration::new(
                "primary-key".to_string(),
                "https://app.datadoghq.eu".to_string(),
                HashMap::from([(
                    "https://additional.example.com".to_string(),
                    vec!["additional-key".to_string()],
                )]),
            ),
            config.endpoint
        );
        assert_eq!(expected_opw_metrics(), config.opw_metrics);
        assert_eq!(ForwarderHttpProtocol::Http1, config.http_protocol);
        assert_eq!(23, config.connection_reset_interval_secs);
        assert!(config.stop_wait_for_inflight);
        assert_eq!(expected_v3_api(), config.v3_api);
        assert_eq!(expected_use_v3_api(), config.use_v3_api);
        assert_eq!("gzip", config.serializer_compressor_kind);
        assert!(config.skip_ssl_validation);
        assert_eq!("/keys.log", config.sslkeylogfile);
        assert_eq!("tlsv1.3", config.min_tls_version);
        assert_eq!(Duration::from_secs(21), config.tls_handshake_timeout);
        assert!(config.allow_arbitrary_tags);
        assert_eq!(22, config.api_key_validation_interval_mins);
        assert!(config.routing_targets.is_none());
    }

    #[test]
    fn traces_forwarder_configuration_routes_traces_independently() {
        let shared = distinct_shared_configuration();
        let config = traces_forwarder_configuration(&shared);

        // The traces intake, API key, and additional endpoints replace the shared ones.
        assert_eq!(
            EndpointConfiguration::new(
                "apm-key".to_string(),
                "https://apm.example.com".to_string(),
                HashMap::from([(
                    "https://apm-additional.example.com".to_string(),
                    vec!["apm-additional-key".to_string()],
                )]),
            )
            .with_api_key_setting("apm_config.api_key"),
            config.endpoint
        );
        // Alternate metrics intakes and sketch shadowing never apply to traces.
        assert_eq!(OpwMetricsConfiguration::default(), config.opw_metrics);
        assert_eq!(0.0, config.v3_api.sketches.shadow_sample_rate);
        assert_eq!(
            0.52,
            forwarder_configuration(&shared).v3_api.sketches.shadow_sample_rate
        );
        assert!(config.routing_targets.is_none());

        // Traces reset connections on their own interval, not the shared forwarder's.
        assert_eq!(57, config.connection_reset_interval_secs);
        assert_eq!(23, forwarder_configuration(&shared).connection_reset_interval_secs);

        // Everything else is the shared forwarder configuration.
        let expected = forwarder_configuration(&shared);
        assert_eq!(expected.endpoint_concurrency, config.endpoint_concurrency);
        assert_eq!(expected.request_timeout_secs, config.request_timeout_secs);
        assert_eq!(expected.retry.storage_path, config.retry.storage_path);
        assert_eq!(expected.proxy.https, config.proxy.https);
        assert_eq!(expected.min_tls_version, config.min_tls_version);
    }

    #[test]
    fn traces_forwarder_configuration_can_skip_the_main_endpoint() {
        let mut shared = distinct_shared_configuration();
        shared.endpoints.traces.skip_main_endpoint = true;

        let endpoint = EndpointConfiguration::new(
            "apm-key".to_string(),
            "https://apm.example.com".to_string(),
            HashMap::from([(
                "https://apm-additional.example.com".to_string(),
                vec!["apm-additional-key".to_string()],
            )]),
        )
        .with_api_key_setting("apm_config.api_key")
        .without_primary();
        assert_eq!(endpoint, traces_forwarder_configuration(&shared).endpoint);
        // The shared forwarder keeps sending to its primary endpoint.
        assert!(forwarder_configuration(&shared).endpoint != endpoint);
    }

    #[test]
    fn the_shared_forwarder_ignores_the_traces_intake() {
        let config = forwarder_configuration(&distinct_shared_configuration());

        assert_eq!(
            EndpointConfiguration::new(
                "primary-key".to_string(),
                "https://app.datadoghq.eu".to_string(),
                HashMap::from([(
                    "https://additional.example.com".to_string(),
                    vec!["additional-key".to_string()],
                )]),
            ),
            config.endpoint
        );
    }

    #[test]
    fn traces_use_the_api_key_when_no_override_is_configured() {
        let mut shared = distinct_shared_configuration();
        shared.endpoints.traces.api_key_override = None;

        assert_eq!(
            EndpointConfiguration::new(
                "primary-key".to_string(),
                "https://apm.example.com".to_string(),
                HashMap::from([(
                    "https://apm-additional.example.com".to_string(),
                    vec!["apm-additional-key".to_string()],
                )]),
            ),
            traces_forwarder_configuration(&shared).endpoint
        );
    }

    #[test]
    fn the_traces_override_leaves_the_shared_forwarder_and_additional_endpoints_alone() {
        let shared = distinct_shared_configuration();
        let shared_endpoint = forwarder_configuration(&shared).endpoint;
        let traces_endpoint = traces_forwarder_configuration(&shared).endpoint;

        // The key the metrics, logs, and events forwarder presents is still `api_key`.
        assert_eq!(
            EndpointConfiguration::new(
                "primary-key".to_string(),
                "https://app.datadoghq.eu".to_string(),
                shared.endpoints.additional_endpoints.clone(),
            ),
            shared_endpoint
        );
        // The override replaces the key of the primary traces endpoint only. Additional endpoints keep their own keys.
        assert_eq!(
            EndpointConfiguration::new(
                "apm-key".to_string(),
                "https://apm.example.com".to_string(),
                shared.endpoints.traces.additional_endpoints.clone(),
            )
            .with_api_key_setting("apm_config.api_key"),
            traces_endpoint
        );
    }

    /// Returns a live source of a configuration with the given keys, and the publisher that replaces it.
    fn live_endpoints(
        api_key: &str, api_key_override: Option<&str>,
    ) -> (LivePublisher<SalukiConfiguration>, LiveSource<SalukiConfiguration>) {
        channel(configuration_with_keys(api_key, api_key_override))
    }

    fn configuration_with_keys(api_key: &str, api_key_override: Option<&str>) -> SalukiConfiguration {
        let mut config = SalukiConfiguration::default();
        config.shared.endpoints.api_key = api_key.to_string();
        config.shared.endpoints.traces.api_key_override =
            api_key_override.map(|key| RedactedApiKey::new(key.to_string()));
        config
    }

    async fn is_pending<T>(view: &mut Live<T>) -> bool
    where
        T: Clone + PartialEq + 'static,
    {
        tokio::time::timeout(Duration::from_millis(50), view.changed())
            .await
            .is_err()
    }

    #[tokio::test]
    async fn a_live_api_key_change_does_not_reach_the_traces_key_while_the_override_is_configured() {
        let (mut publisher, source) = live_endpoints("core-key", Some("apm-key"));
        let mut traces = traces_api_key(&source);
        let mut shared = source.live(|config| &config.shared.endpoints.api_key);
        assert_eq!("apm-key", traces.as_str());

        publisher.publish(configuration_with_keys("rotated-key", Some("apm-key")));

        // The other forwarders still follow `api_key`, and the traces forwarder doesn't.
        assert_eq!("rotated-key", shared.changed().await);
        assert!(is_pending(&mut traces).await);
        assert_eq!("apm-key", traces.as_str());
    }

    #[tokio::test]
    async fn a_live_api_key_change_reaches_the_traces_key_without_an_override() {
        let (mut publisher, source) = live_endpoints("core-key", None);
        let mut traces = traces_api_key(&source);
        assert_eq!("core-key", traces.as_str());

        publisher.publish(configuration_with_keys("rotated-key", None));

        assert_eq!("rotated-key", traces.changed().await);
    }

    #[tokio::test]
    async fn the_traces_forwarder_follows_the_override_and_then_the_api_key() {
        // This builds the traces forwarder as `run` does, so it fails if the forwarder follows `api_key` alone.
        let (mut publisher, source) = live_endpoints("core-key", Some("apm-key"));
        let forwarder = traces_datadog_forwarder(&source);
        let mut key = forwarder
            .primary_api_key_view()
            .expect("the traces key is a required view");
        assert_eq!("apm-key", key.as_str());

        // A change to `api_key` doesn't reach traces while the override is set.
        publisher.publish(configuration_with_keys("rotated-key", Some("apm-key")));
        assert!(is_pending(&mut key).await);
        assert_eq!("apm-key", key.as_str());

        // A change to the override does.
        publisher.publish(configuration_with_keys("rotated-key", Some("rotated-apm-key")));
        assert_eq!("rotated-apm-key", key.changed().await);

        // Without the override, the forwarder follows `api_key` again at once.
        publisher.publish(configuration_with_keys("rotated-key", None));
        assert_eq!("rotated-key", key.changed().await);
        publisher.publish(configuration_with_keys("final-key", None));
        assert_eq!("final-key", key.changed().await);

        // The endpoint the forwarder starts with holds the effective key and the setting it came from.
        let (_, source) = live_endpoints("core-key", Some("apm-key"));
        assert_eq!(
            traces_forwarder_configuration(&source.load().shared).endpoint,
            EndpointConfiguration::new(
                "apm-key".to_string(),
                source.load().shared.endpoints.traces_primary_endpoint(),
                HashMap::new(),
            )
            .with_api_key_setting("apm_config.api_key")
        );
    }

    #[tokio::test]
    async fn the_apm_source_key_follows_the_traces_key_and_the_shared_forwarder_keeps_the_api_key() {
        let (mut publisher, source) = live_endpoints("core-key", Some("apm-key"));
        let mut apm_source_key = traces_api_key(&source);
        let mut shared = source.live(|config| &config.shared.endpoints.api_key);
        assert_eq!("apm-key", apm_source_key.as_str());

        publisher.publish(configuration_with_keys("rotated-key", Some("rotated-apm-key")));

        assert_eq!("rotated-apm-key", apm_source_key.changed().await);
        assert_eq!("rotated-key", shared.changed().await);
    }

    #[test]
    fn retry_configuration_comes_from_resolved_configuration() {
        let retry = forwarder_configuration(&distinct_shared_configuration()).retry;

        assert_eq!(2.5, retry.backoff_factor);
        assert_eq!(1.5, retry.backoff_base);
        assert_eq!(3.5, retry.backoff_max);
        assert_eq!(28, retry.recovery_error_decrease_factor);
        assert!(retry.recovery_reset);
        // Only the deprecated size is explicit, so it wins, scaled from payloads to bytes.
        assert_eq!(30 * shared::MAX_PAYLOAD_SIZE_BYTES, retry.queue_max_size_bytes);
        assert_eq!(33, retry.storage_max_size_bytes);
        assert_eq!(0.25, retry.flush_to_disk_mem_ratio);
        assert_eq!(PathBuf::from("/storage"), retry.storage_path);
        assert_eq!(Some(PathBuf::from("/run")), retry.run_path);
        assert_eq!(0.75, retry.storage_max_disk_ratio);
        assert_eq!(27, retry.outdated_file_in_days);
        assert_eq!(29, retry.capacity_time_interval_secs);
    }

    #[test]
    fn proxy_configuration_comes_from_resolved_configuration() {
        let proxy = forwarder_configuration(&distinct_shared_configuration()).proxy;

        assert_eq!("http://http-proxy.example.com", proxy.http);
        assert_eq!("http://https-proxy.example.com", proxy.https);
        assert_eq!(vec!["no-proxy.example.com".to_string()], proxy.no_proxy);
        assert!(proxy.no_proxy_nonexact_match);
        assert!(!proxy.use_proxy_for_cloud_metadata);
    }

    #[test]
    fn forwarder_http_protocol_maps_every_variant() {
        for (configured, expected) in [
            (shared::ForwarderHttpProtocol::Auto, ForwarderHttpProtocol::Auto),
            (shared::ForwarderHttpProtocol::Http1, ForwarderHttpProtocol::Http1),
        ] {
            let mut shared = distinct_shared_configuration();
            shared.endpoints.forwarder.http_protocol = configured;

            assert_eq!(
                expected,
                forwarder_configuration(&shared).http_protocol,
                "{configured:?}"
            );
        }
    }

    #[test]
    fn v3_series_mode_maps_every_variant() {
        for (configured, expected) in [
            (shared::V3SeriesMode::Enabled, V3SeriesMode::Enabled),
            (shared::V3SeriesMode::Disabled, V3SeriesMode::Disabled),
            (shared::V3SeriesMode::DatadogOnly, V3SeriesMode::DatadogOnly),
        ] {
            assert_eq!(expected, v3_series_mode(configured), "{configured:?}");
        }
    }

    #[test]
    fn datadog_metrics_configuration_comes_from_resolved_configuration() {
        let config = datadog_metrics_configuration(&distinct_shared_configuration());

        assert_eq!(42, config.max_metrics_per_payload);
        assert_eq!(43, config.max_payload_size);
        assert_eq!(47, config.max_uncompressed_payload_size);
        assert_eq!(44, config.max_series_payload_size);
        assert_eq!(46, config.max_series_uncompressed_payload_size);
        assert_eq!(45, config.max_series_points_per_payload);
        assert_eq!(Duration::from_millis(41), config.flush_timeout);
        assert_eq!("gzip", config.compressor_kind);
        // The Agent's level is explicit and ADP's is not, so the Agent's level applies.
        assert_eq!(9, config.zstd_compressor_level);
        assert!(config.use_v2_series_api);
        assert!(config.log_payloads);
        assert!(config.additional_tags.is_none());
        assert_eq!(expected_v3_api(), config.v3_api);
        assert_eq!(expected_use_v3_api(), config.use_v3_api);
        assert_eq!(expected_opw_metrics(), config.opw_metrics);
        assert_eq!("https://app.datadoghq.eu", config.primary_endpoint);
        assert_eq!(
            HashMap::from([(
                "https://additional.example.com".to_string(),
                vec!["additional-key".to_string()],
            )]),
            config.additional_endpoints
        );
        assert!(config.routing.is_none());
    }

    #[test]
    fn mrf_configuration_comes_from_resolved_configuration() {
        let mrf = multi_region_failover::Domain {
            enabled: true,
            api_key: Some("mrf-api-key".to_string()),
            site: Some("datadoghq.eu".to_string()),
            ..Default::default()
        };
        let config = mrf_configuration(&mrf);

        assert!(config.is_enabled());
        assert_eq!(Some("mrf-api-key"), config.api_key());
        assert_eq!(Some("https://app.mrf.datadoghq.eu"), config.metrics_endpoint_url());
    }
}
