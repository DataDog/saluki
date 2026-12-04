//! The fixture of the `otlp-traces-toplevel-off` case: spans whose top-level marks come from how they relate to their
//! parents, because the case turns the marking by span kind off.
//!
//! Without the marking by span kind, a span is top-level when it is a root, when its parent is not in its trace, or when
//! its parent is in another service. A probe is a span that shows one of those rules, or a span that the rules leave
//! unmarked. Each span has an operation name that matches its name, so that a difference names the span that causes it.

use otlp_protos::opentelemetry::proto::trace::v1::span::SpanKind;

use super::{probe_request, span_in, ProbeResource, ProbeSpan};
use crate::common::string;

/// The seed of the traces of `toplevel_off_fixture`: trace `n`, counted from 1, has the seed `TOPLEVEL_OFF_SEED + n`.
const TOPLEVEL_OFF_SEED: u32 = 0x1000;

/// The service of the root of the first trace, of its child, and of the orphan.
const SERVICE_A: &str = "probe-tlo-a";

/// The service of the span that sits below a service boundary.
const SERVICE_B: &str = "probe-tlo-b";

/// The service of the two roots that name a peer.
const PEER_SERVICE: &str = "probe-tlo-peer";

/// The service of the root that has an instrumentation scope.
const SCOPE_SERVICE: &str = "probe-tlo-scope";

/// The service of the root that stands for a service with no relation to the others.
const SSI_SERVICE: &str = "probe-ssi";

/// The name and the version of the instrumentation scope of `SCOPE_SERVICE`.
const SCOPE: (&str, &str) = ("otlpprobe.scope", "1.2.3");

/// The traces of `toplevel_off_fixture`.
fn toplevel_off_traces() -> Vec<Vec<ProbeSpan>> {
    vec![
        // A root, a child in the same service, and a span in another service below that child.
        vec![
            span_in(SERVICE_A, "tlo.root", SpanKind::Server),
            span_in(SERVICE_A, "tlo.client", SpanKind::Client).child_of(1),
            span_in(SERVICE_B, "tlo.b.entry", SpanKind::Internal).child_of(2),
        ],
        // A span whose parent, span 9, is never sent.
        vec![span_in(SERVICE_A, "tlo.orphan", SpanKind::Internal).child_of(9)],
        // Two roots that name different peers. The second one fails, so the two have different rare signatures. They
        // share one stats group when the stats leave out the peer tags.
        vec![span_in(PEER_SERVICE, "tlo.peer", SpanKind::Client).with_attribute("peer.service", string("peer-x"))],
        vec![span_in(PEER_SERVICE, "tlo.peer", SpanKind::Client)
            .with_attribute("peer.service", string("peer-y"))
            .failed()],
        // A root in a resource that has an instrumentation scope.
        vec![span_in(SCOPE_SERVICE, "tlo.scope", SpanKind::Server)],
        // A root of a service that no other span uses.
        vec![span_in(SSI_SERVICE, "ssi.root", SpanKind::Server)],
    ]
}

