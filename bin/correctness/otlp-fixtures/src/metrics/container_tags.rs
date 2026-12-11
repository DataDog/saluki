//! The body of the `otlp-metrics-container-tags` integration case: an OTLP metrics request with two resources, which
//! each receiver enriches with the tags of a container that its tagger knows.
//!
//! - `container` is a gauge whose resource names a container with `container.id`. The case sends the request from
//!   inside the container that its fake Docker API describes, so the real ID exists only when the case runs. The body
//!   holds `CONTAINER_ID_PLACEHOLDER`, which has the length of a container ID, and the sender writes the ID over it. The
//!   length prefixes stay valid, so the body needs no new encoding.
//! - `control` is a gauge whose resource names nothing. Its tags show that the container tags don't leak to a sibling
//!   resource of the same request.
//!
//! Neither resource holds a tag that the case expects at the intake. The tagger supplies them.
//!
//! A probe name starts with `otlpprobe.ctrtags.`, and no probe name is a prefix of another.

use super::{gauge, point, point_time, request, resource, resource_metrics};
use crate::common::{kv, string};

/// The directory of the body file, relative to the root of the repository.
pub const BODIES_DIR: &str = "test/integration/cases/otlp-metrics-container-tags/bodies";

/// The length of a container ID: 64 hexadecimal characters.
const CONTAINER_ID_LENGTH: usize = 64;

/// The text that the sender replaces with the container ID. It has the length of the ID.
pub const CONTAINER_ID_PLACEHOLDER: &str = "container-id-placeholder-the-sender-replaces-it-with-the-real-id";
const _: () = assert!(CONTAINER_ID_PLACEHOLDER.len() == CONTAINER_ID_LENGTH);

const CONTAINER: &str = "otlpprobe.ctrtags.container";
const CONTROL: &str = "otlpprobe.ctrtags.control";

/// A gauge named `name` with one point of the value 1.
fn unit_gauge(name: &str) -> otlp_protos::opentelemetry::proto::metrics::v1::Metric {
    gauge(name, vec![point(point_time(1), 1.0, vec![])])
}

/// The request with the `container` resource first, and the `control` resource after it.
fn container_tags_fixture() -> Vec<u8> {
    request(vec![
        resource_metrics(
            resource(vec![kv("container.id", string(CONTAINER_ID_PLACEHOLDER))]),
            None,
            vec![unit_gauge(CONTAINER)],
        ),
        resource_metrics(None, None, vec![unit_gauge(CONTROL)]),
    ])
}

/// The name and the bytes of each body, by the name of its file.
pub fn bodies() -> Vec<(&'static str, Vec<u8>)> {
    vec![("container_tags.pb", container_tags_fixture())]
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceRequest;
    use prost::Message as _;

    use super::*;

    #[test]
    fn the_body_holds_the_placeholder_once_in_the_container_resource_only() {
        let body = container_tags_fixture();
        let occurrences = body
            .windows(CONTAINER_ID_LENGTH)
            .filter(|window| *window == CONTAINER_ID_PLACEHOLDER.as_bytes())
            .count();
        assert_eq!(occurrences, 1);

        let request = ExportMetricsServiceRequest::decode(body.as_slice()).unwrap();
        let attributes = |index: usize| {
            request.resource_metrics[index]
                .resource
                .as_ref()
                .map(|resource| resource.attributes.len())
        };
        assert_eq!(request.resource_metrics.len(), 2);
        assert_eq!(attributes(0), Some(1));
        assert_eq!(attributes(1), None);
    }

    #[test]
    fn a_container_id_written_over_the_placeholder_still_decodes_to_that_id() {
        let id = "0123456789abcdef".repeat(4);
        let mut body = container_tags_fixture();
        let start = body
            .windows(CONTAINER_ID_LENGTH)
            .position(|window| window == CONTAINER_ID_PLACEHOLDER.as_bytes())
            .unwrap();
        body[start..start + CONTAINER_ID_LENGTH].copy_from_slice(id.as_bytes());

        let request = ExportMetricsServiceRequest::decode(body.as_slice()).unwrap();
        let attribute = &request.resource_metrics[0].resource.as_ref().unwrap().attributes[0];
        assert_eq!(attribute.key, "container.id");
        assert_eq!(format!("{:?}", attribute.value), format!("{:?}", Some(string(&id))));
    }

    #[test]
    fn no_probe_name_is_a_prefix_of_another() {
        assert!(!CONTROL.starts_with(CONTAINER) && !CONTAINER.starts_with(CONTROL));
    }
}
