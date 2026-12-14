//! The fixtures of the `otlp-metrics-nonfinite*` cases: OTLP data whose translation produces a non-finite value, next to
//! data whose translation does not, and a control.
//!
//! The translators of ADP and the Agent drop a non-finite input value. They do not check three outputs:
//!
//! - the `min` or `max` of a delta histogram or delta exponential histogram, which becomes a `.min` or `.max` gauge;
//! - the difference of two finite cumulative monotonic sum values, which overflows to infinity;
//! - the difference of two finite cumulative histogram sums, which overflows in the same way.
//!
//! In the distributions mode of histograms, the same outputs reach the summary of a sketch. The paired request holds a
//! probe for each of them, and probes whose outputs are all finite. A case sends it to ADP and to the Agent. The
//! control follows it on the same sender, so a receiver that is dead or stuck cannot deliver it.
//!
//! A probe name starts with `otlpprobe.mnf.`, and no probe name is a prefix of another.

use otlp_protos::opentelemetry::proto::metrics::v1::{
    exponential_histogram_data_point::Buckets, metric::Data, AggregationTemporality, ExponentialHistogram,
    ExponentialHistogramDataPoint, HistogramDataPoint, Metric,
};

use super::{cumulative_sum, histogram, metric, point_time, request, resource_metrics, NOV_2023_NANOS};

/// The name of the gauge that `control_fixture` holds.
const CONTROL: &str = "otlpprobe.mnf.control";

fn name(probe: &str) -> String {
    format!("otlpprobe.mnf.{}", probe)
}

/// A delta histogram of two observations, one in each of two buckets, with the given sum, minimum and maximum.
///
/// The outputs are `.count` 2, `.sum`, and the gauges `.min` and `.max`.
fn delta_histogram(probe: &str, sum: f64, min: f64, max: f64) -> Metric {
    histogram(
        &name(probe),
        AggregationTemporality::Delta,
        vec![HistogramDataPoint {
            start_time_unix_nano: NOV_2023_NANOS,
            time_unix_nano: point_time(1),
            count: 2,
            sum: Some(sum),
            bucket_counts: vec![1, 1],
            explicit_bounds: vec![1.5],
            min: Some(min),
            max: Some(max),
            ..Default::default()
        }],
    )
}

/// A delta exponential histogram of two observations in two buckets at scale 0. Its sum is 4, its minimum is `min`, and
/// its maximum is 3.
fn exponential_histogram(probe: &str, min: f64) -> Metric {
    let point = ExponentialHistogramDataPoint {
        start_time_unix_nano: NOV_2023_NANOS,
        time_unix_nano: point_time(1),
        count: 2,
        sum: Some(4.0),
        scale: 0,
        positive: Some(Buckets {
            offset: 0,
            bucket_counts: vec![1, 1],
        }),
        min: Some(min),
        max: Some(3.0),
        ..Default::default()
    };
    metric(
        &name(probe),
        Data::ExponentialHistogram(ExponentialHistogram {
            data_points: vec![point],
            aggregation_temporality: AggregationTemporality::Delta as i32,
        }),
    )
}

/// A cumulative histogram with three points, in one bucket. Point `n` counts `n`, and its sum is `sums[n - 1]`.
fn cumulative_histogram(probe: &str, sums: [f64; 3]) -> Metric {
    let data_points = sums
        .iter()
        .zip(1..)
        .map(|(sum, number)| HistogramDataPoint {
            start_time_unix_nano: NOV_2023_NANOS,
            time_unix_nano: point_time(number),
            count: number,
            sum: Some(*sum),
            bucket_counts: vec![number],
            ..Default::default()
        })
        .collect();
    histogram(&name(probe), AggregationTemporality::Cumulative, data_points)
}

