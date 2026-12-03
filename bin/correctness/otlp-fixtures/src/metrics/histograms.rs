//! The histogram fixtures of the `otlp-metrics-histogram-counters` and `otlp-metrics-histogram-nobuckets` cases: OTLP
//! histograms that both receivers must translate to the same metrics, in each of the two histogram modes.
//!
//! Each probe isolates one rule of the translation of a histogram point: how a receiver names the buckets, which points
//! it skips, and how it reports a cumulative histogram. The two cases send the same probes. They differ in the mode
//! of the receivers, so each probe has an output in each mode. The `counters` mode sends one count for each bucket. The
//! `nobuckets` mode sends the aggregations of the histogram, its count, sum, minimum and maximum, and no buckets.
//!
//! A probe name starts with `otlpprobe.mdist.`, except the original histogram `otlp.histogram`. No probe name is a
//! prefix of another. Both fixtures also hold an exponential histogram. Only in the `counters` mode do both receivers
//! send its sketch.
//!
//! The fixture of the `nobuckets` case also holds the probes on which the receivers differ, and the case records each
//! difference as a known difference: bucket counts and bounds of mismatched length, and empty bucket counts with bounds
//! (DataDog/saluki#3561), the sketch of an exponential histogram (DataDog/saluki#3562), and an exponential histogram
//! point flagged with no recorded value (DataDog/saluki#3563). The `counters` case leaves them out: a point with
//! bounds and no bucket counts has no output on either side in that mode, and the TODO comments above
//! `counters_fixture` name the others.
//!
//! The bounds of a probe are 1 and 10, which make the buckets `(-inf, 1]`, `(1, 10]` and `(10, inf)`, unless the
//! description of the probe says otherwise. A cumulative probe has the start time `NOV_2023_NANOS`, which is before any
//! receiver starts. Every minimum and maximum is finite.

use otlp_protos::opentelemetry::proto::metrics::v1::{
    exponential_histogram_data_point::Buckets, metric::Data, AggregationTemporality, DataPointFlags,
    ExponentialHistogram, ExponentialHistogramDataPoint, HistogramDataPoint, Metric,
};

use super::{
    delta_histogram, histogram, metric, point_time, request, resource_metrics, NOV_2023_NANOS, ONE_SECOND_NANOS,
};

/// The explicit bounds of the probes that do not name their own.
const BOUNDS: [f64; 2] = [1.0, 10.0];

/// The explicit bounds of the probe `bounds_format`: a negative bound, zero, bounds that a receiver writes in
/// scientific notation, and a bound that is a whole number.
const FORMAT_BOUNDS: [f64; 6] = [-2.0, 0.0, 0.00001, 0.001, 1_000_000.0, 1_200_000.0];

fn name(probe: &str) -> String {
    format!("otlpprobe.mdist.{}", probe)
}

/// A point of a histogram with the bounds `BOUNDS`, reported at the time of point `number`. Every point of a probe has
/// the same start time.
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

/// The exponential histogram `exp`, a delta histogram of one point at scale 0. The positive buckets are `(1, 2]` and
/// `(2, 4]`, with 1 and 2 observations, and one observation is zero.
pub(super) fn exponential_probe() -> Metric {
    let point = ExponentialHistogramDataPoint {
        start_time_unix_nano: NOV_2023_NANOS,
        time_unix_nano: point_time(1),
        count: 4,
        sum: Some(7.5),
        scale: 0,
        zero_count: 1,
        positive: Some(Buckets {
            offset: 0,
            bucket_counts: vec![1, 2],
        }),
        ..Default::default()
    };
    exponential_histogram(&name("exp"), point)
}

/// A delta exponential histogram of one point.
fn exponential_histogram(name: &str, point: ExponentialHistogramDataPoint) -> Metric {
    metric(
        name,
        Data::ExponentialHistogram(ExponentialHistogram {
            data_points: vec![point],
            aggregation_temporality: AggregationTemporality::Delta as i32,
        }),
    )
}

