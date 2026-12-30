//! The fixture of the `otlp-traces-v1` case: spans that tell its two settings apart.
//!
//! The case sets a span name remapping, and it turns on the older receive path of the Agent. Each setting has probes of
//! its own, so that a side that ignores one setting fails the probes of that setting only:
//!
//! - The remapping setting changes the operation name of a span that has no `operation.name`. The probe `v1 remap`
//!   shows it.
//! - The older receive path sends the `otel.library.*` tags of the instrumentation scope and no `otel.scope.*` tags,
//!   and it does not remap an `operation.name` that a span sets. The probes `v1.scope` and `v1 explicit` show them.
//!   With the remapping alone, the other receive path keeps the `otel.scope.*` tags and remaps that name.
//!
//! Every resource has a deployment environment. Without one, the older receive path of the Agent takes the environment
//! of the payload from its default environment, and ADP leaves it empty (DataDog/saluki#2458).

use otlp_protos::opentelemetry::proto::trace::v1::span::SpanKind;

use super::{probe_request, span_in, ProbeResource, ProbeSpan};
use crate::common::{array, string};

/// The seed of the traces of `v1_fixture`: trace `n`, counted from 1, has the seed `V1_SEED + n`.
const V1_SEED: u32 = 0x1500;

/// The service of the spans that the remapping names.
const REMAP_SERVICE: &str = "probe-v1-remap";

/// The service of the span whose instrumentation scope the older receive path writes.
const SCOPE_SERVICE: &str = "probe-v1-scope";

/// The service of the resource whose container attributes hold arrays only.
const JSON_TAGS_SERVICE: &str = "probe-v1-json-tags";

/// The name and the version of the instrumentation scope of `REMAP_SERVICE`.
const REMAP_SCOPE: (&str, &str) = ("io.opentelemetry.javaagent.http", "2.1.0");

/// The name and the version of the instrumentation scope of `SCOPE_SERVICE` and `JSON_TAGS_SERVICE`.
const SCOPE: (&str, &str) = ("probe.v1.scope", "1.2.3");

/// The operation name that the remapping of the case replaces: the name of the instrumentation scope of
/// `REMAP_SERVICE`, a dot, and the span kind `server`. The `datadog.yaml` of the case sets the remapping.
const REMAPPED_NAME: &str = "io.opentelemetry.javaagent.http.server";

/// The deployment environment of every resource.
const ENVIRONMENT: &str = "probe-v1-env";

/// The traces of `v1_fixture`.
fn v1_traces() -> Vec<Vec<ProbeSpan>> {
    vec![
        // A server span with no `operation.name`. The remapping gives it the name `http.request`.
        vec![ProbeSpan::new(REMAP_SERVICE, "v1 remap", SpanKind::Server)
            .with_strings(&[("http.request.method", "GET"), ("http.route", "/v1/remap")])],
        // A server span that sets the name that the remapping replaces. The older receive path keeps the name, and the
        // other receive path remaps it.
        vec![
            ProbeSpan::new(REMAP_SERVICE, "v1 explicit", SpanKind::Server).with_strings(&[
                ("operation.name", REMAPPED_NAME),
                ("http.request.method", "GET"),
                ("http.route", "/v1/explicit"),
            ]),
        ],
        // An internal span in a resource that has an instrumentation scope. Its name is not a key of the remapping.
        vec![span_in(SCOPE_SERVICE, "v1.scope", SpanKind::Internal)],
        // An internal span in a resource with a container ID and no valid container tag. The older receive path takes
        // the container ID from an array, and the other receive path does not.
        vec![span_in(JSON_TAGS_SERVICE, "v1.json_tags", SpanKind::Internal)],
    ]
}

