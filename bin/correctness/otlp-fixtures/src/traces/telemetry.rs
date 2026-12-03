//! The bodies of the `otlp-traces-telemetry` integration case: OTLP trace requests from clients that name their SDK, and
//! one that does not.
//!
//! The case sends each body to the OTLP/HTTP receiver of ADP and of the Agent. It then reads the counters of each side
//! that tell spans and traces apart by the SDK of the client, and checks that the spans reach each intake. The number of
//! spans and traces of each body is exact, and differs between bodies, so a counter that mixes clients shows in its sum.
//!
//! - `go` is one trace of 3 spans, from the Go SDK 1.30.0.
//! - `python` is two traces, of 3 and 2 spans, from the Python SDK 1.2.3.
//! - `nosdk` is one trace of one span, whose resource names no SDK.
//!
//! Every span is from the service `SERVICE`.

use otlp_protos::opentelemetry::proto::trace::v1::span::SpanKind;

use super::{probe_request, ProbeResource, ProbeSpan};
use crate::common::string;

/// The directory of the body files, relative to the root of the repository.
pub const BODIES_DIR: &str = "test/integration/cases/otlp-traces-telemetry/bodies";

/// The service of every span.
const SERVICE: &str = "otlp-traces-telemetry";

/// The seeds of the traces of each body: trace `n`, counted from 1, has the seed of its body plus `n`.
const GO_SEED: u32 = 0x1400;
const PYTHON_SEED: u32 = 0x1410;
const NOSDK_SEED: u32 = 0x1420;

/// A resource of `SERVICE` from the SDK `language` and `version`.
fn client(language: &str, version: &str) -> ProbeResource {
    ProbeResource::new(SERVICE)
        .with_attribute("telemetry.sdk.language", string(language))
        .with_attribute("telemetry.sdk.version", string(version))
}

/// A `SERVER` span named `root`, with one `INTERNAL` child for each name in `children`.
fn trace(root: &'static str, children: &[&'static str]) -> Vec<ProbeSpan> {
    let mut spans = vec![ProbeSpan::new(SERVICE, root, SpanKind::Server)];
    spans.extend(
        children
            .iter()
            .map(|name| ProbeSpan::new(SERVICE, name, SpanKind::Internal).child_of(1)),
    );
    spans
}

fn go_fixture() -> Vec<u8> {
    let traces = [trace(
        "otlpprobe.ttele.go.root",
        &["otlpprobe.ttele.go.child_1", "otlpprobe.ttele.go.child_2"],
    )];
    probe_request(&[client("go", "1.30.0")], GO_SEED, &traces)
}

fn python_fixture() -> Vec<u8> {
    let traces = [
        trace(
            "otlpprobe.ttele.python.root_1",
            &["otlpprobe.ttele.python.child_1a", "otlpprobe.ttele.python.child_1b"],
        ),
        trace("otlpprobe.ttele.python.root_2", &["otlpprobe.ttele.python.child_2a"]),
    ];
    probe_request(&[client("python", "1.2.3")], PYTHON_SEED, &traces)
}

fn nosdk_fixture() -> Vec<u8> {
    let traces = [trace("otlpprobe.ttele.nosdk.root", &[])];
    probe_request(&[ProbeResource::new(SERVICE)], NOSDK_SEED, &traces)
}

/// The name and the bytes of each body, by the name of its file.
pub fn bodies() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("go.pb", go_fixture()),
        ("python.pb", python_fixture()),
        ("nosdk.pb", nosdk_fixture()),
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use otlp_protos::opentelemetry::proto::{
        collector::trace::v1::ExportTraceServiceRequest, common::v1::any_value::Value,
    };
    use prost::Message as _;

    use super::*;

    /// The number of spans and of traces of a body, and the value of its SDK attribute `key`, if it has one.
    fn summary(body: Vec<u8>, key: &str) -> (usize, usize, Option<String>) {
        let request = ExportTraceServiceRequest::decode(body.as_slice()).unwrap();
        assert_eq!(request.resource_spans.len(), 1);
        let resource_spans = &request.resource_spans[0];
        let spans = &resource_spans.scope_spans[0].spans;
        let traces: HashSet<&[u8]> = spans.iter().map(|span| span.trace_id.as_slice()).collect();
        let attribute = resource_spans
            .resource
            .as_ref()
            .unwrap()
            .attributes
            .iter()
            .find(|attribute| attribute.key == key)
            .and_then(|attribute| match attribute.value.as_ref()?.value.as_ref()? {
                Value::StringValue(value) => Some(value.clone()),
                _ => None,
            });
        (spans.len(), traces.len(), attribute)
    }

    #[test]
    fn each_body_holds_its_spans_and_traces_from_its_client() {
        let language = "telemetry.sdk.language";
        let version = "telemetry.sdk.version";
        assert_eq!(summary(go_fixture(), language), (3, 1, Some("go".to_string())));
        assert_eq!(summary(go_fixture(), version), (3, 1, Some("1.30.0".to_string())));
        assert_eq!(summary(python_fixture(), language), (5, 2, Some("python".to_string())));
        assert_eq!(summary(python_fixture(), version), (5, 2, Some("1.2.3".to_string())));
        assert_eq!(summary(nosdk_fixture(), language), (1, 1, None));
        assert_eq!(summary(nosdk_fixture(), version), (1, 1, None));
    }

    #[test]
    fn the_bodies_share_no_trace_or_span_id() {
        let mut trace_ids = HashSet::new();
        let mut span_ids = HashSet::new();
        for (_, body) in bodies() {
            let request = ExportTraceServiceRequest::decode(body.as_slice()).unwrap();
            for span in &request.resource_spans[0].scope_spans[0].spans {
                assert!(span_ids.insert(span.span_id.clone()), "a span ID repeats");
                trace_ids.insert(span.trace_id.clone());
            }
        }
        assert_eq!(span_ids.len(), 9);
        assert_eq!(trace_ids.len(), 4);
    }
}
