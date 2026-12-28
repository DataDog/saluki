//! The fixtures of the `otlp-metrics-edge-cases` case: OTLP metric edge cases that ADP must translate correctly, then
//! go on to deliver healthy metrics.
//!
//! The edge cases are a sum whose name collides with a series derived from a histogram, malformed histograms, and a
//! sum in the raw value mode. The case checks only ADP, against exact expected values. It does not compare ADP with the
//! Agent, because the Agent does not handle these inputs: it rejects the raw value mode, and it stops at a histogram
//! whose bucket counts and bounds do not match.
//!
//! - The collision request holds a cumulative histogram and a cumulative monotonic sum whose name is the name of a
//!   derived series of the histogram, `.min`. ADP keeps the previous numbers of sums apart from the previous extrema of
//!   histograms, so each series holds its own differences.
//! - The malformed request holds a histogram whose bucket counts and bounds do not match, a histogram whose bounds are
//!   not sorted, and a gauge that shows that the translation goes on after the bad histogram.
//! - The raw request holds a cumulative monotonic sum that a translator reports as the raw values of a gauge.
//! - The control follows the other requests on the same sender, so a receiver that is dead or stuck cannot deliver it.
//!
//! A probe name starts with `otlpprobe.medge.`. No probe name is a prefix of another, except that the sum `collide.min`
//! has the name of a derived series of the histogram `collide`.

use otlp_protos::opentelemetry::proto::metrics::v1::{AggregationTemporality, HistogramDataPoint, Metric};

use super::{
    control_request, cumulative_sum, gauge, histogram, point, point_time, request, resource_metrics, NOV_2023_NANOS,
};

/// The name of the gauge that `control_fixture` holds.
const CONTROL: &str = "otlpprobe.medge.control";

fn name(probe: &str) -> String {
    format!("otlpprobe.medge.{}", probe)
}

/// A delta histogram of three observations in `bucket_counts`, with the given explicit bounds, a sum of 4, and no
/// minimum or maximum.
fn delta_histogram(probe: &str, bucket_counts: Vec<u64>, explicit_bounds: Vec<f64>) -> Metric {
    histogram(
        &name(probe),
        AggregationTemporality::Delta,
        vec![HistogramDataPoint {
            start_time_unix_nano: NOV_2023_NANOS,
            time_unix_nano: point_time(1),
            count: 3,
            sum: Some(4.0),
            bucket_counts,
            explicit_bounds,
            ..Default::default()
        }],
    )
}

/// The request with the histogram `collide` and the sum `collide.min`, in one resource.
///
/// `collide` is a cumulative histogram with the minimum and the maximum, in one bucket below the bound 10. Its points
/// have the counts 1, 2 and 3, and the sums 1, 3 and 6. The first point reports nothing, so the series have these totals:
///
/// - `collide.count`: 2, from the differences 1 and 1.
/// - `collide.sum`: 5, from the differences 2 and 3.
///
/// `collide.min` is a cumulative monotonic sum of 10, 20 and 35, so its total is 25, from the differences 10 and 15.
pub fn collision_fixture() -> Vec<u8> {
    let points = [(1, 1.0, 1.0, 1.0), (2, 3.0, 1.0, 2.0), (3, 6.0, 1.0, 3.0)]
        .into_iter()
        .zip(1..)
        .map(|((count, sum, min, max), number)| HistogramDataPoint {
            start_time_unix_nano: NOV_2023_NANOS,
            time_unix_nano: point_time(number),
            count,
            sum: Some(sum),
            bucket_counts: vec![count, 0],
            explicit_bounds: vec![10.0],
            min: Some(min),
            max: Some(max),
            ..Default::default()
        })
        .collect();
    request(vec![resource_metrics(
        None,
        None,
        vec![
            histogram(&name("collide"), AggregationTemporality::Cumulative, points),
            cumulative_sum(&name("collide.min"), &[10.0, 20.0, 35.0]),
        ],
    )])
}