/// The probes that both fixtures hold. Each one is a histogram metric of a resource without attributes. Each point has
/// the bounds `BOUNDS`, unless the description of the probe says otherwise.
///
/// Both receivers send the outputs below. A `.bucket` series has the tags `lower_bound` and `upper_bound`. A receiver
/// writes a bound like Go, with `.0` after a whole number. A `.min` and a `.max` series is a gauge, and every other
/// series is a count. The outputs of the `nobuckets` mode are for receivers that send the aggregations.
///
/// - `otlp.histogram`, a delta histogram with the buckets 1, 2 and 3, count 6, and sum 23.5. It has no minimum and no
///   maximum. In `counters` mode: the series `.bucket` 1, 2 and 3. In `nobuckets` mode: the series `.count` 6 and
///   `.sum` 23.5.
///
/// - `delta_minmax`, a delta histogram with the buckets 1, 2 and 4, count 7, sum 30, minimum 0.5 and maximum 12. In
///   `counters` mode: the series `.bucket` 1, 2 and 4. In `nobuckets` mode: the series `.count` 7 and `.sum` 30, and
///   the gauges `.min` 0.5 and `.max` 12.
///
/// - `cumulative.rise`, a cumulative histogram of three points with the buckets 1, 1 and 1, then 3, 5 and 9, then 4,
///   9 and 17. The counts are 3, 17 and 30, and the sums are 10, 50 and 80. Each point has the minimum 0.5 and the
///   maximum 20. The first point reports nothing. In `counters` mode: the series `.bucket` 3, 8 and 16, which are the
///   differences. In `nobuckets` mode: the series `.count` 27 and `.sum` 70. A cumulative histogram has no `.min` and
///   no `.max`.
///
/// - `cumulative.fall`, a cumulative histogram of three points with one start time. The buckets are 4, 8 and 16, then
///   1, 2 and 4, then 9, 10 and 28. The counts are 28, 7 and 47, and the sums are 100, 20 and 260. The count of point 2
///   falls, so point 2 is a reset and has no `.count` and no `.sum`. Point 3 continues from point 2. The buckets of a
///   point do not depend on its count. In `counters` mode: the series `.bucket` 5, 2 and 12, which are the sums of the
///   differences -3 and 8, -6 and 8, and -12 and 24. In `nobuckets` mode: the series `.count` 40 and `.sum` 240.
///
/// - `bounds_format`, a delta histogram with the bounds `FORMAT_BOUNDS`, the buckets 1, 2, 4, 8, 16, 32 and 64, count
///   127, and sum 3000000. In `counters` mode: 7 series `.bucket` with the values of the buckets. The bounds in the
///   tags are `-inf`, `-2.0`, `0`, `1e-05`, `0.001`, `1e+06.0`, `1.2e+06.0` and `inf`. In `nobuckets` mode: the series
///   `.count` 127 and `.sum` 3000000.
///
/// - `bucketless`, a delta histogram with no buckets and no bounds, count 5, and sum 10. In `counters` mode: no
///   series, because the point has no bucket. In `nobuckets` mode: the series `.count` 5 and `.sum` 10.
///
/// - `no_recorded`, a delta histogram of two points. Point 1 has the buckets 1, 0 and 0, count 1, and sum 0.5. Point
///   2 has the buckets 0, 8 and 0, count 8, and sum 40, and the flag that says it records no value. A receiver skips
///   point 2. In `counters` mode: the series `.bucket` 1, 0 and 0. In `nobuckets` mode: the series `.count` 1 and
///   `.sum` 0.5.
///
/// - `no_sum`, a delta histogram with the buckets 2, 0 and 1, count 3, and no sum. A receiver takes the sum as 0. In
///   `counters` mode: the series `.bucket` 2, 0 and 1. In `nobuckets` mode: the series `.count` 3 and `.sum` 0.
pub(super) fn shared_probes() -> Vec<Metric> {
    use AggregationTemporality::{Cumulative, Delta};

    let delta_minmax = HistogramDataPoint {
        min: Some(0.5),
        max: Some(12.0),
        ..explicit_point(1, [1, 2, 4], 7, 30.0)
    };
    let with_extrema = |point: HistogramDataPoint| HistogramDataPoint {
        min: Some(0.5),
        max: Some(20.0),
        ..point
    };
    let cumulative_points = [
        explicit_point(1, [1, 1, 1], 3, 10.0),
        explicit_point(2, [3, 5, 9], 17, 50.0),
        explicit_point(3, [4, 9, 17], 30, 80.0),
    ]
    .map(with_extrema);
    let cumulative_fall_points = vec![
        explicit_point(1, [4, 8, 16], 28, 100.0),
        explicit_point(2, [1, 2, 4], 7, 20.0),
        explicit_point(3, [9, 10, 28], 47, 260.0),
    ];
    let bounds_format = HistogramDataPoint {
        bucket_counts: vec![1, 2, 4, 8, 16, 32, 64],
        explicit_bounds: FORMAT_BOUNDS.to_vec(),
        ..explicit_point(1, [0; 3], 127, 3_000_000.0)
    };
    let bucketless = HistogramDataPoint {
        bucket_counts: vec![],
        explicit_bounds: vec![],
        ..explicit_point(1, [0; 3], 5, 10.0)
    };
    let no_recorded = [
        explicit_point(1, [1, 0, 0], 1, 0.5),
        HistogramDataPoint {
            flags: DataPointFlags::NoRecordedValueMask as u32,
            ..explicit_point(2, [0, 8, 0], 8, 40.0)
        },
    ];
    let no_sum = HistogramDataPoint {
        sum: None,
        ..explicit_point(1, [2, 0, 1], 3, 0.0)
    };

    vec![
        delta_histogram("otlp.histogram", ONE_SECOND_NANOS, 2 * ONE_SECOND_NANOS),
        histogram(&name("delta_minmax"), Delta, vec![delta_minmax]),
        histogram(&name("cumulative.rise"), Cumulative, cumulative_points.into()),
        histogram(&name("cumulative.fall"), Cumulative, cumulative_fall_points),
        histogram(&name("bounds_format"), Delta, vec![bounds_format]),
        histogram(&name("bucketless"), Delta, vec![bucketless]),
        histogram(&name("no_recorded"), Delta, no_recorded.into()),
        histogram(&name("no_sum"), Delta, vec![no_sum]),
    ]
}