/// Spans of the services `probe-tlo-a`, `probe-tlo-b`, `probe-tlo-peer`, `probe-tlo-scope` and `probe-ssi`, which show
/// the top-level marks that follow from the relations between spans.
///
/// There are 6 traces and 8 spans. The span names are `tlo.root`, `tlo.client`, `tlo.b.entry`, `tlo.orphan`,
/// `tlo.peer` for two spans, `tlo.scope` and `ssi.root`.
pub fn toplevel_off_fixture() -> Vec<u8> {
    probe_request(
        &[
            ProbeResource::new(SERVICE_A),
            ProbeResource::new(SERVICE_B),
            ProbeResource::new(PEER_SERVICE),
            ProbeResource::new(SCOPE_SERVICE).with_scope(SCOPE.0, SCOPE.1),
            ProbeResource::new(SSI_SERVICE),
        ],
        TOPLEVEL_OFF_SEED,
        &toplevel_off_traces(),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};

    use otlp_protos::opentelemetry::proto::{
        collector::trace::v1::ExportTraceServiceRequest,
        common::v1::any_value::Value,
        trace::v1::{status::StatusCode, ResourceSpans, Span},
    };
    use prost::Message as _;

    use super::*;

    fn request() -> ExportTraceServiceRequest {
        ExportTraceServiceRequest::decode(toplevel_off_fixture().as_slice()).unwrap()
    }

    fn service_of(resource_spans: &ResourceSpans) -> String {
        resource_spans
            .resource
            .as_ref()
            .unwrap()
            .attributes
            .iter()
            .find(|attribute| attribute.key == "service.name")
            .and_then(|attribute| match &attribute.value.as_ref()?.value {
                Some(Value::StringValue(service)) => Some(service.clone()),
                _ => None,
            })
            .expect("a resource has a service.name")
    }

    /// Returns each span of the fixture with the `service.name` of the resource that holds it.
    fn spans() -> Vec<(String, Span)> {
        request()
            .resource_spans
            .iter()
            .flat_map(|resource_spans| {
                let service = service_of(resource_spans);
                resource_spans
                    .scope_spans
                    .iter()
                    .flat_map(|scope_spans| scope_spans.spans.iter())
                    .map(move |span| (service.clone(), span.clone()))
            })
            .collect()
    }

    fn peer_service(span: &Span) -> Option<String> {
        span.attributes
            .iter()
            .find(|attribute| attribute.key == "peer.service")
            .and_then(|attribute| match &attribute.value.as_ref()?.value {
                Some(Value::StringValue(peer)) => Some(peer.clone()),
                _ => None,
            })
    }

    #[test]
    fn the_counts_match_the_case() {
        // The `otlp-traces-toplevel-off` case expects these counts of each side.
        let spans = spans();

        let traces: HashSet<Vec<u8>> = spans.iter().map(|(_, span)| span.trace_id.clone()).collect();
        assert_eq!(traces.len(), 6);
        assert_eq!(spans.len(), 8);
        let in_service = |service: &str| spans.iter().filter(|(name, _)| name == service).count();
        assert_eq!(in_service(SERVICE_A), 3);
        assert_eq!(in_service(SERVICE_B), 1);
        assert_eq!(in_service(PEER_SERVICE), 2);
        assert_eq!(in_service(SCOPE_SERVICE), 1);
        assert_eq!(in_service(SSI_SERVICE), 1);
    }

    #[test]
    fn every_name_is_unique_but_the_two_peer_spans() {
        let mut names: BTreeMap<String, usize> = BTreeMap::new();
        for (_, span) in spans() {
            *names.entry(span.name).or_default() += 1;
        }

        let repeated: Vec<(&str, usize)> = names
            .iter()
            .filter(|(_, count)| **count > 1)
            .map(|(name, count)| (name.as_str(), *count))
            .collect();
        assert_eq!(repeated, [("tlo.peer", 2)]);
        assert_eq!(names.len(), 7);
    }

    #[test]
    fn each_span_names_its_operation_after_itself() {
        for (_, span) in spans() {
            let operation = span
                .attributes
                .iter()
                .find(|attribute| attribute.key == "operation.name")
                .and_then(|attribute| match &attribute.value.as_ref()?.value {
                    Some(Value::StringValue(operation)) => Some(operation.clone()),
                    _ => None,
                });
            assert_eq!(operation, Some(span.name.clone()));
        }
    }

    #[test]
    fn the_spans_of_the_first_trace_cross_a_service_boundary() {
        let spans = spans();
        let span = |name: &str| spans.iter().find(|(_, span)| span.name == name).unwrap().clone();
        let (root_service, root) = span("tlo.root");
        let (client_service, client) = span("tlo.client");
        let (entry_service, entry) = span("tlo.b.entry");

        assert!(root.parent_span_id.is_empty());
        assert_eq!(client.parent_span_id, root.span_id);
        assert_eq!(entry.parent_span_id, client.span_id);
        assert_eq!(root_service, SERVICE_A);
        assert_eq!(client_service, SERVICE_A);
        assert_eq!(entry_service, SERVICE_B);
        assert_eq!(root.trace_id, client.trace_id);
        assert_eq!(root.trace_id, entry.trace_id);
    }

    #[test]
    fn the_orphan_has_a_parent_that_no_span_has() {
        let spans = spans();
        let (_, orphan) = spans.iter().find(|(_, span)| span.name == "tlo.orphan").unwrap();

        assert!(!orphan.parent_span_id.is_empty());
        assert!(spans.iter().all(|(_, span)| span.span_id != orphan.parent_span_id));
    }

    #[test]
    fn the_peer_spans_name_different_peers_and_only_the_second_fails() {
        let spans = spans();
        let peers: Vec<&Span> = spans
            .iter()
            .filter(|(_, span)| span.name == "tlo.peer")
            .map(|(_, span)| span)
            .collect();

        assert_eq!(peers.len(), 2);
        assert!(peers.iter().all(|span| span.parent_span_id.is_empty()));
        assert_eq!(peer_service(peers[0]).as_deref(), Some("peer-x"));
        assert_eq!(peer_service(peers[1]).as_deref(), Some("peer-y"));
        assert!(peers[0].status.is_none());
        assert_eq!(peers[1].status.as_ref().unwrap().code, StatusCode::Error as i32);
        assert_ne!(peers[0].trace_id, peers[1].trace_id);
    }

    #[test]
    fn only_the_scope_resource_has_an_instrumentation_scope() {
        for resource_spans in request().resource_spans {
            let service = service_of(&resource_spans);
            for scope_spans in &resource_spans.scope_spans {
                match &scope_spans.scope {
                    Some(scope) => {
                        assert_eq!(service, SCOPE_SERVICE);
                        assert_eq!((scope.name.as_str(), scope.version.as_str()), SCOPE);
                    }
                    None => assert_ne!(service, SCOPE_SERVICE),
                }
            }
        }
    }

    #[test]
    fn every_span_id_is_unique() {
        let spans = spans();
        let ids: HashSet<Vec<u8>> = spans.iter().map(|(_, span)| span.span_id.clone()).collect();

        assert_eq!(ids.len(), spans.len());
    }
}