/// The request with the histograms `bad_lengths` and `unsorted`, and the gauge `malformed_sibling`, in one resource.
///
/// - `bad_lengths` has three bucket counts and one bound, so ADP drops its sketch. It reports `.count` 3 and `.sum` 4.
/// - `unsorted` has the bounds 2 and 1 in this order, with three bucket counts. ADP reports `.count` 3, `.sum` 4 and one
///   sketch.
/// - `malformed_sibling` is a gauge with the value 1.
pub fn malformed_fixture() -> Vec<u8> {
    request(vec![resource_metrics(
        None,
        None,
        vec![
            delta_histogram("bad_lengths", vec![1, 1, 1], vec![1.0]),
            delta_histogram("unsorted", vec![1, 1, 1], vec![2.0, 1.0]),
            gauge(&name("malformed_sibling"), vec![point(point_time(1), 1.0, vec![])]),
        ],
    )])
}

/// The request with the cumulative monotonic sum `raw` of 1, 3 and 6. A translator that reports raw values reports one
/// gauge point for each value.
pub fn raw_fixture() -> Vec<u8> {
    request(vec![resource_metrics(
        None,
        None,
        vec![cumulative_sum(&name("raw"), &[1.0, 3.0, 6.0])],
    )])
}

/// A request with one gauge, `otlpprobe.medge.control`, with the value 1.
pub fn control_fixture() -> Vec<u8> {
    control_request(CONTROL)
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::{
        collector::metrics::v1::ExportMetricsServiceRequest, metrics::v1::metric::Data,
    };
    use prost::Message as _;

    use super::*;

    fn metrics(request: Vec<u8>) -> Vec<Metric> {
        let request = ExportMetricsServiceRequest::decode(request.as_slice()).unwrap();
        assert_eq!(request.resource_metrics.len(), 1);
        assert_eq!(request.resource_metrics[0].scope_metrics.len(), 1);
        request.resource_metrics[0].scope_metrics[0].metrics.clone()
    }

    fn names(request: Vec<u8>) -> Vec<String> {
        metrics(request).into_iter().map(|metric| metric.name).collect()
    }

    #[test]
    fn each_request_holds_its_probes_under_the_prefix() {
        assert_eq!(names(collision_fixture()), [name("collide"), name("collide.min")]);
        assert_eq!(
            names(malformed_fixture()),
            [name("bad_lengths"), name("unsorted"), name("malformed_sibling")]
        );
        assert_eq!(names(raw_fixture()), [name("raw")]);
        assert_eq!(names(control_fixture()), [CONTROL.to_string()]);
    }

    #[test]
    fn the_only_probe_name_that_is_a_prefix_of_another_is_the_collision() {
        let all: Vec<String> = [
            collision_fixture(),
            malformed_fixture(),
            raw_fixture(),
            control_fixture(),
        ]
        .into_iter()
        .flat_map(names)
        .collect();
        let mut prefixes: Vec<(&str, &str)> = Vec::new();
        for one in &all {
            for other in &all {
                if one != other && other.starts_with(one.as_str()) {
                    prefixes.push((one.as_str(), other.as_str()));
                }
            }
        }
        // `collide` is a prefix of `collide.min`, and nothing else is a prefix of another name.
        assert_eq!(prefixes, [("otlpprobe.medge.collide", "otlpprobe.medge.collide.min")]);
    }

    #[test]
    fn the_malformed_histograms_differ_from_a_valid_one_in_their_bounds() {
        let metrics = metrics(malformed_fixture());
        let bounds = |index: usize| {
            let Some(Data::Histogram(histogram)) = &metrics[index].data else {
                panic!("{} is not a histogram", metrics[index].name);
            };
            let point = &histogram.data_points[0];
            (point.bucket_counts.len(), point.explicit_bounds.clone())
        };

        // A valid histogram has one more bucket count than it has bounds.
        let (counts, bounds_of_bad_lengths) = bounds(0);
        assert_ne!(counts, bounds_of_bad_lengths.len() + 1);
        let (counts, bounds_of_unsorted) = bounds(1);
        assert_eq!(counts, bounds_of_unsorted.len() + 1);
        assert!(bounds_of_unsorted[0] > bounds_of_unsorted[1]);
    }
}
