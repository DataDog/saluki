//! Shared fixtures and payload helpers for the Datadog component tests.
//!
//! The fixtures state the values a translated Agent configuration carries when nothing is configured, so a test only
//! has to state what it is actually varying. They copy those defaults by hand, so they can drift from the schema.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use http_body_util::BodyExt as _;
use rand::{
    distr::{Alphanumeric, SampleString as _},
    rngs::StdRng,
    SeedableRng as _,
};
use saluki_common::sync::live::{self, LivePublisher, LiveSource};
use saluki_core::data_model::payload::Payload;
use tracing::debug;

use super::api_key::{ApiKeyView, LiveApiKeys};
use super::config::{ForwarderConfiguration, ForwarderHttpProtocol, OpwMetricsConfiguration};
use super::endpoints::EndpointConfiguration;
use super::protocol::{UseV3ApiConfig, V3ApiConfig, V3ApiSettings, V3Mode, V3RoutingConfig};
use super::proxy::ProxyConfiguration;
use super::retry::RetryConfiguration;
use crate::encoders::DatadogMetricsConfiguration;

/// Initializes the process-wide TLS state that HTTPS clients are built with: the default crypto provider and the
/// platform root certificates.
///
/// Both can be initialized only once per process, so every test that builds an HTTPS client calls this rather than
/// initializing them itself.
pub(crate) fn init_tls() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        init_crypto_provider();
        saluki_tls::load_platform_root_certificates().expect("failed to load platform root certificates");
    });
}

/// Initializes the default TLS crypto provider, as application bootstrap does, but not the platform root certificates.
///
/// Tests that build only clients with their own root store, such as plaintext clients with an empty store, call this
/// rather than [`init_tls`], so they don't depend on the certificates of the host. Without the provider, a FIPS build
/// falls back to one whose cipher suites aren't all FIPS-approved, and the HTTP clients refuse to build.
pub(crate) fn init_crypto_provider() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            match saluki_tls::initialize_default_crypto_provider() {
                Ok(()) => {}
                Err(e) if rustls::crypto::CryptoProvider::get_default().is_some() => {
                    debug!(error = %e, "TLS crypto provider was initialized by another test.");
                }
                Err(e) => panic!("failed to initialize TLS crypto provider: {e}"),
            }
        }
    });
}

/// Test API key, distinct from any endpoint-specific key a test configures.
pub(crate) const TEST_API_KEY: &str = "test-api-key";

/// Primary endpoint the Agent's default `site` resolves to.
pub(crate) const DEFAULT_PRIMARY_ENDPOINT: &str = "https://app.datadoghq.com";

/// Sum of the default component timeouts: the Agent's default deadline for the final aggregation flush, plus the
/// default forwarder stop grace from [`forwarder_configuration`]. Tests use it as a tighter bound than the default
/// topology shutdown timeout.
pub(crate) const COMPONENT_STOP_TIMEOUTS: Duration = Duration::from_secs(4);

/// Returns the V3 routing settings the Agent's schema defaults resolve to.
pub(crate) fn default_v3_routing() -> V3RoutingConfig {
    V3RoutingConfig {
        enabled: V3Mode::DatadogOnly,
        endpoints: HashMap::new(),
    }
}

/// Returns retry settings carrying the Agent's schema defaults.
pub(crate) fn retry_configuration() -> RetryConfiguration {
    RetryConfiguration {
        backoff_factor: 2.0,
        backoff_base: 2.0,
        backoff_max: 64.0,
        recovery_error_decrease_factor: 2,
        recovery_reset: false,
        queue_max_size_bytes: 15 * 1024 * 1024,
        storage_max_size_bytes: 0,
        flush_to_disk_mem_ratio: 0.5,
        storage_path: PathBuf::new(),
        run_path: None,
        storage_max_disk_ratio: 0.8,
        outdated_file_in_days: 10,
        capacity_time_interval_secs: 900,
    }
}

/// Returns forwarder settings carrying the Agent's schema defaults, sending to the default primary endpoint.
pub(crate) fn forwarder_configuration() -> ForwarderConfiguration {
    ForwarderConfiguration {
        endpoint_concurrency: 10,
        endpoint_concurrency_multiplier: 1,
        max_idle_connections_per_host: 1,
        request_timeout_secs: 20,
        endpoint_buffer_size: 100,
        endpoint: EndpointConfiguration::new(
            TEST_API_KEY.to_string(),
            DEFAULT_PRIMARY_ENDPOINT.to_string(),
            HashMap::new(),
        ),
        retry: retry_configuration(),
        proxy: ProxyConfiguration {
            http: String::new(),
            https: String::new(),
            no_proxy: Vec::new(),
            no_proxy_nonexact_match: false,
            use_proxy_for_cloud_metadata: false,
        },
        opw_metrics: OpwMetricsConfiguration::default(),
        http_protocol: ForwarderHttpProtocol::Auto,
        connection_reset_interval_secs: 0,
        stop_wait_for_inflight: false,
        stop_timeout: Duration::from_secs(2),
        v3_api: V3ApiConfig {
            sketches: V3ApiSettings {
                endpoints: Vec::new(),
                max_compressed_payload_size: 2_621_440,
                max_uncompressed_payload_size: 4_194_304,
                max_points_per_payload: usize::MAX,
                beta_route: "/api/intake/metrics/v3beta/sketches".to_string(),
                shadow_sample_rate: 0.0,
                shadow_sites: vec!["datadoghq.com".to_string()],
            },
            compression_level: 0,
        },
        use_v3_api: UseV3ApiConfig {
            series: default_v3_routing(),
            sketches: default_v3_routing(),
        },
        serializer_compressor_kind: "zstd".to_string(),
        skip_ssl_validation: false,
        sslkeylogfile: String::new(),
        min_tls_version: "tlsv1.2".to_string(),
        tls_handshake_timeout: Duration::from_secs(10),
        allow_arbitrary_tags: false,
        api_key_validation_interval_mins: 60,
        routing_targets: None,
    }
}

