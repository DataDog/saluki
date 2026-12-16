//! The fixtures of the `otlp-metrics-histogram-malformed` case: OTLP histograms with malformed buckets or skipped
//! points, for receivers that send each histogram as a distribution, with the aggregations.
//!
//! The paired request holds the probes on which ADP and the Agent agree. The length request holds a point whose bucket
//! counts and bounds have mismatched lengths, next to a valid sibling. The Agent fails the export of the whole batch
//! that holds such a point, and retries it. ADP drops the sketch of the point and keeps everything else. The case sends
//! the length request last to each side, so that the retries of the Agent hold back nothing else.
//!
//! A probe name starts with `otlpprobe.mhb.`, and no probe name is a prefix of another.

use otlp_protos::opentelemetry::proto::metrics::v1::{
    exponential_histogram_data_point::Buckets, metric::Data, AggregationTemporality, DataPointFlags,
    ExponentialHistogram, ExponentialHistogramDataPoint, HistogramDataPoint,
};

use super::{histogram, metric, point_time, request, resource_metrics, NOV_2023_NANOS};

/// The explicit bounds of every explicit histogram probe.
const BOUNDS: [f64; 2] = [1.0, 10.0];

fn name(probe: &str) -> String {
    format!("otlpprobe.mhb.{}", probe)
}

/// A delta point with the bounds `BOUNDS`, reported at the time of point 1.
fn delta_point(bucket_counts: Vec<u64>, count: u64, sum: f64) -> HistogramDataPoint {
    HistogramDataPoint {
        start_time_unix_nano: NOV_2023_NANOS,
        time_unix_nano: point_time(1),
        count,
        sum: Some(sum),
        bucket_counts,
        explicit_bounds: BOUNDS.to_vec(),
        ..Default::default()
    }
}

/// A delta exponential point at scale 0, reported at the time of point `number`. The positive buckets are `(1, 2]`
/// and `(2, 4]`, with `buckets` observations.
fn exponential_point(number: u64, buckets: [u64; 2], count: u64, sum: f64) -> ExponentialHistogramDataPoint {
    ExponentialHistogramDataPoint {
        start_time_unix_nano: NOV_2023_NANOS,
        time_unix_nano: point_time(number),
        count,
        sum: Some(sum),
        scale: 0,
        positive: Some(Buckets {
            offset: 0,
            bucket_counts: buckets.to_vec(),
        }),
        ..Default::default()
    }
}

/// One request that both sides receive. Its outputs, on each side, are:
///
/// - `empty_counts`, a delta histogram with the bounds `BOUNDS` and no bucket counts, count 4, sum 9, minimum 1 and
///   maximum 8. The point has no buckets, so a receiver sends `.count` 4, `.sum` 9, `.min` 1 and `.max` 8, and one
///   sketch with the 4 observations.
/// - `flagged_exp`, a delta exponential histogram of two points. Point 1 has one observation in each bucket, count 2,
///   and sum 3. Point 2 has 2 and 3 observations, count 5, sum 10, and the flag that says it records no value. A
///   receiver skips point 2, so it sends `.count` 2 and `.sum` 3, and one sketch with the 2 observations.
pub fn paired_fixture() -> Vec<u8> {
    let empty_counts = HistogramDataPoint {
        min: Some(1.0),
        max: Some(8.0),
        ..delta_point(vec![], 4, 9.0)
    };
    let flagged_exp = vec![
        exponential_point(1, [1, 1], 2, 3.0),
        ExponentialHistogramDataPoint {
            flags: DataPointFlags::NoRecordedValueMask as u32,
            ..exponential_point(2, [2, 3], 5, 10.0)
        },
    ];

    request(vec![resource_metrics(
        None,
        None,
        vec![
            histogram(&name("empty_counts"), AggregationTemporality::Delta, vec![empty_counts]),
            metric(
                &name("flagged_exp"),
                Data::ExponentialHistogram(ExponentialHistogram {
                    data_points: flagged_exp,
                    aggregation_temporality: AggregationTemporality::Delta as i32,
                }),
            ),
        ],
    )])
}

