use std::{collections::HashMap, collections::VecDeque, ops::Range, sync::Arc, time::Duration};

use async_trait::async_trait;
use ddsketch::DDSketch;
use http::{HeaderValue, Method, Request, Uri};
use protobuf::{rt::WireType, CodedOutputStream};
use saluki_common::{
    buf::{ChunkedBytesBuffer, FrozenChunkedBytesBuffer},
    iter::ReusableDeduplicator,
};
use saluki_core::{
    accounting::{MemoryBounds, MemoryBoundsBuilder},
    components::{encoders::*, BuildContext},
    data_model::{
        event::{
            metric::{Histogram, Metric, MetricOrigin, MetricValues},
            EventType,
        },
        payload::{HttpPayload, Payload, PayloadMetadata, PayloadType},
        tags::{SharedTagSet, Tag},
    },
    observability::ComponentMetricsExt as _,
    runtime,
    topology::{EventsBuffer, PayloadsBuffer, PayloadsDispatcher},
};
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use saluki_io::compression::{CompressionScheme, Compressor};
use saluki_metrics::MetricsBuilder;
use smallvec::SmallVec;
use tokio::{
    io::AsyncWriteExt as _,
    select,
    sync::mpsc::{self, Sender},
    time::sleep,
};
use tracing::{debug, error, warn};
use url::Url;

use self::v3::{
    V3EncodedMetrics, V3EncodedRequest, V3EncoderStats, V3MetricType, V3PayloadLimits, V3PayloadRequest,
    V3PayloadSplitReason, V3SerializerTelemetry, V3Writer,
};
use crate::{
    common::datadog::{
        clamp_payload_limits,
        config::OpwMetricsConfiguration,
        endpoints::{
            resolve_additional_endpoints, series_v3_config_can_enable_v3, EndpointV3Settings, ResolvedEndpoint,
            V3EndpointConfig,
        },
        io::RB_BUFFER_CHUNK_SIZE,
        protocol::{MetricsPayloadInfo, UseV3ApiConfig, V3ApiConfig, V3RoutingConfig},
        request_builder::{FlushedRequest, RequestBuilder, RequestBuilderError},
        routing::{MetricsRoutingTargets, RoutingTargetCatalog, RoutingTargetKind, RoutingTargetSet},
        sketch_shadow::{sketch_shadow_eligible, SketchShadowDestination, SketchShadowMetadata},
        telemetry::ComponentTelemetry,
        DEFAULT_SERIALIZER_COMPRESSED_SIZE_LIMIT, DEFAULT_SERIALIZER_UNCOMPRESSED_SIZE_LIMIT, METRICS_SERIES_V3_PATH,
        METRICS_SKETCHES_V3_PATH,
    },
    encoders::datadog::metrics::v2::MetricsEndpointEncoder,
};

mod endpoint;
use self::endpoint::{EndpointConfiguration, MetricsEndpoint};
use self::shadow::{SketchShadowConfig, SketchShadowState};

mod shadow;

mod v1;
mod v2;
mod v3;

const V3_SKETCHES_ENDPOINT_URI: &str = METRICS_SKETCHES_V3_PATH;

/// Encoding mode for a metrics endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MetricsEncoderMode {
    /// Send V2 payloads only.
    V2Only,
    /// V3 is enabled for at least one endpoint; generate tagged V2 and V3 payloads so each endpoint
    /// receives the protocol version configured for it.
    V3Enabled,
}

impl MetricsEncoderMode {
    fn from_config(use_v3: bool) -> Self {
        match use_v3 {
            false => Self::V2Only,
            true => Self::V3Enabled,
        }
    }

    fn needs_v3(self) -> bool {
        matches!(self, Self::V3Enabled)
    }

    fn needs_tagging(self) -> bool {
        matches!(self, Self::V3Enabled)
    }
}

fn metrics_encoder_mode_for_config(use_v3: bool, metrics_v3_disabled_by_compressor: bool) -> MetricsEncoderMode {
    let use_v3 = use_v3 && !metrics_v3_disabled_by_compressor;
    MetricsEncoderMode::from_config(use_v3)
}

fn selected_metrics_primary_v3_override(opw_metrics: &OpwMetricsConfiguration) -> Option<bool> {
    selected_metrics_primary_endpoint(opw_metrics).map(|(_, use_v3_series)| use_v3_series)
}

fn selected_metrics_primary_endpoint(opw_metrics: &OpwMetricsConfiguration) -> Option<(&str, bool)> {
    let selected = opw_metrics.selected_endpoint()?;
    let url = selected.url.trim();
    metrics_primary_url_can_resolve(url).then_some((url, selected.use_v3_series))
}

fn metrics_primary_url_can_resolve(url: &str) -> bool {
    if url.is_empty() {
        return false;
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        Url::parse(url).is_ok_and(|url| url.host_str().is_some())
    } else {
        Url::parse(&format!("https://{url}")).is_ok_and(|url| url.host_str().is_some())
    }
}

fn series_v3_can_be_enabled_for_config(
    use_v2_api_series: bool, metrics_primary_v3_override: Option<bool>, has_additional_endpoints: bool,
    series_config: &V3RoutingConfig,
) -> bool {
    use_v2_api_series
        && (metrics_primary_v3_override == Some(true)
            || ((metrics_primary_v3_override != Some(false) || has_additional_endpoints)
                && series_v3_config_can_enable_v3(series_config)))
}

/// Datadog Metrics encoder.
///
/// Generates Datadog metrics payloads for the Datadog platform.
#[derive(Clone)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub struct DatadogMetricsConfiguration {
    /// Maximum number of input metrics to encode into a single request payload.
    ///
    /// This applies both to the series and sketches endpoints.
    pub max_metrics_per_payload: usize,

    /// Maximum compressed size, in bytes, of generic payloads.
    ///
    /// This applies to V1 JSON series payloads and V2 sketch payloads, matching the Datadog Agent's generic payload
    /// builder. V2 series payloads use the series-specific limit instead. The effective value is clamped to
    /// the Agent's default intake-safe limit of 2,621,440 bytes, so larger configured values do not allow payloads that
    /// intake may reject. If set to `0`, every non-empty compressed payload exceeds the limit and is dropped during
    /// flush.
    pub max_payload_size: usize,

    /// Maximum uncompressed size, in bytes, of generic payloads.
    ///
    /// This applies to V1 JSON series payloads and V2 sketch payloads, matching the Datadog Agent's generic payload
    /// builder. V2 series payloads use the series-specific limit instead. The effective value
    /// is clamped to the Agent's default intake-safe limit of 4,194,304 bytes, so larger configured values do not allow
    /// payloads that intake may reject. Values smaller than the minimum endpoint framing size prevent the request
    /// builder from starting.
    pub max_uncompressed_payload_size: usize,

    /// Maximum compressed size, in bytes, of a V2 series payload.
    ///
    /// This applies only when the V2 series API is in use. V1 series and sketches use the generic payload limit
    /// instead. The effective value is clamped to the V2 series API limit of 512,000 bytes, so larger configured values
    /// do not allow payloads that intake would reject. If set to `0`, every non-empty compressed payload exceeds the
    /// limit and is dropped during flush.
    pub max_series_payload_size: usize,

    /// Maximum uncompressed size, in bytes, of a V2 series payload.
    ///
    /// This applies only when the V2 series API is in use. V1 series and sketches use the generic uncompressed payload
    /// limit instead. The effective value is clamped to the V2 series API limit of 5,242,880 bytes, so larger configured
    /// values do not allow payloads that intake would reject. This limit protects the encoder before compression, so
    /// compressed payload size may still force a separate flush. Values smaller than the minimum endpoint framing size
    /// prevent the request builder from starting.
    pub max_series_uncompressed_payload_size: usize,

    /// Maximum number of data points, across all series, to encode into a single series request payload.
    ///
    /// This applies only to series metrics (counters, gauges, rates, sets) and not to sketch metrics (histograms,
    /// distributions). A single metric series may contribute multiple data points when it carries more than one
    /// timestamp/value pair. When encoding an input would cause the running data point total to exceed this limit, the
    /// current payload is flushed first and the input is placed in the next payload.
    pub max_series_points_per_payload: usize,

    /// Flush timeout for pending requests.
    ///
    /// When the destination has written metrics to the in-flight request payload, but it has not yet reached the
    /// payload size limits that would force the payload to be flushed, the destination will wait for a period of time
    /// before flushing the in-flight request payload. This allows for the possibility of other events to be processed
    /// and written into the request payload, thereby maximizing the payload size and reducing the number of requests
    /// generated and sent overall.
    pub flush_timeout: Duration,

    /// Compression kind to use for the request payloads.
    pub compressor_kind: String,

    /// Effective zstd compression level for the request payloads.
    pub zstd_compressor_level: i32,

    /// Whether to use the V2 API for series metrics.
    ///
    /// When `true`, series metrics are sent to the V2 protobuf endpoint (`/api/v2/series`). When `false`, series
    /// metrics are sent to the legacy V1 JSON endpoint (`/api/v1/series`). This setting doesn't affect sketch
    /// metrics.
    pub use_v2_series_api: bool,

    /// Whether to log metric payload contents before encoding.
    ///
    /// This logs decoded metric objects, not the encoded JSON/protobuf HTTP body.
    pub log_payloads: bool,

    /// Additional tags to apply to all forwarded metrics, if any.
    pub additional_tags: Option<SharedTagSet>,

    /// V3 API configuration for per-endpoint V3 support.
    ///
    /// Configures which endpoints receive V3 payloads.
    pub v3_api: V3ApiConfig,

    /// Agent-compatible V3 API configuration.
    pub use_v3_api: UseV3ApiConfig,

    /// Metrics routing to an alternate intake.
    pub opw_metrics: OpwMetricsConfiguration,

    /// The primary metrics endpoint, as configured and not altered in any way.
    pub primary_endpoint: String,

    /// Additional endpoints that metrics may be dual-shipped to, keyed by endpoint URL with their API keys.
    pub additional_endpoints: HashMap<String, Vec<String>>,

    /// Routing targets that series and sketch payloads emitted by this encoder are addressed to.
    ///
    /// When unset, payloads are not addressed to specific targets and reach every endpoint of the forwarder. See
    /// [`with_routing`](Self::with_routing).
    pub routing: Option<MetricsRouting>,
}

/// The routing targets an encoder addresses its payloads to, and the catalog they belong to.
///
/// Set with [`DatadogMetricsConfiguration::with_routing`].
#[derive(Clone)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub struct MetricsRouting {
    catalog: Arc<RoutingTargetCatalog>,
    targets: Arc<MetricsRoutingTargets>,
}

impl DatadogMetricsConfiguration {
    /// Addresses series and sketch payloads to the given routing targets.
    ///
    /// The forwarder these payloads are sent to must share `catalog`. Protocol selection then considers only the
    /// targeted endpoints: for example, V2 series payloads are not encoded when every targeted endpoint accepts V3.
    pub fn with_routing(mut self, catalog: Arc<RoutingTargetCatalog>, targets: RoutingTargetSet) -> Self {
        self.routing = Some(MetricsRouting {
            catalog,
            targets: Arc::new(MetricsRoutingTargets::new(targets)),
        });
        self
    }

    /// Restricts endpoint-aware protocol selection to a single overridden metrics endpoint.
    ///
    /// This mirrors a forwarder branch that replaces the normal primary endpoint and removes additional and
    /// alternate-intake endpoints, such as Multi-Region Failover.
    pub fn with_metrics_endpoint_override(mut self, dd_url: String) -> Self {
        self.v3_api.sketches.shadow_sample_rate = 0.0;
        self.primary_endpoint = dd_url;
        self.additional_endpoints = HashMap::new();
        self.opw_metrics.disable();
        self
    }

    /// Forces series and sketches to use V2.
    ///
    /// This is used for local destinations that only accept the V2 protocol, such as the Cluster Agent.
    pub fn with_v2_only(mut self) -> Self {
        self.v3_api.sketches.shadow_sample_rate = 0.0;
        self.v3_api.sketches.endpoints.clear();
        self.use_v3_api = UseV3ApiConfig::disabled();
        self.opw_metrics.clear_v3_series_overrides();
        self
    }

    fn v3_series_payload_limits(&self) -> V3PayloadLimits {
        V3PayloadLimits::new(
            self.max_series_payload_size,
            self.max_series_uncompressed_payload_size,
            self.max_metrics_per_payload,
            self.max_series_points_per_payload,
        )
    }

    fn v3_sketch_payload_limits(&self) -> V3PayloadLimits {
        let sketches = &self.v3_api.sketches;
        let (uncompressed_limit, compressed_limit) = clamp_payload_limits(
            sketches.max_uncompressed_payload_size,
            sketches.max_compressed_payload_size,
            DEFAULT_SERIALIZER_UNCOMPRESSED_SIZE_LIMIT,
            DEFAULT_SERIALIZER_COMPRESSED_SIZE_LIMIT,
        );
        V3PayloadLimits::new(
            compressed_limit,
            uncompressed_limit,
            self.max_metrics_per_payload,
            sketches.max_points_per_payload,
        )
    }

    fn endpoint_v3_settings(
        &self, configured_endpoint: &str, metrics_primary_v3_override: Option<bool>,
    ) -> EndpointV3Settings {
        EndpointV3Settings::from_v3_config(V3EndpointConfig {
            configured_endpoint,
            use_v3_api: &self.use_v3_api,
            metrics_primary_v3_override,
            serializer_v3_sketches_endpoints: &self.v3_api.sketches.endpoints,
        })
    }

    /// Returns the V3 settings of the endpoint that receives the primary stream.
    ///
    /// An alternate metrics intake replaces the primary endpoint for metrics, so it receives the primary stream with its
    /// own protocol settings.
    fn primary_stream_v3_settings(&self) -> Result<EndpointV3Settings, GenericError> {
        if let Some((metrics_primary_url, metrics_primary_v3_override)) =
            selected_metrics_primary_endpoint(&self.opw_metrics)
        {
            let metrics_primary = ResolvedEndpoint::from_raw_endpoint(metrics_primary_url, "")
                .error_context("Failed parsing/resolving the metrics primary destination endpoint.")?;
            Ok(self.endpoint_v3_settings(metrics_primary.configured_endpoint(), Some(metrics_primary_v3_override)))
        } else {
            let primary = ResolvedEndpoint::from_raw_endpoint(&self.primary_endpoint, "")
                .error_context("Failed parsing/resolving the primary destination endpoint.")?;
            Ok(self.endpoint_v3_settings(primary.configured_endpoint(), None))
        }
    }

    fn any_endpoint_matches(
        &self, mut predicate: impl FnMut(&EndpointV3Settings) -> bool,
    ) -> Result<bool, GenericError> {
        if let Some(routing) = &self.routing {
            for target in routing.targets.targets().iter() {
                let Some(target) = routing.catalog.get(target) else {
                    continue;
                };
                let settings = match target.kind() {
                    RoutingTargetKind::Primary => self.primary_stream_v3_settings()?,
                    RoutingTargetKind::Additional => self.endpoint_v3_settings(target.configured_endpoint(), None),
                };
                if predicate(&settings) {
                    return Ok(true);
                }
            }

            return Ok(false);
        }

        if predicate(&self.primary_stream_v3_settings()?) {
            return Ok(true);
        }

        for endpoint in resolve_additional_endpoints(&self.additional_endpoints)
            .error_context("Failed parsing/resolving the additional destination endpoints.")?
        {
            let settings = self.endpoint_v3_settings(endpoint.configured_endpoint(), None);
            if predicate(&settings) {
                return Ok(true);
            }
        }

        Ok(false)
    }

    fn build_sketch_shadow_config(&self, disabled_by_compressor: bool) -> Result<SketchShadowConfig, GenericError> {
        let settings = &self.v3_api.sketches;
        if disabled_by_compressor || settings.shadow_sample_rate <= 0.0 || settings.shadow_sample_rate.is_nan() {
            return Ok(SketchShadowConfig::default());
        }
        let valid_route = settings
            .beta_route
            .parse::<Uri>()
            .is_ok_and(|uri| uri.path_and_query().is_some_and(|path| path.path().starts_with('/')));
        if !valid_route {
            warn!(route = %settings.beta_route, "Invalid sketch shadow route. Disabling sketch shadowing.");
            return Ok(SketchShadowConfig::default());
        }
        let mut eligible_destinations = Vec::new();
        let primary_v3_settings = self.primary_stream_v3_settings()?;
        let primary = ResolvedEndpoint::from_raw_endpoint(&self.primary_endpoint, "")?;
        // OPW and Vector replace the primary, and never get V3 sketches.
        let has_metrics_primary = selected_metrics_primary_endpoint(&self.opw_metrics).is_some();
        let include_primary = self
            .routing
            .as_ref()
            .is_none_or(|routing| routing.targets.targets().contains(routing.catalog.primary()));
        if include_primary && !has_metrics_primary && sketch_shadow_eligible(&primary, &primary_v3_settings, settings) {
            eligible_destinations.push(Arc::<str>::from(primary.configured_endpoint()));
        }
        for endpoint in resolve_additional_endpoints(&self.additional_endpoints)? {
            let configured = endpoint.configured_endpoint();
            let included = self.routing.as_ref().is_none_or(|routing| {
                routing.targets.targets().iter().any(|id| {
                    routing.catalog.get(id).is_some_and(|target| {
                        target.kind() == RoutingTargetKind::Additional && target.configured_endpoint() == configured
                    })
                })
            });
            if included
                && sketch_shadow_eligible(&endpoint, &self.endpoint_v3_settings(configured, None), settings)
                && !eligible_destinations
                    .iter()
                    .any(|destination| destination.as_ref() == configured)
            {
                eligible_destinations.push(Arc::from(configured));
            }
        }
        Ok(SketchShadowConfig {
            eligible_destinations,
            sample_rate: settings.shadow_sample_rate,
            beta_route: settings.beta_route.clone(),
        })
    }

    fn requires_v2_series(&self, metrics_v3_disabled_by_compressor: bool) -> Result<bool, GenericError> {
        if !self.use_v2_series_api || metrics_v3_disabled_by_compressor {
            return Ok(true);
        }

        self.any_endpoint_matches(|settings| !settings.use_v3_series)
    }

    fn requires_v3_series(&self, metrics_v3_disabled_by_compressor: bool) -> Result<bool, GenericError> {
        if metrics_v3_disabled_by_compressor {
            return Ok(false);
        }

        let metrics_primary_v3_override = selected_metrics_primary_v3_override(&self.opw_metrics);
        if !series_v3_can_be_enabled_for_config(
            self.use_v2_series_api,
            metrics_primary_v3_override,
            !self.additional_endpoints.is_empty(),
            &self.use_v3_api.series,
        ) {
            return Ok(false);
        }

        self.any_endpoint_matches(|settings| settings.use_v3_series)
    }

    fn requires_v2_sketches(&self, metrics_v3_disabled_by_compressor: bool) -> Result<bool, GenericError> {
        if metrics_v3_disabled_by_compressor {
            return Ok(true);
        }

        self.any_endpoint_matches(|settings| !settings.use_v3_sketches)
    }

    fn requires_v3_sketches(&self, metrics_v3_disabled_by_compressor: bool) -> Result<bool, GenericError> {
        if metrics_v3_disabled_by_compressor {
            return Ok(false);
        }

        self.any_endpoint_matches(|settings| settings.use_v3_sketches)
    }
}

#[async_trait]
impl EncoderBuilder for DatadogMetricsConfiguration {
    fn input_event_type(&self) -> EventType {
        EventType::Metric
    }

    fn output_payload_type(&self) -> PayloadType {
        PayloadType::Http
    }

