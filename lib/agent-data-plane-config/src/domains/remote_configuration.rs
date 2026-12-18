//! Controls which trace settings ADP receives from the core Agent through Remote Configuration.

use serde::Serialize;

/// Switches for remote trace sampling settings and OTLP trace attribute mappings.
///
/// ADP subscribes only in connected mode with a local trace pipeline. Each product switch also requires
/// [`enabled`](Self::enabled) to be `true`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Domain {
    /// Whether Remote Configuration is on (`remote_configuration.enabled`).
    ///
    /// Defaults to `true`.
    pub enabled: bool,

    /// Whether remote trace sampling updates apply (`remote_configuration.apm_sampling.enabled`).
    ///
    /// Defaults to `true`. Has no effect when [`enabled`](Self::enabled) is `false`.
    pub apm_sampling_enabled: bool,

    /// Whether remote OTLP trace attribute mappings apply (`remote_configuration.apm_semantics.enabled`).
    ///
    /// Defaults to `false`. Has no effect when [`enabled`](Self::enabled) is `false`.
    pub apm_semantics_enabled: bool,
}

impl Default for Domain {
    fn default() -> Self {
        Self {
            enabled: true,
            apm_sampling_enabled: true,
            apm_semantics_enabled: false,
        }
    }
}
