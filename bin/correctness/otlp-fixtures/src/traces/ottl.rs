//! The fixtures of the `otlp-traces-ottl-filtering` and `otlp-traces-ottl-transform` cases: one probe for each OTTL
//! condition or statement that a case checks.
//!
//! A probe is a trace of one `SERVER` span. Its name is `ottl.<probe>`, and so is its operation name, so that a case
//! selects it by name. The conditions and statements of a case act on the attributes of a span, and a probe holds the
//! value that one of them matches. A sibling probe holds a value that the same condition leaves alone.

use otlp_protos::opentelemetry::proto::trace::v1::span::SpanKind;

use super::{probe_request, ProbeResource, ProbeSpan};
use crate::common::{int, string};

/// The seed of the traces of `ottl_filtering_fixture`: trace `n`, counted from 1, has the seed `FILTERING_SEED + n`.
const FILTERING_SEED: u32 = 0x1300;

/// The seed of the traces of `ottl_transform_fixture`: trace `n`, counted from 1, has the seed `TRANSFORM_SEED + n`.
const TRANSFORM_SEED: u32 = 0x1310;

/// The service of the probes that a filter condition acts on.
const FILTER_SERVICE: &str = "probe-ottl-filter";

/// The service of the resource that the load also sends, and that a condition on its `deployment.environment` drops.
/// The resource of the probe in this service has no environment, so the probe survives.
const GATEWAY_SERVICE: &str = "api-gateway";

/// The service of the probes that a transform statement acts on.
const TRANSFORM_SERVICE: &str = "probe-ottl-transform";

/// A `SERVER` span of `service` whose name and operation name are `name`.
fn probe(service: &'static str, name: &'static str) -> ProbeSpan {
    ProbeSpan::new(service, name, SpanKind::Server).with_attribute("operation.name", string(name))
}

/// A trace of one probe of `FILTER_SERVICE`, with the string attribute `key`.
fn filter_probe(name: &'static str, key: &str, value: &str) -> Vec<ProbeSpan> {
    vec![probe(FILTER_SERVICE, name).with_attribute(key, string(value))]
}

/// The traces of `ottl_filtering_fixture`.
fn filtering_traces() -> Vec<Vec<ProbeSpan>> {
    vec![
        // A string attribute against a string literal.
        filter_probe("ottl.str_drop", "probe.drop", "yes"),
        filter_probe("ottl.str_keep", "probe.drop", "no"),
        // An integer attribute against an integer literal.
        vec![probe(FILTER_SERVICE, "ottl.int_drop").with_attribute("probe.n", int(5))],
        vec![probe(FILTER_SERVICE, "ottl.int_keep").with_attribute("probe.n", int(6))],
        // A span attribute that names a container.
        filter_probe("ottl.container_drop", "container.name", "app_container_1"),
        filter_probe("ottl.container_keep", "container.name", "app_container_2"),
        // A span of the gateway, which no condition on a span or on its resource drops.
        vec![probe(GATEWAY_SERVICE, "ottl.gateway_control")],
    ]
}

/// Seven traces of one span each, for the filter conditions of `otlp-traces-ottl-filtering`.
///
/// - `ottl.str_drop` and `ottl.str_keep` are in `probe-ottl-filter`, with the string `probe.drop` set to `yes` and to
///   `no`. A condition on `probe.drop` that equals `yes` drops the first.
/// - `ottl.int_drop` and `ottl.int_keep` are in `probe-ottl-filter`, with the integer `probe.n` set to 5 and to 6. A
///   condition on `probe.n` that equals 5 drops the first.
/// - `ottl.container_drop` and `ottl.container_keep` are in `probe-ottl-filter`, with the string `container.name` set to
///   `app_container_1` and to `app_container_2`. A condition on `container.name` that equals `app_container_1` drops
///   the first.
/// - `ottl.gateway_control` is in `api-gateway`, in a resource with no `deployment.environment`. A condition on that
///   attribute does not drop it, so the case can require that no other span of the service survives.
pub fn ottl_filtering_fixture() -> Vec<u8> {
    probe_request(
        &[ProbeResource::new(FILTER_SERVICE), ProbeResource::new(GATEWAY_SERVICE)],
        FILTERING_SEED,
        &filtering_traces(),
    )
}

/// The names of the probes of `ottl_transform_fixture`.
const TRANSFORM_PROBES: [&str; 5] = ["ottl.str", "ottl.int", "ottl.double", "ottl.priority", "ottl.timing"];