    async fn build(&self, context: BuildContext) -> Result<Box<dyn Encoder + Send>, GenericError> {
        let metrics_builder = MetricsBuilder::from_component_context(context.component_context());
        let telemetry = ComponentTelemetry::from_builder(&metrics_builder);
        let v3_serializer_telemetry = V3SerializerTelemetry::from_builder(&metrics_builder);

        let v2_compression_scheme = CompressionScheme::new(&self.compressor_kind, self.zstd_compressor_level);
        let v3_compression_scheme = if self.v3_api.compression_level > 0 {
            CompressionScheme::new(&self.compressor_kind, self.v3_api.compression_level)
        } else {
            v2_compression_scheme
        };
        let series_endpoint_uri = METRICS_SERIES_V3_PATH.to_string();
        let series_payload_limits = self.v3_series_payload_limits();

        let v2_endpoint_config = EndpointConfiguration::new(
            v2_compression_scheme,
            self.max_metrics_per_payload,
            self.max_series_points_per_payload,
            self.additional_tags.clone(),
        );
        let endpoint_config = EndpointConfiguration::new(
            v3_compression_scheme,
            self.max_metrics_per_payload,
            // Actually enforced by V3PayloadLimits, required for the
            // constructor shared between V1/V2/V3.
            usize::MAX,
            self.additional_tags.clone(),
        );

        // Derive the encoding mode for each metric type from the configuration.
        let metrics_v3_disabled_by_compressor = matches!(v3_compression_scheme, CompressionScheme::Zlib(_));
        let use_v3_series = self.requires_v3_series(metrics_v3_disabled_by_compressor)?;
        let series_mode = metrics_encoder_mode_for_config(use_v3_series, metrics_v3_disabled_by_compressor);
        let use_v3_sketches = self.requires_v3_sketches(metrics_v3_disabled_by_compressor)?;
        let sketches_mode = metrics_encoder_mode_for_config(use_v3_sketches, metrics_v3_disabled_by_compressor);
        let series_endpoint = if self.use_v2_series_api {
            MetricsEndpoint::SeriesV2
        } else {
            MetricsEndpoint::SeriesV1
        };
        let v3_runtime_config = V3RuntimeConfig {
            endpoint_config,
            series_payload_limits,
            sketch_payload_limits: self.v3_sketch_payload_limits(),
            sketch_shadow: self.build_sketch_shadow_config(metrics_v3_disabled_by_compressor)?,
            series_endpoint_uri,
            serializer_telemetry: v3_serializer_telemetry,
        };
        let generic_payload_limits = clamp_payload_limits(
            self.max_uncompressed_payload_size,
            self.max_payload_size,
            DEFAULT_SERIALIZER_UNCOMPRESSED_SIZE_LIMIT,
            DEFAULT_SERIALIZER_COMPRESSED_SIZE_LIMIT,
        );
        let (series_uncompressed_limit, series_compressed_limit) = if series_endpoint == MetricsEndpoint::SeriesV2 {
            clamp_payload_limits(
                self.max_series_uncompressed_payload_size,
                self.max_series_payload_size,
                v2::SERIES_V2_UNCOMPRESSED_SIZE_LIMIT,
                v2::SERIES_V2_COMPRESSED_SIZE_LIMIT,
            )
        } else {
            generic_payload_limits
        };
        let v2_series_builder = if self.requires_v2_series(metrics_v3_disabled_by_compressor)? {
            let mut builder = v2::create_v2_request_builder(series_endpoint, &v2_endpoint_config)
                .await
                .error_context("Failed to create V2 series request builder.")?;
            builder.with_len_limits(series_uncompressed_limit, series_compressed_limit)?;
            Some(builder)
        } else {
            debug!("All metrics series endpoints use authoritative V3; disabling V2 series encoding.");
            None
        };

        let (sketches_uncompressed_limit, sketches_compressed_limit) = generic_payload_limits;
        let v2_sketch_builder = if self.requires_v2_sketches(metrics_v3_disabled_by_compressor)? {
            let mut builder = v2::create_v2_request_builder(MetricsEndpoint::Sketches, &v2_endpoint_config)
                .await
                .error_context("Failed to create V2 sketches request builder.")?;
            builder.with_len_limits(sketches_uncompressed_limit, sketches_compressed_limit)?;
            Some(builder)
        } else {
            debug!("All metrics sketch endpoints use authoritative V3; disabling V2 sketch encoding.");
            None
        };

        let flush_timeout = if self.flush_timeout.is_zero() {
            // We always give ourselves a minimum flush timeout of 10ms to allow for some very minimal amount of
            // batching, while still practically flushing things almost immediately.
            Duration::from_millis(10)
        } else {
            self.flush_timeout
        };

        if series_mode.needs_v3() || sketches_mode.needs_v3() {
            debug!(?series_mode, ?sketches_mode, "V3 encoding support is enabled.");
        }

        Ok(Box::new(DatadogMetrics {
            v2_series_builder,
            v2_sketch_builder,
            series_mode,
            sketches_mode,
            v3_runtime_config,
            telemetry,
            flush_timeout,
            log_payloads: self.log_payloads,
            routing_targets: self.routing.as_ref().map(|routing| Arc::clone(&routing.targets)),
        }))
    }
}

impl MemoryBounds for DatadogMetricsConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        // TODO: How do we properly represent the requests we can generate that may be sitting around in-flight?
        //
        // Theoretically, we'll end up being limited by the size of the downstream forwarder's interconnect, and however
        // many payloads it will buffer internally... so realistically the firm limit boils down to the forwarder itself
        // but we'll have a hard time in the forwarder knowing the maximum size of any given payload being sent in, which
        // then makes it hard to calculate a proper firm bound even though we know the rest of the values required to
        // calculate the firm bound.
        builder
            .minimum()
            .with_single_value::<DatadogMetrics>("component struct")
            .with_array::<EventsBuffer>("request builder events channel", 8)
            .with_array::<PayloadsBuffer>("request builder payloads channel", 8);

        if self.v3_api.sketches.shadow_sample_rate > 0.0 {
            builder
                .firm()
                .with_array::<Metric>("sampled sketch batch", self.max_metrics_per_payload);
        }

        builder
            .firm()
            // Capture the size of the "split re-encode" buffers in the request builders, which is where we keep owned
            // versions of metrics that we encode in case we need to actually re-encode them during a split operation.
            .with_array::<Metric>("series metrics split re-encode buffer", self.max_metrics_per_payload)
            .with_array::<Metric>("sketch metrics split re-encode buffer", self.max_metrics_per_payload);
    }
}

pub struct DatadogMetrics {
    v2_series_builder: Option<RequestBuilder<v2::MetricsEndpointEncoder>>,
    v2_sketch_builder: Option<RequestBuilder<v2::MetricsEndpointEncoder>>,
    series_mode: MetricsEncoderMode,
    sketches_mode: MetricsEncoderMode,
    v3_runtime_config: V3RuntimeConfig,
    telemetry: ComponentTelemetry,
    flush_timeout: Duration,
    log_payloads: bool,
    routing_targets: Option<Arc<MetricsRoutingTargets>>,
}

struct V3RuntimeConfig {
    endpoint_config: EndpointConfiguration,
    series_payload_limits: V3PayloadLimits,
    sketch_payload_limits: V3PayloadLimits,
    sketch_shadow: SketchShadowConfig,
    series_endpoint_uri: String,
    serializer_telemetry: V3SerializerTelemetry,
}

#[async_trait]
impl Encoder for DatadogMetrics {
    async fn run(mut self: Box<Self>, mut context: EncoderContext) -> Result<(), GenericError> {
        let Self {
            v2_series_builder,
            v2_sketch_builder,
            series_mode,
            sketches_mode,
            v3_runtime_config,
            telemetry,
            flush_timeout,
            log_payloads,
            routing_targets,
        } = *self;

        let mut health = context.take_health_handle();

        let (events_tx, events_rx) = mpsc::channel(8);
        let (payloads_tx, mut payloads_rx) = mpsc::channel(8);

        // Run our request builder task on the worker pool.
        //
        // The request builder task ignores the shutdown signal on purpose: it drains its incoming event buffer channel
        // until the channel closes, which is what guarantees every buffered metric is encoded and dispatched.
        let request_builder_fut = run_request_builder(
            v2_series_builder,
            v2_sketch_builder,
            series_mode,
            sketches_mode,
            v3_runtime_config,
            telemetry,
            events_rx,
            payloads_tx,
            flush_timeout,
            log_payloads,
        );
        runtime::worker("request_builder", request_builder_fut)
            .on_runtime(context.topology_context().global_thread_pool().clone())
            .needed()
            .spawn();

        health.mark_ready();
        debug!("Datadog Metrics encoder started.");

        loop {
            select! {
                biased;

                _ = health.live() => continue,
                maybe_payload = payloads_rx.recv() => match maybe_payload {
                    Some(payload) => {
                        apply_routing_and_dispatch(context.dispatcher(), payload, routing_targets.as_ref()).await;
                    }
                    None => break,
                },
                maybe_event_buffer = context.events().next() => match maybe_event_buffer {
                    Some(event_buffer) => {
                        // Both channels between this task and the request builder task are bounded, and each task is
                        // the producer on one and the consumer on the other. Blocking outright on `events_tx` would
                        // stop us draining `payloads_rx`, which can deadlock: the builder task blocks sending a
                        // payload once `payloads_tx` is full, so it never returns to receive from `events_rx`, so
                        // capacity never frees up here. Keep draining payloads while we wait for capacity so that at
                        // least one of the two channels is always making progress.
                        let permit = loop {
                            select! {
                                biased;

                                permit = events_tx.reserve() => break permit
                                    .error_context("Failed to reserve capacity for event buffer.")?,
                                maybe_payload = payloads_rx.recv() => match maybe_payload {
                                    Some(payload) => {
                                        apply_routing_and_dispatch(context.dispatcher(), payload, routing_targets.as_ref()).await;
                                    },

                                    // Our payloads channel is gone, which means our request builder task went away unexpectedly.
                                    None => return Err(generic_error!("Request builder task stopped before accepting event buffer.")),
                                }
                            }
                        };

                        permit.send(event_buffer);
                    }
                    None => break,
                },
            }
        }

        // Drop the events sender, which signals the request builder task to stop.
        drop(events_tx);

        // Continue draining the payloads receiver until it is closed.
        while let Some(payload) = payloads_rx.recv().await {
            apply_routing_and_dispatch(context.dispatcher(), payload, routing_targets.as_ref()).await;
        }

        // Draining `payloads_rx` to completion already implies the request builder finished: it owns the only sender,
        // so the channel only closes once that child's future has run to completion (or been dropped).
        debug!("Datadog Metrics encoder stopped.");

        Ok(())
    }
}

/// Addresses a payload to the encoder's routing targets, if it has any, and dispatches it.
///
/// Every payload the encoder emits goes through here, so that none can leave without its routing targets.
async fn apply_routing_and_dispatch(
    dispatcher: &PayloadsDispatcher, payload: Payload, routing_targets: Option<&Arc<MetricsRoutingTargets>>,
) {
    let payload = apply_routing_targets(payload, routing_targets);
    if let Err(e) = dispatcher.dispatch(payload).await {
        error!("Failed to dispatch payload: {}", e);
    }
}

fn apply_routing_targets(payload: Payload, routing_targets: Option<&Arc<MetricsRoutingTargets>>) -> Payload {
    let Some(routing_targets) = routing_targets else {
        return payload;
    };

    match payload {
        Payload::Http(http_payload) => {
            let (mut metadata, request) = http_payload.into_parts();
            metadata.set(Arc::clone(routing_targets));
            Payload::Http(HttpPayload::new(metadata, request))
        }
        payload => payload,
    }
}

/// Logs the decoded contents of a metric prior to encoding.
///
/// This logs the metric object itself, not the encoded JSON/protobuf HTTP body.
fn log_metric_payload(metric: &Metric) {
    match metric.values() {
        MetricValues::Counter(..) | MetricValues::Rate(..) | MetricValues::Gauge(..) | MetricValues::Set(..) => {
            debug!(?metric, "Flushing series metric.")
        }
        MetricValues::Histogram(..) | MetricValues::Distribution(..) => {
            debug!(?metric, "Flushing sketch metric.")
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_request_builder(
    mut v2_series_builder: Option<RequestBuilder<v2::MetricsEndpointEncoder>>,
    mut v2_sketch_builder: Option<RequestBuilder<v2::MetricsEndpointEncoder>>, series_mode: MetricsEncoderMode,
    sketches_mode: MetricsEncoderMode, v3_runtime_config: V3RuntimeConfig, telemetry: ComponentTelemetry,
    mut events_rx: mpsc::Receiver<EventsBuffer>, mut payloads_tx: mpsc::Sender<PayloadsBuffer>,
    flush_timeout: Duration, log_payloads: bool,
) -> Result<(), GenericError> {
    let mut pending_flush = false;
    let mut input_closed = false;
    let pending_flush_timeout = sleep(flush_timeout);
    tokio::pin!(pending_flush_timeout);

    let mut sketch_shadow_state = SketchShadowState::new(&v3_runtime_config.sketch_shadow);

    let tag_series = series_mode.needs_tagging();
    let tag_sketches = sketches_mode.needs_tagging();
    let v3_series_flush_context = V3FlushContext {
        endpoint_config: &v3_runtime_config.endpoint_config,
        payload_limits: v3_runtime_config.series_payload_limits,
        series_endpoint_uri: &v3_runtime_config.series_endpoint_uri,
        serializer_telemetry: &v3_runtime_config.serializer_telemetry,
        telemetry: &telemetry,
        is_shadow: false,
    };
    let v3_sketch_flush_context = V3FlushContext {
        payload_limits: v3_runtime_config.sketch_payload_limits,
        ..v3_series_flush_context
    };
    let mut v3_series = series_mode
        .needs_v3()
        .then(|| V3EncoderState::new(v3_series_flush_context));
    let mut v3_sketches = sketches_mode
        .needs_v3()
        .then(|| V3EncoderState::new(v3_sketch_flush_context));

    loop {
        select! {
            maybe_event_buffer = events_rx.recv(), if !input_closed => {
                let Some(event_buffer) = maybe_event_buffer else {
                    // Input has ended, so flush now rather than at the flush timeout.
                    input_closed = true;
                    pending_flush_timeout.as_mut().reset(tokio::time::Instant::now());
                    continue;
                };

                for metric in event_buffer.into_events::<Metric>() {

                    if log_payloads {
                        log_metric_payload(&metric);
                    }

                    // A series metric whose points are all non-finite would encode to a series with no points, which
                    // intake rejects as an empty value set. Drop it whole rather than emit an empty series.
                    if !v1::has_emittable_point(&metric) {
                        debug!(metric = %metric.context().name(), "Dropping series metric with no finite points.");
                        telemetry.events_dropped_encoder().increment(1);
                        continue;
                    }

                    // Figure out which endpoint the metric belongs to, and grab the relevant V2 builder/V3 storage.
                    let endpoint = MetricsEndpoint::from_metric(&metric);
                    let (endpoint_mode, maybe_v2_builder, maybe_v3_state) = match endpoint {
                        MetricsEndpoint::SeriesV1 | MetricsEndpoint::SeriesV2 => (
                            series_mode,
                            &mut v2_series_builder,
                            &mut v3_series,
                        ),
                        MetricsEndpoint::Sketches => (
                            sketches_mode,
                            &mut v2_sketch_builder,
                            &mut v3_sketches,
                        ),
                    };
                    let metric_point_count = metric.values().len();
                    // Attempt encoding the metric for V2 if configured.
                    //
                    // If the metric could not be encoded, remove its buffered V3 copy when this endpoint also requires
                    // a V2 encoding.
                    let v2_payload_info = match endpoint {
                        MetricsEndpoint::SeriesV1 | MetricsEndpoint::SeriesV2 => {
                            tag_series.then(MetricsPayloadInfo::v2_series)
                        }
                        MetricsEndpoint::Sketches => tag_sketches.then(MetricsPayloadInfo::v2_sketches),
                    };
                    if let Some(builder) = maybe_v2_builder {
                        if let Some(state) = maybe_v3_state.as_mut() {
                            state.metrics.push(metric.clone());
                            state.points += metric_point_count;
                        }
                        let result = if endpoint == MetricsEndpoint::Sketches && sketch_shadow_state.is_enabled() {
                            sketch_shadow_state.encode(builder, metric, v3_sketch_flush_context, &mut payloads_tx).await?
                        } else {
                            encode_v2_metrics(builder, metric, &telemetry, &mut payloads_tx, v2_payload_info).await?
                        };
                        if !result && !matches!(endpoint_mode, MetricsEncoderMode::V3Enabled) {
                            if let Some(state) = maybe_v3_state.as_mut() {
                                let _ = state.metrics.pop();
                                state.points = state.points.saturating_sub(metric_point_count);
                            }
                        }
                    } else if let Some(state) = maybe_v3_state.as_mut() {
                        state.metrics.push(metric);
                        state.points += metric_point_count;
                    }

                    let v3_payload_info = match endpoint {
                        MetricsEndpoint::SeriesV1 | MetricsEndpoint::SeriesV2 => {
                            tag_series.then(MetricsPayloadInfo::v3_series)
                        }
                        MetricsEndpoint::Sketches => tag_sketches.then(MetricsPayloadInfo::v3_sketches),
                    };
                    let mut split_metric = None;
                    if let Some(state) = maybe_v3_state.as_mut() {
                        let should_flush_v3 = match endpoint_mode {
                            MetricsEncoderMode::V2Only => false,
                            MetricsEncoderMode::V3Enabled => {
                                if state.context.payload_limits.point_count_fits(metric_point_count)
                                    && state.context.payload_limits.point_count_exceeds_limit(state.points)
                                    && state.metrics.len() > 1
                                {
                                    state.context
                                        .serializer_telemetry
                                        .record_split_reason(V3PayloadSplitReason::MaxPoints);
                                    if let Some(metric) = state.metrics.pop() {
                                        state.points = state.points.saturating_sub(metric.values().len());
                                        split_metric = Some(metric);
                                    }
                                    true
                                } else {
                                    state.context.payload_limits.should_flush_point_count_limit(state.points)
                                        || state.context
                                            .payload_limits
                                            .should_flush_metric_count_limit(&state.metrics)
                                }
                            }
                        };
                        if should_flush_v3 {
                            encode_and_flush_v3_metrics(endpoint, state, &mut payloads_tx, v3_payload_info).await?;
                        }

                        if matches!(endpoint_mode, MetricsEncoderMode::V3Enabled) {
                            if let Some(metric) = split_metric.take() {
                                state.points += metric.values().len();
                                state.metrics.push(metric);
                            }
                        }
                    }
                }

                debug!("Processed event buffer.");

                // If we're not already pending a flush, we'll start the countdown.
                if !pending_flush {
                    pending_flush_timeout.as_mut().reset(tokio::time::Instant::now() + flush_timeout);
                    pending_flush = true;
                }
            },
            _ = &mut pending_flush_timeout, if pending_flush => {
                debug!("Flushing pending request(s).");

                pending_flush = false;

                // Flush any pending series metrics.
                let v2_series_payload_info = tag_series.then(MetricsPayloadInfo::v2_series);
                let mut v2_series_flush_succeeded = true;
                if let Some(builder) = &mut v2_series_builder {
                    if let Err(e) = flush_v2_metrics(builder, &mut payloads_tx, v2_series_payload_info).await {
                        error!(error = %e, "Failed to flush V2 series metrics: {}", e);
                        v2_series_flush_succeeded = false;
                    }
                }

                let v3_series_payload_info = tag_series.then(MetricsPayloadInfo::v3_series);
                if let Some(state) = &mut v3_series {
                    if v2_series_flush_succeeded || matches!(series_mode, MetricsEncoderMode::V3Enabled) {
                        if let Err(e) = encode_and_flush_v3_series_metrics(
                            state,
                            &mut payloads_tx,
                            v3_series_payload_info,
                        )
                        .await
                        {
                            error!(error = %e, "Failed to flush V3 series metrics: {}", e);
                        }
                    } else {
                        warn!("Failed to flush V2 series metrics, skipping V3 series flush.");
                        state.metrics.clear();
                        state.points = 0;
                    }
                }

                // Flush any pending sketch metrics.
                let v2_sketches_payload_info = tag_sketches.then(MetricsPayloadInfo::v2_sketches);
                let mut v2_sketches_flush_succeeded = true;
                if let Some(builder) = &mut v2_sketch_builder {
                    let result = if sketch_shadow_state.is_enabled() {
                        sketch_shadow_state.flush(builder, v3_sketch_flush_context, &mut payloads_tx).await
                    } else {
                        flush_v2_metrics(builder, &mut payloads_tx, v2_sketches_payload_info).await.map(|_| ())
                    };
                    if let Err(e) = result {
                        error!(error = %e, "Failed to flush V2 sketch metrics: {}", e);
                        v2_sketches_flush_succeeded = false;
                    }
                }

                let v3_sketches_payload_info = tag_sketches.then(MetricsPayloadInfo::v3_sketches);
                if let Some(state) = &mut v3_sketches {
                    if v2_sketches_flush_succeeded || matches!(sketches_mode, MetricsEncoderMode::V3Enabled) {
                        if let Err(e) = encode_and_flush_v3_sketch_metrics(
                            state,
                            &mut payloads_tx,
                            v3_sketches_payload_info,
                        )
                        .await
                        {
                            error!(error = %e, "Failed to flush V3 sketch metrics: {}", e);
                        }
                    } else {
                        warn!("Failed to flush V2 sketch metrics, skipping V3 sketch flush.");
                        state.metrics.clear();
                        state.points = 0;
                    }
                }

                debug!("All flushed requests sent to I/O task. Waiting for next event buffer...");
            },

            // Event buffers channel has been closed, and we have no pending flushing, so we're all done.
            else => break,
        }
    }

    Ok(())
}

async fn encode_v2_metrics(
    request_builder: &mut RequestBuilder<v2::MetricsEndpointEncoder>, metric: Metric, telemetry: &ComponentTelemetry,
    payloads_tx: &mut mpsc::Sender<Payload>, payload_info: Option<MetricsPayloadInfo>,
) -> Result<bool, GenericError> {
    // Encode the metric. If we get it back, that means the current request is full, and we need to
    // flush it before we can try to encode the metric again... so we'll hold on to it in that case
    // before flushing and trying to encode it again.
    let metric_to_retry = match request_builder.encode(metric).await {
        Ok(None) => return Ok(true),
        Ok(Some(metric)) => metric,
        Err(RequestBuilderError::InvalidInput { input }) => {
            debug!(metric_name = %input.context().name(), "Dropping metric with no emittable values.");
            telemetry.events_dropped_encoder().increment(1);
            return Ok(false);
        }
        Err(e) => {
            error!(error = %e, "Failed to encode metric.");
            telemetry.events_dropped_encoder().increment(1);
            return Ok(false);
        }
    };

    flush_v2_metrics(request_builder, payloads_tx, payload_info).await?;

    // Now try to encode the metric again. An empty payload can still have no room for it. This happens with a limit of
    // zero metrics per payload. It also happens when V1 framing takes a large metric over the uncompressed size limit.
    match request_builder.encode(metric_to_retry).await {
        Ok(None) => Ok(true),
        Ok(Some(metric)) => {
            debug!(
                metric_name = %metric.context().name(),
                "Dropping metric that doesn't fit in an empty payload. Check the configured payload limits."
            );
            telemetry.events_dropped_encoder().increment(1);
            Ok(false)
        }
        Err(e) => {
            error!(error = %e, "Failed to encode metric.");
            telemetry.events_dropped_encoder().increment(1);
            Ok(false)
        }
    }
}

async fn flush_v2_metrics(
    request_builder: &mut RequestBuilder<MetricsEndpointEncoder>, payloads_tx: &mut mpsc::Sender<Payload>,
    payload_info: Option<MetricsPayloadInfo>,
) -> Result<usize, GenericError> {
    let mut requests_flushed = 0;

    let maybe_requests = request_builder.flush().await;
    for maybe_request in maybe_requests {
        match maybe_request {
            Ok(FlushedRequest {
                inputs,
                data_points,
                request,
                ..
            }) => {
                requests_flushed += 1;

                flush_payload(request, inputs, data_points, payloads_tx, payload_info).await?;
            }

            // TODO: Increment a counter here that metrics were dropped due to a flush failure.
            Err(e) => {
                if !e.is_recoverable() {
                    return Err(GenericError::from(e).context("Failed to flush request."));
                }
            }
        }
    }

    Ok(requests_flushed)
}

/// Buffered metrics and batching state for one V3 metric type.
struct V3EncoderState<'a> {
    metrics: Vec<Metric>,
    points: usize,
    context: V3FlushContext<'a>,
    workspace: V3EncodingWorkspace,
}

impl<'a> V3EncoderState<'a> {
    fn new(context: V3FlushContext<'a>) -> Self {
        Self {
            metrics: Vec::new(),
            points: 0,
            context,
            workspace: V3EncodingWorkspace::default(),
        }
    }
}

struct V3EncodingWorkspace {
    ratio: V3CompressionRatio,
    writer: V3Writer,
    promoted_tags_deduplicator: ReusableDeduplicator<str>,
}

impl Default for V3EncodingWorkspace {
    fn default() -> Self {
        Self {
            ratio: V3CompressionRatio::default(),
            writer: V3Writer::new(),
            promoted_tags_deduplicator: ReusableDeduplicator::new(),
        }
    }
}

#[derive(Clone, Copy)]
struct V3FlushContext<'a> {
    endpoint_config: &'a EndpointConfiguration,
    payload_limits: V3PayloadLimits,
    series_endpoint_uri: &'a str,
    serializer_telemetry: &'a V3SerializerTelemetry,
    telemetry: &'a ComponentTelemetry,
    is_shadow: bool,
}

impl V3FlushContext<'_> {
    fn record_dropped_metrics(self, count: usize) {
        if !self.is_shadow {
            self.telemetry.events_dropped_encoder().increment(count as u64);
        }
    }
}

