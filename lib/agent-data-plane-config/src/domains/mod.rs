//! Per-domain resolved config, grouped by ownership domain. Each field is owned by exactly one
//! subsystem; cross-cutting values live in `shared` instead.
// TODO: consider a different name instead of Domain

use serde::Serialize;

pub mod apm;
pub mod checks;
pub mod dogstatsd;
pub mod logs;
pub mod metrics_endpoint_routing;
pub mod multi_region_failover;
pub mod otlp;
pub mod remote_configuration;
pub mod traces;

/// Per-domain resolved configuration.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct DomainConfiguration {
    /// APM configuration.
    pub apm: apm::Domain,
    /// DogStatsD configuration.
    pub dogstatsd: dogstatsd::Domain,
    /// Logs configuration.
    pub logs: logs::Domain,
    /// OTLP configuration.
    pub otlp: otlp::Domain,
    /// Traces configuration.
    pub traces: traces::Domain,
    /// Checks configuration.
    pub checks: checks::Domain,
    /// Metrics endpoint routing configuration.
    pub metrics_endpoint_routing: metrics_endpoint_routing::Domain,
    /// Multi-Region Failover configuration.
    pub multi_region_failover: multi_region_failover::Domain,
    /// Remote configuration settings.
    pub remote_configuration: remote_configuration::Domain,
}