/// One request that holds every probe. Its outputs, for a translator that reports the aggregations of histograms and no
/// buckets, are:
///
/// - `inf_extrema`, a delta histogram with the minimum +Inf and the maximum -Inf, as some producers write an empty one:
///   `.count` 2 and `.sum` 3, and the non-finite gauges `.min` and `.max`.
/// - `nan_min`, a delta histogram with the minimum NaN and the maximum 2: `.count` 2, `.sum` 3 and `.max` 2, and the
///   non-finite gauge `.min`.
/// - `exp_nan_min`, a delta exponential histogram with the minimum NaN and the maximum 3: `.count` 2, `.sum` 4 and
///   `.max` 3, and the non-finite gauge `.min`.
/// - `sum_overflow`, a cumulative monotonic sum of -1e308, 1e308 and 1.5e308. The first point reports nothing. The
///   difference of the second point overflows to +Inf, and the third point reports the finite difference 5e307.
/// - `hist_sum_overflow`, a cumulative histogram with the counts 1, 2 and 3 and the sums of `sum_overflow`. The first
///   point reports nothing. The other two report `.count` 1 and 1, and the `.sum` differences of `sum_overflow`.
/// - `finite_extrema`, a delta histogram with the minimum 1 and the maximum 2, so all its outputs are finite: `.count` 2,
///   `.sum` 3, `.min` 1 and `.max` 2.
/// - `sum_healthy`, a cumulative monotonic sum of 1, 3 and 6, which reports the differences 2 and 3.
///
/// In the distributions mode of histograms, each histogram point that reports a `.count` above reports a sketch
/// instead. The sketch of `inf_extrema`, `nan_min` and `exp_nan_min` has a non-finite minimum or maximum. The first
/// sketch of `hist_sum_overflow` has the sum and the average +Inf, and its second sketch is finite.
pub fn paired_fixture() -> Vec<u8> {
    let overflowing_sums = [-1e308, 1e308, 1.5e308];
    request(vec![resource_metrics(
        None,
        None,
        vec![
            delta_histogram("inf_extrema", 3.0, f64::INFINITY, f64::NEG_INFINITY),
            delta_histogram("nan_min", 3.0, f64::NAN, 2.0),
            exponential_histogram("exp_nan_min", f64::NAN),
            cumulative_sum(&name("sum_overflow"), &overflowing_sums),
            cumulative_histogram("hist_sum_overflow", overflowing_sums),
            delta_histogram("finite_extrema", 3.0, 1.0, 2.0),
            cumulative_sum(&name("sum_healthy"), &[1.0, 3.0, 6.0]),
        ],
    )])
}

