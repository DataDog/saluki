//! Connects the trace pipeline to the core Agent's Remote Configuration service.
//!
//! The Agent supplies trace sampling settings (`APM_SAMPLING`) and mappings from trace concepts such
//! as HTTP status to attribute names (`APM_SEMANTIC_CORE_DD`). ADP subscribes to enabled products
//! through the remote agent runtime's Remote Configuration client, which is only available in
//! connected mode with Remote Configuration enabled: sampling settings with a local trace pipeline,
//! and mappings with a local trace pipeline or the APM relay, whose `/info` reports peer tags
//! derived from them. Without a subscription, components use configured sampling settings and the
//! mappings embedded in ADP.

use agent_data_plane_config::domains::remote_configuration;
use datadog_agent_apm::{sampling::TraceSamplingSubscription, semantics::SemanticRegistryProvider};
use datadog_agent_runtime::facade::{Initialized, RemoteAgent};
use saluki_error::GenericError;

use crate::{
    config::{DataPlaneConfiguration, OtlpPlan},
    internal::AgentDataPlane,
};

/// The trace products ADP requests from the Agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RcProducts {
    /// Whether to request trace sampling settings.
    pub sampling: bool,

    /// Whether to request trace attribute mappings.
    pub semantics: bool,
}

impl RcProducts {
    /// Disables all products.
    pub(crate) const NONE: Self = Self {
        sampling: false,
        semantics: false,
    };

    /// Returns `true` if any product is enabled.
    pub(crate) const fn any(self) -> bool {
        self.sampling || self.semantics
    }
}

/// Chooses which trace products to subscribe to, from the pipelines that `dp` runs for `otlp` and the product switches
/// in `rc`.
///
/// Each subscription requires the corresponding product switch. Sampling settings also require a local trace pipeline,
/// and attribute mappings a local trace pipeline or the APM relay, as the peer tags on `/info` follow them like the
/// trace-agent's do. Connected mode and the global Remote Configuration switch are checked by the remote agent runtime.
pub(crate) fn enabled_products(
    dp: &DataPlaneConfiguration<'_>, otlp: &OtlpPlan, rc: &remote_configuration::Domain,
) -> RcProducts {
    let traces_pipeline = dp.traces_pipeline_required(otlp);
    if !traces_pipeline && !dp.apm_enabled() {
        return RcProducts::NONE;
    }

    RcProducts {
        sampling: traces_pipeline && rc.apm_sampling_enabled,
        semantics: rc.apm_semantics_enabled,
    }
}

/// Handles passed to trace components for Remote Configuration updates.
///
/// By default, the sampler uses its configured settings, and OTLP translation and APM stats use the attribute mappings
/// embedded in ADP. When subscribed, these components read updates from the same polling worker.
#[derive(Default)]
pub(crate) struct RemoteConfigSubscriptions {
    /// Sampling settings for the trace sampler, if `APM_SAMPLING` is enabled.
    pub trace_sampling: Option<TraceSamplingSubscription>,

    /// Attribute mappings shared by the OTLP source and APM stats.
    pub semantic_registry: SemanticRegistryProvider,
}

impl RemoteConfigSubscriptions {
    /// Subscribes to the selected `products` through the remote agent's Remote Configuration client.
    ///
    /// With no products, returns default handles without asking for the client, so no connection is made. Default
    /// handles are also returned when the client isn't available, in standalone mode or with Remote Configuration
    /// turned off.
    ///
    /// # Errors
    ///
    /// Returns an error if the client can't connect to the Agent, or a subscription fails.
    pub(crate) async fn subscribe(
        products: RcProducts, agent: &mut RemoteAgent<AgentDataPlane, Initialized>,
    ) -> Result<Self, GenericError> {
        let mut subscriptions = Self::default();
        if !products.any() {
            return Ok(subscriptions);
        }
        let Some(client) = agent.remote_config_client().await? else {
            return Ok(subscriptions);
        };

        if products.sampling {
            subscriptions.trace_sampling = Some(TraceSamplingSubscription::new(&client)?);
        }
        if products.semantics {
            subscriptions.semantic_registry = SemanticRegistryProvider::subscribe(&client)?;
        }

        Ok(subscriptions)
    }
}

#[cfg(test)]
mod tests {
    use agent_data_plane_config::SalukiConfiguration;

    use super::*;