// TODO(#3561, #3563): move each probe below to `shared_probes` once its issue is fixed, and drop its known differences
// from the `otlp-metrics-histogram-nobuckets` case.
/// The probes on which the receivers differ in `nobuckets` mode, with the aggregations. Each one is a delta histogram
/// of one point, of a resource without attributes. The baseline is the Agent, and the comparison is ADP.
///
/// - `malformed.length`, a histogram with the bounds `BOUNDS` and the buckets 1 and 2, one bucket short, count 3, and
///   sum 12. The Agent sends the series `.count` 3 and `.sum` 12, because this mode does not read the buckets. ADP
///   drops the point (DataDog/saluki#3561).
///
/// - `malformed.empty_counts`, a histogram with the bounds `BOUNDS` and no buckets, count 4, and sum 9. The Agent sends
///   the series `.count` 4 and `.sum` 9. ADP drops the point (DataDog/saluki#3561).
///
/// - `flagged_exp`, an exponential histogram at scale 0 with the positive buckets `(1, 2]` and `(2, 4]`, with one
///   observation each, count 2, sum 3, and the flag that says it records no value. The Agent drops the point. ADP sends
///   the series `.count` 2 and `.sum` 3 (DataDog/saluki#3563).
fn known_difference_probes() -> Vec<Metric> {
    let malformed_length = HistogramDataPoint {
        bucket_counts: vec![1, 2],
        ..explicit_point(1, [0; 3], 3, 12.0)
    };
    let malformed_empty_counts = HistogramDataPoint {
        bucket_counts: vec![],
        ..explicit_point(1, [0; 3], 4, 9.0)
    };
    let flagged_exp = ExponentialHistogramDataPoint {
        start_time_unix_nano: NOV_2023_NANOS,
        time_unix_nano: point_time(1),
        count: 2,
        sum: Some(3.0),
        scale: 0,
        positive: Some(Buckets {
            offset: 0,
            bucket_counts: vec![1, 1],
        }),
        flags: DataPointFlags::NoRecordedValueMask as u32,
        ..Default::default()
    };

    vec![
        histogram(
            &name("malformed.length"),
            AggregationTemporality::Delta,
            vec![malformed_length],
        ),
        histogram(
            &name("malformed.empty_counts"),
            AggregationTemporality::Delta,
            vec![malformed_empty_counts],
        ),
        exponential_histogram(&name("flagged_exp"), flagged_exp),
    ]
}

// TODO(#3561): check `malformed.length` in the `counters` case. In that mode the Agent drops the whole request when the
// bucket counts and bounds of a point have mismatched lengths, so the probe can't share a request with the others.
// TODO(#3563): check `flagged_exp` in the `counters` case, and find out whether ADP sends a sketch for it.
/// One request that holds the shared probes and the exponential histogram `exp`, for the `counters` case.
///
/// The exponential histogram has the buckets `(1, 2]` and `(2, 4]` with 1 and 2 observations, one zero observation,
/// count 4, and sum 7.5. A receiver sends one sketch for it, with the 4 observations. It sends no `.count` and no
/// `.sum` series, because the receivers of this case send no aggregations.
pub fn counters_fixture() -> Vec<u8> {
    let mut metrics = shared_probes();
    metrics.push(exponential_probe());
    request(vec![resource_metrics(None, None, metrics)])
}