/// Returns metrics encoder settings carrying the Agent's schema defaults, sending to the default primary endpoint.
pub(crate) fn datadog_metrics_configuration() -> DatadogMetricsConfiguration {
    DatadogMetricsConfiguration {
        max_metrics_per_payload: 10_000,
        max_payload_size: 2_621_440,
        max_uncompressed_payload_size: 4_194_304,
        max_series_payload_size: 512_000,
        max_series_uncompressed_payload_size: 5_242_880,
        max_series_points_per_payload: 10_000,
        flush_timeout: Duration::from_secs(2),
        compressor_kind: "zstd".to_string(),
        zstd_compressor_level: 3,
        use_v2_series_api: true,
        log_payloads: false,
        additional_tags: None,
        v3_api: V3ApiConfig {
            sketches: V3ApiSettings {
                endpoints: Vec::new(),
                max_compressed_payload_size: 2_621_440,
                max_uncompressed_payload_size: 4_194_304,
                max_points_per_payload: usize::MAX,
                beta_route: "/api/intake/metrics/v3beta/sketches".to_string(),
                shadow_sample_rate: 0.0,
                shadow_sites: vec!["datadoghq.com".to_string()],
            },
            compression_level: 0,
        },
        use_v3_api: UseV3ApiConfig {
            series: default_v3_routing(),
            sketches: default_v3_routing(),
        },
        opw_metrics: OpwMetricsConfiguration::default(),
        primary_endpoint: DEFAULT_PRIMARY_ENDPOINT.to_string(),
        additional_endpoints: HashMap::new(),
        routing: None,
    }
}

/// The values a test changes while a forwarder runs.
#[derive(Clone, Default)]
pub(crate) struct LiveRoot {
    /// Primary API key.
    pub(crate) api_key: String,

    /// Additional endpoints, keyed by URL with their API keys.
    pub(crate) additional_endpoints: HashMap<String, Vec<String>>,

    /// API key of a single-destination override, which configuration can leave unset.
    pub(crate) override_api_key: Option<String>,

    /// Whether secret resolution might replace a rejected API key.
    pub(crate) secrets_in_use: bool,
}

/// Values a test can replace, and the live views projected out of them.
///
/// This stands in for the configuration system: `publish` is what the system does once it has translated an update.
/// Keeping the publisher keeps the views' channel open.
pub(crate) struct LiveConfiguration {
    pub(crate) publisher: LivePublisher<LiveRoot>,
    pub(crate) source: LiveSource<LiveRoot>,
}

impl LiveConfiguration {
    /// Creates a channel holding `root`.
    pub(crate) fn new(root: LiveRoot) -> Self {
        let (publisher, source) = live::channel(root);
        Self { publisher, source }
    }

    /// Returns the live views a Datadog forwarder's endpoints take their API keys from.
    pub(crate) fn api_keys(&self) -> LiveApiKeys {
        LiveApiKeys {
            primary: Some(ApiKeyView::Required(self.source.live(|root| &root.api_key))),
            additional: Some(self.source.live(|root| &root.additional_endpoints)),
        }
    }
}

/// Returns a string of `len` random alphanumeric characters, which compresses far less than repeated characters do.
///
/// The characters come from a random number generator seeded with `seed`, so every run produces the same string.
pub(crate) fn incompressible_string(len: usize, seed: u64) -> String {
    let mut rng = StdRng::seed_from_u64(seed);
    Alphanumeric.sample_string(&mut rng, len)
}

/// Returns the event count and decompressed body of each zstd-compressed HTTP payload, in order.
pub(crate) async fn decompressed_bodies(payloads: Vec<Payload>) -> Vec<(usize, Vec<u8>)> {
    let mut bodies = Vec::new();
    for payload in payloads {
        let (metadata, request) = payload
            .try_into_http_payload()
            .expect("payload should be HTTP")
            .into_parts();
        let compressed = request
            .into_body()
            .collect()
            .await
            .expect("body should collect")
            .to_bytes();
        let body = zstd::stream::decode_all(compressed.as_ref()).expect("body should decompress");
        bodies.push((metadata.event_count(), body));
    }
    bodies
}
