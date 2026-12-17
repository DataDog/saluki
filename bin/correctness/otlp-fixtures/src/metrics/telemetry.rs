//! The bodies of the `otlp-metrics-telemetry` integration case: OTLP metrics requests whose effect on the telemetry of a
//! receiver is known.
//!
//! The case sends each body to the OTLP/HTTP receiver of ADP, and some to the receiver of the Agent. It then reads the
//! usage beacons that each side sends to its intake, and the counters that ADP serves for itself. A body holds only
//! what the checks of the case need, so the number of requests, data points and drops that a body causes is exact.
//!
//! - `data` and `second` hold two gauges each. One is a probe. The other is a runtime metric of a language, so a
//!   receiver that detects languages reports a runtime beacon for the request. The resource of both names a host that
//!   is not the host of the receiver, so the case can tell the host of a beacon from the host of a metric.
//! - `empty` is a request with no resources, which encodes as zero bytes.
//! - `drops` holds one metric of each kind that ADP counts as dropped, and a healthy sibling. The case sends it to ADP
//!   only, because it checks the drop counters of ADP.
//! - `control` follows the other requests on the same sender, so a receiver that is dead or stuck cannot deliver it.
//!
//! A probe name starts with `otlpprobe.mtele.`, and no probe name is a prefix of another.

use otlp_protos::opentelemetry::proto::metrics::v1::{AggregationTemporality, HistogramDataPoint, Metric};

use super::{
    control_request, gauge, histogram, monotonic_sum, point, point_time, request, resource, resource_metrics,
    stats_payload_envelope, NOV_2023_NANOS,
};
use crate::common::{kv, string};

/// The directory of the body files, relative to the root of the repository.
pub const BODIES_DIR: &str = "test/integration/cases/otlp-metrics-telemetry/bodies";

/// The `service.name` of the resource of `data` and `second`.
const SERVICE: &str = "otlp-metrics-telemetry";

/// The `host.name` of the resource of `data` and `second`. The case gives its receivers other hostnames.
pub const RESOURCE_HOST: &str = "otlpprobe-mtele-resource-host";

/// The name of the gauge that `control` holds.
const CONTROL: &str = "otlpprobe.mtele.control";

/// The number of data points that `drops` holds in its sum of an unspecified temporality.
const UNSPECIFIED_POINTS: u64 = 5;

fn name(probe: &str) -> String {
    format!("otlpprobe.mtele.{}", probe)
}

/// A gauge with one point of `value`.
fn unit_gauge(name: &str, value: f64) -> Metric {
    gauge(name, vec![point(point_time(1), value, vec![])])
}

/// A request with one resource on `RESOURCE_HOST`, and these gauges, each of one point.
fn host_request(gauges: &[(String, f64)]) -> Vec<u8> {
    request(vec![resource_metrics(
        resource(vec![
            kv("service.name", string(SERVICE)),
            kv("host.name", string(RESOURCE_HOST)),
        ]),
        None,
        gauges.iter().map(|(name, value)| unit_gauge(name, *value)).collect(),
    )])
}

/// The first request: the gauge `data`, and the Go runtime metric `process.runtime.go.goroutines`.
fn data_fixture() -> Vec<u8> {
    host_request(&[(name("data"), 1.0), ("process.runtime.go.goroutines".to_string(), 7.0)])
}

/// The second request: the gauge `second`, and the JVM runtime metric `jvm.thread.count`. Its language is not the one of
/// the first request.
fn second_fixture() -> Vec<u8> {
    host_request(&[(name("second"), 2.0), ("jvm.thread.count".to_string(), 3.0)])
}

/// The request that ADP counts drops for, with the drops that it holds:
///
/// - `drops.nonfinite` is a gauge of two points, a NaN and an infinity. ADP drops both, and counts `invalid_value` 2.
/// - `drops.temporality` is a monotonic sum of `UNSPECIFIED_POINTS` points with an unspecified temporality. ADP drops
///   every point, and counts `unsupported_temporality` 5.
/// - `drops.bad_lengths` is a delta histogram of three bucket counts and one bound. ADP drops its sketch, and counts
///   `histogram_conversion` 1. ADP sends no aggregation metrics by default, so nothing of it reaches the intake.
/// - `dd.internal.stats.payload` is the APM stats payload as a Collector sends it, a sum of one point with no
///   temporality. ADP drops its point, and counts `apm_stats_payload` 1, not `unsupported_temporality`.
/// - `drops.sibling` is a gauge of the value 1. ADP translates it, so the intake shows that the request got through the
///   translator.
fn drops_fixture() -> Vec<u8> {
    let nonfinite = gauge(
        &name("drops.nonfinite"),
        vec![
            point(point_time(1), f64::NAN, vec![]),
            point(point_time(2), f64::INFINITY, vec![]),
        ],
    );
    let temporality = monotonic_sum(
        &name("drops.temporality"),
        AggregationTemporality::Unspecified,
        (1..=UNSPECIFIED_POINTS)
            .map(|number| point(point_time(number), number as f64, vec![]))
            .collect(),
    );
    let bad_lengths = histogram(
        &name("drops.bad_lengths"),
        AggregationTemporality::Delta,
        vec![HistogramDataPoint {
            start_time_unix_nano: NOV_2023_NANOS,
            time_unix_nano: point_time(1),
            count: 3,
            sum: Some(4.0),
            bucket_counts: vec![1, 1, 1],
            explicit_bounds: vec![1.0],
            ..Default::default()
        }],
    );
    request(vec![resource_metrics(
        None,
        None,
        vec![
            nonfinite,
            temporality,
            bad_lengths,
            stats_payload_envelope(),
            unit_gauge(&name("drops.sibling"), 1.0),
        ],
    )])
}

