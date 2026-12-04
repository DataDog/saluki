//! The fixtures of the `otlp-metrics-exphist-extreme` case: delta exponential histograms with extreme scales, bucket
//! offsets and counts, which ADP and the reference implementation must handle and then go on to deliver healthy
//! metrics.
//!
//! Every histogram point has no minimum or maximum, so a translator that sends aggregation metrics reports only its
//! `.count` and `.sum`. Each hazard has a distribution that neither translator can convert:
//!
//! - `offset_max`: at scale 0, two buckets from the offset `i32::MAX`, so the second bucket index is past `i32::MAX`.
//! - `offset_top`: at scale 0, one bucket at the offset `i32::MAX`.
//! - `pos_inf`: at scale 0, one bucket at the offset 1024, whose lower bound is +Inf.
//! - `scale_min`: the scale `i32::MIN`.
//! - `underflow`: at scale 0, one bucket at the offset -1100, whose bounds underflow to zero.
//! - `straddle`: at scale -1, one bucket at the offset -538, whose lower bound rounds to zero and whose upper
//!   bound does not. Remapping it from the index of zero would take about 2^31 iterations. The point holds two
//!   observations, so the one-observation shortcut of the reference implementation does not replace its sketch with
//!   an exact value.
//! - `too_many`: a zero count of 300,000,000, more observations than a sketch holds. The translators drop this point
//!   with its aggregation metrics.
//!
//! `valid` is a healthy histogram in the same request. The control follows the hazards on the same sender, so a
//! receiver that is dead or stuck cannot deliver it.
//!
//! A probe name starts with `otlpprobe.mexp.`, and no probe name is a prefix of another.

use otlp_protos::opentelemetry::proto::{
    collector::metrics::v1::ExportMetricsServiceRequest,
    metrics::v1::{
        exponential_histogram_data_point::Buckets, metric::Data, number_data_point, AggregationTemporality,
        ExponentialHistogram, ExponentialHistogramDataPoint, Gauge, Metric, NumberDataPoint, ResourceMetrics,
        ScopeMetrics,
    },
};
use prost::Message as _;

/// 2023-11-14T22:13:20Z, in nanoseconds: the start of every histogram point.
const START_NANOS: u64 = 1_700_000_000_000_000_000;

/// Ten seconds after `START_NANOS`: the time of every point.
const TIME_NANOS: u64 = START_NANOS + 10_000_000_000;

/// The name of the gauge that `control_fixture` holds.
const CONTROL: &str = "otlpprobe.mexp.control";

/// The zero count of `too_many`. A sketch holds at most 4096 bins of 65,535 observations, or 268,431,360.
const TOO_MANY: u64 = 300_000_000;

fn name(probe: &str) -> String {
    format!("otlpprobe.mexp.{}", probe)
}

fn buckets(offset: i32, bucket_counts: &[u64]) -> Option<Buckets> {
    Some(Buckets {
        offset,
        bucket_counts: bucket_counts.to_vec(),
    })
}

/// A delta exponential histogram with one point, without a minimum or a maximum.
fn exponential_histogram(probe: &str, count: u64, sum: f64, point: ExponentialHistogramDataPoint) -> Metric {
    Metric {
        name: name(probe),
        data: Some(Data::ExponentialHistogram(ExponentialHistogram {
            data_points: vec![ExponentialHistogramDataPoint {
                start_time_unix_nano: START_NANOS,
                time_unix_nano: TIME_NANOS,
                count,
                sum: Some(sum),
                ..point
            }],
            aggregation_temporality: AggregationTemporality::Delta as i32,
        })),
        ..Default::default()
    }
}