    struct Case {
        name: &'static str,
        sampling: bool,
        semantics: bool,
        otlp: bool,
        otlp_proxy_metrics: bool,
        otlp_proxy_traces: bool,
        apm: bool,
        traces: bool,
        error_tracking_standalone: bool,
        expected: RcProducts,
    }

    const SAMPLING: RcProducts = RcProducts {
        sampling: true,
        semantics: false,
    };
    const SEMANTICS: RcProducts = RcProducts {
        sampling: false,
        semantics: true,
    };
    const BOTH: RcProducts = RcProducts {
        sampling: true,
        semantics: true,
    };

    // Baseline with both products and a local trace pipeline enabled.
    const ON: Case = Case {
        name: "",
        sampling: true,
        semantics: true,
        otlp: true,
        otlp_proxy_metrics: false,
        otlp_proxy_traces: false,
        apm: false,
        traces: true,
        error_tracking_standalone: false,
        expected: BOTH,
    };

    #[tokio::test]
    async fn enabled_products_requires_a_product_key_and_a_consumer() {
        let cases = [
            Case { name: "all on", ..ON },
            Case {
                name: "sampling only",
                semantics: false,
                expected: SAMPLING,
                ..ON
            },
            Case {
                name: "semantics only",
                sampling: false,
                expected: SEMANTICS,
                ..ON
            },
            Case {
                name: "both product keys off",
                sampling: false,
                semantics: false,
                expected: RcProducts::NONE,
                ..ON
            },
            Case {
                name: "otlp off: no traces pipeline",
                otlp: false,
                expected: RcProducts::NONE,
                ..ON
            },
            Case {
                name: "otlp traces proxied: no traces pipeline",
                otlp_proxy_traces: true,
                expected: RcProducts::NONE,
                ..ON
            },
            Case {
                name: "otlp proxy with traces kept: traces pipeline",
                otlp_proxy_metrics: true,
                ..ON
            },
            Case {
                name: "apm relay without traces pipeline: semantics only",
                otlp: false,
                apm: true,
                expected: SEMANTICS,
                ..ON
            },
            Case {
                name: "apm relay with otlp traces proxied: semantics only",
                otlp_proxy_traces: true,
                apm: true,
                expected: SEMANTICS,
                ..ON
            },
            Case {
                name: "apm relay with semantics key off",
                otlp: false,
                apm: true,
                semantics: false,
                expected: RcProducts::NONE,
                ..ON
            },
            Case {
                name: "apm relay with traces off: no products",
                otlp: false,
                apm: true,
                traces: false,
                expected: RcProducts::NONE,
                ..ON
            },
            Case {
                name: "apm relay with traces off but error tracking standalone on: semantics only",
                otlp: false,
                apm: true,
                traces: false,
                error_tracking_standalone: true,
                expected: SEMANTICS,
                ..ON
            },
            Case {
                name: "apm relay with traces pipeline",
                apm: true,
                ..ON
            },
        ];

        for case in cases {
            let mut config = SalukiConfiguration::default();
            config.domains.remote_configuration.apm_sampling_enabled = case.sampling;
            config.domains.remote_configuration.apm_semantics_enabled = case.semantics;
            config.control.otlp = case.otlp;
            config.control.apm = case.apm;
            config.domains.traces.apm_enabled = case.traces;
            config.domains.traces.error_tracking_standalone_enabled = case.error_tracking_standalone;
            config.domains.otlp.receiver.grpc.endpoint = "localhost:4317".to_string();
            config.domains.otlp.proxy.grpc_endpoint = "127.0.0.1:4319".to_string();
            // OTLP needs at least one signal to run, and traces need their own.
            config.domains.otlp.receiver.metrics_enabled = true;
            config.domains.otlp.traces.enabled = true;
            config.domains.otlp.proxy.metrics_enabled = case.otlp_proxy_metrics;
            config.domains.otlp.proxy.traces_enabled = case.otlp_proxy_traces;

            let dp = DataPlaneConfiguration::from_configuration(&config);
            let otlp = OtlpPlan::resolve(&dp).await;
            let products = enabled_products(&dp, &otlp, &config.domains.remote_configuration);
            assert_eq!(products, case.expected, "{}", case.name);
            assert_eq!(
                products.any(),
                case.expected != RcProducts::NONE,
                "{}: any()",
                case.name
            );
        }
    }
}
