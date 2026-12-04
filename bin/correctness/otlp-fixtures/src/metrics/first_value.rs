//! The fixtures of the cases that run both OTLP receivers with the settings `keep` and `drop` of
//! `initial_cumulative_monotonic_value`, and with a short `delta_ttl`.
//!
//! A cumulative monotonic series has a first point when it is new, when it has reset, and when a receiver forgot it. A
//! receiver reports the value of a first point only if the point is the first of the data points of its metric, and
//! the setting `initial_cumulative_monotonic_value` allows it. The setting `auto` allows it when the series starts after
//! the receiver started, `keep` always allows it, and `drop` never does. The setting `delta_ttl` is the time that a
//! receiver remembers a series. When a receiver forgot a series, the next point is a first point again.
//!
//! The probes of the sums corpus and the time-to-live probes have the prefix `otlpprobe.msum.`. The probes of the
//! histogram corpus have the prefix `otlpprobe.mdist.`.

use otlp_protos::opentelemetry::proto::{
    common::v1::InstrumentationScope,
    metrics::v1::{AggregationTemporality, Metric, ResourceMetrics},
};

use super::{gauge, histograms, monotonic_sum, point, point_time, request, resource_metrics, sums, NOV_2023_NANOS};
use crate::common::{kv, string};

/// The probes of the histogram corpus that the request `keep_fixture` holds, besides the exponential histogram.
const KEPT_HISTOGRAM_PROBES: [&str; 2] = ["otlpprobe.mdist.delta_minmax", "otlpprobe.mdist.cumulative.rise"];

/// The probe `scope`: a gauge of 1 in a scope that has a name, a version and an attribute.
///
/// With the default setting, a receiver adds the name and the version of the scope as tags, and the scope attribute.
fn scope_probe() -> ResourceMetrics {
    let scope = InstrumentationScope {
        name: "otlpprobe-scope".to_string(),
        version: "1.2.3".to_string(),
        attributes: vec![kv("scope.attr", string("scope-value"))],
        ..Default::default()
    };
    resource_metrics(
        None,
        Some(scope),
        vec![gauge(&sums::name("scope"), vec![point(point_time(1), 1.0, vec![])])],
    )
}

/// The probes of the sums corpus, two histograms of the histogram corpus, its exponential histogram, and the probe
/// `scope`, for a receiver with the settings `keep` and `send_aggregation_metrics`, and with no scope tags.
///
/// A receiver with the setting `keep` reports the first value of a cumulative monotonic sum as a count, whatever the
/// start time of the series. So the total of a probe is its total with `auto` and a series that starts before the
/// receiver, plus the first value. A summary count is such a sum too. These totals differ from the descriptions in
/// `sums_probes`:
///
/// - `cum.basic`: 107, the first value 100 and the differences 1, 2 and 4.
/// - `cum.reset_value`: 124, the first value 100 and the differences 8 and 16. The reset at point 3 reports nothing,
///   because point 3 is not the first of the data points of its metric.
/// - `cum.reset_start`: 196, the first value 100 and the differences 32 and 64.
/// - `cum.start_eq_time`: 132, the first value 100 and the difference 32.
/// - `cum.zero_start`: 111, the first value 100 and the differences 1, 2 and 8.
/// - `cum.out_of_order`: 106, the first value 100 and the differences 2 and 4.
/// - `cum.dup_ts`: 148, the first value 100 and the differences 16 and 32.
/// - `cum.int`: 164, the first value 100 and the difference 64.
/// - `cum.pods`: 312. Each of the four resources holds a metric of one point, so the first point of each pod is the
///   first of the data points of its metric. The first values are 100 and 200. The differences are 4 and 8.
/// - `first.past`: 1003, the first value 1000 and the difference 3. `first.future`: 2005, as with `auto`.
/// - `summary.count`: 25, the first value 10 and the difference 15. `summary.sum` stays 160.
///
/// The setting changes no other probe: the delta sums, the gauges, the non-monotonic sum, and the sums that a receiver
/// reports as a gauge of their rate. A cumulative histogram has no first value either.
///
/// The aggregations add the series `.count` and `.sum` to the sketch of each histogram, and the gauges `.min` and
/// `.max` to a delta histogram that has a minimum and a maximum:
///
/// - `histogram`, in `sums_probes`: the count 6 and the sum 23.5.
/// - `delta_minmax`: the count 7, the sum 30, the minimum 0.5 and the maximum 12.
/// - `cumulative.rise`: the count 27 and the sum 70, which are the differences of its points. Its sketch holds the same
///   observations.
/// - `exp`: the count 4 and the sum 7.5.
///
/// The probe `scope` is a gauge of 1 in a scope that has a name, a version and an attribute.
pub fn keep_fixture() -> Vec<u8> {
    let mut resources = sums::sums_probes();
    let mut metrics: Vec<Metric> = histograms::shared_probes()
        .into_iter()
        .filter(|metric| KEPT_HISTOGRAM_PROBES.contains(&metric.name.as_str()))
        .collect();
    metrics.push(histograms::exponential_probe());
    resources.push(resource_metrics(None, None, metrics));
    resources.push(scope_probe());
    request(resources)
}