fn request(metrics: Vec<Metric>) -> Vec<u8> {
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            scope_metrics: vec![ScopeMetrics {
                metrics,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
    .encode_to_vec()
}

/// The request with every hazard and the histogram `valid`, in one resource.
///
/// The translators report `.count` and `.sum` for each hazard except `too_many`, which they drop with its aggregation
/// metrics: `offset_max` 2 and 4, `offset_top` 1 and 2, `pos_inf` 1 and 1, `scale_min` 3 and 3, `underflow` 2 and 0,
/// and `straddle` 2 and 0. `valid` holds one observation in the bucket [1, 2) and two in [2, 4) at scale 0, with a sum
/// of 4.5, so they report a sketch, a `.count` of 3 and a `.sum` of 4.5.
pub fn hazards_fixture() -> Vec<u8> {
    request(vec![
        exponential_histogram(
            "offset_max",
            2,
            4.0,
            ExponentialHistogramDataPoint {
                positive: buckets(i32::MAX, &[1, 1]),
                ..Default::default()
            },
        ),
        exponential_histogram(
            "offset_top",
            1,
            2.0,
            ExponentialHistogramDataPoint {
                positive: buckets(i32::MAX, &[1]),
                ..Default::default()
            },
        ),
        exponential_histogram(
            "pos_inf",
            1,
            1.0,
            ExponentialHistogramDataPoint {
                positive: buckets(1024, &[1]),
                ..Default::default()
            },
        ),
        exponential_histogram(
            "scale_min",
            3,
            3.0,
            ExponentialHistogramDataPoint {
                scale: i32::MIN,
                positive: buckets(0, &[3]),
                ..Default::default()
            },
        ),
        exponential_histogram(
            "underflow",
            2,
            0.0,
            ExponentialHistogramDataPoint {
                positive: buckets(-1100, &[2]),
                ..Default::default()
            },
        ),
        exponential_histogram(
            "straddle",
            2,
            0.0,
            ExponentialHistogramDataPoint {
                scale: -1,
                positive: buckets(-538, &[2]),
                ..Default::default()
            },
        ),
        exponential_histogram(
            "too_many",
            TOO_MANY,
            0.0,
            ExponentialHistogramDataPoint {
                zero_count: TOO_MANY,
                ..Default::default()
            },
        ),
        exponential_histogram(
            "valid",
            3,
            4.5,
            ExponentialHistogramDataPoint {
                positive: buckets(0, &[1, 2]),
                ..Default::default()
            },
        ),
    ])
}

/// A request with one gauge, `otlpprobe.mexp.control`, with the value 1.
pub fn control_fixture() -> Vec<u8> {
    request(vec![Metric {
        name: CONTROL.to_string(),
        data: Some(Data::Gauge(Gauge {
            data_points: vec![NumberDataPoint {
                time_unix_nano: TIME_NANOS,
                value: Some(number_data_point::Value::AsDouble(1.0)),
                ..Default::default()
            }],
        })),
        ..Default::default()
    }])
}

#[cfg(test)]
mod tests {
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

    fn point(metric: &Metric) -> &ExponentialHistogramDataPoint {
        let Some(Data::ExponentialHistogram(histogram)) = &metric.data else {
            panic!("{} is not an exponential histogram", metric.name);
        };
        assert_eq!(histogram.data_points.len(), 1);
        &histogram.data_points[0]
    }

    #[test]
    fn each_request_holds_its_probes_under_the_prefix() {
        let probes = [
            "offset_max",
            "offset_top",
            "pos_inf",
            "scale_min",
            "underflow",
            "straddle",
            "too_many",
            "valid",
        ];
        assert_eq!(names(hazards_fixture()), probes.map(name));
        assert_eq!(names(control_fixture()), [CONTROL.to_string()]);
    }

    #[test]
    fn no_probe_name_is_a_prefix_of_another() {
        let all: Vec<String> = [hazards_fixture(), control_fixture()]
            .into_iter()
            .flat_map(names)
            .collect();
        for one in &all {
            for other in &all {
                assert!(
                    one == other || !other.starts_with(one.as_str()),
                    "{} is a prefix of {}",
                    one,
                    other
                );
            }
        }
    }

    #[test]
    fn each_point_counts_the_observations_of_its_buckets() {
        for metric in metrics(hazards_fixture()) {
            let point = point(&metric);
            let observations = point.zero_count
                + [&point.positive, &point.negative]
                    .into_iter()
                    .flatten()
                    .flat_map(|buckets| buckets.bucket_counts.iter())
                    .sum::<u64>();
            assert_eq!(point.count, observations, "{}", metric.name);
            assert!(point.min.is_none() && point.max.is_none(), "{}", metric.name);
        }
    }

    #[test]
    fn too_many_holds_more_observations_than_a_sketch() {
        let metrics = metrics(hazards_fixture());
        let too_many = metrics.iter().find(|metric| metric.name == name("too_many")).unwrap();
        assert!(point(too_many).zero_count > 4096 * u64::from(u16::MAX));
    }
}