/// Five traces of one span each, in `probe-ottl-transform`, for the statements of `otlp-traces-ottl-transform`.
///
/// A probe has a string attribute `probe.id` that holds its name, so a statement with a `where` clause on `probe.id`
/// acts on one probe, and on no span of the load. The statement of a probe sets a string, an integer, a double, a
/// sampling priority or an operation name. See the case for each.
pub fn ottl_transform_fixture() -> Vec<u8> {
    let traces: Vec<Vec<ProbeSpan>> = TRANSFORM_PROBES
        .into_iter()
        .map(|name| vec![probe(TRANSFORM_SERVICE, name).with_attribute("probe.id", string(name))])
        .collect();
    probe_request(&[ProbeResource::new(TRANSFORM_SERVICE)], TRANSFORM_SEED, &traces)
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

    fn resource_spans(request: Vec<u8>) -> Vec<ResourceSpans> {
        ExportTraceServiceRequest::decode(request.as_slice())
            .unwrap()
            .resource_spans
    }

    fn value<'a>(attributes: &'a [KeyValue], key: &str) -> Option<&'a Value> {
        attributes
            .iter()
            .find(|attribute| attribute.key == key)
            .and_then(|attribute| attribute.value.as_ref())
            .and_then(|value| value.value.as_ref())
    }

    /// Returns each span of `request` with the `service.name` of its resource.
    fn spans(request: Vec<u8>) -> Vec<(String, Span)> {
        resource_spans(request)
            .into_iter()
            .flat_map(|resource_spans| {
                let service = match value(&resource_spans.resource.unwrap().attributes, "service.name") {
                    Some(Value::StringValue(service)) => service.clone(),
                    other => panic!("unexpected service {:?}", other),
                };
                resource_spans.scope_spans[0]
                    .spans
                    .iter()
                    .map(move |span| (service.clone(), span.clone()))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn span_named(spans: &[(String, Span)], name: &str) -> (String, Span) {
        let mut found = spans.iter().filter(|(_, span)| span.name == name);
        let span = found.next().unwrap_or_else(|| panic!("no span named {name}"));
        assert!(found.next().is_none(), "more than one span named {name}");
        span.clone()
    }

    /// Asserts that every span is the only one of its trace, and that its name and operation name are the same
    /// distinct `ottl.` name.
    fn assert_one_named_span_in_each_trace(spans: &[(String, Span)]) {
        let traces: HashSet<_> = spans.iter().map(|(_, span)| span.trace_id.clone()).collect();
        assert_eq!(traces.len(), spans.len());
        let names: HashSet<_> = spans.iter().map(|(_, span)| span.name.clone()).collect();
        assert_eq!(names.len(), spans.len());
        for (_, span) in spans {
            assert!(span.name.starts_with("ottl."), "{}", span.name);
            assert_eq!(
                value(&span.attributes, "operation.name"),
                Some(&Value::StringValue(span.name.clone()))
            );
        }
    }

    #[test]
    fn the_filtering_fixture_holds_seven_named_spans_in_seven_traces() {
        // The `otlp-traces-ottl-filtering` case expects the survivors and the drops of these seven.
        let spans = spans(ottl_filtering_fixture());

        assert_eq!(spans.len(), 7);
        assert_one_named_span_in_each_trace(&spans);
        let in_service = |service: &str| spans.iter().filter(|(found, _)| found == service).count();
        assert_eq!(in_service(FILTER_SERVICE), 6);
        assert_eq!(in_service(GATEWAY_SERVICE), 1);
    }

    #[test]
    fn the_filtering_fixture_sets_the_number_as_an_integer_and_the_other_values_as_strings() {
        let spans = spans(ottl_filtering_fixture());
        let attribute = |name: &str, key: &str| value(&span_named(&spans, name).1.attributes, key).cloned();

        assert_eq!(attribute("ottl.int_drop", "probe.n"), Some(Value::IntValue(5)));
        assert_eq!(attribute("ottl.int_keep", "probe.n"), Some(Value::IntValue(6)));
        assert_eq!(
            attribute("ottl.str_drop", "probe.drop"),
            Some(Value::StringValue("yes".to_string()))
        );
        assert_eq!(
            attribute("ottl.str_keep", "probe.drop"),
            Some(Value::StringValue("no".to_string()))
        );
        assert_eq!(
            attribute("ottl.container_drop", "container.name"),
            Some(Value::StringValue("app_container_1".to_string()))
        );
        assert_eq!(
            attribute("ottl.container_keep", "container.name"),
            Some(Value::StringValue("app_container_2".to_string()))
        );
    }

    #[test]
    fn the_gateway_control_has_no_deployment_environment() {
        let resources = resource_spans(ottl_filtering_fixture());

        let gateway = resources
            .iter()
            .map(|resource_spans| &resource_spans.resource.as_ref().unwrap().attributes)
            .find(|attributes| value(attributes, "service.name") == Some(&Value::StringValue("api-gateway".into())))
            .unwrap();
        assert_eq!(value(gateway, "deployment.environment"), None);
    }

    #[test]
    fn the_transform_fixture_holds_five_probes_that_name_themselves() {
        // The `otlp-traces-ottl-transform` case has one statement for each, selected by `probe.id`.
        let spans = spans(ottl_transform_fixture());

        assert_eq!(spans.len(), 5);
        assert_one_named_span_in_each_trace(&spans);
        for (service, span) in &spans {
            assert_eq!(service, TRANSFORM_SERVICE);
            assert_eq!(
                value(&span.attributes, "probe.id"),
                Some(&Value::StringValue(span.name.clone()))
            );
        }
    }
}
