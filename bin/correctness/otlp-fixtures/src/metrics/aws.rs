//! The AWS deployment fixture: one gauge that names no host, and one gauge that names its own.
//!
//! The `otlp-metrics-sidecar-*` cases run the Agent in a sidecar deployment, which has no hostname. A receiver gives a
//! resource that names no host the hostname of the Agent, and in a sidecar that is no host. The second gauge is a control:
//! it keeps the host that it names in any deployment.

use super::{host_name, request, resource_metrics, unit_gauge};

/// The host that the control gauge names.
pub const EXPLICIT_HOST: &str = "otlpaws-explicit-host";

/// A gauge with no resource, and a gauge whose resource has a `host.name`.
pub fn deployment_fixture() -> Vec<u8> {
    request(vec![
        resource_metrics(None, None, vec![unit_gauge("otlpaws.fallback")]),
        resource_metrics(host_name(EXPLICIT_HOST), None, vec![unit_gauge("otlpaws.explicit")]),
    ])
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceRequest;
    use prost::Message as _;

    use super::*;

    #[test]
    fn only_the_control_gauge_names_a_host() {
        let request = ExportMetricsServiceRequest::decode(deployment_fixture().as_slice()).unwrap();
        let hosts = request
            .resource_metrics
            .into_iter()
            .map(|resource_metrics| {
                let name = resource_metrics.scope_metrics[0].metrics[0].name.clone();
                let host = resource_metrics.resource.and_then(|resource| {
                    resource
                        .attributes
                        .into_iter()
                        .find(|attribute| attribute.key == "host.name")
                });
                (name, host.is_some())
            })
            .collect::<Vec<_>>();

        assert_eq!(
            hosts,
            [
                ("otlpaws.fallback".to_string(), false),
                ("otlpaws.explicit".to_string(), true)
            ]
        );
    }
}