async fn encode_and_flush_v3_metrics(
    endpoint: MetricsEndpoint, state: &mut V3EncoderState<'_>, payloads_tx: &mut mpsc::Sender<Payload>,
    payload_info: Option<MetricsPayloadInfo>,
) -> Result<(), GenericError> {
    match endpoint {
        MetricsEndpoint::SeriesV1 | MetricsEndpoint::SeriesV2 => {
            encode_and_flush_v3_series_metrics(state, payloads_tx, payload_info).await
        }
        MetricsEndpoint::Sketches => encode_and_flush_v3_sketch_metrics(state, payloads_tx, payload_info).await,
    }
}

async fn encode_and_flush_v3_series_metrics(
    state: &mut V3EncoderState<'_>, payloads_tx: &mut mpsc::Sender<Payload>, payload_info: Option<MetricsPayloadInfo>,
) -> Result<(), GenericError> {
    state.points = 0;
    if state.metrics.is_empty() {
        return Ok(());
    }
    let result = encode_and_flush_v3_payload_requests(
        state.context.series_endpoint_uri,
        &state.metrics,
        state.context,
        "series",
        &mut state.workspace,
        payloads_tx,
        payload_info,
    )
    .await;
    state.metrics.clear();
    result
}

async fn encode_and_flush_v3_sketch_metrics(
    state: &mut V3EncoderState<'_>, payloads_tx: &mut mpsc::Sender<Payload>, payload_info: Option<MetricsPayloadInfo>,
) -> Result<(), GenericError> {
    state.points = 0;
    if state.metrics.is_empty() {
        return Ok(());
    }
    let result = encode_and_flush_v3_payload_requests(
        V3_SKETCHES_ENDPOINT_URI,
        &state.metrics,
        state.context,
        "sketches",
        &mut state.workspace,
        payloads_tx,
        payload_info,
    )
    .await;
    state.metrics.clear();
    result
}

/// Smallest compression ratio used when translating the compressed size limit into an uncompressed byte target.
///
/// Guards against dividing by a pathologically small ratio and producing an enormous target.
const V3_MIN_COMPRESSION_RATIO: f64 = 0.02;

/// Fraction of the derived byte target that a batch is actually cut at.
///
/// Leaves headroom so that ordinary variation between batches does not push the finalized payload over the real limit
/// and force the expensive re-encode path.
const V3_BATCH_TARGET_MARGIN: f64 = 0.9;

/// Weight given to the newest observation when updating the compression ratio.
const V3_RATIO_SMOOTHING: f64 = 0.25;

/// Tracks the compression ratio observed on emitted V3 payloads, so batches can be sized against the compressed limit.
///
/// V3 payloads are columnar and only compressed once the whole batch is finalized, so unlike the V2 request builder
/// there is no live compressor to consult with a [`CompressionEstimator`] while batching. Instead we remember how well
/// recent payloads compressed and use that to turn the compressed size limit (which is the limit that actually binds
/// for metrics intake) into an uncompressed byte target for the next batch.
#[derive(Default)]
struct V3CompressionRatio {
    ratio: Option<f64>,
}

impl V3CompressionRatio {
    /// Returns the uncompressed byte target that a batch should be cut at.
    fn uncompressed_target(&self, limits: V3PayloadLimits) -> usize {
        // Until a payload has been observed, assume the data will not compress at all. That errs towards batches that
        // are too small, which costs an extra payload, rather than too large, which costs a full re-encode.
        let ratio = self.ratio.unwrap_or(1.0).clamp(V3_MIN_COMPRESSION_RATIO, 1.0);
        let target_from_compressed_limit = (limits.max_compressed_size as f64 / ratio) as usize;
        let target = target_from_compressed_limit.min(limits.max_uncompressed_size);

        // Always leave room for at least one metric, however small the limits are.
        (((target as f64) * V3_BATCH_TARGET_MARGIN) as usize).max(1)
    }

    /// Records the uncompressed and compressed sizes of an emitted payload.
    fn record(&mut self, uncompressed_len: usize, compressed_len: usize) {
        if uncompressed_len == 0 {
            return;
        }

        let observed = compressed_len as f64 / uncompressed_len as f64;
        self.ratio = Some(match self.ratio {
            Some(current) => (current * (1.0 - V3_RATIO_SMOOTHING)) + (observed * V3_RATIO_SMOOTHING),
            None => observed,
        });
    }
}

/// A contiguous run of metrics encoded into a single V3 payload.
struct V3Batch {
    encoded: V3EncodedMetrics,
    event_count: usize,
    data_point_count: usize,
}

/// Encodes metrics starting at `*idx` into a single V3 payload, stopping once a payload limit or
/// `target_uncompressed_len` is reached, and advances `*idx` past everything consumed.
///
/// Sizing the batch while encoding it is what keeps this to a single encode pass. The alternative (encoding a large
/// batch and halving it whenever the result is too big) re-encodes and re-compresses the same metrics once per level of
/// splitting, which is dominated by dictionary rebuilding on high-cardinality data
fn build_v3_batch(
    metrics: &[Metric], idx: &mut usize, context: V3FlushContext<'_>, payload_kind: &'static str,
    target_uncompressed_len: usize, workspace: &mut V3EncodingWorkspace,
) -> Option<V3Batch> {
    let writer = &mut workspace.writer;
    let additional_tags = context.endpoint_config.additional_tags();
    let mut data_point_count = 0usize;
    let mut cut_for_size = false;

    while *idx < metrics.len() {
        let metric = &metrics[*idx];

        if !metric_has_emittable_values(metric) {
            debug!(metric_name = %metric.context().name(), "Dropping metric with no emittable values.");
            context.record_dropped_metrics(1);
            *idx += 1;
            continue;
        }

        let metric_points = emittable_point_count(metric);
        if !context.payload_limits.point_count_fits(metric_points) {
            // This metric exceeds the point limit on its own, so it cannot fit in any payload.
            context.serializer_telemetry.record_item_too_big();
            context
                .serializer_telemetry
                .record_split_reason(V3PayloadSplitReason::ItemTooBig);
            warn!(
                payload_kind,
                data_points = metric_points,
                point_limit = context.payload_limits.max_points_per_payload,
                "Dropping oversized V3 metric that exceeds the point-count limit."
            );
            context.record_dropped_metrics(1);
            *idx += 1;
            continue;
        }

        // Limits that have to be honoured before the metric goes in. The first metric of a batch is always admitted,
        // since it has already been checked to fit by itself.
        if writer.metric_count() > 0 {
            if !context
                .payload_limits
                .point_count_fits(data_point_count + metric_points)
            {
                context
                    .serializer_telemetry
                    .record_split_reason(V3PayloadSplitReason::MaxPoints);
                break;
            }

            if context.payload_limits.metric_count_reached(writer.metric_count()) {
                break;
            }
        }

        write_metric_to_v3(
            writer,
            metric,
            additional_tags,
            &mut workspace.promoted_tags_deduplicator,
        );
        data_point_count += metric_points;
        *idx += 1;

        // The size contribution of a metric is only knowable once it is written, since dictionary deduplication makes
        // it depend on what came before. Cutting after the fact can overshoot by one metric, which the target's
        // headroom absorbs; the finalized payload is checked against the real limits regardless.
        if writer.estimated_uncompressed_len() >= target_uncompressed_len {
            cut_for_size = true;
            break;
        }
    }

    // Only count this as a payload boundary if metrics actually remain: a batch that ends on the last metric was not
    // split by anything.
    if cut_for_size && *idx < metrics.len() {
        context
            .serializer_telemetry
            .record_split_reason(V3PayloadSplitReason::PayloadFull);
    }

    let event_count = writer.metric_count();
    if event_count == 0 {
        return None;
    }

    match writer.finish() {
        Ok(encoded) => Some(V3Batch {
            encoded,
            event_count,
            data_point_count,
        }),
        Err(e) => {
            error!(error = %e, payload_kind, events = event_count, "Failed to encode V3 metrics payload request.");
            context.record_dropped_metrics(event_count);
            None
        }
    }
}

/// Turns an encoded batch into a payload request, returning `None` if it does not fit the payload limits.
async fn create_v3_batch_request(
    endpoint_uri: &str, batch: V3Batch, context: V3FlushContext<'_>, payload_kind: &'static str,
    ratio: &mut V3CompressionRatio,
) -> Option<V3PayloadRequest> {
    let V3Batch {
        mut encoded,
        event_count,
        data_point_count,
    } = batch;

    let encoded_request = match create_v3_request(
        endpoint_uri,
        &encoded.payload,
        context.endpoint_config.compression_scheme(),
    )
    .await
    {
        Ok(request) => request,
        Err(e) => {
            error!(error = %e, payload_kind, events = event_count, "Failed to create V3 metrics request.");
            context.record_dropped_metrics(event_count);
            return None;
        }
    };

    // Feed the observation back even when the request is too big: an oversized batch is exactly the case where the
    // target needs correcting.
    ratio.record(encoded_request.uncompressed_len, encoded_request.compressed_len);

    if !context.payload_limits.request_fits(&encoded_request) {
        return None;
    }

    // Per-column compressed sizes are measured only for requests we actually emit. Measuring them eagerly in
    // `create_v3_request` would compress every column of every oversized attempt that gets discarded, which is pure
    // waste.
    if let Err(e) = measure_v3_column_compressed_sizes(
        &mut encoded.stats,
        &encoded.payload,
        context.endpoint_config.compression_scheme(),
    )
    .await
    {
        error!(error = %e, payload_kind, "Failed to measure V3 column compressed sizes.");
    } else {
        record_v3_serializer_stats(context.serializer_telemetry, &encoded.stats);
    }

    Some(V3PayloadRequest {
        request: encoded_request.request,
        event_count,
        data_point_count,
    })
}

/// Re-encodes an oversized range as progressively smaller ranges until each one fits.
///
/// The byte target is an estimate. Each split costs another encode and compression, so use this path only after
/// a request attempt exceeds the endpoint limits.
async fn split_and_encode_oversized_v3_range(
    endpoint_uri: &str, metrics: &[Metric], range: Range<usize>, context: V3FlushContext<'_>,
    payload_kind: &'static str, workspace: &mut V3EncodingWorkspace,
) -> Vec<V3PayloadRequest> {
    // `build_v3_batch` advances past metrics it drops. Preserve that decision when the accepted batch has to be
    // re-encoded: retrying the raw source range would otherwise resurrect those metrics.
    let accepted_metrics = metrics[range]
        .iter()
        .filter(|metric| {
            metric_has_emittable_values(metric)
                && context.payload_limits.point_count_fits(emittable_point_count(metric))
        })
        .collect::<Vec<_>>();

    let mut requests = Vec::new();
    let mut pending_ranges = VecDeque::new();
    pending_ranges.push_back(0..accepted_metrics.len());

    while let Some(range) = pending_ranges.pop_front() {
        if range.is_empty() {
            continue;
        }

        let metrics_in_range = &accepted_metrics[range.clone()];
        let event_count = metrics_in_range.len();
        let data_point_count = metrics_in_range
            .iter()
            .map(|metric| emittable_point_count(metric))
            .sum();

        for metric in metrics_in_range {
            write_metric_to_v3(
                &mut workspace.writer,
                metric,
                context.endpoint_config.additional_tags(),
                &mut workspace.promoted_tags_deduplicator,
            );
        }
        let encoded = match workspace.writer.finish() {
            Ok(encoded) => encoded,
            Err(e) => {
                error!(error = %e, payload_kind, events = event_count, "Failed to encode V3 metrics payload request.");
                context.record_dropped_metrics(event_count);
                continue;
            }
        };
        let batch = V3Batch {
            encoded,
            event_count,
            data_point_count,
        };

        if let Some(request) =
            create_v3_batch_request(endpoint_uri, batch, context, payload_kind, &mut workspace.ratio).await
        {
            requests.push(request);
            continue;
        }

        if range.len() == 1 {
            // The encoded request is too large and this range cannot be split any further.
            context.serializer_telemetry.record_item_too_big();
            context
                .serializer_telemetry
                .record_split_reason(V3PayloadSplitReason::ItemTooBig);
            warn!(
                payload_kind,
                compressed_limit = context.payload_limits.max_compressed_size,
                uncompressed_limit = context.payload_limits.max_uncompressed_size,
                "Dropping oversized V3 metric that cannot be split further."
            );
            context.record_dropped_metrics(1);
            continue;
        }

        // Retry this oversized range as two smaller ranges, preserving the original metric order.
        context
            .serializer_telemetry
            .record_split_reason(V3PayloadSplitReason::PayloadFull);
        let pivot = range.start + range.len() / 2;
        pending_ranges.push_front(pivot..range.end);
        pending_ranges.push_front(range.start..pivot);
    }

    requests
}

