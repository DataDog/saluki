//! OTLP fixtures for the `otlp-rcv-gates` integration case.
//!
//! The case sends one trace over each protocol to each arm that serves traces, and checks that both reach the intake.
//! The OTLP/HTTP request is the `traces.pb` body of `otlp-rcv-http`, whose spans are from the service `otlp-rcv-http`.
//! The gRPC request is the body in this file, whose spans are from a service of its own, so the intake shows what each
//! protocol delivered.

use otlp_protos::opentelemetry::proto::collector::trace::v1::ExportTraceServiceRequest;
use prost::Message as _;

use crate::traces;

/// The directory of the body files, relative to the root of the repository.
pub const BODIES_DIR: &str = "test/integration/cases/otlp-rcv-gates/bodies";

/// The `service.name` of the spans of the gRPC body.
const GRPC_SERVICE: &str = "otlp-rcv-gates-grpc";

/// The seed of the trace of the gRPC body. The traces of `otlp-rcv-http` use the seeds 1 to 6.
const GRPC_TRACE_SEED: u32 = 7;

fn grpc_traces_request() -> ExportTraceServiceRequest {
    traces::trace_request(GRPC_TRACE_SEED, GRPC_SERVICE, 1)
}

/// Every body file of the case: its name, relative to [`BODIES_DIR`], and its bytes.
pub fn bodies() -> Vec<(String, Vec<u8>)> {
    vec![("traces_grpc.pb".to_string(), grpc_traces_request().encode_to_vec())]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rcv_http;

    #[test]
    fn the_grpc_trace_has_a_service_and_a_trace_of_its_own() {
        let request = grpc_traces_request();
        let resource = request.resource_spans[0].resource.as_ref().unwrap();
        let service = resource
            .attributes
            .iter()
            .find(|attribute| attribute.key == "service.name")
            .unwrap();
        assert_eq!(service.value, Some(crate::common::string(GRPC_SERVICE)));
        assert_eq!(request.resource_spans[0].scope_spans[0].spans.len(), 1);

        let http_body = rcv_http::bodies()
            .into_iter()
            .find(|(name, _)| name == "traces.pb")
            .expect("the HTTP body")
            .1;
        let http = ExportTraceServiceRequest::decode(http_body.as_slice()).unwrap();
        let ids =
            |request: &ExportTraceServiceRequest| request.resource_spans[0].scope_spans[0].spans[0].trace_id.clone();
        assert_ne!(ids(&request), ids(&http));
    }
}