/// The probes of the sums corpus, for a receiver with the setting `drop`.
///
/// A receiver with the setting `drop` never reports the first value of a cumulative monotonic sum. So each total is the
/// one in the description of the probe, and `first.future` has the total 5, its difference. With `auto`, the receiver
/// reports the first value 2000, and the total is 2005.
pub fn drop_fixture() -> Vec<u8> {
    request(sums::sums_probes())
}

/// One request with a point of the probe `probe`, for each `(number, value)`: a cumulative monotonic sum that starts at
/// `NOV_2023_NANOS`, with the value at the time of point `number`.
fn ttl_request(probe: &str, points: &[(u64, f64)]) -> Vec<u8> {
    let points: Vec<_> = points
        .iter()
        .map(|&(number, value)| (NOV_2023_NANOS, number, value))
        .collect();
    request(vec![resource_metrics(
        None,
        None,
        vec![monotonic_sum(
            &sums::name(probe),
            AggregationTemporality::Cumulative,
            sums::cumulative_points(&points),
        )],
    )])
}

/// The first request of the probe `ttl.idle`: a cumulative monotonic sum with the value 4.
///
/// A case sends the second request, `ttl_idle_second_fixture`, after a pause that is longer than the time to live. With
/// the setting `keep`, a receiver that forgot the series reports both values, so the total is 4 + 12 = 16. A receiver
/// that remembers the series reports the first value 4 and the difference 8, so the total is 12.
pub fn ttl_idle_first_fixture() -> Vec<u8> {
    ttl_request("ttl.idle", &[(1, 4.0)])
}

/// The second request of the probe `ttl.idle`: the same sum, with the value 12 at a later time.
pub fn ttl_idle_second_fixture() -> Vec<u8> {
    ttl_request("ttl.idle", &[(2, 12.0)])
}