#[allow(clippy::too_many_arguments)]
async fn encode_and_flush_v3_payload_requests(
    endpoint_uri: &str, metrics: &[Metric], context: V3FlushContext<'_>, payload_kind: &'static str,
    workspace: &mut V3EncodingWorkspace, payloads_tx: &mut mpsc::Sender<Payload>,
    payload_info: Option<MetricsPayloadInfo>,
) -> Result<(), GenericError> {
    encode_v3_payload_requests(
        endpoint_uri,
        metrics,
        context,
        payload_kind,
        workspace,
        payloads_tx,
        payload_info,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn encode_v3_payload_requests(
    endpoint_uri: &str, metrics: &[Metric], context: V3FlushContext<'_>, payload_kind: &'static str,
    workspace: &mut V3EncodingWorkspace, payloads_tx: &mut Sender<Payload>, payload_info: Option<MetricsPayloadInfo>,
    sampled_destinations: Option<Arc<[SketchShadowDestination]>>,
) -> Result<(), GenericError> {
    let mut shadow_requests = Vec::new();
    let target_uncompressed_len = workspace.ratio.uncompressed_target(context.payload_limits);
    let mut idx = 0;

    while idx < metrics.len() {
        let batch_start = idx;
        let Some(batch) = build_v3_batch(
            metrics,
            &mut idx,
            context,
            payload_kind,
            target_uncompressed_len,
            workspace,
        ) else {
            // `build_v3_batch` always consumes at least one metric when one is available, but guard against spinning
            // on a batch that somehow produced nothing.
            if idx == batch_start {
                error!(
                    payload_kind,
                    "V3 batching made no progress; dropping remaining metrics."
                );
                context.record_dropped_metrics(metrics.len() - idx);
                break;
            }
            continue;
        };

        let requests =
            match create_v3_batch_request(endpoint_uri, batch, context, payload_kind, &mut workspace.ratio).await {
                Some(request) => vec![request],
                // Split when the real request exceeds the limit despite sizing against the byte target. The target
                // adjusts from the compression ratios of emitted payloads.
                None => {
                    split_and_encode_oversized_v3_range(
                        endpoint_uri,
                        metrics,
                        batch_start..idx,
                        context,
                        payload_kind,
                        workspace,
                    )
                    .await
                }
            };

        for payload_request in requests {
            if sampled_destinations.is_some() {
                shadow_requests.push(payload_request);
                continue;
            }
            flush_payload(
                payload_request.request,
                payload_request.event_count,
                payload_request.data_point_count,
                payloads_tx,
                payload_info,
            )
            .await?;
            debug!(
                payload_kind,
                events = payload_request.event_count,
                data_points = payload_request.data_point_count,
                "Sent V3 payload."
            );
        }
    }

    if let Some(sampled_destinations) = sampled_destinations {
        // Validation requires the complete metric set from the already-dispatched V2 baseline.
        if shadow_requests.iter().map(|request| request.event_count).sum::<usize>() != metrics.len() {
            return Ok(());
        }
        let request_count = shadow_requests.len();
        for (request_index, request) in shadow_requests.into_iter().enumerate() {
            shadow::enqueue_sketch_request(
                request.request,
                request.event_count,
                request.data_point_count,
                payloads_tx,
                SketchShadowMetadata {
                    sampled_destinations: Arc::clone(&sampled_destinations),
                    request_index,
                    request_count,
                    is_shadow: true,
                },
            )
            .await?;
        }
    }
    Ok(())
}

fn record_v3_serializer_stats(telemetry: &V3SerializerTelemetry, stats: &V3EncoderStats) {
    telemetry.record_values_count(stats.value_encoding_stats);

    for column in &stats.columns {
        let uncompressed_size = column.range.len() as u64;
        let compressed_size = column.compressed_len as u64;
        telemetry.record_column_size(column.field_number, uncompressed_size, compressed_size);
    }
}

/// Measures the compressed size of each V3 column, for telemetry purposes.
///
/// This is deliberately separate from building the request: it is only worth paying for columns belonging to a request
/// that will actually be sent, since oversized requests are discarded and re-encoded as smaller ranges.
async fn measure_v3_column_compressed_sizes(
    stats: &mut V3EncoderStats, payload: &[u8], compression_scheme: CompressionScheme,
) -> Result<(), GenericError> {
    for column in &mut stats.columns {
        column.compressed_len = compressed_v3_len(&payload[column.range.clone()], compression_scheme)
            .await
            .error_context("Failed to measure V3 column compressed size.")?;
    }

    Ok(())
}

async fn compressed_v3_len(bytes: &[u8], compression_scheme: CompressionScheme) -> Result<usize, GenericError> {
    if matches!(compression_scheme, CompressionScheme::Noop) {
        return Ok(bytes.len());
    }

    let buffer = ChunkedBytesBuffer::new(RB_BUFFER_CHUNK_SIZE);
    let mut compressor = Compressor::from_scheme(compression_scheme, buffer);
    compressor
        .write_all(bytes)
        .await
        .error_context("Failed to compress V3 bytes.")?;
    compressor
        .flush()
        .await
        .error_context("Failed to flush V3 compressor.")?;
    compressor
        .shutdown()
        .await
        .error_context("Failed to shutdown V3 compressor.")?;

    Ok(compressor.into_inner().freeze().len())
}

async fn flush_payload(
    request: Request<FrozenChunkedBytesBuffer>, event_count: usize, data_point_count: usize,
    payloads_tx: &mut mpsc::Sender<Payload>, payload_info: Option<MetricsPayloadInfo>,
) -> Result<(), GenericError> {
    let mut payload_meta = PayloadMetadata::from_event_and_data_point_count(event_count, data_point_count);
    if let Some(info) = payload_info {
        payload_meta = payload_meta.with(info);
    }
    let http_payload = HttpPayload::new(payload_meta, request);
    let payload = Payload::Http(http_payload);

    payloads_tx
        .send(payload)
        .await
        .error_context("Failed to send payload.")?;

    Ok(())
}

// Encodes a batch of metrics to V3 columnar format.
#[cfg(test)]
fn encode_v3_metrics_batch<'a>(
    metrics: impl IntoIterator<Item = &'a Metric>, additional_tags: &SharedTagSet,
) -> Result<V3EncodedMetrics, GenericError> {
    let mut writer = V3Writer::new();
    let mut tags_deduplicator = ReusableDeduplicator::new();

    for metric in metrics.into_iter().filter(|metric| metric_has_emittable_values(metric)) {
        write_metric_to_v3(&mut writer, metric, additional_tags, &mut tags_deduplicator);
    }

    writer
        .finalize()
        .map_err(|e| generic_error!("Failed to serialize V3 payload: {}", e))
}

/// Returns `true` if the encoders can write `sketch` as a sketch point.
///
/// A sketch point needs a count or bins, and a finite summary. The wire formats have no way to leave out one summary
/// field, and a zero in its place is a false value. So the encoders skip the whole point, as they skip a non-finite
/// scalar point. The Agent writes a non-finite summary as it is.
pub(super) fn sketch_has_emittable_values(sketch: &DDSketch) -> bool {
    let has_values = !sketch.is_empty() || !sketch.bins().is_empty();
    let summary = [
        sketch.stored_min(),
        sketch.stored_max(),
        sketch.stored_sum(),
        sketch.stored_avg(),
    ];
    has_values && summary.into_iter().all(f64::is_finite)
}

pub(super) fn metric_has_emittable_values(metric: &Metric) -> bool {
    match metric.values() {
        MetricValues::Counter(points) | MetricValues::Rate(points, _) | MetricValues::Gauge(points) => {
            points.into_iter().any(|(_, value)| emittable_scalar_point(value))
        }
        MetricValues::Set(points) => points.into_iter().any(|(_, value)| emittable_scalar_point(value)),
        MetricValues::Distribution(sketches) => sketches
            .into_iter()
            .any(|(_, sketch)| sketch_has_emittable_values(sketch)),
        MetricValues::Histogram(points) => points
            .into_iter()
            .any(|(_, histogram)| histogram_has_emittable_values(histogram)),
    }
}

/// Returns the number of points of `metric` that the encoders write.
pub(super) fn emittable_point_count(metric: &Metric) -> usize {
    match metric.values() {
        MetricValues::Counter(points) | MetricValues::Rate(points, _) | MetricValues::Gauge(points) => points
            .into_iter()
            .filter(|(_, value)| emittable_scalar_point(*value))
            .count(),
        MetricValues::Set(points) => points
            .into_iter()
            .filter(|(_, value)| emittable_scalar_point(*value))
            .count(),
        MetricValues::Distribution(sketches) => sketches
            .into_iter()
            .filter(|(_, sketch)| sketch_has_emittable_values(sketch))
            .count(),
        MetricValues::Histogram(points) => points
            .into_iter()
            .filter(|(_, histogram)| histogram_has_emittable_values(histogram))
            .count(),
    }
}

/// Converts `histogram` to the sketch that the encoders write for it.
///
/// Its samples are finite, but their sum can still overflow, so the sketch may not be emittable.
pub(super) fn histogram_to_sketch(histogram: &Histogram) -> DDSketch {
    let mut sketch = DDSketch::default();
    for sample in histogram.samples() {
        sketch.insert_n(sample.value.into_inner(), sample.weight.0 as u64);
    }
    sketch
}

/// Returns `sketch_has_emittable_values(&histogram_to_sketch(histogram))` without building the sketch.
///
/// This computes the sketch summary as `DDSketch::adjust_basic_stats` does, in the same order, so it gives the same
/// non-finite results. The running average can overflow even when the sum does not: samples of `-1e308` and then
/// `1e308` sum to zero, but the average steps by `(1e308 - -1e308) / 2`, which is infinite. Every sample adds at least
/// one bin, so the sketch has values if the histogram has samples.
fn histogram_has_emittable_values(histogram: &Histogram) -> bool {
    let samples = histogram.samples();
    let mut count = 0u64;
    let mut min = f64::MAX;
    let mut max = f64::MIN;
    let mut sum = 0.0;
    let mut avg = 0.0;
    for sample in samples {
        let v = sample.value.into_inner();
        let n = sample.weight.0 as u64;
        min = min.min(v);
        max = max.max(v);
        count += n;
        sum += v * n as f64;
        if n == 1 {
            avg += (v - avg) / count as f64;
        } else {
            avg += (v - avg) * n as f64 / count as f64;
        }
    }
    !samples.is_empty() && [min, max, sum, avg].into_iter().all(f64::is_finite)
}

/// Writes a single metric to the V3 writer.
fn write_metric_to_v3(
    writer: &mut V3Writer, metric: &Metric, additional_tags: &SharedTagSet,
    promoted_tags_deduplicator: &mut ReusableDeduplicator<str>,
) {
    let metric_type = match metric.values() {
        MetricValues::Counter(..) => V3MetricType::Count,
        MetricValues::Rate(..) => V3MetricType::Rate,
        MetricValues::Gauge(..) | MetricValues::Set(..) => V3MetricType::Gauge,
        MetricValues::Histogram(..) | MetricValues::Distribution(..) => V3MetricType::Sketch,
    };
    let is_sketch = metric_type == V3MetricType::Sketch;

    let context = metric.context();
    let mut builder = writer.write(metric_type, context.name());

    let mut promoted_tags = SmallVec::<[(&str, bool); 4]>::new();
    let tags = context
        .tags()
        .into_iter()
        .map(|tag| (tag, false))
        .chain(additional_tags.into_iter().map(|tag| (tag.as_str(), false)))
        .chain(context.origin_tags().into_iter().map(|tag| (tag.as_str(), true)));
    builder.set_unique_tags(tags.filter_map(|(tag, is_origin)| {
        if !is_sketch && SeriesResources::is_reserved_tag(tag) {
            promoted_tags.push((tag, is_origin));
            None
        } else {
            Some(tag)
        }
    }));

    let mut resources = if promoted_tags.is_empty() {
        SmallVec::new()
    } else {
        // Tags use instrumented/additional/origin order, but resources give origin tags first position.
        let (other, origin) = promoted_tags.split_at(promoted_tags.partition_point(|(_, is_origin)| !is_origin));
        let tags = origin.iter().chain(other).map(|(tag, _)| *tag);
        let SeriesResources {
            device, mut resources, ..
        } = SeriesResources::from_tags(tags, promoted_tags_deduplicator);
        if let Some(device) = device {
            resources.insert(0, ("device", device));
        }
        resources
    };
    if let Some(host) = context.host().filter(|host| !host.is_empty()) {
        resources.insert(0, ("host", host));
    }
    builder.set_resources(&resources);

    // Origin metadata
    if let Some(origin) = metric.metadata().origin() {
        match origin {
            MetricOrigin::SourceType(source_type) => {
                builder.set_source_type(source_type.as_ref());
            }
            MetricOrigin::OriginMetadata {
                product,
                subproduct,
                product_detail,
            } => {
                builder.set_origin(*product, *subproduct, *product_detail, false);
            }
        }
    }

    if metric_type != V3MetricType::Sketch {
        if let Some(unit) = metric.metadata().unit() {
            builder.set_unit(unit);
        }
    }

    // Points based on metric type
    match metric.values() {
        MetricValues::Counter(points) | MetricValues::Gauge(points) => {
            for (ts, val) in points {
                if !emittable_scalar_point(val) {
                    continue;
                }
                let timestamp = ts.map(|t| t.get() as i64).unwrap_or(0);
                builder.add_point(timestamp, val);
            }
        }
        MetricValues::Rate(points, interval) => {
            builder.set_interval(interval.as_secs());
            for (ts, val) in points {
                // Scale by interval as done in V2. A zero interval is an unnormalized rate.
                let scaled = if interval.is_zero() {
                    val
                } else {
                    val / interval.as_secs_f64()
                };
                if !emittable_scalar_point(scaled) {
                    continue;
                }
                let timestamp = ts.map(|t| t.get() as i64).unwrap_or(0);
                builder.add_point(timestamp, scaled);
            }
        }
        MetricValues::Set(points) => {
            // Set values are already converted to count in the iterator
            for (ts, count) in points {
                if !emittable_scalar_point(count) {
                    continue;
                }
                let timestamp = ts.map(|t| t.get() as i64).unwrap_or(0);
                builder.add_point(timestamp, count);
            }
        }
        MetricValues::Distribution(sketches) => {
            for (ts, sketch) in sketches {
                let timestamp = ts.map(|t| t.get() as i64).unwrap_or(0);
                if sketch_has_emittable_values(sketch) {
                    let bin_keys: Vec<i32> = sketch.bins().iter().map(|b| b.key()).collect();
                    let bin_counts: Vec<u32> = sketch.bins().iter().map(|b| b.count()).collect();
                    builder.add_sketch(
                        timestamp,
                        sketch.count() as i64,
                        sketch.stored_sum(),
                        sketch.stored_min(),
                        sketch.stored_max(),
                        &bin_keys,
                        &bin_counts,
                    );
                }
            }
        }
        MetricValues::Histogram(histograms) => {
            for (ts, histogram) in histograms {
                let timestamp = ts.map(|t| t.get() as i64).unwrap_or(0);
                let sketch = histogram_to_sketch(histogram);
                if sketch_has_emittable_values(&sketch) {
                    let bin_keys: Vec<i32> = sketch.bins().iter().map(|b| b.key()).collect();
                    let bin_counts: Vec<u32> = sketch.bins().iter().map(|b| b.count()).collect();
                    builder.add_sketch(
                        timestamp,
                        sketch.count() as i64,
                        sketch.sum().unwrap_or(0.0),
                        sketch.min().unwrap_or(0.0),
                        sketch.max().unwrap_or(0.0),
                        &bin_keys,
                        &bin_counts,
                    );
                }
            }
        }
    }

    builder.close();
}

#[inline]
fn emittable_scalar_point(point: f64) -> bool {
    point.is_finite()
}

/// The meaning of one tag for the resources of a series.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SeriesTagKind<'a> {
    /// A tag that the series keeps in its tag list.
    Plain,

    /// A `device:<value>` tag. The value can be empty.
    Device(&'a str),

    /// A `dd.internal.resource:<type>:<name>` tag, with its type and name.
    ///
    /// `None` is a tag whose value has no `:`, an empty type, or an empty name. The encoders remove the tag and add no
    /// resource.
    Resource(Option<(&'a str, &'a str)>),
}

impl<'a> SeriesTagKind<'a> {
    /// Classifies `tag` for the resources of a series.
    ///
    /// The prefixes are case-sensitive. A resource value splits at its first `:`, so the name of a resource can contain
    /// `:`. A bare `device` or `dd.internal.resource` tag has no `:` after its name, so it is a `Plain` tag.
    fn from_tag(tag: &'a str) -> Self {
        if let Some(device) = tag.strip_prefix("device:") {
            Self::Device(device)
        } else if let Some(resource) = tag.strip_prefix("dd.internal.resource:") {
            Self::Resource(
                resource
                    .split_once(':')
                    .filter(|(resource_type, resource_name)| !resource_type.is_empty() && !resource_name.is_empty()),
            )
        } else {
            Self::Plain
        }
    }
}

/// The resources of a series that come from its tags.
///
/// Series encoders remove reserved tags from the tag list, even if a tag adds no resource. Sketches keep every tag
/// and have no resources other than the host.
#[derive(Debug, Default, Eq, PartialEq)]
struct SeriesResources<'a> {
    /// The value of the last `device:` tag, or `None` if there is no such tag or its value is empty.
    device: Option<&'a str>,

    /// The type and name of each valid `dd.internal.resource:` tag, in tag order.
    resources: SmallVec<[(&'a str, &'a str); 4]>,

    /// `false` when no tag is a `device:` or `dd.internal.resource:` tag, so every tag stays.
    ///
    /// This is separate from `device` and `resources` because a malformed `dd.internal.resource:` tag adds no resource
    /// but still leaves the tag list.
    removes_tags: bool,
}

impl<'a> SeriesResources<'a> {
    /// Reads the resources of a series from the tags of `metric` and from `additional_tags`.
    ///
    /// This method reads the origin tags of the context, then the instrumented tags, then `additional_tags`. A `device:`
    /// tag replaces the value of each earlier one, so the last one wins. The Agent also reads the origin tags before the
    /// tags of the metric.
    ///
    /// This method reads the tags through `tags_deduplicator`, which removes duplicate tags. The Agent keeps duplicates.
    /// Thus, `device:a`, `device:b`, `device:a` gives `b`, not `a`. Two copies of one `dd.internal.resource:` tag give
    /// one resource, not two.
    fn from_metric(
        metric: &'a Metric, additional_tags: &'a SharedTagSet, tags_deduplicator: &mut ReusableDeduplicator<str>,
    ) -> Self {
        let tags = || {
            metric
                .context()
                .origin_tags()
                .into_iter()
                .map(Tag::as_str)
                .chain(metric.context().tags())
                .chain(additional_tags.into_iter().map(Tag::as_str))
        };

        // Most series have no `device:` or `dd.internal.resource:` tag. This check skips the deduplicator, which hashes
        // each tag.
        if !tags().any(Self::is_reserved_tag) {
            return Self::default();
        }

        Self::from_tags(tags().filter(|tag| Self::is_reserved_tag(tag)), tags_deduplicator)
    }

    /// Reads resources from tags in precedence order. At least one tag must be reserved.
    fn from_tags(tags: impl Iterator<Item = &'a str>, tags_deduplicator: &mut ReusableDeduplicator<str>) -> Self {
        let mut device = None;
        let mut resources = SmallVec::new();
        for tag in tags_deduplicator.deduplicated(tags) {
            match SeriesTagKind::from_tag(tag) {
                SeriesTagKind::Plain | SeriesTagKind::Resource(None) => {}
                SeriesTagKind::Device(value) => device = Some(value),
                SeriesTagKind::Resource(Some(resource)) => resources.push(resource),
            }
        }

        Self {
            device: device.filter(|device| !device.is_empty()),
            resources,
            removes_tags: true,
        }
    }

    /// Returns `true` if the series keeps `tag` in its tag list.
    fn keeps_tag(&self, tag: &str) -> bool {
        !self.removes_tags || !Self::is_reserved_tag(tag)
    }

    /// Returns `true` if a series removes `tag` from its tag list.
    fn is_reserved_tag(tag: &str) -> bool {
        !matches!(SeriesTagKind::from_tag(tag), SeriesTagKind::Plain)
    }
}

/// Returns every tag of `metric` for the series and sketch encoders, in chain order.
///
/// The chain order is the instrumented tags of the context, then `additional_tags`, then the origin tags of the
/// context. Callers pass the result through a `ReusableDeduplicator`, which keeps the first copy of each tag. Thus, a
/// duplicate keeps the position of its first source in that order: instrumented, then additional, then origin.
fn metric_tags<'a>(metric: &'a Metric, additional_tags: &'a SharedTagSet) -> impl Iterator<Item = &'a str> {
    metric
        .context()
        .tags()
        .into_iter()
        .chain(additional_tags.into_iter().map(Tag::as_str))
        .chain(metric.context().origin_tags().into_iter().map(Tag::as_str))
}

/// Creates a V3 HTTP request from encoded payload data.
async fn create_v3_request(
    endpoint_uri: &str, payload: &[u8], compression_scheme: CompressionScheme,
) -> Result<V3EncodedRequest, GenericError> {
    // Keep the wire payload as one continuous compressed stream. Per-column compressed sizes are measured
    // independently for telemetry.
    let mut header_buf = [0; 16];
    let header_len = {
        let mut header_writer = CodedOutputStream::bytes(&mut header_buf);
        header_writer.write_tag(3, WireType::LengthDelimited)?;
        header_writer.write_uint64_no_tag(payload.len() as u64)?;
        header_writer.flush()?;
        header_writer.total_bytes_written() as usize
    };

    let uncompressed_len = header_len + payload.len();

    let buffer = ChunkedBytesBuffer::new(RB_BUFFER_CHUNK_SIZE);
    let mut compressor = Compressor::from_scheme(compression_scheme, buffer);
    compressor
        .write_all(&header_buf[..header_len])
        .await
        .error_context("Failed to compress V3 payload.")?;
    compressor
        .write_all(payload)
        .await
        .error_context("Failed to compress V3 payload.")?;
    compressor
        .flush()
        .await
        .error_context("Failed to flush V3 compressor.")?;
    compressor
        .shutdown()
        .await
        .error_context("Failed to shutdown V3 compressor.")?;

    let compressed_buf = compressor.into_inner().freeze();
    let compressed_len = compressed_buf.len();

    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(endpoint_uri)
        .header(http::header::CONTENT_TYPE, "application/x-protobuf");

    if let Some(encoding) = content_encoding_for_scheme(compression_scheme) {
        builder = builder.header(http::header::CONTENT_ENCODING, encoding);
    }

    let request = builder
        .body(compressed_buf)
        .map_err(|e| generic_error!("Failed to build V3 request: {}", e))?;

    Ok(V3EncodedRequest {
        request,
        compressed_len,
        uncompressed_len,
    })
}