/// One request that holds the shared probes, the exponential histogram `exp` and the probes on which the receivers
/// differ, for the `nobuckets` case.
///
/// Both receivers send the series `.count` 4 and `.sum` 7.5 of the exponential histogram. The Agent also sends its
/// sketch, with the 4 observations, and ADP does not (DataDog/saluki#3562).
pub fn nobuckets_fixture() -> Vec<u8> {
    let mut metrics = shared_probes();
    metrics.push(exponential_probe());
    metrics.extend(known_difference_probes());
    request(vec![resource_metrics(None, None, metrics)])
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
        assert!(request.resource_metrics[0].resource.is_none());
        assert_eq!(request.resource_metrics[0].scope_metrics.len(), 1);
        request.resource_metrics[0].scope_metrics[0].metrics.clone()
    }

    fn names(metrics: &[Metric]) -> Vec<&str> {
        metrics.iter().map(|metric| metric.name.as_str()).collect()
    }

    /// The temporality and the points of the explicit histogram that has this name.
    fn explicit(metrics: &[Metric], probe: &str) -> (i32, Vec<HistogramDataPoint>) {
        let metric = metrics
            .iter()
            .find(|metric| metric.name == probe || metric.name == name(probe))
            .unwrap_or_else(|| panic!("no probe {probe}"));
        match metric.data.clone().expect("a probe has data") {
            Data::Histogram(histogram) => (histogram.aggregation_temporality, histogram.data_points),
            other => panic!("{probe} is not an explicit histogram: {other:?}"),
        }
    }

    #[test]
    fn the_case_fixtures_differ_in_the_probes_of_known_differences_only() {
        let counters = metrics(counters_fixture());
        let nobuckets = metrics(nobuckets_fixture());

        let shared = shared_probes();
        assert_eq!(counters[..shared.len()], shared[..]);
        assert!(shared
            .iter()
            .all(|metric| matches!(metric.data, Some(Data::Histogram(_)))));
        assert_eq!(counters.len(), shared.len() + 1);
        assert_eq!(counters.last().unwrap().name, name("exp"));
        assert!(matches!(
            counters.last().unwrap().data,
            Some(Data::ExponentialHistogram(_))
        ));
        assert_eq!(nobuckets[..counters.len()], counters[..]);
        assert_eq!(nobuckets[counters.len()..], known_difference_probes()[..]);
    }

    #[test]
    fn the_first_probe_is_the_original_histogram_and_the_other_names_are_probes_of_the_prefix() {
        let metrics = metrics(nobuckets_fixture());
        assert_eq!(
            metrics[0],
            delta_histogram("otlp.histogram", ONE_SECOND_NANOS, 2 * ONE_SECOND_NANOS)
        );

        let names = names(&metrics);
        for probe in &names[1..] {
            assert!(probe.starts_with("otlpprobe.mdist."), "{probe}");
        }
        for (index, one) in names.iter().enumerate() {
            for other in &names[index + 1..] {
                assert!(!one.starts_with(other) && !other.starts_with(one), "{one} and {other}");
            }
        }
    }

    #[test]
    fn each_shared_point_obeys_the_count_rule_and_the_bounds_rule_except_the_bucketless_point() {
        for metric in &shared_probes() {
            let Some(Data::Histogram(histogram)) = &metric.data else {
                panic!("{} is not an explicit histogram", metric.name);
            };
            for point in &histogram.data_points {
                if metric.name == name("bucketless") {
                    assert!(point.bucket_counts.is_empty() && point.explicit_bounds.is_empty());
                    continue;
                }
                assert_eq!(
                    point.bucket_counts.len(),
                    point.explicit_bounds.len() + 1,
                    "{}",
                    metric.name
                );
                assert!(point.explicit_bounds.windows(2).all(|pair| pair[0] < pair[1]));
                assert_eq!(point.sum.is_none(), metric.name == name("no_sum"), "{}", metric.name);
                assert_eq!(point.bucket_counts.iter().sum::<u64>(), point.count, "{}", metric.name);
                assert!(point.min.is_none_or(f64::is_finite) && point.max.is_none_or(f64::is_finite));
            }
        }
    }

    #[test]
    fn the_cumulative_probe_rises_and_the_falling_probe_lowers_its_count_under_one_start_time() {
        let metrics = metrics(counters_fixture());

        let (temporality, points) = explicit(&metrics, "cumulative.rise");
        assert_eq!(temporality, AggregationTemporality::Cumulative as i32);
        assert_eq!(
            points.iter().map(|point| point.count).collect::<Vec<_>>(),
            vec![3, 17, 30]
        );
        assert_eq!(
            points.iter().map(|point| point.sum).collect::<Vec<_>>(),
            vec![Some(10.0), Some(50.0), Some(80.0)]
        );
        assert!(points.windows(2).all(|pair| pair[0]
            .bucket_counts
            .iter()
            .zip(&pair[1].bucket_counts)
            .all(|(a, b)| a < b)));
        assert!(points
            .iter()
            .all(|point| point.min == Some(0.5) && point.max == Some(20.0)));

        let (temporality, points) = explicit(&metrics, "cumulative.fall");
        assert_eq!(temporality, AggregationTemporality::Cumulative as i32);
        assert_eq!(
            points.iter().map(|point| point.count).collect::<Vec<_>>(),
            vec![28, 7, 47]
        );
        assert!(points.iter().all(|point| point.start_time_unix_nano == NOV_2023_NANOS));
        assert!(points
            .windows(2)
            .all(|pair| pair[0].time_unix_nano < pair[1].time_unix_nano));
    }

    #[test]
    fn only_the_second_point_of_the_no_recorded_probe_has_the_flag() {
        let (_, points) = explicit(&metrics(counters_fixture()), "no_recorded");
        assert_eq!(
            points.iter().map(|point| point.flags).collect::<Vec<_>>(),
            vec![0, DataPointFlags::NoRecordedValueMask as u32]
        );
        assert!(points[0].time_unix_nano < points[1].time_unix_nano);
    }

    #[test]
    fn the_format_probe_has_a_bound_of_each_notation() {
        let (_, points) = explicit(&metrics(counters_fixture()), "bounds_format");
        let [point] = points.as_slice() else {
            panic!("expected one point");
        };
        assert_eq!(point.explicit_bounds, FORMAT_BOUNDS.to_vec());
        assert!(point.explicit_bounds.contains(&0.0));
        assert!(point.explicit_bounds.iter().any(|bound| *bound < 0.0));
        assert!(point
            .explicit_bounds
            .iter()
            .any(|bound| bound.abs() < 1e-4 && *bound != 0.0));
        assert!(point.explicit_bounds.iter().any(|bound| *bound >= 1e6));
        assert_eq!(point.bucket_counts, vec![1, 2, 4, 8, 16, 32, 64]);
    }

    #[test]
    fn each_probe_of_a_known_difference_breaks_one_rule_in_a_single_delta_point() {
        let metrics = metrics(nobuckets_fixture());

        for (probe, buckets) in [("malformed.length", 2), ("malformed.empty_counts", 0)] {
            let (temporality, points) = explicit(&metrics, probe);
            assert_eq!(temporality, AggregationTemporality::Delta as i32);
            let [point] = points.as_slice() else {
                panic!("expected one point for {probe}");
            };
            assert_eq!(point.explicit_bounds, BOUNDS.to_vec(), "{probe}");
            assert_eq!(point.bucket_counts.len(), buckets, "{probe}");
            assert_ne!(point.bucket_counts.len(), point.explicit_bounds.len() + 1, "{probe}");
            assert_eq!(point.flags, 0, "{probe}");
            assert!(point.min.is_none() && point.max.is_none(), "{probe}");
        }

        let flagged = metrics
            .iter()
            .find(|metric| metric.name == name("flagged_exp"))
            .unwrap();
        let Some(Data::ExponentialHistogram(exponential)) = &flagged.data else {
            panic!("flagged_exp is not an exponential histogram");
        };
        assert_eq!(
            exponential.aggregation_temporality,
            AggregationTemporality::Delta as i32
        );
        let [point] = exponential.data_points.as_slice() else {
            panic!("expected one point");
        };
        assert_eq!(point.flags, DataPointFlags::NoRecordedValueMask as u32);
        assert_eq!(
            point.positive.as_ref().unwrap().bucket_counts.iter().sum::<u64>() + point.zero_count,
            point.count
        );
        assert!(point.min.is_none() && point.max.is_none());
    }

    #[test]
    fn the_exponential_probe_has_a_count_that_the_buckets_and_the_zero_count_explain() {
        let Some(Data::ExponentialHistogram(exponential)) = metrics(counters_fixture()).pop().unwrap().data else {
            panic!("the last probe is not an exponential histogram");
        };
        assert_eq!(
            exponential.aggregation_temporality,
            AggregationTemporality::Delta as i32
        );
        let [point] = exponential.data_points.as_slice() else {
            panic!("expected one point");
        };
        let buckets = point.positive.as_ref().unwrap();
        assert_eq!(point.scale, 0);
        assert_eq!(buckets.offset, 0);
        assert_eq!(
            buckets.bucket_counts.iter().sum::<u64>() + point.zero_count,
            point.count
        );
        assert_eq!(point.count, 4, "a count of 1 is a special case of the sketch");
    }
}