/// The name and the bytes of each body, by the name of its file.
pub fn bodies() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("data.pb", data_fixture()),
        ("second.pb", second_fixture()),
        ("empty.pb", Vec::new()),
        ("drops.pb", drops_fixture()),
        ("control.pb", control_request(CONTROL)),
    ]
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::{
        collector::metrics::v1::ExportMetricsServiceRequest, metrics::v1::metric::Data,
    };
    use prost::Message as _;

    use super::*;

    fn decode(body: Vec<u8>) -> ExportMetricsServiceRequest {
        ExportMetricsServiceRequest::decode(body.as_slice()).unwrap()
    }

    fn names(body: Vec<u8>) -> Vec<String> {
        decode(body)
            .resource_metrics
            .iter()
            .flat_map(|resource| &resource.scope_metrics)
            .flat_map(|scope| &scope.metrics)
            .map(|metric| metric.name.clone())
            .collect()
    }

    #[test]
    fn the_empty_request_has_no_resource_and_no_byte() {
        let body = bodies().into_iter().find(|(file, _)| *file == "empty.pb").unwrap().1;

        assert!(body.is_empty());
        assert!(decode(body).resource_metrics.is_empty());
    }

    #[test]
    fn each_data_request_holds_a_probe_and_a_runtime_metric_of_its_own_language() {
        assert_eq!(
            names(data_fixture()),
            [name("data"), "process.runtime.go.goroutines".to_string()]
        );
        assert_eq!(
            names(second_fixture()),
            [name("second"), "jvm.thread.count".to_string()]
        );
    }

    #[test]
    fn the_resource_of_a_data_request_names_a_host_that_no_receiver_has() {
        for body in [data_fixture(), second_fixture()] {
            let request = decode(body);
            let attributes = &request.resource_metrics[0].resource.as_ref().unwrap().attributes;
            assert!(attributes
                .iter()
                .any(|attribute| attribute.key == "host.name"
                    && format!("{:?}", attribute.value).contains(RESOURCE_HOST)));
        }
    }

    #[test]
    fn the_drops_request_holds_the_inputs_that_each_counter_counts() {
        let request = decode(drops_fixture());
        let metrics = &request.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), 5);

        let points = |metric: &Metric| match metric.data.as_ref().unwrap() {
            Data::Gauge(gauge) => gauge.data_points.len(),
            Data::Sum(sum) => sum.data_points.len(),
            other => panic!("unexpected data {other:?}"),
        };
        // Two points that ADP drops as invalid, and five that it drops for their temporality.
        assert_eq!(points(&metrics[0]), 2);
        assert_eq!(points(&metrics[1]) as u64, UNSPECIFIED_POINTS);

        let Some(Data::Gauge(gauge)) = &metrics[0].data else {
            panic!("not a gauge")
        };
        assert!(gauge.data_points.iter().all(|point| {
            use otlp_protos::opentelemetry::proto::metrics::v1::number_data_point::Value;
            matches!(point.value, Some(Value::AsDouble(value)) if !value.is_finite())
        }));

        let Some(Data::Sum(sum)) = &metrics[1].data else {
            panic!("not a sum")
        };
        assert_eq!(sum.aggregation_temporality, AggregationTemporality::Unspecified as i32);

        // The histogram has one bound, so it needs two bucket counts, and it has three.
        let Some(Data::Histogram(histogram)) = &metrics[2].data else {
            panic!("not a histogram")
        };
        let histogram_point = &histogram.data_points[0];
        assert_ne!(
            histogram_point.bucket_counts.len(),
            histogram_point.explicit_bounds.len() + 1
        );

        // The envelope has no temporality, so ADP would count it as `unsupported_temporality` if it did not skip it.
        assert_eq!(metrics[3].name, crate::metrics::STATS_PAYLOAD_NAME);
        let Some(Data::Sum(envelope)) = &metrics[3].data else {
            panic!("not a sum")
        };
        assert_eq!(
            envelope.aggregation_temporality,
            AggregationTemporality::Unspecified as i32
        );
        assert_eq!(envelope.data_points.len(), 1);
    }

    #[test]
    fn no_probe_name_is_a_prefix_of_another() {
        let all: Vec<String> = [
            data_fixture(),
            second_fixture(),
            drops_fixture(),
            control_request(CONTROL),
        ]
        .into_iter()
        .flat_map(names)
        .filter(|name| name.starts_with("otlpprobe.mtele."))
        .collect();
        for one in &all {
            for other in &all {
                assert!(
                    one == other || !other.starts_with(one.as_str()),
                    "{one} is a prefix of {other}"
                );
            }
        }
    }
}