fn content_encoding_for_scheme(compression_scheme: CompressionScheme) -> Option<HeaderValue> {
    match compression_scheme {
        CompressionScheme::Noop => None,
        CompressionScheme::Gzip(_) => Some(HeaderValue::from_static("gzip")),
        CompressionScheme::Zlib(_) => Some(HeaderValue::from_static("deflate")),
        CompressionScheme::Zstd(_) => Some(HeaderValue::from_static("zstd")),
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, io::Cursor, num::NonZeroU64};

    use bytes::Bytes;
    use datadog_protos::metrics::{v3::MetricData as V3MetricData, SketchPayload};
    use protobuf::Message as _;
    use saluki_core::components::test_util::TestComponentDriver;
    use saluki_core::data_model::{
        event::{
            metric::{context::Context, MetricMetadata, SampleRate},
            Event,
        },
        payload::Payload,
        tags::{Tag, TagSet},
    };
    use saluki_metrics::test::TestRecorder;
    use stringtheory::MetaString;
    use tokio::time::timeout;

    use super::*;
    use crate::common::datadog::{
        config::OpwMetricsSettings,
        protocol::V3Mode,
        test_util::{datadog_metrics_configuration, decompressed_bodies, default_v3_routing, incompressible_string},
    };

    #[tokio::test]
    async fn input_close_flushes_without_waiting_for_the_flush_timeout() {
        let mut config = datadog_metrics_configuration();
        config.flush_timeout = Duration::from_secs(60);
        let (control, mut output) = TestComponentDriver::encoder(config).await.unwrap();
        control
            .send_events([Event::Metric(Metric::counter("final.flush", 1.0))])
            .await;

        let (result, payloads) = timeout(Duration::from_secs(5), async {
            tokio::join!(control.shutdown(), output.collect())
        })
        .await
        .expect("encoder should flush as soon as its input ends");
        result.expect("encoder should stop cleanly");
        assert_eq!(payloads.len(), 1);
    }

    /// Returns a catalog built from the endpoints of `config`, the way the topology builds the one it shares.
    fn catalog_for(config: &DatadogMetricsConfiguration) -> Arc<RoutingTargetCatalog> {
        Arc::new(
            RoutingTargetCatalog::new(&config.primary_endpoint, &config.additional_endpoints)
                .expect("catalog should build"),
        )
    }

    #[test]
    fn routing_targets_address_series_and_sketch_payloads() {
        use crate::common::datadog::{
            METRICS_SERIES_V1_PATH, METRICS_SERIES_V2_PATH, METRICS_SERIES_V3_BETA_PATH, METRICS_SKETCHES_PATH,
        };

        let catalog = catalog_for(&datadog_metrics_configuration());
        for targets in [RoutingTargetSet::new(), catalog.select(|_| true)] {
            let routing_targets = Arc::new(MetricsRoutingTargets::new(targets));
            for (path, info) in [
                (METRICS_SERIES_V1_PATH, MetricsPayloadInfo::v2_series()),
                (METRICS_SERIES_V2_PATH, MetricsPayloadInfo::v2_series()),
                (METRICS_SERIES_V3_BETA_PATH, MetricsPayloadInfo::v3_series()),
                (METRICS_SERIES_V3_PATH, MetricsPayloadInfo::v3_series()),
                (METRICS_SKETCHES_PATH, MetricsPayloadInfo::v2_sketches()),
                (METRICS_SKETCHES_V3_PATH, MetricsPayloadInfo::v3_sketches()),
            ] {
                for tagged in [false, true] {
                    let mut metadata = PayloadMetadata::from_event_count(1);
                    if tagged {
                        metadata.set(info);
                    }
                    let body = ChunkedBytesBuffer::new(RB_BUFFER_CHUNK_SIZE).freeze();
                    let request = Request::builder().uri(path).body(body).unwrap();
                    let payload = Payload::Http(HttpPayload::new(metadata, request));
                    let routed = apply_routing_targets(payload, Some(&routing_targets))
                        .try_into_http_payload()
                        .unwrap();
                    let (metadata, _) = routed.into_parts();
                    let payload_targets = metadata.get::<Arc<MetricsRoutingTargets>>();
                    assert!(Arc::ptr_eq(payload_targets.unwrap(), &routing_targets));
                    assert_eq!(metadata.get::<MetricsPayloadInfo>(), tagged.then_some(&info));
                }
            }
        }
    }

    // TODO: Build a routed encoder and run it end to end, asserting that every payload it dispatches carries the
    // configured routing targets. Nothing covers `build` handing `routing_targets` to the running encoder: if it passed
    // `None` instead, every payload would leave unaddressed and reach every endpoint, and every test would still pass.

    // TODO: The same end-to-end test should cover the run loop sending each payload through
    // `apply_routing_and_dispatch`, including payloads drained at shutdown. A dispatch that bypassed it would also
    // leave payloads unaddressed, and nothing here would notice.

    #[test]
    fn metrics_v3_disabled_by_compressor_uses_v2_only() {
        assert_eq!(MetricsEncoderMode::V2Only, metrics_encoder_mode_for_config(true, true));
        assert_eq!(
            MetricsEncoderMode::V3Enabled,
            metrics_encoder_mode_for_config(true, false)
        );
    }

    #[test]
    fn mixed_v2_and_v3_endpoints_require_both_series_encoders() {
        // The primary Datadog endpoint is V3-authoritative under `datadog_only`, while the additional
        // endpoint is not a Datadog URL and stays on V2.
        let mut config = datadog_metrics_configuration();
        config.use_v3_api.series.enabled = V3Mode::DatadogOnly;
        config.additional_endpoints = HashMap::from([(
            "https://custom.example.com".to_string(),
            vec!["additional-api-key".to_string()],
        )]);

        assert!(config.requires_v2_series(false).expect("endpoints should resolve"));
        assert!(config.requires_v3_series(false).expect("endpoints should resolve"));
    }

    #[test]
    fn sketch_encoders_follow_the_protocols_of_the_endpoints() {
        const CUSTOM: &str = "https://custom.example.com";
        let with_additional = || {
            let mut config = datadog_metrics_configuration();
            config.additional_endpoints = HashMap::from([(CUSTOM.to_string(), vec!["additional-key".to_string()])]);
            config
        };

        let default = datadog_metrics_configuration();
        let mixed = with_additional();
        let mut all_v3 = with_additional();
        all_v3.use_v3_api.sketches.enabled = V3Mode::Enabled;
        let mut opw = all_v3.clone();
        opw.additional_endpoints.clear();
        opw.opw_metrics.observability_pipelines_worker = OpwMetricsSettings {
            enabled: true,
            url: "https://opw.example.com".to_string(),
            use_v3_series: true,
        };
        let mut v2_only = all_v3.clone();
        v2_only.v3_api.sketches.endpoints = vec![v2_only.primary_endpoint.clone()];
        let v2_only = v2_only.with_v2_only();

        for (name, config, expects_v2, expects_v3) in [
            ("default", default, false, true),
            ("mixed", mixed, true, true),
            ("all V3", all_v3, false, true),
            ("OPW", opw, true, false),
            ("V2 only", v2_only, true, false),
        ] {
            assert_eq!(config.requires_v2_sketches(false).unwrap(), expects_v2, "{name}");
            assert_eq!(config.requires_v3_sketches(false).unwrap(), expects_v3, "{name}");
            assert!(config.requires_v2_sketches(true).unwrap(), "{name} with zlib");
            assert!(!config.requires_v3_sketches(true).unwrap(), "{name} with zlib");
        }
    }

    #[test]
    fn routing_targets_limit_protocol_selection_to_payload_targets() {
        // The primary Datadog endpoint is V3-authoritative under `datadog_only`, while the custom additional endpoint
        // stays on V2. Each target set therefore proves that primary and additional endpoints can both be selected or
        // excluded.
        let mut base = datadog_metrics_configuration();
        base.use_v3_api.series.enabled = V3Mode::DatadogOnly;
        base.additional_endpoints = HashMap::from([(
            "https://custom.example.com".to_string(),
            vec!["additional-api-key".to_string()],
        )]);
        let catalog = catalog_for(&base);
        let primary = catalog.select(|target| target.kind() == RoutingTargetKind::Primary);
        let additional = catalog.select(|target| target.kind() == RoutingTargetKind::Additional);

        for (targets, expects_v2, expects_v3) in [
            (primary, false, true),
            (additional, true, false),
            (catalog.select(|_| true), true, true),
            (RoutingTargetSet::new(), false, false),
        ] {
            let config = base.clone().with_routing(Arc::clone(&catalog), targets);
            assert_eq!(config.requires_v2_series(false).unwrap(), expects_v2);
            assert_eq!(config.requires_v3_series(false).unwrap(), expects_v3);
            assert_eq!(config.requires_v2_sketches(false).unwrap(), expects_v2);
            assert_eq!(config.requires_v3_sketches(false).unwrap(), expects_v3);
        }
    }

    #[test]
    fn alternate_metrics_intakes_inherit_the_primary_target_but_keep_their_protocol() {
        for use_vector in [false, true] {
            for use_v3_series in [false, true] {
                let mut base = datadog_metrics_configuration();
                // Give ordinary endpoints the opposite protocol so using the wrong destination is observable.
                base.use_v3_api.series.enabled = if use_v3_series {
                    V3Mode::Disabled
                } else {
                    V3Mode::Enabled
                };
                let alternate = OpwMetricsSettings {
                    enabled: true,
                    url: "https://alternate.example.com".to_string(),
                    use_v3_series,
                };
                if use_vector {
                    base.opw_metrics.vector = alternate;
                } else {
                    base.opw_metrics.observability_pipelines_worker = alternate;
                }
                base.additional_endpoints = HashMap::from([(
                    "https://alternate.example.com".to_string(),
                    vec!["additional-key".to_string()],
                )]);
                let catalog = catalog_for(&base);
                let primary = catalog.select(|target| target.kind() == RoutingTargetKind::Primary);
                let additional = catalog.select(|target| target.kind() == RoutingTargetKind::Additional);
                for (targets, expects_v3) in [(primary, use_v3_series), (additional, !use_v3_series)] {
                    let config = base.clone().with_routing(Arc::clone(&catalog), targets);
                    assert_eq!(config.requires_v2_series(false).unwrap(), !expects_v3);
                    assert_eq!(config.requires_v3_series(false).unwrap(), expects_v3);
                }
            }
        }
    }

    #[test]
    fn all_v2_endpoints_do_not_require_v3_series() {
        let mut config = datadog_metrics_configuration();
        config.use_v3_api.series.enabled = V3Mode::DatadogOnly;
        config.primary_endpoint = "http://127.0.0.1:9091".to_string();

        assert!(config.requires_v2_series(false).expect("endpoints should resolve"));
        assert!(!config.requires_v3_series(false).expect("endpoints should resolve"));
    }

    #[test]
    fn enabled_v3_series_mode_requires_only_v3_series() {
        let mut config = datadog_metrics_configuration();
        config.use_v3_api.series.enabled = V3Mode::Enabled;

        assert!(!config.requires_v2_series(false).expect("endpoints should resolve"));
        assert!(config.requires_v3_series(false).expect("endpoints should resolve"));
    }

    #[test]
    fn v1_series_configuration_takes_precedence_over_v3() {
        let mut config = datadog_metrics_configuration();
        config.use_v2_series_api = false;
        config.use_v3_api.series.enabled = V3Mode::Enabled;

        let series_v3_can_be_enabled =
            series_v3_can_be_enabled_for_config(config.use_v2_series_api, None, false, &config.use_v3_api.series);

        assert!(!series_v3_can_be_enabled);

        assert_eq!(
            MetricsEncoderMode::V2Only,
            metrics_encoder_mode_for_config(series_v3_can_be_enabled, false)
        );

        assert!(
            config.requires_v2_series(false).expect("endpoint should resolve"),
            "V1 configuration must retain the legacy series builder even when V3 is enabled"
        );
    }

    #[test]
    fn endpoint_override_uses_the_overridden_endpoint_protocol() {
        let mut config = datadog_metrics_configuration();
        config.use_v3_api.series.enabled = V3Mode::Disabled;
        config.primary_endpoint = "https://primary.example.com".to_string();
        config.use_v3_api.series.endpoints =
            HashMap::from([("https://v3-mrf.example.com".to_string(), V3Mode::Enabled)]);

        let v2_mrf_config = config
            .clone()
            .with_metrics_endpoint_override("https://v2-mrf.example.com".to_string());
        let v3_mrf_config = config.with_metrics_endpoint_override("https://v3-mrf.example.com".to_string());

        assert!(v2_mrf_config
            .requires_v2_series(false)
            .expect("V2 MRF endpoint should resolve"));
        assert!(!v2_mrf_config
            .requires_v3_series(false)
            .expect("V2 MRF endpoint should resolve"));
        assert!(!v3_mrf_config
            .requires_v2_series(false)
            .expect("V3 MRF endpoint should resolve"));
        assert!(v3_mrf_config
            .requires_v3_series(false)
            .expect("V3 MRF endpoint should resolve"));
    }

    #[test]
    fn an_endpoint_override_drops_the_configured_additional_and_alternate_endpoints() {
        let mut config = datadog_metrics_configuration();
        config.primary_endpoint = "https://primary.example.com".to_string();
        config.additional_endpoints = HashMap::from([(
            "https://additional.example.com".to_string(),
            vec!["additional-api-key".to_string()],
        )]);
        config.opw_metrics.observability_pipelines_worker = OpwMetricsSettings {
            enabled: true,
            url: "https://opw.example.com".to_string(),
            use_v3_series: true,
        };

        let config = config.with_metrics_endpoint_override("https://mrf.example.com".to_string());

        assert_eq!("https://mrf.example.com", config.primary_endpoint);
        assert!(config.additional_endpoints.is_empty());
        assert_eq!(None, config.opw_metrics.selected_endpoint().map(|opw| opw.url));
    }

    #[test]
    fn v2_only_override_requires_only_v2_series() {
        let mut config = datadog_metrics_configuration();
        config.use_v3_api.series.enabled = V3Mode::Enabled;
        let config = config.with_v2_only();

        assert_eq!(V3Mode::Disabled, config.use_v3_api.series.enabled);
        assert!(config.use_v3_api.series.endpoints.is_empty());
        assert!(config.requires_v2_series(false).expect("endpoint should resolve"));
        assert!(!config.requires_v3_series(false).expect("endpoint should resolve"));
    }

    #[test]
    fn agent_default_v3_does_not_enable_opw_only_encoder_mode() {
        let series_config = default_v3_routing();
        // An alternate intake whose URL cannot resolve does not fall through to the Vector intake.
        let opw_metrics = OpwMetricsConfiguration {
            observability_pipelines_worker: OpwMetricsSettings {
                enabled: true,
                url: "http://[::1".to_string(),
                use_v3_series: false,
            },
            vector: OpwMetricsSettings {
                enabled: true,
                url: "http://vector.example.com".to_string(),
                use_v3_series: false,
            },
        };
        let invalid_metrics_primary_override = selected_metrics_primary_v3_override(&opw_metrics);

        assert!(!series_v3_can_be_enabled_for_config(
            true,
            Some(false),
            false,
            &series_config
        ));
        assert!(series_v3_can_be_enabled_for_config(
            true,
            Some(true),
            false,
            &series_config
        ));
        assert!(series_v3_can_be_enabled_for_config(
            true,
            Some(false),
            true,
            &series_config
        ));
        assert_eq!(None, invalid_metrics_primary_override);
        assert!(series_v3_can_be_enabled_for_config(
            true,
            invalid_metrics_primary_override,
            false,
            &series_config
        ));
    }

    #[test]
    fn v3_encodes_zero_count_distribution_with_bins() {
        let mut sketch = DDSketch::default();
        sketch.insert_n(42.0, 10);
        sketch.set_count(0);
        sketch.set_min(40.0);
        sketch.set_max(45.0);
        sketch.set_sum(123.0);
        sketch.set_avg(0.0);

        let metric = Metric::from_parts(
            Context::from_static_parts("zero.count.distribution", &[]),
            MetricValues::distribution((123_u64, sketch)),
            MetricMetadata::default(),
        );

        let encoded = encode_v3_metrics_batch(&[metric], &SharedTagSet::default())
            .expect("zero-count distribution should encode to V3");
        let metric_data = V3MetricData::parse_from_bytes(&encoded.payload).expect("V3 metric data should decode");

        assert_eq!(metric_data.numPoints, vec![1]);
    }

    #[test]
    fn v3_skips_empty_distribution() {
        let metric = Metric::from_parts(
            Context::from_static_parts("empty.distribution", &[]),
            MetricValues::distribution((123_u64, DDSketch::default())),
            MetricMetadata::default(),
        );

        let encoded =
            encode_v3_metrics_batch(&[metric], &SharedTagSet::default()).expect("empty distribution should encode");
        let metric_data = V3MetricData::parse_from_bytes(&encoded.payload).expect("V3 metric data should decode");

        assert!(metric_data.numPoints.is_empty());
    }

    #[tokio::test]
    async fn create_v3_request_uses_configured_endpoint_uri() {
        let encoded = V3Writer::new().finalize().expect("empty V3 payload should encode");
        let request = create_v3_request(
            "/api/intake/metrics/custom/series",
            &encoded.payload,
            CompressionScheme::noop(),
        )
        .await
        .expect("request should be created");

        assert_eq!("/api/intake/metrics/custom/series", request.request.uri());
    }

    #[tokio::test]
    async fn create_v3_request_uses_single_stream_body_and_column_telemetry() {
        let metrics = vec![Metric::counter("v3.single.stream", 42.0)];
        let mut encoded =
            encode_v3_metrics_batch(&metrics, &SharedTagSet::default()).expect("metrics should encode to V3");
        let expected_payload = encoded.payload.clone();

        let request = create_v3_request(METRICS_SERIES_V3_PATH, &encoded.payload, CompressionScheme::noop())
            .await
            .expect("request should be created");
        measure_v3_column_compressed_sizes(&mut encoded.stats, &encoded.payload, CompressionScheme::noop())
            .await
            .expect("column compressed sizes should be measured");

        for column in &encoded.stats.columns {
            assert_eq!(column.compressed_len, column.range.len());
        }

        let mut expected_body = Vec::new();
        {
            let mut os = CodedOutputStream::vec(&mut expected_body);
            os.write_tag(3, WireType::LengthDelimited).unwrap();
            os.write_uint64_no_tag(expected_payload.len() as u64).unwrap();
            os.flush().unwrap();
        }
        expected_body.extend_from_slice(&expected_payload);

        assert_eq!(request.request.into_body().into_bytes(), Bytes::from(expected_body));
    }

    #[tokio::test]
    async fn create_v3_request_zstd_body_decodes_to_metric_payload() {
        let metrics = vec![Metric::counter("v3.single.stream.zstd", 42.0)];
        let mut encoded =
            encode_v3_metrics_batch(&metrics, &SharedTagSet::default()).expect("metrics should encode to V3");
        let expected_payload = encoded.payload.clone();

        let request = create_v3_request(
            METRICS_SERIES_V3_PATH,
            &encoded.payload,
            CompressionScheme::zstd_default(),
        )
        .await
        .expect("request should be created");
        measure_v3_column_compressed_sizes(&mut encoded.stats, &encoded.payload, CompressionScheme::zstd_default())
            .await
            .expect("column compressed sizes should be measured");

        for column in &encoded.stats.columns {
            let expected_compressed_len = compressed_v3_len(
                &encoded.payload[column.range.clone()],
                CompressionScheme::zstd_default(),
            )
            .await
            .expect("column compressed size should be measured");
            assert_eq!(column.compressed_len, expected_compressed_len);
        }

        let mut expected_body = Vec::new();
        {
            let mut os = CodedOutputStream::vec(&mut expected_body);
            os.write_tag(3, WireType::LengthDelimited).unwrap();
            os.write_uint64_no_tag(expected_payload.len() as u64).unwrap();
            os.flush().unwrap();
        }
        expected_body.extend_from_slice(&expected_payload);

        let decoded_body = zstd::stream::decode_all(Cursor::new(request.request.into_body().into_bytes()))
            .expect("compressed V3 body should decode");
        assert_eq!(decoded_body, expected_body);
    }

    #[test]
    fn v3_drops_non_finite_scalar_points() {
        const NUM_POINTS_FIELD_NUMBER: u32 = 15;
        const VALUE_SINT64_FIELD_NUMBER: u32 = 17;

        let metrics = vec![
            Metric::from_parts(
                Context::from_static_parts("v3.finite.counter", &[]),
                MetricValues::counter([(1, 1.0_f64), (2, f64::NAN), (3, f64::INFINITY), (4, 2.0)]),
                MetricMetadata::default(),
            ),
            Metric::from_parts(
                Context::from_static_parts("v3.finite.gauge", &[]),
                MetricValues::gauge([(1, 3.0_f64), (2, f64::NAN), (3, 4.0)]),
                MetricMetadata::default(),
            ),
            Metric::from_parts(
                Context::from_static_parts("v3.finite.rate", &[]),
                MetricValues::rate(
                    [(1, 30.0_f64), (2, f64::INFINITY), (3, f64::NAN)],
                    Duration::from_secs(10),
                ),
                MetricMetadata::default(),
            ),
            Metric::set("v3.finite.set", "alpha"),
        ];

        let encoded = encode_v3_metrics_batch(&metrics, &SharedTagSet::default()).expect("metrics should encode to V3");
        let column = |field_number| {
            encoded
                .stats
                .columns
                .iter()
                .find(|column| column.field_number == field_number)
                .map(|column| &encoded.payload[column.range.clone()])
        };

        assert_eq!(column(NUM_POINTS_FIELD_NUMBER), Some(&[2, 2, 1, 1][..]));
        // Values are 1, 2, 3, 4, 3 (rate scaled by 10s), and 1 (set cardinality), encoded as sint64.
        assert_eq!(column(VALUE_SINT64_FIELD_NUMBER), Some(&[2, 4, 6, 8, 6, 2][..]));
        assert_eq!(encoded.stats.value_encoding_stats.sint64, 6);
        assert_eq!(encoded.stats.value_encoding_stats.float64, 0);
    }

    // A metric of only non-finite points is not written, and the finite metric of the same context is, whatever the
    // order. The Agent writes these points as they are. It picks the value column of a series from the kinds of its
    // points: a NaN is a float64 value, and an infinity is a float32 value. ADP writes neither.
    // https://github.com/DataDog/datadog-agent/blob/92824ec3d3f4a4c5b0926452999a39df5b4eb850/pkg/serializer/internal/metrics/iterable_series_v3.go#L510-L545
    // https://github.com/DataDog/datadog-agent/blob/92824ec3d3f4a4c5b0926452999a39df5b4eb850/pkg/serializer/internal/metrics/iterable_series_v3.go#L1202-L1229
    #[test]
    fn v3_drops_a_metric_of_only_non_finite_points_and_writes_a_finite_metric_of_the_same_context() {
        let context = Context::from_static_parts("overflow.series", &[]);
        let non_finite = Metric::from_parts(
            context.clone(),
            MetricValues::counter([(1, f64::NAN), (2, f64::INFINITY), (3, f64::NEG_INFINITY)]),
            MetricMetadata::default(),
        );
        let finite = Metric::from_parts(context, MetricValues::counter((4, 5e307)), MetricMetadata::default());

        for metrics in [[non_finite.clone(), finite.clone()], [finite, non_finite]] {
            let encoded =
                encode_v3_metrics_batch(&metrics, &SharedTagSet::default()).expect("metrics should encode to V3");
            let metric_data = V3MetricData::parse_from_bytes(&encoded.payload).expect("V3 metric data should decode");

            assert_eq!(metric_data.numPoints, vec![1]);
            assert_eq!(metric_data.valsFloat64, vec![5e307]);
            assert!(metric_data.valsFloat32.is_empty());
            assert!(metric_data.valsSint64.is_empty());
        }
    }

    /// A sketch of two observations of 1.0, with a finite summary.
    fn finite_sketch() -> DDSketch {
        let mut sketch = DDSketch::default();
        sketch.insert_n(1.0, 2);
        sketch
    }

    /// Each sketch of two observations whose summary has one non-finite field, and the name of that field.
    fn non_finite_summary_sketches() -> Vec<(String, DDSketch)> {
        let mut sketches = Vec::new();
        for field in ["min", "max", "sum", "avg"] {
            for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                let mut sketch = finite_sketch();
                match field {
                    "min" => sketch.set_min(value),
                    "max" => sketch.set_max(value),
                    "sum" => sketch.set_sum(value),
                    _ => sketch.set_avg(value),
                }
                sketches.push((format!("{field} {value}"), sketch));
            }
        }
        sketches
    }

    /// A distribution of `sketches`, stamped in order starting at 1.
    fn distribution(context: &Context, sketches: Vec<DDSketch>) -> Metric {
        let points = (1..).zip(sketches).map(|(ts, sketch)| (NonZeroU64::new(ts), sketch));
        Metric::from_parts(
            context.clone(),
            MetricValues::Distribution(points.collect()),
            MetricMetadata::default(),
        )
    }

    #[test]
    fn a_sketch_is_emittable_with_values_and_a_finite_summary() {
        assert!(sketch_has_emittable_values(&finite_sketch()));
        assert!(!sketch_has_emittable_values(&DDSketch::default()));

        // A count of zero with bins and a zero summary stays emittable.
        let mut zero_count = finite_sketch();
        zero_count.set_count(0);
        zero_count.set_sum(0.0);
        zero_count.set_avg(0.0);
        zero_count.set_min(0.0);
        zero_count.set_max(0.0);
        assert!(sketch_has_emittable_values(&zero_count));

        for (field, sketch) in non_finite_summary_sketches() {
            assert!(!sketch_has_emittable_values(&sketch), "{field}");
        }
    }

    // The Agent writes the summary of a sketch as it is, so it sends a NaN or an infinite minimum, maximum or sum. ADP
    // skips the sketch point instead, as it skips a non-finite scalar point.
    // https://github.com/DataDog/datadog-agent/blob/256236cec94fa81bcb902de3e559f3c33b094db8/pkg/serializer/internal/metrics/iterable_series_v3.go#L594-L658
    #[test]
    fn v3_skips_a_sketch_point_with_a_non_finite_summary() {
        let context = Context::from_static_parts("v3.sketch.summary", &[]);
        for (field, sketch) in non_finite_summary_sketches() {
            let metric = distribution(&context, vec![finite_sketch(), sketch]);
            let encoded =
                encode_v3_metrics_batch(&[metric], &SharedTagSet::default()).expect("sketch should encode to V3");
            let metric_data = V3MetricData::parse_from_bytes(&encoded.payload).expect("V3 metric data should decode");

            assert_eq!(metric_data.numPoints, vec![1], "{field}");
            assert_eq!(metric_data.timestamps, vec![1], "{field}");
            assert_eq!(metric_data.sketchNumBins, vec![1], "{field}");
        }
    }

    // A distribution of only sketch points with a non-finite summary is not written, and the finite distribution of
    // the same context is, whatever the order.
    #[test]
    fn v3_drops_a_distribution_of_only_non_finite_summaries_and_writes_a_finite_one_of_the_same_context() {
        let context = Context::from_static_parts("v3.sketch.summary", &[]);
        let non_finite = distribution(
            &context,
            non_finite_summary_sketches()
                .into_iter()
                .map(|(_, sketch)| sketch)
                .collect(),
        );
        let finite = distribution(&context, vec![finite_sketch()]);

        for metrics in [[non_finite.clone(), finite.clone()], [finite, non_finite]] {
            let encoded =
                encode_v3_metrics_batch(&metrics, &SharedTagSet::default()).expect("sketches should encode to V3");
            let metric_data = V3MetricData::parse_from_bytes(&encoded.payload).expect("V3 metric data should decode");

            assert_eq!(metric_data.types.len(), 1);
            assert_eq!(metric_data.numPoints, vec![1]);
            assert_eq!(metric_data.sketchNumBins, vec![1]);
        }
    }

    /// A histogram of two samples of `value`.
    fn histogram_of(value: f64) -> Histogram {
        let mut histogram = Histogram::default();
        histogram.insert(value, SampleRate::unsampled());
        histogram.insert(value, SampleRate::unsampled());
        histogram
    }

    /// A histogram metric of `histograms`, stamped in order starting at 1.
    fn histogram_metric(context: &Context, histograms: Vec<Histogram>) -> Metric {
        let points = (1..)
            .zip(histograms)
            .map(|(ts, histogram)| (NonZeroU64::new(ts), histogram));
        Metric::from_parts(
            context.clone(),
            MetricValues::Histogram(points.collect()),
            MetricMetadata::default(),
        )
    }

    // The samples of a histogram are finite, but their sum can overflow. A histogram whose every point overflows has no
    // sketch point to write, so it is not written, and the finite histogram of the same context is, whatever the order.
    #[test]
    fn v3_drops_a_histogram_whose_every_sum_overflows_and_writes_a_finite_one_of_the_same_context() {
        let context = Context::from_static_parts("v3.histogram.overflow", &[]);
        let overflowing = histogram_metric(&context, vec![histogram_of(f64::MAX), histogram_of(f64::MAX)]);
        let finite = histogram_metric(&context, vec![histogram_of(1.0)]);
        assert!(!metric_has_emittable_values(&overflowing));

        for metrics in [[overflowing.clone(), finite.clone()], [finite, overflowing]] {
            let encoded =
                encode_v3_metrics_batch(&metrics, &SharedTagSet::default()).expect("histograms should encode to V3");
            let metric_data = V3MetricData::parse_from_bytes(&encoded.payload).expect("V3 metric data should decode");

            assert_eq!(metric_data.types.len(), 1);
            assert_eq!(metric_data.numPoints, vec![1]);
        }
    }

    // The admission check of a histogram computes the summary of the sketch that the histogram converts to, without
    // building the sketch, so it has to give the same answer as the sketch.
    #[test]
    fn a_histogram_is_emittable_exactly_when_its_sketch_is() {
        let cases = [
            ("empty", &[][..], false),
            ("all finite", &[(-5.0, 1.0), (2.0, 1.0), (5.0, 1.0)][..], true),
            ("all finite with weights", &[(1.0, 3.0), (2.0, 5.0)][..], true),
            ("overflowing sum", &[(f64::MAX, 1.0), (f64::MAX, 1.0)][..], false),
            ("overflowing weighted sum", &[(f64::MAX, 2.0)][..], false),
            ("overflowing running average", &[(-1e308, 1.0), (1e308, 1.0)][..], false),
            ("large finite samples", &[(1e308, 1.0), (-1e307, 1.0)][..], true),
            ("weight under one", &[(1.0, 0.5)][..], false),
        ];

        for (name, samples, emittable) in cases {
            let histogram = Histogram::from_weighted_samples(samples.iter().copied(), 1.0, true);
            let sketch = histogram_to_sketch(&histogram);
            assert_eq!(sketch_has_emittable_values(&sketch), emittable, "{name}");
            assert_eq!(histogram_has_emittable_values(&histogram), emittable, "{name}");
        }

        // The running average overflows even though the sum does not.
        let histogram = Histogram::from_weighted_samples([(-1e308, 1.0), (1e308, 1.0)], 1.0, false);
        let sketch = histogram_to_sketch(&histogram);
        assert_eq!(sketch.stored_sum(), 0.0);
        assert_eq!(sketch.stored_avg(), f64::INFINITY);
    }

    #[test]
    fn the_point_count_of_a_metric_leaves_out_skipped_points() {
        let context = Context::from_static_parts("point.count", &[]);
        let (_, non_finite) = non_finite_summary_sketches().remove(0);
        let mixed_distribution = distribution(&context, vec![finite_sketch(), non_finite]);
        let mixed_histogram = histogram_metric(&context, vec![histogram_of(f64::MAX), histogram_of(1.0)]);
        let mixed_gauge = Metric::gauge(context.clone(), [(1u64, 1.0), (2u64, f64::NAN), (3u64, 2.0)]);

        assert_eq!(emittable_point_count(&mixed_distribution), 1);
        assert_eq!(emittable_point_count(&mixed_histogram), 1);
        assert_eq!(emittable_point_count(&mixed_gauge), 2);
    }

    #[test]
    fn v3_encodes_zero_interval_rate_without_scaling() {
        const NUM_POINTS_FIELD_NUMBER: u32 = 15;
        const VALUE_SINT64_FIELD_NUMBER: u32 = 17;

        let metrics = vec![Metric::rate("v3.unnormalized.rate", 42.0, Duration::ZERO)];
        let encoded = encode_v3_metrics_batch(&metrics, &SharedTagSet::default()).expect("rate should encode to V3");
        let column = |field_number| {
            encoded
                .stats
                .columns
                .iter()
                .find(|column| column.field_number == field_number)
                .map(|column| &encoded.payload[column.range.clone()])
        };

        assert_eq!(column(NUM_POINTS_FIELD_NUMBER), Some(&[1][..]));
        assert_eq!(column(VALUE_SINT64_FIELD_NUMBER), Some(&[84][..]));
    }

    #[tokio::test]
    async fn v3_serializer_stats_record_agent_style_value_and_column_counters() {
        const VALUE_SINT64_FIELD_NUMBER: u32 = 17;

        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let serializer_telemetry = V3SerializerTelemetry::from_builder(&MetricsBuilder::default());
        let metrics = vec![
            Metric::gauge("v3.telemetry.zero", [(123, 0.0), (124, 0.0)]),
            Metric::counter("v3.telemetry.sint64", [(123, 100.0), (124, 200.0)]),
            Metric::gauge("v3.telemetry.float32", [(123, 1.5), (124, 2.25)]),
            Metric::gauge("v3.telemetry.float64", [(123, (1i64 << 30) as f64), (124, 1.5)]),
        ];
        let mut encoded =
            encode_v3_metrics_batch(&metrics, &SharedTagSet::default()).expect("metrics should encode to V3");
        measure_v3_column_compressed_sizes(&mut encoded.stats, &encoded.payload, CompressionScheme::noop())
            .await
            .expect("column compressed sizes should be measured");

        let value_sint64_column = encoded
            .stats
            .columns
            .iter()
            .find(|column| column.field_number == VALUE_SINT64_FIELD_NUMBER)
            .expect("sint64 value column should be present");
        let value_sint64_len = value_sint64_column.range.len() as u64;
        assert_eq!(value_sint64_column.compressed_len as u64, value_sint64_len);

        record_v3_serializer_stats(&serializer_telemetry, &encoded.stats);

        assert_eq!(
            recorder.counter(("serializer.v3_values_count", &[("type", "zero")])),
            Some(2)
        );
        assert_eq!(
            recorder.counter(("serializer.v3_values_count", &[("type", "sint64")])),
            Some(2)
        );
        assert_eq!(
            recorder.counter(("serializer.v3_values_count", &[("type", "float32")])),
            Some(2)
        );
        assert_eq!(
            recorder.counter(("serializer.v3_values_count", &[("type", "float64")])),
            Some(2)
        );
        assert_eq!(
            recorder.counter((
                "serializer.v3_column_size",
                &[("column", "ValueSint64"), ("compressed", "uncompressed")]
            )),
            Some(value_sint64_len)
        );
        assert_eq!(
            recorder.counter((
                "serializer.v3_column_size",
                &[("column", "ValueSint64"), ("compressed", "compressed")]
            )),
            Some(value_sint64_len)
        );
    }

    async fn create_v3_test_request(metrics: &[Metric]) -> V3EncodedRequest {
        let encoded = encode_v3_metrics_batch(metrics, &SharedTagSet::default()).expect("metrics should encode to V3");
        create_v3_request(METRICS_SERIES_V3_PATH, &encoded.payload, CompressionScheme::noop())
            .await
            .expect("request should be created")
    }

    fn test_v3_flush_context<'a>(
        ep_config: &'a EndpointConfiguration, payload_limits: V3PayloadLimits,
        serializer_telemetry: &'a V3SerializerTelemetry, telemetry: &'a ComponentTelemetry,
    ) -> V3FlushContext<'a> {
        V3FlushContext {
            endpoint_config: ep_config,
            payload_limits,
            series_endpoint_uri: METRICS_SERIES_V3_PATH,
            serializer_telemetry,
            telemetry,
            is_shadow: false,
        }
    }

    /// Collected form of a payload emitted by `encode_and_flush_v3_payload_requests`.
    struct CollectedV3Payload {
        event_count: usize,
        data_point_count: usize,
        request: Request<FrozenChunkedBytesBuffer>,
    }

    /// Drives `encode_and_flush_v3_payload_requests` and collects the payloads it emits.
    ///
    /// The channel is sized generously because nothing drains it concurrently here; production drains it from the
    /// encoder's main task.
    async fn collect_v3_payload_requests(metrics: &[Metric], context: V3FlushContext<'_>) -> Vec<CollectedV3Payload> {
        let (mut payloads_tx, mut payloads_rx) = tokio::sync::mpsc::channel(64);
        let mut workspace = V3EncodingWorkspace::default();
        encode_and_flush_v3_payload_requests(
            METRICS_SERIES_V3_PATH,
            metrics,
            context,
            "series",
            &mut workspace,
            &mut payloads_tx,
            None,
        )
        .await
        .expect("payload requests should encode and flush");
        drop(payloads_tx);

        let mut collected = Vec::new();
        while let Some(payload) = payloads_rx.recv().await {
            let Payload::Http(http_payload) = payload else {
                panic!("expected HTTP payload");
            };
            let (metadata, request) = http_payload.into_parts();
            collected.push(CollectedV3Payload {
                event_count: metadata.event_count(),
                data_point_count: metadata.data_point_count(),
                request,
            });
        }

        collected
    }

    #[tokio::test]
    async fn v3_payload_requests_split_by_compressed_size_limit() {
        let metrics = vec![
            Metric::counter("v3.compressed.split.one", 1.0),
            Metric::counter("v3.compressed.split.two", 2.0),
        ];
        let single_request = create_v3_test_request(&metrics[..1]).await;
        let combined_request = create_v3_test_request(&metrics).await;
        assert!(combined_request.compressed_len > single_request.compressed_len);

        let limits = V3PayloadLimits::new(single_request.compressed_len, usize::MAX, 10_000, 10_000);
        let ep_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, usize::MAX, None);
        let telemetry = ComponentTelemetry::from_builder(&MetricsBuilder::default());
        let serializer_telemetry = V3SerializerTelemetry::from_builder(&MetricsBuilder::default());

        let context = test_v3_flush_context(&ep_config, limits, &serializer_telemetry, &telemetry);
        let requests = collect_v3_payload_requests(&metrics, context).await;

        assert_eq!(2, requests.len());
        assert_eq!(
            vec![1, 1],
            requests.iter().map(|request| request.event_count).collect::<Vec<_>>()
        );
        assert!(requests
            .iter()
            .all(|request| request.request.body().len() <= limits.max_compressed_size));
    }

    // A distribution whose skipped point would take it over the point limit still fits, and the payload counts only the
    // point that it writes.
    #[tokio::test]
    async fn v3_payload_requests_count_only_emittable_sketch_points() {
        let context = Context::from_static_parts("v3.sketch.count", &[]);
        let (_, non_finite) = non_finite_summary_sketches().remove(0);
        let metrics = vec![distribution(&context, vec![finite_sketch(), non_finite])];

        let limits = V3PayloadLimits::new(usize::MAX, usize::MAX, 10_000, 1);
        let ep_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, usize::MAX, None);
        let telemetry = ComponentTelemetry::from_builder(&MetricsBuilder::default());
        let serializer_telemetry = V3SerializerTelemetry::from_builder(&MetricsBuilder::default());

        let context = test_v3_flush_context(&ep_config, limits, &serializer_telemetry, &telemetry);
        let requests = collect_v3_payload_requests(&metrics, context).await;

        assert_eq!(
            vec![(1, 1)],
            requests
                .iter()
                .map(|request| (request.event_count, request.data_point_count))
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn v3_byte_fallback_does_not_resurrect_metric_over_point_limit() {
        let point_oversized_metric = Metric::counter("v3.fallback.over.point.limit", [(123, 1.0), (124, 2.0)]);

        let byte_oversized_metric = Metric::counter(
            concat!(
                "v3.fallback.over.byte.limit.",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
                "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
            ),
            3.0,
        );

        let point_oversized_request = create_v3_test_request(std::slice::from_ref(&point_oversized_metric)).await;
        let byte_oversized_request = create_v3_test_request(std::slice::from_ref(&byte_oversized_metric)).await;

        assert!(byte_oversized_request.compressed_len > point_oversized_request.compressed_len);

        let limits = V3PayloadLimits::new(point_oversized_request.compressed_len, usize::MAX, 10_000, 1);

        let ep_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, usize::MAX, None);
        let telemetry = ComponentTelemetry::from_builder(&MetricsBuilder::default());
        let serializer_telemetry = V3SerializerTelemetry::from_builder(&MetricsBuilder::default());
        let context = test_v3_flush_context(&ep_config, limits, &serializer_telemetry, &telemetry);

        let requests = collect_v3_payload_requests(&[point_oversized_metric, byte_oversized_metric], context).await;

        let emitted_point_counts = requests
            .iter()
            .map(|request| request.data_point_count)
            .collect::<Vec<_>>();

        assert!(
            emitted_point_counts
                .iter()
                .all(|point_count| *point_count <= limits.max_points_per_payload),
            "fallback emitted request point counts {emitted_point_counts:?} above limit {}",
            limits.max_points_per_payload
        );
    }

    #[tokio::test]
    async fn v3_serializer_stats_record_payload_full_split_reason() {
        let metrics = vec![
            Metric::counter("v3.telemetry.payload_full.one", 1.0),
            Metric::counter("v3.telemetry.payload_full.two", 2.0),
        ];
        let single_request = create_v3_test_request(&metrics[..1]).await;
        let limits = V3PayloadLimits::new(single_request.compressed_len, usize::MAX, 10_000, 10_000);
        let ep_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, usize::MAX, None);
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let telemetry = ComponentTelemetry::from_builder(&MetricsBuilder::default());
        let serializer_telemetry = V3SerializerTelemetry::from_builder(&MetricsBuilder::default());

        let context = test_v3_flush_context(&ep_config, limits, &serializer_telemetry, &telemetry);
        let requests = collect_v3_payload_requests(&metrics, context).await;

        assert_eq!(2, requests.len());
        assert_eq!(
            recorder.counter(("serializer.v3_payload_split_reason", &[("reason", "payload_full")])),
            Some(1)
        );
    }

    #[tokio::test]
    async fn v3_serializer_stats_record_item_too_big_split_reason() {
        let metrics = vec![Metric::counter("v3.telemetry.item_too_big", 1.0)];
        let request = create_v3_test_request(&metrics).await;
        let limits = V3PayloadLimits::new(request.compressed_len - 1, usize::MAX, 10_000, 10_000);
        let ep_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, usize::MAX, None);
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let telemetry = ComponentTelemetry::from_builder(&MetricsBuilder::default());
        let serializer_telemetry = V3SerializerTelemetry::from_builder(&MetricsBuilder::default());

        let context = test_v3_flush_context(&ep_config, limits, &serializer_telemetry, &telemetry);
        let requests = collect_v3_payload_requests(&metrics, context).await;

        assert!(requests.is_empty());
        assert_eq!(recorder.counter("serializer.v3_item_too_big"), Some(1));
        assert_eq!(
            recorder.counter(("serializer.v3_payload_split_reason", &[("reason", "item_too_big")])),
            Some(1)
        );
    }

    #[tokio::test]
    async fn v3_payload_requests_split_by_uncompressed_size_limit() {
        let metrics = vec![
            Metric::counter("v3.uncompressed.split.one", 1.0),
            Metric::counter("v3.uncompressed.split.two", 2.0),
        ];
        let single_request = create_v3_test_request(&metrics[..1]).await;
        let combined_request = create_v3_test_request(&metrics).await;
        assert!(combined_request.uncompressed_len > single_request.uncompressed_len);

        let limits = V3PayloadLimits::new(usize::MAX, single_request.uncompressed_len, 10_000, 10_000);
        let ep_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, usize::MAX, None);
        let telemetry = ComponentTelemetry::from_builder(&MetricsBuilder::default());
        let serializer_telemetry = V3SerializerTelemetry::from_builder(&MetricsBuilder::default());

        let context = test_v3_flush_context(&ep_config, limits, &serializer_telemetry, &telemetry);
        let requests = collect_v3_payload_requests(&metrics, context).await;

        assert_eq!(2, requests.len());
        assert_eq!(
            vec![1, 1],
            requests.iter().map(|request| request.event_count).collect::<Vec<_>>()
        );
    }

    /// Drives `build_v3_batch` to exhaustion, returning the metric range and event count of each batch it cut.
    fn collect_v3_batches(
        metrics: &[Metric], context: V3FlushContext<'_>, target_uncompressed_len: usize,
    ) -> Vec<(Range<usize>, usize)> {
        let mut batches = Vec::new();
        let mut workspace = V3EncodingWorkspace::default();
        let mut idx = 0;
        while idx < metrics.len() {
            let start = idx;
            match build_v3_batch(
                metrics,
                &mut idx,
                context,
                "series",
                target_uncompressed_len,
                &mut workspace,
            ) {
                Some(batch) => batches.push((start..idx, batch.event_count)),
                None if idx == start => break,
                None => {}
            }
        }

        batches
    }

    #[test]
    fn v3_batches_are_cut_at_the_point_limit() {
        let metrics = vec![
            Metric::counter("v3.points.split.one", [(123, 1.0), (124, 2.0)]),
            Metric::counter("v3.points.split.two", [(123, 3.0), (124, 4.0)]),
            Metric::counter("v3.points.split.three", 5.0),
        ];
        let limits = V3PayloadLimits::new(usize::MAX, usize::MAX, 10_000, 3);
        let ep_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, usize::MAX, None);
        let telemetry = ComponentTelemetry::from_builder(&MetricsBuilder::default());
        let serializer_telemetry = V3SerializerTelemetry::from_builder(&MetricsBuilder::default());
        let context = test_v3_flush_context(&ep_config, limits, &serializer_telemetry, &telemetry);

        let batches = collect_v3_batches(&metrics, context, usize::MAX);

        assert_eq!(vec![(0..1, 1), (1..3, 2)], batches);
    }

    #[test]
    fn v3_batches_are_cut_at_the_metric_limit() {
        let metrics = vec![
            Metric::counter("v3.metric.limit.a", 1.0),
            Metric::counter("v3.metric.limit.b", 2.0),
            Metric::counter("v3.metric.limit.c", 3.0),
            Metric::counter("v3.metric.limit.d", 4.0),
            Metric::counter("v3.metric.limit.e", 5.0),
        ];
        let limits = V3PayloadLimits::new(usize::MAX, usize::MAX, 2, 10_000);
        let ep_config = EndpointConfiguration::new(CompressionScheme::noop(), 2, usize::MAX, None);
        let telemetry = ComponentTelemetry::from_builder(&MetricsBuilder::default());
        let serializer_telemetry = V3SerializerTelemetry::from_builder(&MetricsBuilder::default());
        let context = test_v3_flush_context(&ep_config, limits, &serializer_telemetry, &telemetry);

        let batches = collect_v3_batches(&metrics, context, usize::MAX);

        assert_eq!(vec![(0..2, 2), (2..4, 2), (4..5, 1)], batches);
    }

    #[test]
    fn v3_batches_are_cut_at_the_uncompressed_byte_target() {
        let metrics = vec![
            Metric::counter("v3.byte.target.a", 1.0),
            Metric::counter("v3.byte.target.b", 2.0),
            Metric::counter("v3.byte.target.c", 3.0),
            Metric::counter("v3.byte.target.d", 4.0),
        ];
        let limits = V3PayloadLimits::new(usize::MAX, usize::MAX, 10_000, 10_000);
        let ep_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, usize::MAX, None);
        let telemetry = ComponentTelemetry::from_builder(&MetricsBuilder::default());
        let serializer_telemetry = V3SerializerTelemetry::from_builder(&MetricsBuilder::default());
        let context = test_v3_flush_context(&ep_config, limits, &serializer_telemetry, &telemetry);

        // A target of one byte forces a cut after every metric, since the estimate is non-zero once anything is
        // written. This is the mechanism that keeps high-cardinality batches from being encoded and then re-split.
        let batches = collect_v3_batches(&metrics, context, 1);

        assert_eq!(4, batches.len());
        assert!(batches.iter().all(|(_, event_count)| *event_count == 1));
    }

    #[test]
    fn v3_serializer_stats_record_max_points_split_reason() {
        let metrics = vec![
            Metric::counter("v3.telemetry.max_points.one", [(123, 1.0), (124, 2.0)]),
            Metric::counter("v3.telemetry.max_points.two", [(123, 3.0), (124, 4.0)]),
        ];
        let limits = V3PayloadLimits::new(usize::MAX, usize::MAX, 10_000, 2);
        let ep_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, usize::MAX, None);
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let telemetry = ComponentTelemetry::from_builder(&MetricsBuilder::default());
        let serializer_telemetry = V3SerializerTelemetry::from_builder(&MetricsBuilder::default());
        let context = test_v3_flush_context(&ep_config, limits, &serializer_telemetry, &telemetry);

        let batches = collect_v3_batches(&metrics, context, usize::MAX);

        assert_eq!(vec![(0..1, 1), (1..2, 1)], batches);
        assert_eq!(
            recorder.counter(("serializer.v3_payload_split_reason", &[("reason", "max_points")])),
            Some(1)
        );
    }

    #[test]
    fn v3_batches_drop_oversized_metric_and_keep_batching() {
        let metrics = vec![
            Metric::counter("v3.points.oversized.before", [(123, 1.0), (124, 2.0)]),
            Metric::counter(
                "v3.points.oversized.too_big",
                [(123, 3.0), (124, 4.0), (125, 5.0), (126, 6.0)],
            ),
            Metric::counter("v3.points.oversized.after", 7.0),
        ];
        let limits = V3PayloadLimits::new(usize::MAX, usize::MAX, 10_000, 3);
        let ep_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, usize::MAX, None);
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let telemetry = ComponentTelemetry::from_builder(&MetricsBuilder::default());
        let serializer_telemetry = V3SerializerTelemetry::from_builder(&MetricsBuilder::default());
        let context = test_v3_flush_context(&ep_config, limits, &serializer_telemetry, &telemetry);

        let batches = collect_v3_batches(&metrics, context, usize::MAX);

        // Dropping the oversized metric no longer forces a payload boundary: the metrics either side of it share a
        // batch, since together they still fit the point limit.
        assert_eq!(vec![(0..3, 2)], batches);
        assert_eq!(recorder.counter("serializer.v3_item_too_big"), Some(1));
    }

    #[test]
    fn v3_batches_skip_zero_point_metrics_without_splitting() {
        let metrics = vec![
            Metric::counter("v3.points.zero.before", 1.0),
            Metric::counter("v3.points.zero.empty", &[] as &[f64]),
            Metric::counter("v3.points.zero.after", 2.0),
        ];
        let limits = V3PayloadLimits::new(usize::MAX, usize::MAX, 10_000, 10_000);
        let ep_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, usize::MAX, None);
        let telemetry = ComponentTelemetry::from_builder(&MetricsBuilder::default());
        let serializer_telemetry = V3SerializerTelemetry::from_builder(&MetricsBuilder::default());
        let context = test_v3_flush_context(&ep_config, limits, &serializer_telemetry, &telemetry);

        let batches = collect_v3_batches(&metrics, context, usize::MAX);

        assert_eq!(vec![(0..3, 2)], batches);
    }

    #[test]
    fn v3_compression_ratio_targets_the_compressed_limit() {
        let limits = V3PayloadLimits::new(500_000, 5_000_000, 10_000, 10_000);
        let mut ratio = V3CompressionRatio::default();

        // With nothing observed yet, assume no compression: the target tracks the compressed limit directly so the
        // first batch cannot wildly overshoot.
        let initial_target = ratio.uncompressed_target(limits);
        assert_eq!((500_000.0 * V3_BATCH_TARGET_MARGIN) as usize, initial_target);

        // After observing 4:1 compression, the target grows towards the uncompressed budget those bytes imply.
        ratio.record(4_000_000, 1_000_000);
        let observed_target = ratio.uncompressed_target(limits);
        assert!(
            observed_target > initial_target,
            "target should grow once compression is observed: {observed_target} vs {initial_target}"
        );

        // It is still capped by the uncompressed limit, however well the data compresses.
        ratio.record(4_000_000, 40_000);
        ratio.record(4_000_000, 40_000);
        ratio.record(4_000_000, 40_000);
        ratio.record(4_000_000, 40_000);
        ratio.record(4_000_000, 40_000);
        assert!(ratio.uncompressed_target(limits) <= limits.max_uncompressed_size);
    }

    #[test]
    fn v3_series_metric_unit_refs_are_encoded_sparsely() {
        let context = Context::from_static_parts("my.timer.avg", &[]);
        let metadata = MetricMetadata::default().with_unit(MetaString::from_static("millisecond"));
        let gauge = Metric::from_parts(context, MetricValues::gauge([1.0_f64]), metadata);
        let context = Context::from_static_parts("my.counter", &[]);
        let no_unit = Metric::from_parts(context, MetricValues::gauge([2.0_f64]), MetricMetadata::default());
        let context = Context::from_static_parts("my.timer.max", &[]);
        let metadata = MetricMetadata::default().with_unit(MetaString::from_static("millisecond"));
        let same_unit = Metric::from_parts(context, MetricValues::gauge([3.0_f64]), metadata);

        let payload = encode_v3_metrics_batch(&[gauge, no_unit, same_unit], &SharedTagSet::default())
            .expect("V3 metric should encode successfully")
            .payload;

        let expected_unit_dict = [
            0xca, 0x01, // field 25, length-delimited.
            0x0c, // field payload length: varint string length + string bytes.
            0x0b, b'm', b'i', b'l', b'l', b'i', b's', b'e', b'c', b'o', b'n', b'd',
        ];
        assert!(
            payload
                .windows(expected_unit_dict.len())
                .any(|window| window == expected_unit_dict),
            "V3 payload should contain DictUnitStr field for 'millisecond', got bytes: {:?}",
            payload
        );

        let expected_unit_ref = [
            0xd2, 0x01, // field 26, length-delimited.
            0x02, // packed field payload length.
            0x02, 0x00, // sparse unit refs for metrics 1 and 3 only: refs [1, 1] -> deltas [1, 0].
        ];
        assert!(
            payload
                .windows(expected_unit_ref.len())
                .any(|window| window == expected_unit_ref),
            "V3 payload should contain UnitRef field for 'millisecond', got bytes: {:?}",
            payload
        );
    }

    #[test]
    fn v3_sketch_metric_unit_not_encoded() {
        let context = Context::from_static_parts("my.histogram", &[]);
        let metadata = MetricMetadata::default().with_unit(MetaString::from_static("millisecond"));
        let histogram = Metric::from_parts(context, MetricValues::histogram([1.0_f64]), metadata);

        let payload = encode_v3_metrics_batch(&[histogram], &SharedTagSet::default())
            .expect("V3 sketch metric should encode successfully")
            .payload;

        assert!(
            !payload
                .windows(b"millisecond".len())
                .any(|window| window == b"millisecond"),
            "V3 sketch payload should not contain unit bytes, matching the Agent V3 sketch builder: {:?}",
            payload
        );
    }

    #[test]
    fn v3_series_promotes_device_and_internal_resource_tags_to_resources() {
        let context = Context::from_static_parts(
            "series.resources",
            &[
                "env:prod",
                "device:switch1",
                "dd.internal.resource:pod:pod-a",
                "dd.internal.resource:malformed",
            ],
        );
        let context = context.with_host(Some(MetaString::from_static("host-a")));
        let metadata = MetricMetadata::default();
        let metric = Metric::from_parts(context, MetricValues::gauge([1.0_f64]), metadata);

        let payload = encode_v3_metrics_batch(&[metric], &SharedTagSet::default())
            .expect("V3 series should encode successfully")
            .payload;

        assert_contains_bytes(&payload, b"env:prod");
        assert!(!contains_bytes(&payload, b"device:switch1"));
        assert!(!contains_bytes(&payload, b"dd.internal.resource:pod:pod-a"));
        assert!(!contains_bytes(&payload, b"dd.internal.resource:malformed"));

        let expected_resource_dict = [
            0x22, // field 4, length-delimited.
            0x25, // field payload length.
            0x04, b'h', b'o', b's', b't', 0x06, b'h', b'o', b's', b't', b'-', b'a', 0x06, b'd', b'e', b'v', b'i', b'c',
            b'e', 0x07, b's', b'w', b'i', b't', b'c', b'h', b'1', 0x03, b'p', b'o', b'd', 0x05, b'p', b'o', b'd', b'-',
            b'a',
        ];
        assert_contains_bytes(&payload, &expected_resource_dict);
    }

    #[test]
    fn v3_series_promotes_additional_and_origin_resource_tags_without_empty_host() {
        let context = Context::from_static_parts("series.additional_origin_resources", &["env:prod"])
            .with_origin_tags(tag_set(["dd.internal.resource:pod:pod-origin"]));
        let additional_tags = SharedTagSet::from(tag_set([
            "team:core",
            "device:switch1",
            "dd.internal.resource:container:container-a",
        ]));
        let context = context.with_host(Some(MetaString::empty()));
        let metadata = MetricMetadata::default();
        let metric = Metric::from_parts(context, MetricValues::gauge([1.0_f64]), metadata);

        let payload = encode_v3_metrics_batch(&[metric], &additional_tags)
            .expect("V3 series should encode successfully")
            .payload;

        assert_contains_bytes(&payload, b"env:prod");
        assert_contains_bytes(&payload, b"team:core");
        assert!(!contains_bytes(&payload, b"device:switch1"));
        assert!(!contains_bytes(&payload, b"dd.internal.resource:container:container-a"));
        assert!(!contains_bytes(&payload, b"dd.internal.resource:pod:pod-origin"));

        let expected_resource_dict = [
            0x22, // field 4, length-delimited.
            0x34, // field payload length.
            0x06, b'd', b'e', b'v', b'i', b'c', b'e', 0x07, b's', b'w', b'i', b't', b'c', b'h', b'1', 0x03, b'p', b'o',
            b'd', 0x0a, b'p', b'o', b'd', b'-', b'o', b'r', b'i', b'g', b'i', b'n', 0x09, b'c', b'o', b'n', b't', b'a',
            b'i', b'n', b'e', b'r', 0x0b, b'c', b'o', b'n', b't', b'a', b'i', b'n', b'e', b'r', b'-', b'a',
        ];
        assert_contains_bytes(&payload, &expected_resource_dict);
        assert!(!contains_bytes(&payload, b"host"));
    }

    #[test]
    fn v3_series_keeps_bare_tags_and_drops_empty_promotions() {
        let context = Context::from_static_parts(
            "series.tags",
            &["env:prod", "device", "device:eth0", "dd.internal.resource"],
        )
        .with_origin_tags(tag_set(["env:stage", "dd.internal.resource:pod:namespace:pod-a"]));
        let additional_tags = SharedTagSet::from(tag_set([
            "env:prod",
            "device:",
            "dd.internal.resource:",
            "dd.internal.resource::pod-a",
            "dd.internal.resource:pod:",
        ]));
        let metric = Metric::gauge(context, 1.0);

        let mut writer = V3Writer::new();
        let mut expected = writer.write(V3MetricType::Gauge, "series.tags");
        expected.set_tags(["env:prod", "device", "dd.internal.resource", "env:stage"].into_iter());
        expected.set_resources(&[("pod", "namespace:pod-a")]);
        expected.add_point(0, 1.0);
        expected.close();

        let expected = writer.finalize().expect("expected V3 payload should encode");
        let actual = encode_v3_metrics_batch(&[metric], &additional_tags).expect("V3 series should encode");
        assert_eq!(actual.payload, expected.payload);
    }

    #[test]
    fn v3_sketch_keeps_device_and_internal_resource_tags_as_tags() {
        let context = Context::from_static_parts(
            "sketch.resources",
            &["env:prod", "device:switch1", "dd.internal.resource:pod:pod-a"],
        );
        let context = context.with_host(Some(MetaString::from_static("host-a")));
        let metadata = MetricMetadata::default();
        let metric = Metric::from_parts(context, MetricValues::histogram([1.0_f64]), metadata);

        let payload = encode_v3_metrics_batch(&[metric], &SharedTagSet::default())
            .expect("V3 sketch should encode successfully")
            .payload;

        assert_contains_bytes(&payload, b"env:prod");
        assert_contains_bytes(&payload, b"device:switch1");
        assert_contains_bytes(&payload, b"dd.internal.resource:pod:pod-a");

        let expected_resource_dict = [
            0x22, // field 4, length-delimited.
            0x0c, // field payload length.
            0x04, b'h', b'o', b's', b't', 0x06, b'h', b'o', b's', b't', b'-', b'a',
        ];
        assert_contains_bytes(&payload, &expected_resource_dict);
    }

    #[test]
    fn v3_sketch_writes_a_host_resource_only_for_a_non_empty_host() {
        // The Agent writes the host resource of a sketch only when the host is not empty
        // (`pkg/serializer/internal/metrics/iterable_series_v3.go:581` at `92824ec3d3`).
        let host_a_dict: &[u8] = &[0x04, b'h', b'o', b's', b't', 0x06, b'h', b'o', b's', b't', b'-', b'a'];
        let cases: [(Option<&'static str>, &[u8]); 3] = [(None, &[]), (Some(""), &[]), (Some("host-a"), host_a_dict)];

        for (host, expected_dict) in cases {
            let mut sketch = DDSketch::default();
            sketch.insert_n(1.0, 6);
            let context =
                Context::from_static_parts("sketch.resources", &[]).with_host(host.map(MetaString::from_static));
            let metric = Metric::from_parts(
                context,
                MetricValues::distribution((123_u64, sketch)),
                MetricMetadata::default(),
            );

            let encoded =
                encode_v3_metrics_batch(&[metric], &SharedTagSet::default()).expect("V3 sketch should encode");
            let metric_data = V3MetricData::parse_from_bytes(&encoded.payload).expect("V3 metric data should decode");

            assert_eq!(metric_data.dictResourceStr, expected_dict, "host {host:?}");
        }
    }

    #[test]
    fn v3_series_and_sketch_without_origin_write_no_source_type_name() {
        // The Agent keeps an empty source type name out of the dictionary, and sets none on an OTLP series
        // (`iterable_series_v3.go:1176` and `serializerexporter/consumer.go:384-391` at `92824ec3d3`).
        let mut sketch = DDSketch::default();
        sketch.insert_n(1.0, 6);
        let metrics = [
            Metric::from_parts(
                Context::from_static_parts("otlp.series", &[]),
                MetricValues::gauge([1.0_f64]),
                MetricMetadata::default(),
            ),
            Metric::from_parts(
                Context::from_static_parts("otlp.sketch", &[]),
                MetricValues::distribution((123_u64, sketch)),
                MetricMetadata::default(),
            ),
        ];

        for metric in metrics {
            let name = metric.context().name().to_string();
            let encoded =
                encode_v3_metrics_batch(&[metric], &SharedTagSet::default()).expect("V3 metric should encode");
            let metric_data = V3MetricData::parse_from_bytes(&encoded.payload).expect("V3 metric data should decode");

            assert!(metric_data.dictSourceTypeName.is_empty(), "{name}");
            assert!(metric_data.sourceTypeNameRefs.iter().all(|index| *index == 0), "{name}");
        }
    }

    /// Distinct inputs for a [`run_request_builder`] integration test.
    struct RequestBuilderScenario {
        series_mode: MetricsEncoderMode,
        sketches_mode: MetricsEncoderMode,
        payload_limits: V3PayloadLimits,
        flush_timeout: Duration,
    }

    impl RequestBuilderScenario {
        /// Creates a scenario with unbounded V3 size/point limits and a 10 ms flush timeout.
        fn new(series_mode: MetricsEncoderMode, sketches_mode: MetricsEncoderMode) -> Self {
            Self {
                series_mode,
                sketches_mode,
                payload_limits: V3PayloadLimits::new(usize::MAX, usize::MAX, 10_000, 10_000),
                flush_timeout: Duration::from_millis(10),
            }
        }

        /// Sets the V3 per-payload point limit that drives point-count split flushes.
        fn with_max_points_per_payload(mut self, max_points_per_payload: usize) -> Self {
            self.payload_limits = V3PayloadLimits::new(usize::MAX, usize::MAX, 10_000, max_points_per_payload);
            self
        }

        /// Overrides the flush timeout used to bound pending flushes.
        fn with_flush_timeout(mut self, flush_timeout: Duration) -> Self {
            self.flush_timeout = flush_timeout;
            self
        }

        /// Spawns [`run_request_builder`] for this scenario, returning a harness for pushing metrics and draining
        /// flushed payloads.
        async fn spawn(self) -> RequestBuilderHarness {
            let v3_endpoint_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, usize::MAX, None);
            let metrics_builder = MetricsBuilder::default();
            let telemetry = ComponentTelemetry::from_builder(&metrics_builder);
            let serializer_telemetry = V3SerializerTelemetry::from_builder(&metrics_builder);
            let (events_tx, events_rx) = tokio::sync::mpsc::channel(1);
            let (payloads_tx, payloads_rx) = tokio::sync::mpsc::channel(8);

            let handle = tokio::spawn(run_request_builder(
                None,
                None,
                self.series_mode,
                self.sketches_mode,
                V3RuntimeConfig {
                    endpoint_config: v3_endpoint_config,
                    series_payload_limits: self.payload_limits,
                    sketch_payload_limits: self.payload_limits,
                    sketch_shadow: SketchShadowConfig::default(),
                    series_endpoint_uri: METRICS_SERIES_V3_PATH.to_string(),
                    serializer_telemetry,
                },
                telemetry,
                events_rx,
                payloads_tx,
                self.flush_timeout,
                false,
            ));

            RequestBuilderHarness {
                events_tx,
                payloads_rx,
                handle,
            }
        }
    }

    /// A spawned [`run_request_builder`] task plus its input/output channels.
    struct RequestBuilderHarness {
        events_tx: tokio::sync::mpsc::Sender<EventsBuffer>,
        payloads_rx: tokio::sync::mpsc::Receiver<PayloadsBuffer>,
        handle: tokio::task::JoinHandle<Result<(), GenericError>>,
    }

    impl RequestBuilderHarness {
        /// Sends a single event buffer carrying `metrics` to the request builder.
        async fn push_metrics(&self, metrics: impl IntoIterator<Item = Metric>) {
            let mut events = EventsBuffer::default();
            for metric in metrics {
                assert!(
                    events.try_push(Event::Metric(metric)).is_none(),
                    "event buffer should accept metric"
                );
            }
            self.events_tx
                .send(events)
                .await
                .expect("events should be sent to request builder");
        }

        /// Receives the next flushed payload, unwrapping it into its HTTP metadata and request.
        async fn next_http_request(&mut self) -> (PayloadMetadata, Request<FrozenChunkedBytesBuffer>) {
            let payload = timeout(Duration::from_secs(1), self.payloads_rx.recv())
                .await
                .expect("payload should arrive before timeout")
                .expect("payload channel should remain open");
            match payload {
                Payload::Http(http_payload) => http_payload.into_parts(),
                _ => panic!("expected HTTP payload"),
            }
        }

        /// Drops the events sender and waits for the request builder task to stop cleanly.
        async fn shutdown(self) {
            drop(self.events_tx);
            self.handle
                .await
                .expect("request builder task should complete")
                .expect("request builder should stop cleanly");
        }
    }

    #[tokio::test]
    async fn v3_sketches_do_not_inherit_series_size_or_point_limits() {
        use crate::common::datadog::METRICS_SKETCHES_PATH;

        // Regression for Core PR #57176: a sketch that fits its own limits must survive smaller series limits.
        let mut config = datadog_metrics_configuration();
        config.use_v3_api.series.enabled = V3Mode::Enabled;
        config.v3_api.sketches.endpoints = vec![config.primary_endpoint.clone()];
        config.max_series_payload_size = 1;
        config.max_series_uncompressed_payload_size = 1;
        config.max_series_points_per_payload = 1;
        config.flush_timeout = Duration::from_millis(10);
        let (control, mut output) = TestComponentDriver::encoder(config).await.unwrap();
        control
            .send_events([
                Event::Metric(Metric::counter("series.too.large", 1.0)),
                Event::Metric(Metric::distribution("sketch.fits", [(123, 1.0), (124, 2.0)])),
            ])
            .await;
        let (result, payloads) = tokio::join!(control.shutdown(), output.collect());
        result.unwrap();

        // V2 copies are routed separately; inspect only authoritative V3 output.
        let requests: Vec<_> = payloads
            .into_iter()
            .map(|p| p.try_into_http_payload().unwrap().into_parts())
            .filter(|(_, request)| request.uri() != METRICS_SKETCHES_PATH)
            .collect();
        assert_eq!(requests.len(), 1, "only the V3 sketch should fit");
        let (metadata, request) = &requests[0];
        assert_eq!(request.uri(), METRICS_SKETCHES_V3_PATH);
        assert_eq!(metadata.event_count(), 1);
        assert_eq!(metadata.data_point_count(), 2);
    }

    #[tokio::test]
    async fn authoritative_v3_flushes_previous_point_limit_batch() {
        // Authoritative V3 batches independently of V2. With a 3-point limit, the first two-point metric fits but
        // the second would exceed it, so the first flushes as a point-limit split and the second flushes on the
        // pending-flush timeout.
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        // A lone Datadog endpoint under `datadog_only` is authoritative V3, so there's no V2 series encoder.
        let mut config = datadog_metrics_configuration();
        config.use_v3_api.series.enabled = V3Mode::DatadogOnly;
        config.max_series_points_per_payload = 3;
        config.flush_timeout = Duration::from_millis(250);
        assert!(!config.requires_v2_series(false).expect("endpoints should resolve"));

        let (control, mut payloads) = TestComponentDriver::options()
            .with_component_id("metrics")
            .encoder(config)
            .await
            .expect("metrics encoder should build");
        let mut next_request_uri = async || {
            let payload = payloads.next().await.expect("the encoder should flush a payload");
            let (_, request) = payload
                .try_into_http_payload()
                .expect("metrics are sent over HTTP")
                .into_parts();
            request.uri().clone()
        };

        control
            .send_events([
                Event::Metric(Metric::counter("authoritative.v3.points.one", [(123, 1.0), (124, 2.0)])),
                Event::Metric(Metric::counter("authoritative.v3.points.two", [(123, 3.0), (124, 4.0)])),
            ])
            .await;

        // Point-count split flushes the first metric before the second exceeds the limit.
        assert_eq!(METRICS_SERIES_V3_PATH, next_request_uri().await);
        assert!(
            timeout(Duration::from_millis(50), next_request_uri()).await.is_err(),
            "the carried-over metric should wait for the pending-flush timeout"
        );

        // The carried-over metric flushes when the pending-flush timeout fires.
        assert_eq!(METRICS_SERIES_V3_PATH, next_request_uri().await);
        assert_eq!(
            recorder.counter((
                "serializer.v3_payload_split_reason",
                &[
                    ("component_id", "metrics"),
                    ("component_type", "encoder"),
                    ("reason", "max_points")
                ]
            )),
            Some(1)
        );

        control.shutdown().await.expect("metrics encoder should stop cleanly");
        assert!(payloads.collect().await.is_empty(), "nothing should be left to flush");
    }

    #[tokio::test]
    async fn authoritative_v3_sketches_flush_previous_point_limit_batch() {
        // The same authoritative point-limit split applies to sketches, which always target the V3 sketches
        // endpoint: the first distribution flushes as a point-limit split, the second on the pending-flush timeout.
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let mut harness = RequestBuilderScenario::new(MetricsEncoderMode::V2Only, MetricsEncoderMode::V3Enabled)
            .with_max_points_per_payload(3)
            .with_flush_timeout(Duration::from_millis(250))
            .spawn()
            .await;

        harness
            .push_metrics([
                Metric::distribution("authoritative.v3.sketch.points.one", [(123, 1.0), (124, 2.0)]),
                Metric::distribution("authoritative.v3.sketch.points.two", [(123, 3.0), (124, 4.0)]),
            ])
            .await;

        for stage in ["point-limit split", "timeout"] {
            let (_, request) = harness.next_http_request().await;
            assert_eq!(
                V3_SKETCHES_ENDPOINT_URI,
                request.uri(),
                "{stage} sketches payload should target the V3 sketches endpoint"
            );
        }
        assert_eq!(
            recorder.counter(("serializer.v3_payload_split_reason", &[("reason", "max_points")])),
            Some(1)
        );

        harness.shutdown().await;
    }

    #[test]
    fn series_tag_kind_classifies_device_and_internal_resource_tags() {
        let cases = [
            ("env:prod", SeriesTagKind::Plain),
            ("device", SeriesTagKind::Plain),
            ("dd.internal.resource", SeriesTagKind::Plain),
            ("Device:eth0", SeriesTagKind::Plain),
            ("device:eth0", SeriesTagKind::Device("eth0")),
            ("device:", SeriesTagKind::Device("")),
            (
                "dd.internal.resource:pod:pod-a",
                SeriesTagKind::Resource(Some(("pod", "pod-a"))),
            ),
            (
                "dd.internal.resource:t:n:with:colons",
                SeriesTagKind::Resource(Some(("t", "n:with:colons"))),
            ),
            ("dd.internal.resource::n", SeriesTagKind::Resource(None)),
            ("dd.internal.resource:t:", SeriesTagKind::Resource(None)),
            ("dd.internal.resource:t", SeriesTagKind::Resource(None)),
            ("dd.internal.resource:", SeriesTagKind::Resource(None)),
        ];

        for (tag, expected) in cases {
            assert_eq!(SeriesTagKind::from_tag(tag), expected, "tag: {tag}");
        }
    }

    #[test]
    fn series_resources_keep_the_last_device_and_each_valid_resource_in_tag_order() {
        struct Case {
            origin: &'static [&'static str],
            instrumented: &'static [&'static str],
            additional: &'static [&'static str],
            device: Option<&'static str>,
            resources: &'static [(&'static str, &'static str)],
            removes_tags: bool,
        }

        fn case(
            origin: &'static [&'static str], instrumented: &'static [&'static str],
            additional: &'static [&'static str], device: Option<&'static str>,
            resources: &'static [(&'static str, &'static str)], removes_tags: bool,
        ) -> Case {
            Case {
                origin,
                instrumented,
                additional,
                device,
                resources,
                removes_tags,
            }
        }

        let cases = [
            case(&[], &["env:prod"], &[], None, &[], false),
            case(&[], &["device:eth0"], &[], Some("eth0"), &[], true),
            case(&[], &["device:eth0", "device:eth1"], &[], Some("eth1"), &[], true),
            case(&[], &["device:"], &[], None, &[], true),
            case(&[], &["device:", "device:eth0"], &[], Some("eth0"), &[], true),
            case(&[], &["device:eth0", "device:"], &[], None, &[], true),
            case(&[], &["device", "dd.internal.resource"], &[], None, &[], false),
            // Origin tags come first, so an instrumented tag wins over an origin tag, and an additional tag wins over
            // both.
            case(&["device:origin"], &["device:metric"], &[], Some("metric"), &[], true),
            case(
                &[],
                &["device:metric"],
                &["device:endpoint"],
                Some("endpoint"),
                &[],
                true,
            ),
            case(&["device:origin"], &[], &[], Some("origin"), &[], true),
            // The Agent keeps `a`, the last of its three tags. The encoder removes the second `device:a` first.
            case(&[], &["device:a", "device:b"], &["device:a"], Some("b"), &[], true),
            case(
                &["dd.internal.resource:pod:pod-a"],
                &[
                    "dd.internal.resource:container:container-a",
                    "dd.internal.resource:malformed",
                    "dd.internal.resource::name",
                    "dd.internal.resource:type:",
                    "dd.internal.resource:pod:pod-a",
                ],
                &["dd.internal.resource:t:n:with:colons"],
                None,
                &[("pod", "pod-a"), ("container", "container-a"), ("t", "n:with:colons")],
                true,
            ),
        ];

        let mut tags_deduplicator = ReusableDeduplicator::new();
        for case in cases {
            let origin_tags = case.origin.iter().copied().map(Tag::from_static).collect::<TagSet>();
            let context =
                Context::from_static_parts("series.resources", case.instrumented).with_origin_tags(origin_tags);
            let metric = Metric::gauge(context, 1.0);
            let additional_tags = SharedTagSet::from(
                case.additional
                    .iter()
                    .copied()
                    .map(Tag::from_static)
                    .collect::<TagSet>(),
            );

            let actual = SeriesResources::from_metric(&metric, &additional_tags, &mut tags_deduplicator);
            let expected = SeriesResources {
                device: case.device,
                resources: SmallVec::from_slice(case.resources),
                removes_tags: case.removes_tags,
            };
            assert_eq!(
                actual, expected,
                "origin: {:?}, instrumented: {:?}, additional: {:?}",
                case.origin, case.instrumented, case.additional
            );
        }
    }

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|window| window == needle)
    }

    fn assert_contains_bytes(haystack: &[u8], needle: &[u8]) {
        assert!(
            contains_bytes(haystack, needle),
            "expected payload to contain bytes {:?}, got {:?}",
            needle,
            haystack
        );
    }

    fn tag_set<const N: usize>(tags: [&'static str; N]) -> TagSet {
        tags.into_iter().map(Tag::from_static).collect()
    }

    // Regression test to ensure the V2 series request builder enforces `max_series_points_per_payload`.
    //
    // The test encodes more total points than the configured limit and asserts the builder splits them across
    // multiple payloads without any payload exceeding the limit.
    #[tokio::test]
    async fn v2_series_builder_enforces_max_series_points_per_payload() {
        let v2_endpoint_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, 10_000, None);
        let mut builder = v2::create_v2_request_builder(MetricsEndpoint::SeriesV2, &v2_endpoint_config)
            .await
            .expect("V2 request builder should be created");
        builder
            .with_len_limits(usize::MAX, usize::MAX)
            .expect("byte limits should be accepted");

        let mut total_points = 0;
        for i in 0..6_000u32 {
            let metric = Metric::gauge(
                Context::from_parts(MetaString::from(format!("g{i}")), TagSet::default()),
                [(1u64, 1.0), (2u64, 2.0)],
            );
            let mut pending = Some(metric);
            while let Some(metric) = pending.take() {
                if let Some(returned) = builder.encode(metric).await.expect("encode should not error") {
                    for request in builder.flush().await {
                        let FlushedRequest {
                            data_points: points, ..
                        } = request.expect("request should build");
                        assert!(
                            points <= 10_000,
                            "payload carried {} points, over the 10000 limit",
                            points
                        );
                        total_points += points;
                    }
                    pending = Some(returned);
                }
            }
        }
        for request in builder.flush().await {
            let FlushedRequest {
                data_points: points, ..
            } = request.expect("request should build");
            assert!(
                points <= 10_000,
                "final payload carried {} points, over the 10000 limit",
                points
            );
            total_points += points;
        }

        assert_eq!(
            total_points, 12_000,
            "all points should be emitted across the split payloads"
        );
    }

    /// Encodes `metric` with `builder` through `encode_v2_metrics`. Returns whether it was encoded, and the number of events
    /// counted as dropped.
    async fn encode_v2_metric(
        builder: &mut RequestBuilder<v2::MetricsEndpointEncoder>, metric: Metric,
    ) -> (bool, Option<u64>) {
        let recorder = TestRecorder::default();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let telemetry = ComponentTelemetry::from_builder(&MetricsBuilder::default());
        let (mut payloads_tx, _payloads_rx) = mpsc::channel(1);

        let encoded = encode_v2_metrics(builder, metric, &telemetry, &mut payloads_tx, None)
            .await
            .expect("the encoder should keep running");
        let dropped = recorder.counter((
            "component_events_dropped_total",
            &[("intentional", "false"), ("drop_reason", "encoder_failure")][..],
        ));
        (encoded, dropped)
    }

    #[tokio::test]
    async fn v2_metrics_are_dropped_when_no_metric_fits_a_payload() {
        for (endpoint, metric) in [
            (MetricsEndpoint::SeriesV2, Metric::gauge("test.gauge", 1.0)),
            (
                MetricsEndpoint::Sketches,
                Metric::distribution("test.distribution", 1.0),
            ),
        ] {
            let endpoint_config = EndpointConfiguration::new(CompressionScheme::noop(), 0, 10_000, None);
            let mut builder = v2::create_v2_request_builder(endpoint, &endpoint_config)
                .await
                .expect("V2 request builder should be created");

            assert_eq!(encode_v2_metric(&mut builder, metric).await, (false, Some(1)));
        }
    }

    #[tokio::test]
    async fn v1_series_near_the_uncompressed_limit_are_encoded_or_dropped() {
        // The limits cover a series that is too large, one that is too large only with the payload framing, and one that
        // fits.
        let mut outcomes = Vec::new();
        for uncompressed_limit in 32..256 {
            let endpoint_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, 10_000, None);
            let mut builder = v2::create_v2_request_builder(MetricsEndpoint::SeriesV1, &endpoint_config)
                .await
                .expect("V1 request builder should be created");
            builder
                .with_len_limits(uncompressed_limit, 1024 * 1024)
                .expect("the limit should hold the payload framing");

            let (encoded, dropped) = encode_v2_metric(&mut builder, Metric::gauge("test.gauge", 1.0)).await;
            assert_eq!(dropped, Some(u64::from(!encoded)), "limit of {uncompressed_limit}");
            outcomes.push(encoded);
        }

        assert!(outcomes.is_sorted());
        assert_eq!((outcomes.first(), outcomes.last()), (Some(&false), Some(&true)));
    }

    /// Encodes `metrics` with the V2 sketches request builder, and returns the timestamps of the sketches that it
    /// writes and the number of metrics that it rejects as invalid input.
    async fn encode_v2_sketches(metrics: Vec<Metric>) -> (Vec<i64>, usize) {
        let v2_endpoint_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, 10_000, None);
        let mut builder = v2::create_v2_request_builder(MetricsEndpoint::Sketches, &v2_endpoint_config)
            .await
            .expect("V2 request builder should be created");

        let mut rejected = 0;
        for metric in metrics {
            match builder.encode(metric).await {
                Ok(None) => {}
                Ok(Some(_)) => panic!("the payload should hold every metric"),
                Err(RequestBuilderError::InvalidInput { .. }) => rejected += 1,
                Err(e) => panic!("encode should not error: {e}"),
            }
        }

        let mut timestamps = Vec::new();
        for request in builder.flush().await {
            let FlushedRequest { request, .. } = request.expect("request should build");
            let payload = SketchPayload::parse_from_bytes(&request.into_body().into_bytes())
                .expect("sketch payload should decode");
            for sketch in payload.sketches() {
                for dogsketch in sketch.dogsketches() {
                    assert!(
                        [dogsketch.min(), dogsketch.max(), dogsketch.avg(), dogsketch.sum()]
                            .iter()
                            .all(|value| value.is_finite()),
                        "{dogsketch:?}"
                    );
                    timestamps.push(dogsketch.ts());
                }
            }
        }
        (timestamps, rejected)
    }

    // The Agent writes the summary of a sketch as it is, so it sends a NaN or an infinite minimum, maximum, average or
    // sum. ADP skips the sketch point instead, as it skips a non-finite scalar point.
    // https://github.com/DataDog/datadog-agent/blob/256236cec94fa81bcb902de3e559f3c33b094db8/pkg/serializer/internal/metrics/sketch_series_list.go#L277-L296
    #[tokio::test]
    async fn v2_skips_a_sketch_point_with_a_non_finite_summary() {
        let context = Context::from_static_parts("v2.sketch.summary", &[]);
        for (field, sketch) in non_finite_summary_sketches() {
            let metric = distribution(&context, vec![finite_sketch(), sketch]);
            assert_eq!(encode_v2_sketches(vec![metric]).await, (vec![1], 0), "{field}");
        }
    }

    // A distribution of only sketch points with a non-finite summary is invalid input, and the finite distribution of
    // the same context is written, whatever the order.
    #[tokio::test]
    async fn v2_rejects_a_distribution_of_only_non_finite_summaries_and_writes_a_finite_one_of_the_same_context() {
        let context = Context::from_static_parts("v2.sketch.summary", &[]);
        let non_finite = distribution(
            &context,
            non_finite_summary_sketches()
                .into_iter()
                .map(|(_, sketch)| sketch)
                .collect(),
        );
        let finite = distribution(&context, vec![finite_sketch()]);

        for metrics in [vec![non_finite.clone(), finite.clone()], vec![finite, non_finite]] {
            assert_eq!(encode_v2_sketches(metrics).await, (vec![1], 1));
        }
    }

    // The payload counts only the sketch points that it writes.
    #[tokio::test]
    async fn v2_sketch_payload_counts_only_emittable_points() {
        let context = Context::from_static_parts("v2.sketch.count", &[]);
        let (_, non_finite) = non_finite_summary_sketches().remove(0);
        let metric = distribution(&context, vec![finite_sketch(), non_finite]);

        let v2_endpoint_config = EndpointConfiguration::new(CompressionScheme::noop(), 10_000, 10_000, None);
        let mut builder = v2::create_v2_request_builder(MetricsEndpoint::Sketches, &v2_endpoint_config)
            .await
            .expect("V2 request builder should be created");
        assert!(builder.encode(metric).await.expect("encode should not error").is_none());

        let points = builder
            .flush()
            .await
            .into_iter()
            .map(|request| request.expect("request should build").data_points)
            .collect::<Vec<_>>();
        assert_eq!(points, vec![1]);
    }

    // A histogram whose every point overflows its sum is invalid input, and a histogram with one finite point is
    // written with that point only.
    #[tokio::test]
    async fn v2_rejects_a_histogram_whose_every_sum_overflows() {
        let context = Context::from_static_parts("v2.histogram.overflow", &[]);
        let overflowing = histogram_metric(&context, vec![histogram_of(f64::MAX), histogram_of(f64::MAX)]);
        let mixed = histogram_metric(&context, vec![histogram_of(f64::MAX), histogram_of(1.0)]);

        assert_eq!(encode_v2_sketches(vec![overflowing, mixed]).await, (vec![2], 1));
    }

    /// Encodes `metrics` with the encoder set up for the V1 series endpoint, and returns the decompressed request
    /// bodies.
    async fn encode_series_v1(metrics: Vec<Metric>) -> Vec<(usize, Vec<u8>)> {
        let mut config = datadog_metrics_configuration();
        config.use_v2_series_api = false;
        assert!(!config.requires_v3_series(false).expect("endpoints should resolve"));

        let (control, mut payloads) = TestComponentDriver::encoder(config)
            .await
            .expect("metrics encoder should build");
        control.send_events(metrics.into_iter().map(Event::Metric)).await;
        control.shutdown().await.expect("metrics encoder should stop cleanly");

        decompressed_bodies(payloads.collect().await).await
    }

    /// Returns a gauge with a single tag whose value is `tag_value`.
    fn gauge_with_tag(index: usize, tag_value: String) -> Metric {
        let tags = [Tag::from(format!("big:{}", tag_value))]
            .into_iter()
            .collect::<TagSet>();
        Metric::gauge(
            Context::from_parts(MetaString::from(format!("series.v1.{:04}", index)), tags),
            [(1u64, 1.0)],
        )
    }

    /// Asserts that every request body is a V1 series JSON object holding as many metrics as its metadata counts, and
    /// that the requests hold `expected_metrics` metrics in total.
    fn assert_valid_series_v1_requests(requests: &[(usize, Vec<u8>)], expected_metrics: usize) {
        for (index, (event_count, body)) in requests.iter().enumerate() {
            let tail = String::from_utf8_lossy(&body[body.len().saturating_sub(16)..]);
            let payload = serde_json::from_slice::<serde_json::Value>(body)
                .unwrap_or_else(|e| panic!("request {} isn't valid JSON ({}), it ends with {:?}", index, e, tail));
            let series = payload["series"]
                .as_array()
                .expect("payload should hold a series array");
            assert_eq!(
                *event_count,
                series.len(),
                "request {} metadata should count its metrics",
                index
            );
        }
        assert_eq!(requests.iter().map(|(count, _)| count).sum::<usize>(), expected_metrics);
    }

    #[tokio::test]
    async fn series_v1_requests_split_at_compressed_size_estimate_are_valid_json() {
        // About 4 MB of tags that barely compress, so the compressed size estimate rejects a metric before the
        // 4 MiB uncompressed limit is reached.
        let metrics = (0..240)
            .map(|index| gauge_with_tag(index, incompressible_string(16 * 1024, index as u64)))
            .collect::<Vec<_>>();

        let requests = encode_series_v1(metrics).await;
        assert!(requests.len() > 1, "the metrics should be split across requests");
        assert_valid_series_v1_requests(&requests, 240);
    }

    #[tokio::test]
    async fn series_v1_requests_split_at_uncompressed_size_limit_are_valid_json() {
        // About 6 MB of tags that compress to almost nothing, so the 4 MiB uncompressed limit rejects a metric before
        // the compressed size estimate does.
        let metrics = (0..120)
            .map(|index| gauge_with_tag(index, "a".repeat(50_000)))
            .collect::<Vec<_>>();

        let requests = encode_series_v1(metrics).await;
        assert!(requests.len() > 1, "the metrics should be split across requests");
        assert_valid_series_v1_requests(&requests, 120);
    }

    #[tokio::test]
    async fn series_v1_request_with_a_metric_over_the_uncompressed_limit_between_others_is_valid_json() {
        // The encoder drops a metric that's over the uncompressed limit by itself, and carries on with the next one.
        let limit = datadog_metrics_configuration().max_uncompressed_payload_size;
        let metrics = vec![
            gauge_with_tag(0, "before".to_string()),
            gauge_with_tag(1, "a".repeat(limit)),
            gauge_with_tag(2, "after".to_string()),
        ];

        let requests = encode_series_v1(metrics).await;
        assert_valid_series_v1_requests(&requests, 2);
    }

    #[tokio::test]
    async fn series_v1_request_after_a_first_metric_over_the_uncompressed_limit_is_valid_json() {
        let limit = datadog_metrics_configuration().max_uncompressed_payload_size;
        let metrics = vec![
            gauge_with_tag(0, "a".repeat(limit)),
            gauge_with_tag(1, "after".to_string()),
        ];

        let requests = encode_series_v1(metrics).await;
        assert_valid_series_v1_requests(&requests, 1);
    }
}