/// The request of the probe `ttl.resend`: a cumulative monotonic sum with the values 1 and 3.
///
/// A case sends the request again and again, with a pause between the sends that is shorter than the time to live. A
/// receiver drops the points of a resend, because they are not newer than the last point of the series. With the
/// setting `keep`, each new sequence reports the first value 1 and the difference 2, so its total is 3.
///
/// The Agent forgets a series when the time to live has passed since its last accepted point, and a dropped point does
/// not count. So a resend starts a new sequence after each time to live. ADP forgets a series when nothing has read or
/// written it for the time to live, and a dropped point reads it. So ADP reports one sequence.
pub fn ttl_resend_fixture() -> Vec<u8> {
    ttl_request("ttl.resend", &[(1, 1.0), (2, 3.0)])
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::{
        collector::metrics::v1::ExportMetricsServiceRequest,
        metrics::v1::{metric::Data, number_data_point, NumberDataPoint},
    };
    use prost::Message as _;

    use super::*;

    fn decode(request: Vec<u8>) -> ExportMetricsServiceRequest {
        ExportMetricsServiceRequest::decode(request.as_slice()).unwrap()
    }

    /// Every metric of the request, with the scope that holds it.
    fn metrics_of(request: &ExportMetricsServiceRequest) -> Vec<(&Option<InstrumentationScope>, &Metric)> {
        request
            .resource_metrics
            .iter()
            .flat_map(|resource| &resource.scope_metrics)
            .flat_map(|scope| scope.metrics.iter().map(move |metric| (&scope.scope, metric)))
            .collect()
    }

    /// The points of the only metric of the request, as `(start, time, value)`.
    fn ttl_points(request: Vec<u8>) -> Vec<(u64, u64, f64)> {
        let request = decode(request);
        let metrics = metrics_of(&request);
        let [(_, metric)] = metrics.as_slice() else {
            panic!("expected one metric");
        };
        let Some(Data::Sum(sum)) = &metric.data else {
            panic!("{} is not a sum", metric.name);
        };
        assert!(sum.is_monotonic);
        assert_eq!(sum.aggregation_temporality, AggregationTemporality::Cumulative as i32);
        sum.data_points
            .iter()
            .map(|point: &NumberDataPoint| {
                let Some(number_data_point::Value::AsDouble(value)) = point.value else {
                    panic!("not a double");
                };
                (point.start_time_unix_nano, point.time_unix_nano, value)
            })
            .collect()
    }

    #[test]
    fn the_keep_request_holds_the_sums_corpus_the_chosen_histograms_and_the_scope_probe() {
        let keep = decode(keep_fixture());
        let sums = decode(request(sums::sums_probes()));
        assert_eq!(
            keep.resource_metrics[..sums.resource_metrics.len()],
            sums.resource_metrics[..]
        );

        let extra: Vec<&str> = keep.resource_metrics[sums.resource_metrics.len()..]
            .iter()
            .flat_map(|resource| &resource.scope_metrics)
            .flat_map(|scope| &scope.metrics)
            .map(|metric| metric.name.as_str())
            .collect();
        assert_eq!(
            extra,
            [
                "otlpprobe.mdist.delta_minmax",
                "otlpprobe.mdist.cumulative.rise",
                "otlpprobe.mdist.exp",
                "otlpprobe.msum.scope"
            ]
        );
    }

    #[test]
    fn only_the_scope_probe_has_a_scope() {
        let keep = decode(keep_fixture());
        let scoped: Vec<_> = metrics_of(&keep)
            .into_iter()
            .filter(|(scope, _)| scope.is_some())
            .map(|(_, metric)| metric.name.as_str())
            .collect();
        assert_eq!(scoped, ["otlpprobe.msum.scope"]);

        let scope = metrics_of(&keep)
            .into_iter()
            .find_map(|(scope, _)| scope.clone())
            .unwrap();
        assert!(!scope.name.is_empty() && !scope.version.is_empty() && !scope.attributes.is_empty());
    }

    #[test]
    fn no_name_of_the_keep_request_or_of_a_time_to_live_probe_is_a_prefix_of_another() {
        let mut names: Vec<String> = metrics_of(&decode(keep_fixture()))
            .into_iter()
            .map(|(_, metric)| metric.name.clone())
            .collect();
        for request in [ttl_idle_first_fixture(), ttl_resend_fixture()] {
            names.extend(
                metrics_of(&decode(request))
                    .into_iter()
                    .map(|(_, metric)| metric.name.clone()),
            );
        }

        // The pods of `cum.pods` share a name.
        names.sort();
        names.dedup();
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
    fn the_drop_request_is_the_sums_corpus() {
        assert_eq!(drop_fixture(), request(sums::sums_probes()));
    }

    #[test]
    fn the_idle_probe_rises_over_two_requests_that_start_before_any_receiver() {
        let first = ttl_points(ttl_idle_first_fixture());
        let second = ttl_points(ttl_idle_second_fixture());
        let [(start_1, time_1, value_1)] = first.as_slice() else {
            panic!("expected one point");
        };
        let [(start_2, time_2, value_2)] = second.as_slice() else {
            panic!("expected one point");
        };

        // The second point continues the sequence of the first, if a receiver kept it, so only the time to live tells
        // the first value 12 from the difference 8.
        assert_eq!(start_1, start_2);
        assert_eq!(*start_1, NOV_2023_NANOS);
        assert!(time_2 > time_1);
        assert!(value_2 > value_1);
        assert_eq!((*value_1, *value_2), (4.0, 12.0));
    }

    #[test]
    fn the_resend_probe_has_two_rising_points_in_one_sequence() {
        let points = ttl_points(ttl_resend_fixture());
        let [(start_1, time_1, value_1), (start_2, time_2, value_2)] = points.as_slice() else {
            panic!("expected two points");
        };
        assert_eq!(start_1, start_2);
        assert!(time_2 > time_1);
        assert_eq!((*value_1, *value_2), (1.0, 3.0));
    }
}
