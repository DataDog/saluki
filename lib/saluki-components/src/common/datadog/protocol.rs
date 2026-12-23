//! Protocol version types for Datadog payloads.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// The type of metrics payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MetricsPayloadType {
    /// Series metrics (counters, gauges, rates, sets).
    Series,

    /// Sketch metrics (histograms, distributions).
    Sketches,
}

/// Protocol version for metrics payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MetricsProtocolVersion {
    /// V2 protocol (legacy format).
    V2,

    /// V3 protocol (columnar format).
    V3,
}

/// Combined payload info for metrics, encoding both protocol version and metric type.
///
/// This is stored in `PayloadMetadata` and used by the I/O layer to filter payloads
/// based on endpoint V3 settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricsPayloadInfo {
    /// The protocol version (V2 or V3).
    pub version: MetricsProtocolVersion,

    /// The type of metrics (series or sketches).
    pub payload_type: MetricsPayloadType,
}

impl MetricsPayloadInfo {
    /// Creates a new V2 series payload info.
    pub const fn v2_series() -> Self {
        Self {
            version: MetricsProtocolVersion::V2,
            payload_type: MetricsPayloadType::Series,
        }
    }

    /// Creates a new V2 sketches payload info.
    pub const fn v2_sketches() -> Self {
        Self {
            version: MetricsProtocolVersion::V2,
            payload_type: MetricsPayloadType::Sketches,
        }
    }

    /// Creates a new V3 series payload info.
    pub const fn v3_series() -> Self {
        Self {
            version: MetricsProtocolVersion::V3,
            payload_type: MetricsPayloadType::Series,
        }
    }

    /// Creates a new V3 sketches payload info.
    pub const fn v3_sketches() -> Self {
        Self {
            version: MetricsProtocolVersion::V3,
            payload_type: MetricsPayloadType::Sketches,
        }
    }

    /// Returns true if this is a sketch payload.
    pub const fn is_sketch(&self) -> bool {
        matches!(self.payload_type, MetricsPayloadType::Sketches)
    }
}

/// V3 API settings for a specific metric type (series or sketches).
#[derive(Clone, Debug, PartialEq)]
pub struct V3ApiSettings {
    /// Endpoints that receive V3 payloads whatever their mode in [`UseV3ApiConfig`] is.
    ///
    /// Each entry should be a configured endpoint name, such as `https://app.datadoghq.com`.
    pub endpoints: Vec<String>,

    /// Maximum compressed V3 sketch payload size in bytes, capped at 2.5 MiB.
    pub max_compressed_payload_size: usize,

    /// Maximum uncompressed V3 sketch payload size in bytes, capped at 4 MiB.
    pub max_uncompressed_payload_size: usize,

    /// Resolved maximum sketch points per payload; `usize::MAX` disables the cap.
    pub max_points_per_payload: usize,

    /// Route for sampled V3 sketch copies
    pub beta_route: String,

    /// Per-batch sampling probability
    pub shadow_sample_rate: f64,

    /// Resolved destination sites eligible for sampling
    pub shadow_sites: Vec<String>,
}

/// V3 API configuration for per-endpoint V3 support.
#[derive(Clone, Debug, PartialEq)]
pub struct V3ApiConfig {
    /// V3 settings for sketch metrics (histograms, distributions).
    pub sketches: V3ApiSettings,

    /// Override compression level for V3 payloads.
    ///
    /// A value of `0` uses the normal serializer compression level.
    pub compression_level: i32,
}

/// The Datadog Agent's `use_v3_api` configuration section.
#[derive(Clone, Debug, PartialEq)]
pub struct UseV3ApiConfig {
    /// V3 routing of series metrics.
    pub series: V3RoutingConfig,

    /// V3 routing of sketch metrics (`use_v3_api.distributions`).
    pub sketches: V3RoutingConfig,
}

impl UseV3ApiConfig {
    /// Returns routing that sends every metric with the older protocol.
    pub(crate) fn disabled() -> Self {
        Self {
            series: V3RoutingConfig::disabled(),
            sketches: V3RoutingConfig::disabled(),
        }
    }
}

/// Agent-compatible V3 routing of one kind of metric: `use_v3_api.series` or `use_v3_api.distributions`.
#[derive(Clone, Debug, PartialEq)]
pub struct V3RoutingConfig {
    /// Global V3 mode.
    pub enabled: V3Mode,

    /// Per-endpoint V3 mode overrides.
    pub endpoints: HashMap<String, V3Mode>,
}

impl V3RoutingConfig {
    pub(crate) fn disabled() -> Self {
        Self {
            enabled: V3Mode::Disabled,
            endpoints: HashMap::new(),
        }
    }
}

/// Whether one kind of metric, series or sketches, is routed to the V3 metrics intake.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum V3Mode {
    /// Route metrics to the V3 intake.
    Enabled,

    /// Route metrics to the older intake.
    Disabled,

    /// Route metrics to the V3 intake only for endpoints that are Datadog intake URLs.
    DatadogOnly,
}