/// Spans of the services `probe-v1-*`, which show the settings of the `otlp-traces-v1` case.
///
/// Each span is a trace of its own. See `v1_traces` for what each one shows.
pub fn v1_fixture() -> Vec<u8> {
    let resource = |service, scope: (&str, &str)| {
        ProbeResource::new(service)
            .with_attribute("deployment.environment.name", string(ENVIRONMENT))
            .with_scope(scope.0, scope.1)
    };
    probe_request(
        &[
            resource(REMAP_SERVICE, REMAP_SCOPE),
            resource(SCOPE_SERVICE, SCOPE),
            resource(JSON_TAGS_SERVICE, SCOPE)
                .with_attribute("container.id", array(vec![string("a")]))
                .with_attribute("k8s.pod.name", array(vec![string("a")]))
                .with_attribute("datadog.container.tag.team", array(vec![string("a")])),
        ],
        V1_SEED,
        &v1_traces(),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use otlp_protos::opentelemetry::proto::{
        collector::trace::v1::ExportTraceServiceRequest,
        common::v1::{any_value::Value, KeyValue},
        trace::v1::{ResourceSpans, Span},
    };
    use prost::Message as _;

    use super::*;

    fn request() -> ExportTraceServiceRequest {
        ExportTraceServiceRequest::decode(v1_fixture().as_slice()).unwrap()
    }

    fn string_attribute(attributes: &[KeyValue], key: &str) -> Option<String> {
        attributes
            .iter()
            .find(|attribute| attribute.key == key)
            .and_then(|attribute| match &attribute.value.as_ref()?.value {
                Some(Value::StringValue(value)) => Some(value.clone()),
                _ => None,
            })
    }

    fn service_of(resource_spans: &ResourceSpans) -> String {
        string_attribute(&resource_spans.resource.as_ref().unwrap().attributes, "service.name")
            .expect("a resource has a service.name")
    }

    /// Returns each span of the fixture with the service and the instrumentation scope of the resource that holds it.
    fn spans() -> Vec<(String, (String, String), Span)> {
        request()
            .resource_spans
            .iter()
            .flat_map(|resource_spans| {
                let service = service_of(resource_spans);
                resource_spans.scope_spans.iter().flat_map(move |scope_spans| {
                    let scope = scope_spans.scope.as_ref().expect("a resource has a scope");
                    let scope = (scope.name.clone(), scope.version.clone());
                    let service = service.clone();
                    scope_spans
                        .spans
                        .iter()
                        .map(move |span| (service.clone(), scope.clone(), span.clone()))
                })
            })
            .collect()
    }

    fn span_named(name: &str) -> (String, (String, String), Span) {
        spans().into_iter().find(|(_, _, span)| span.name == name).unwrap()
    }

    #[test]
    fn the_counts_match_the_case() {
        // The `otlp-traces-v1` case expects these counts of each side.
        let spans = spans();

        let traces: HashSet<Vec<u8>> = spans.iter().map(|(_, _, span)| span.trace_id.clone()).collect();
        assert_eq!(traces.len(), 4);
        assert_eq!(spans.len(), 4);
        let in_service = |service: &str| spans.iter().filter(|(name, _, _)| name == service).count();
        assert_eq!(in_service(REMAP_SERVICE), 2);
        assert_eq!(in_service(SCOPE_SERVICE), 1);
        assert_eq!(in_service(JSON_TAGS_SERVICE), 1);
    }

    #[test]
    fn every_span_is_a_root_with_a_name_of_its_own() {
        let spans = spans();
        let names: HashSet<&str> = spans.iter().map(|(_, _, span)| span.name.as_str()).collect();

        assert_eq!(
            names,
            HashSet::from(["v1 remap", "v1 explicit", "v1.scope", "v1.json_tags"])
        );
        assert!(spans.iter().all(|(_, _, span)| span.parent_span_id.is_empty()));
    }

    #[test]
    fn every_span_id_is_unique() {
        let spans = spans();
        let ids: HashSet<Vec<u8>> = spans.iter().map(|(_, _, span)| span.span_id.clone()).collect();

        assert_eq!(ids.len(), spans.len());
    }

    #[test]
    fn the_remap_probe_has_no_operation_name_and_a_scope_that_the_remapping_names() {
        let (service, (scope, _), span) = span_named("v1 remap");

        assert_eq!(service, REMAP_SERVICE);
        assert_eq!(span.kind, SpanKind::Server as i32);
        assert_eq!(string_attribute(&span.attributes, "operation.name"), None);
        assert_eq!(format!("{scope}.server"), REMAPPED_NAME);
    }

    #[test]
    fn the_explicit_probe_sets_the_name_that_the_remapping_replaces() {
        let (service, (scope, _), span) = span_named("v1 explicit");

        assert_eq!(service, REMAP_SERVICE);
        assert_eq!(span.kind, SpanKind::Server as i32);
        assert_eq!(
            string_attribute(&span.attributes, "operation.name").as_deref(),
            Some(REMAPPED_NAME)
        );
        assert_eq!(format!("{scope}.server"), REMAPPED_NAME);
    }

    #[test]
    fn the_scope_probe_has_an_operation_name_that_the_remapping_leaves_alone() {
        let (service, scope, span) = span_named("v1.scope");
        let operation_name = string_attribute(&span.attributes, "operation.name");

        assert_eq!(service, SCOPE_SERVICE);
        assert_eq!((scope.0.as_str(), scope.1.as_str()), SCOPE);
        assert_eq!(operation_name.as_deref(), Some("v1.scope"));
        assert_ne!(operation_name.as_deref(), Some(REMAPPED_NAME));
    }

    #[test]
    fn the_http_probes_have_a_route_of_their_own() {
        let routes: Vec<Option<String>> = ["v1 remap", "v1 explicit"]
            .iter()
            .map(|name| string_attribute(&span_named(name).2.attributes, "http.route"))
            .collect();

        assert_eq!(
            routes,
            [Some("/v1/remap".to_string()), Some("/v1/explicit".to_string())]
        );
    }

    #[test]
    fn every_resource_has_the_deployment_environment() {
        for resource_spans in request().resource_spans {
            let attributes = &resource_spans.resource.as_ref().unwrap().attributes;
            assert_eq!(
                string_attribute(attributes, "deployment.environment.name").as_deref(),
                Some(ENVIRONMENT)
            );
        }
    }
}
