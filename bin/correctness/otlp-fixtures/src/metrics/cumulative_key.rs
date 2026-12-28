//! The fixtures of the `otlp-metrics-cumulative-key` case: cumulative monotonic sums whose tags change how the Agent
//! identifies a series.
//!
//! The Agent keys a cumulative series by its sorted tags plus `name:<name>`, `host:<host>` and `originID:<origin>`
//! entries. ADP hashes the name, the host, the origin and the tags separately. The probe `swap.x` has the attribute
//! `name` set to the name of `swap.y`, and `swap.y` has it set to the name of `swap.x`. The Agent gives both metrics one
//! key, so they share one series. ADP keeps them apart.
//!
//! The case sends `first_fixture` and then `second_fixture` to each side. Every series starts before any receiver
//! starts, so a receiver does not report the value of a first point. A probe name starts with `otlpprobe.mck.`, and no
//! probe name is a prefix of another.

use otlp_protos::opentelemetry::proto::{
    common::v1::KeyValue,
    metrics::v1::{AggregationTemporality, Metric, NumberDataPoint},
};

use super::{monotonic_sum, point, point_time, request, resource_metrics, NOV_2023_NANOS};
use crate::common::{kv, string};

fn name(probe: &str) -> String {
    format!("otlpprobe.mck.{}", probe)
}

/// A cumulative monotonic sum with one point of `value` at the time of point `number`, with `attributes`.
fn cumulative_point(probe: &str, number: u64, value: f64, attributes: Vec<KeyValue>) -> Metric {
    let data_point = NumberDataPoint {
        start_time_unix_nano: NOV_2023_NANOS,
        ..point(point_time(number), value, attributes)
    };
    monotonic_sum(&name(probe), AggregationTemporality::Cumulative, vec![data_point])
}

/// A point of `swap.x` and then a point of `swap.y`. Each has the attribute `name` set to the name of the other.
fn swap_pair(numbers: (u64, u64), values: (f64, f64)) -> Vec<Metric> {
    vec![
        cumulative_point("swap.x", numbers.0, values.0, vec![kv("name", string(&name("swap.y")))]),
        cumulative_point("swap.y", numbers.1, values.1, vec![kv("name", string(&name("swap.x")))]),
    ]
}

/// The first request: `swap.x` 10 at point 1 and `swap.y` 100 at point 2.
///
/// ADP sees two first points, and reports nothing. The Agent sees a first point of `swap.x`, and then `swap.y`
/// continues that series with the difference 90.
pub fn first_fixture() -> Vec<u8> {
    request(vec![resource_metrics(None, None, swap_pair((1, 2), (10.0, 100.0)))])
}

/// The second request: `swap.x` 15 at point 3 and `swap.y` 130 at point 4.
///
/// ADP reports `swap.x` 5 and `swap.y` 30. In the Agent, `swap.x` resets the shared series, because 15 is less than
/// 100, and `swap.y` reports the difference 115. So the Agent reports `swap.y` 90 + 115 = 205, and nothing for `swap.x`.
pub fn second_fixture() -> Vec<u8> {
    request(vec![resource_metrics(None, None, swap_pair((3, 4), (15.0, 130.0)))])
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::{
        collector::metrics::v1::ExportMetricsServiceRequest,
        common::v1::any_value::Value as AnyValue,
        metrics::v1::{metric::Data, number_data_point::Value},
    };
    use prost::Message as _;

    use super::*;

    /// A point as its metric name, time, value, and string attributes.
    type DecodedPoint = (String, u64, f64, Vec<(String, String)>);

    /// Each point of the request, in order.
    fn points(request: Vec<u8>) -> Vec<DecodedPoint> {
        let request = ExportMetricsServiceRequest::decode(request.as_slice()).unwrap();
        let mut points = Vec::new();
        for resource_metrics in &request.resource_metrics {
            for scope_metrics in &resource_metrics.scope_metrics {
                for metric in &scope_metrics.metrics {
                    let Some(Data::Sum(sum)) = &metric.data else {
                        panic!("{} is not a sum", metric.name);
                    };
                    assert!(sum.is_monotonic, "{}", metric.name);
                    assert_eq!(
                        sum.aggregation_temporality,
                        AggregationTemporality::Cumulative as i32,
                        "{}",
                        metric.name
                    );
                    for point in &sum.data_points {
                        assert_eq!(point.start_time_unix_nano, NOV_2023_NANOS, "{}", metric.name);
                        let Some(Value::AsDouble(value)) = point.value else {
                            panic!("{} has the point value {:?}", metric.name, point.value);
                        };
                        let attributes = point
                            .attributes
                            .iter()
                            .map(|kv| match kv.value.as_ref().and_then(|value| value.value.as_ref()) {
                                Some(AnyValue::StringValue(value)) => (kv.key.clone(), value.clone()),
                                other => panic!("{} has the attribute value {other:?}", metric.name),
                            })
                            .collect();
                        points.push((metric.name.clone(), point.time_unix_nano, value, attributes));
                    }
                }
            }
        }
        points
    }

    fn attribute(key: &str, value: &str) -> Vec<(String, String)> {
        vec![(key.to_string(), value.to_string())]
    }

    #[test]
    fn the_requests_hold_the_points_that_the_case_expects() {
        let swap_x = name("swap.x");
        let swap_y = name("swap.y");

        assert_eq!(
            points(first_fixture()),
            vec![
                (swap_x.clone(), point_time(1), 10.0, attribute("name", &swap_y)),
                (swap_y.clone(), point_time(2), 100.0, attribute("name", &swap_x)),
            ]
        );
        assert_eq!(
            points(second_fixture()),
            vec![
                (swap_x.clone(), point_time(3), 15.0, attribute("name", &swap_y)),
                (swap_y.clone(), point_time(4), 130.0, attribute("name", &swap_x)),
            ]
        );
    }
}