/// One request that each side receives last. It holds two delta histograms:
///
/// - `lenreq.bad`, with the bucket counts 1 and 2, one short for the bounds `BOUNDS`, count 3, and sum 12.
/// - `lenreq.sibling`, a valid histogram with the buckets 1, 2 and 4, count 7, and sum 30.
///
/// ADP sends `lenreq.bad.count` 3 and `.sum` 12 without a sketch, and `lenreq.sibling.count` 7 and `.sum` 30 with one
/// sketch of 7 observations. The Agent sends nothing for this request.
pub fn length_fixture() -> Vec<u8> {
    request(vec![resource_metrics(
        None,
        None,
        vec![
            histogram(
                &name("lenreq.bad"),
                AggregationTemporality::Delta,
                vec![delta_point(vec![1, 2], 3, 12.0)],
            ),
            histogram(
                &name("lenreq.sibling"),
                AggregationTemporality::Delta,
                vec![delta_point(vec![1, 2, 4], 7, 30.0)],
            ),
        ],
    )])
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::{collector::metrics::v1::ExportMetricsServiceRequest, metrics::v1::Metric};
    use prost::Message as _;

    use super::*;

    /// The metrics of the only resource and scope of the request.
    fn metrics(request: Vec<u8>) -> Vec<Metric> {
        let request = ExportMetricsServiceRequest::decode(request.as_slice()).unwrap();
        assert_eq!(request.resource_metrics.len(), 1);
        assert_eq!(request.resource_metrics[0].scope_metrics.len(), 1);
        request.resource_metrics[0].scope_metrics[0].metrics.clone()
    }

    fn explicit_point(metrics: &[Metric], probe: &str) -> HistogramDataPoint {
        let metric = metrics.iter().find(|metric| metric.name == name(probe)).unwrap();
        let Some(Data::Histogram(histogram)) = &metric.data else {
            panic!("{probe} is not an explicit histogram");
        };
        let [point] = histogram.data_points.as_slice() else {
            panic!("expected one point for {probe}");
        };
        point.clone()
    }

    #[test]
    fn no_probe_name_is_a_prefix_of_another() {
        let mut names: Vec<String> = [paired_fixture(), length_fixture()]
            .into_iter()
            .flat_map(metrics)
            .map(|metric| metric.name)
            .collect();
        names.sort();
        let expected: Vec<String> = ["empty_counts", "flagged_exp", "lenreq.bad", "lenreq.sibling"]
            .map(name)
            .into();
        assert_eq!(names, expected);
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
    fn the_length_probe_breaks_only_the_length_rule_and_its_sibling_obeys_every_rule() {
        let metrics = metrics(length_fixture());

        let bad = explicit_point(&metrics, "lenreq.bad");
        assert_eq!(bad.bucket_counts.len(), bad.explicit_bounds.len());
        assert_eq!(bad.bucket_counts.iter().sum::<u64>(), bad.count);

        let sibling = explicit_point(&metrics, "lenreq.sibling");
        assert_eq!(sibling.bucket_counts.len(), sibling.explicit_bounds.len() + 1);
        assert_eq!(sibling.bucket_counts.iter().sum::<u64>(), sibling.count);
    }

    #[test]
    fn the_empty_counts_probe_has_bounds_and_no_bucket_counts() {
        let point = explicit_point(&metrics(paired_fixture()), "empty_counts");
        assert!(point.bucket_counts.is_empty());
        assert_eq!(point.explicit_bounds, BOUNDS.to_vec());
        assert_eq!((point.min, point.max), (Some(1.0), Some(8.0)));
    }

    #[test]
    fn only_the_second_point_of_the_flagged_probe_has_the_flag() {
        let metrics = metrics(paired_fixture());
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
        let points = &exponential.data_points;
        assert_eq!(
            points.iter().map(|point| point.flags).collect::<Vec<_>>(),
            vec![0, DataPointFlags::NoRecordedValueMask as u32]
        );
        for point in points {
            assert_eq!(
                point.positive.as_ref().unwrap().bucket_counts.iter().sum::<u64>(),
                point.count
            );
        }
        assert!(points[0].time_unix_nano < points[1].time_unix_nano);
        assert_ne!(points[0].count, 1, "a count of 1 is a special case of the sketch");
    }
}
