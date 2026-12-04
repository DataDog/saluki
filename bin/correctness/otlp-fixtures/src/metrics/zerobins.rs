//! The fixtures of the `otlp-metrics-zerobins` case: OTLP histogram points that report no observations and have
//! observations in their buckets, next to valid points and a control.
//!
//! OTLP requires the count of a histogram point to equal the total of its buckets. A point that breaks the rule, with a
//! count of zero and populated buckets, translates to a sketch that says "no observations" in its count and "some
//! observations" in its bins. The Agent sends that sketch, and ADP drops it. The `.count` and `.sum` series of the point
//! do not change.
//!
//! The paired request holds a probe for each way to reach such a sketch, and probes that must keep their sketch. The
//! case sends it to both software under test. The control follows it on the same sender, so a receiver that is dead or
//! stuck cannot deliver it.
//!
//! A probe name starts with `otlpprobe.zerobins.`, and no probe name is a prefix of another.

use otlp_protos::opentelemetry::proto::metrics::v1::{
    exponential_histogram_data_point::Buckets, metric::Data, AggregationTemporality, ExponentialHistogram,
    ExponentialHistogramDataPoint, HistogramDataPoint, Metric,
};

use super::{histogram, metric, point_time, request, resource_metrics, NOV_2023_NANOS};

/// The explicit bounds of every explicit probe, which make the three buckets `(-inf, 10]`, `(10, 100]` and `(100, inf)`.
const BOUNDS: [f64; 2] = [10.0, 100.0];

fn name(probe: &str) -> String {
    format!("otlpprobe.zerobins.{}", probe)
}

/// A point of an explicit histogram that is reported at the time of point `number`. Every point of a probe has the same
/// start time.
fn explicit_point(number: u64, buckets: [u64; 3], count: u64, sum: f64) -> HistogramDataPoint {
    HistogramDataPoint {
        start_time_unix_nano: NOV_2023_NANOS,
        time_unix_nano: point_time(number),
        count,
        sum: Some(sum),
        bucket_counts: buckets.to_vec(),
        explicit_bounds: BOUNDS.to_vec(),
        ..Default::default()
    }
}

fn explicit_histogram(probe: &str, temporality: AggregationTemporality, points: Vec<HistogramDataPoint>) -> Metric {
    histogram(&name(probe), temporality, points)
}

/// A delta histogram of one point.
fn delta_explicit(probe: &str, buckets: [u64; 3], count: u64, sum: f64) -> Metric {
    explicit_histogram(
        probe,
        AggregationTemporality::Delta,
        vec![explicit_point(1, buckets, count, sum)],
    )
}