#[cfg(test)]
mod payload_limits {
    use super::v2;
    use crate::common::datadog::{
        clamp_payload_limits, test_util::datadog_metrics_configuration, DEFAULT_SERIALIZER_COMPRESSED_SIZE_LIMIT,
        DEFAULT_SERIALIZER_UNCOMPRESSED_SIZE_LIMIT,
    };

    #[test]
    fn v3_payload_limits_come_from_the_series_limits() {
        let mut config = datadog_metrics_configuration();
        config.max_series_payload_size = 1234;
        config.max_series_uncompressed_payload_size = 5678;
        config.max_series_points_per_payload = 500;

        let limits = config.v3_series_payload_limits();

        assert_eq!(1234, limits.max_compressed_size);
        assert_eq!(5678, limits.max_uncompressed_size);
        assert_eq!(500, limits.max_points_per_payload);
    }

    #[test]
    fn clamps_v3_sketch_payload_sizes_to_generic_limits() {
        let mut config = datadog_metrics_configuration();
        config.v3_api.sketches.max_points_per_payload = 43;
        for (compressed, uncompressed, expected) in [
            (
                DEFAULT_SERIALIZER_COMPRESSED_SIZE_LIMIT + 1,
                DEFAULT_SERIALIZER_UNCOMPRESSED_SIZE_LIMIT + 1,
                (
                    DEFAULT_SERIALIZER_COMPRESSED_SIZE_LIMIT,
                    DEFAULT_SERIALIZER_UNCOMPRESSED_SIZE_LIMIT,
                ),
            ),
            (1234, 5678, (1234, 5678)),
        ] {
            config.v3_api.sketches.max_compressed_payload_size = compressed;
            config.v3_api.sketches.max_uncompressed_payload_size = uncompressed;
            let limits = config.v3_sketch_payload_limits();
            assert_eq!((limits.max_compressed_size, limits.max_uncompressed_size), expected);
            assert_eq!(limits.max_points_per_payload, 43);
        }
    }

    #[test]
    fn clamps_series_payload_limit_keys_to_api_limits() {
        let (uncompressed_limit, compressed_limit) = clamp_payload_limits(
            v2::SERIES_V2_UNCOMPRESSED_SIZE_LIMIT + 1,
            v2::SERIES_V2_COMPRESSED_SIZE_LIMIT + 1,
            v2::SERIES_V2_UNCOMPRESSED_SIZE_LIMIT,
            v2::SERIES_V2_COMPRESSED_SIZE_LIMIT,
        );
        assert_eq!(uncompressed_limit, v2::SERIES_V2_UNCOMPRESSED_SIZE_LIMIT);
        assert_eq!(compressed_limit, v2::SERIES_V2_COMPRESSED_SIZE_LIMIT);

        let (uncompressed_limit, compressed_limit) = clamp_payload_limits(
            5678,
            1234,
            v2::SERIES_V2_UNCOMPRESSED_SIZE_LIMIT,
            v2::SERIES_V2_COMPRESSED_SIZE_LIMIT,
        );
        assert_eq!(uncompressed_limit, 5678);
        assert_eq!(compressed_limit, 1234);
    }
}