/// A request with one gauge, `otlpprobe.mnf.control`, with the value 1.
pub fn control_fixture() -> Vec<u8> {
    super::control_request(CONTROL)
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::{
        collector::metrics::v1::ExportMetricsServiceRequest,
        metrics::v1::{number_data_point::Value, Sum},
    };
    use prost::Message as _;

    use super::*;

    /// The metrics of the only resource and scope of the request.
    fn metrics(request: Vec<u8>) -> Vec<Metric> {
        let request = ExportMetricsServiceRequest::decode(request.as_slice()).unwrap();
        assert_eq!(request.resource_metrics.len(), 1);
        assert_eq!(request.resource_metrics[0].scope_metrics.len(), 1);
        request.resource_metrics[0].scope_metrics[0].metrics.clone()
    }

    fn probe(probe: &str) -> Metric {
        metrics(paired_fixture())
            .into_iter()
            .find(|metric| metric.name == name(probe))
            .unwrap_or_else(|| panic!("the paired request has no probe {probe}"))
    }

    fn histogram_points(probe: &str) -> Vec<HistogramDataPoint> {
        match probe_data(probe) {
            Data::Histogram(histogram) => histogram.data_points,
            other => panic!("{probe} is not a histogram: {other:?}"),
        }
    }

    fn probe_data(probe_name: &str) -> Data {
        probe(probe_name).data.expect("a probe has data")
    }

    fn sum_values(probe_name: &str) -> Vec<f64> {
        let Data::Sum(Sum { data_points, .. }) = probe_data(probe_name) else {
            panic!("{probe_name} is not a sum");
        };
        data_points
            .iter()
            .map(|point| match point.value {
                Some(Value::AsDouble(value)) => value,
                other => panic!("{probe_name} has the point value {other:?}"),
            })
            .collect()
    }

    #[test]
    fn the_paired_request_holds_each_probe_once_and_no_name_is_a_prefix_of_another() {
        let mut names: Vec<String> = metrics(paired_fixture())
            .into_iter()
            .map(|metric| metric.name)
            .collect();
        names.sort();
        let mut expected: Vec<String> = [
            "exp_nan_min",
            "finite_extrema",
            "hist_sum_overflow",
            "inf_extrema",
            "nan_min",
            "sum_healthy",
            "sum_overflow",
        ]
        .map(name)
        .into();
        expected.sort();
        assert_eq!(names, expected);

        let control = metrics(control_fixture());
        assert_eq!(control.len(), 1);
        names.push(control[0].name.clone());
        for (index, one) in names.iter().enumerate() {
            for other in &names[index + 1..] {
                assert!(
                    !one.starts_with(other.as_str()) && !other.starts_with(one.as_str()),
                    "{one} and {other}"
                );
            }
        }
    }

    #[test]
    fn the_extrema_probes_hold_the_non_finite_extrema_that_their_outputs_name() {
        let extrema = |probe_name: &str| {
            let points = histogram_points(probe_name);
            assert_eq!(points.len(), 1);
            (points[0].min.unwrap(), points[0].max.unwrap())
        };

        assert_eq!(extrema("inf_extrema"), (f64::INFINITY, f64::NEG_INFINITY));
        let (min, max) = extrema("nan_min");
        assert!(min.is_nan());
        assert_eq!(max, 2.0);
        assert_eq!(extrema("finite_extrema"), (1.0, 2.0));

        let Data::ExponentialHistogram(exponential) = probe_data("exp_nan_min") else {
            panic!("exp_nan_min is not an exponential histogram");
        };
        let point = &exponential.data_points[0];
        assert!(point.min.unwrap().is_nan());
        assert_eq!(point.max, Some(3.0));
        assert_eq!(
            exponential.aggregation_temporality,
            AggregationTemporality::Delta as i32
        );
    }

    #[test]
    fn the_second_difference_of_an_overflow_probe_overflows_and_the_third_does_not() {
        let sums = sum_values("sum_overflow");
        let histogram_sums: Vec<f64> = histogram_points("hist_sum_overflow")
            .iter()
            .map(|point| point.sum.unwrap())
            .collect();
        assert_eq!(sums, histogram_sums);

        let differences: Vec<f64> = sums.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert_eq!(differences.len(), 2);
        assert!(sums.iter().all(|sum| sum.is_finite()));
        assert_eq!(differences[0], f64::INFINITY);
        assert!(differences[1].is_finite());
        assert!((differences[1] - 5e307).abs() < 1e293);

        let counts: Vec<u64> = histogram_points("hist_sum_overflow")
            .iter()
            .map(|point| point.count)
            .collect();
        assert_eq!(counts, [1, 2, 3]);
        assert_eq!(sum_values("sum_healthy"), [1.0, 3.0, 6.0]);
    }

    #[test]
    fn the_points_of_a_cumulative_probe_share_a_start_time_and_increase() {
        let Data::Sum(Sum { data_points, .. }) = probe_data("sum_overflow") else {
            panic!("sum_overflow is not a sum");
        };
        assert!(data_points
            .iter()
            .all(|point| point.start_time_unix_nano == NOV_2023_NANOS));
        let times: Vec<u64> = data_points.iter().map(|point| point.time_unix_nano).collect();
        assert!(times.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(times[0] > NOV_2023_NANOS);
    }
}