/// A delta exponential histogram of one point at scale 0, with the buckets `(1, 2]` and up from offset 0.
fn delta_exponential(probe: &str, buckets: Vec<u64>, count: u64, sum: f64) -> Metric {
    let point = ExponentialHistogramDataPoint {
        start_time_unix_nano: NOV_2023_NANOS,
        time_unix_nano: point_time(1),
        count,
        sum: Some(sum),
        scale: 0,
        positive: Some(Buckets {
            offset: 0,
            bucket_counts: buckets,
        }),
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

/// One request that holds every probe. Its outputs, for a translator that reports the aggregations of histograms and
/// distributions, are:
///
/// - `explicit.delta`, a delta histogram with count 0, sum 12.5 and 10 observations in the bucket `(10, 100]`: the
///   series `.count` 0 and `.sum` 12.5, and a sketch with a count of zero and a bin, for the Agent only.
/// - `exp.delta`, a delta exponential histogram with count 0, sum 3 and 2 observations in the bucket `(1, 2]`: the series
///   `.count` 0 and `.sum` 3, and a sketch with a count of zero and a bin, for the Agent only.
/// - `explicit.cumulative`, a cumulative histogram of two points with one start time. The seed has the buckets 5, 5 and
///   0, count 10 and sum 100. The second point has the buckets 4, 5 and 1, count 10 and sum 100. Each point obeys the
///   count rule, but a bucket goes down under one start time. The seed reports nothing. The second point has the
///   series `.count` 0 and `.sum` 0, and a sketch with a count of zero and a bin, for the Agent only.
/// - `valid.delta`, a delta histogram with the buckets 1, 2 and 3, count 6 and sum 300: the series `.count` 6 and `.sum`
///   300, and a sketch of 6 observations.
/// - `empty.delta`, a delta histogram of two points. The first has the buckets 0, 4 and 0, count 4 and sum 40. The
///   second, one step later, has no observations: its buckets, count and sum are 0. The first point has a sketch of 4
///   observations, and the second has none. Both have the series `.count` and `.sum`.
pub fn paired_fixture() -> Vec<u8> {
    let cumulative = explicit_histogram(
        "explicit.cumulative",
        AggregationTemporality::Cumulative,
        vec![
            explicit_point(1, [5, 5, 0], 10, 100.0),
            explicit_point(2, [4, 5, 1], 10, 100.0),
        ],
    );
    let empty = explicit_histogram(
        "empty.delta",
        AggregationTemporality::Delta,
        vec![
            explicit_point(1, [0, 4, 0], 4, 40.0),
            explicit_point(2, [0, 0, 0], 0, 0.0),
        ],
    );
    request(vec![resource_metrics(
        None,
        None,
        vec![
            delta_explicit("explicit.delta", [0, 10, 0], 0, 12.5),
            delta_exponential("exp.delta", vec![2], 0, 3.0),
            cumulative,
            delta_explicit("valid.delta", [1, 2, 3], 6, 300.0),
            empty,
        ],
    )])
}

/// A request with one valid delta histogram, `otlpprobe.zerobins.control.delta`, with the buckets 2, 1 and 0, count 3 and
/// sum 25.
pub fn control_fixture() -> Vec<u8> {
    request(vec![resource_metrics(
        None,
        None,
        vec![delta_explicit("control.delta", [2, 1, 0], 3, 25.0)],
    )])
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceRequest;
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

    fn explicit_points(probe_name: &str) -> Vec<HistogramDataPoint> {
        match probe(probe_name).data.expect("a probe has data") {
            Data::Histogram(histogram) => histogram.data_points,
            other => panic!("{probe_name} is not an explicit histogram: {other:?}"),
        }
    }

    #[test]
    fn the_paired_request_holds_each_probe_once_and_no_name_is_a_prefix_of_another() {
        let mut names: Vec<String> = metrics(paired_fixture())
            .into_iter()
            .map(|metric| metric.name)
            .collect();
        names.sort();
        let mut expected: Vec<String> = [
            "empty.delta",
            "exp.delta",
            "explicit.cumulative",
            "explicit.delta",
            "valid.delta",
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
    fn the_delta_probes_report_no_observation_and_hold_some_in_their_buckets() {
        let explicit = &explicit_points("explicit.delta")[0];
        assert_eq!((explicit.count, explicit.sum), (0, Some(12.5)));
        assert_eq!(explicit.bucket_counts.iter().sum::<u64>(), 10);

        let Data::ExponentialHistogram(exponential) = probe("exp.delta").data.unwrap() else {
            panic!("exp.delta is not an exponential histogram");
        };
        let point = &exponential.data_points[0];
        assert_eq!((point.count, point.sum, point.scale), (0, Some(3.0), 0));
        assert_eq!(point.positive.as_ref().unwrap().bucket_counts, vec![2]);
        assert_eq!(point.positive.as_ref().unwrap().offset, 0);
    }

    #[test]
    fn the_cumulative_probe_obeys_the_count_rule_in_each_point_and_moves_a_bucket_under_one_start_time() {
        let Data::Histogram(histogram) = probe("explicit.cumulative").data.unwrap() else {
            panic!("explicit.cumulative is not an explicit histogram");
        };
        assert_eq!(
            histogram.aggregation_temporality,
            AggregationTemporality::Cumulative as i32
        );
        let [seed, second] = histogram.data_points.as_slice() else {
            panic!("expected two points");
        };
        assert_eq!(seed.start_time_unix_nano, second.start_time_unix_nano);
        assert!(seed.time_unix_nano < second.time_unix_nano);
        for point in [seed, second] {
            assert_eq!(point.bucket_counts.iter().sum::<u64>(), point.count);
        }
        assert_eq!((seed.count, seed.sum), (second.count, second.sum));
        assert!(seed
            .bucket_counts
            .iter()
            .zip(&second.bucket_counts)
            .any(|(before, after)| after < before));
    }

    #[test]
    fn the_valid_probes_obey_the_count_rule() {
        let valid = explicit_points("valid.delta");
        assert_eq!(valid.len(), 1);
        assert_eq!((valid[0].count, valid[0].sum), (6, Some(300.0)));

        let control = metrics(control_fixture());
        let Some(Data::Histogram(histogram)) = &control[0].data else {
            panic!("the control is not an explicit histogram");
        };
        assert_eq!(
            histogram.data_points[0].bucket_counts.iter().sum::<u64>(),
            histogram.data_points[0].count
        );
    }

    #[test]
    fn the_empty_probe_sends_a_valid_point_and_then_an_empty_one_at_a_later_time() {
        let [valid, empty] = explicit_points("empty.delta").try_into().expect("expected two points");
        assert_eq!(valid.bucket_counts.iter().sum::<u64>(), valid.count);
        assert!(valid.count > 0);
        assert!(valid.time_unix_nano < empty.time_unix_nano);
        assert_eq!(
            (empty.count, empty.sum, empty.bucket_counts),
            (0, Some(0.0), vec![0, 0, 0])
        );
    }
}
