//! The sums corpus: OTLP sums, gauges, a summary and a histogram that both receivers must translate to the same
//! metrics.
//!
//! Each probe isolates one rule of the translation of a sum: how a cumulative series resets, what a receiver does with
//! points that arrive out of order, and which sums become a gauge of their rate. A cumulative probe has the start time
//! `NOV_2023_NANOS`, which is before any receiver starts, unless its description says otherwise. The differences of a
//! probe are powers of two where possible, so that a wrong total shows which point leaked or got lost.
//!
//! A probe name starts with `otlpprobe.msum.`, and no probe name is a prefix of another. The names in
//! `RATE_AS_GAUGE_NAMES` have no such prefix, because a receiver treats those names in a special way.
//!
//! The probes of the `datadog.metric.as_type` attribute are in this module too, because they are sums. Their names
//! start with `otlpprobe.astype.`.

use otlp_protos::opentelemetry::proto::{
    common::v1::{AnyValue, KeyValue},
    metrics::v1::{
        exemplar, metric::Data, number_data_point, summary_data_point::ValueAtQuantile, AggregationTemporality,
        DataPointFlags, Exemplar, Metric, NumberDataPoint, ResourceMetrics, Summary, SummaryDataPoint,
    },
};

use super::{
    cumulative_sum, delta_histogram, gauge, metric, monotonic_sum, non_monotonic_sum, point, point_time, request,
    resource, resource_metrics, NOV_2023_NANOS, ONE_SECOND_NANOS, POINT_STEP_NANOS,
};
use crate::common::{int, kv, string};

/// The sums that a receiver reports as a gauge of their rate, instead of as a count of their differences. Both
/// receivers report these names in this way.
pub const RATE_AS_GAUGE_NAMES: [&str; 14] = [
    "kafka.net.bytes_out.rate",
    "kafka.net.bytes_in.rate",
    "kafka.replication.isr_shrinks.rate",
    "kafka.replication.isr_expands.rate",
    "kafka.replication.leader_elections.rate",
    "jvm.gc.minor_collection_count",
    "jvm.gc.major_collection_count",
    "jvm.gc.minor_collection_time",
    "jvm.gc.major_collection_time",
    "kafka.messages_in.rate",
    "kafka.request.produce.failed.rate",
    "kafka.request.fetch.failed.rate",
    "kafka.replication.unclean_leader_elections.rate",
    "kafka.log.flush_rate.rate",
];

/// The `k8s.pod.uid` of the two pods of the probe `cum.pods`.
const POD_UIDS: [&str; 2] = ["otlpprobe-pod-a", "otlpprobe-pod-b"];

/// 2100-01-01T00:00:00Z, in nanoseconds. It is after the start of any receiver, and after every point time.
const YEAR_2100_NANOS: u64 = 4_102_444_800 * ONE_SECOND_NANOS;

pub(super) fn name(probe: &str) -> String {
    format!("otlpprobe.msum.{}", probe)
}

/// The points of a cumulative series, in the order of the list. An item is `(start, number, value)`: the point starts
/// at `start` and is reported at the time of point `number`.
pub(super) fn cumulative_points(points: &[(u64, u64, f64)]) -> Vec<NumberDataPoint> {
    points
        .iter()
        .map(|&(start, number, value)| NumberDataPoint {
            start_time_unix_nano: start,
            ..point(point_time(number), value, vec![])
        })
        .collect()
}

/// The points of a delta series, one for each value, reported at the times of points 1, 2 and so on. A delta point has
/// no start time.
fn delta_points(values: &[f64]) -> Vec<NumberDataPoint> {
    values
        .iter()
        .zip(1..)
        .map(|(value, number)| point(point_time(number), *value, vec![]))
        .collect()
}

/// The point with the same value as `point`, as an integer.
fn into_int(mut point: NumberDataPoint) -> NumberDataPoint {
    if let Some(number_data_point::Value::AsDouble(value)) = point.value {
        point.value = Some(number_data_point::Value::AsInt(value as i64));
    }
    point
}

/// The resource of one pod of the probe `cum.pods`, with one point of the pod.
fn pod_resource(pod_uid: &str, number: u64, value: f64) -> ResourceMetrics {
    resource_metrics(
        resource(vec![kv("k8s.pod.uid", string(pod_uid))]),
        None,
        vec![monotonic_sum(
            &name("cum.pods"),
            AggregationTemporality::Cumulative,
            cumulative_points(&[(NOV_2023_NANOS, number, value)]),
        )],
    )
}

/// A summary of two points with the quantiles 0.5, 0.99 and 1.
fn summary_probe() -> Metric {
    let summary_point = |number, count, sum, values: [f64; 3]| SummaryDataPoint {
        start_time_unix_nano: NOV_2023_NANOS,
        time_unix_nano: point_time(number),
        count,
        sum,
        quantile_values: [0.5, 0.99, 1.0]
            .into_iter()
            .zip(values)
            .map(|(quantile, value)| ValueAtQuantile { quantile, value })
            .collect(),
        ..Default::default()
    };
    metric(
        &name("summary"),
        Data::Summary(Summary {
            data_points: vec![
                summary_point(1, 10, 100.0, [12.5, 25.0, 26.0]),
                summary_point(2, 25, 260.0, [14.0, 30.0, 31.0]),
            ],
        }),
    )
}

/// The probes of the sums corpus. Each one is a metric of a resource without attributes, except `cum.pods`, which has a
/// resource for each point.
///
/// Both receivers send the outputs below with the default `auto` setting for the first value of a cumulative monotonic
/// sum. That setting reports the first value only when the series starts after the receiver started. Every cumulative
/// series here starts before that, except `first.future`, so its first point reports nothing. Point `n` of a probe is
/// at the time `point_time(n)`. A total is the sum of the values that the receiver reports for the probe.
///
/// - `cum.basic`, with the values 100, 101, 103 and 107: the count 7, from the differences 1, 2 and 4.
/// - `cum.reset_value`, with 100, 108, 4 and 20: the count 24. The fall to 4 is a reset, which reports nothing. The
///   differences are 8 and 16.
/// - `cum.reset_start`, with 100, 132, 140 and 204, where the start time of points 3 and 4 is later than the start time
///   of points 1 and 2: the count 96. The new start time is a reset, although the value rises, so point 3 reports
///   nothing. The differences are 32 and 64.
/// - `cum.start_eq_time`, with 100, 200 and 232, where all three points start at the time of point 2: the count 32. A
///   point that starts at its own time is a reset, so point 2 reports nothing. Point 3 continues the new sequence.
///   Point 1 starts after its own time, and a receiver does not check this. Point 2 has the start time of point 1. So
///   only the rule for a point that starts at its own time can reset point 2.
/// - `cum.zero_start`, with 100, 101, 103, 3 and 11, where point 1 starts at `NOV_2023_NANOS` and the other points have
///   no start time: the count 11. A point with no start time continues the sequence, so point 2 reports 1, although its
///   start time is not the start time of point 1. The fall to 3 is a reset. The differences are 1, 2 and 8.
/// - `cum.out_of_order`, with the points in the order of the times 1, 3, 2 and 4, and the values 100, 102, 101 and 106:
///   the count 6. A receiver drops the point of time 2, which is older than the last point that it saw. The differences
///   are 2 and 4.
/// - `cum.dup_ts`, with 100, 116, 999 and 148, where points 2 and 3 have one time: the count 48. A receiver drops
///   point 3, which is not newer than the last point. The differences are 16 and 32.
/// - `cum.int`, with the integers 100 and 164: the count 64.
/// - `cum.pods`, in four resources of two pods, with the points A 100, B 200, A 104 and B 208: the count 12. The pod is
///   part of the identity of a series, so each pod has a series of its own. The differences are 4 and 8. The tags do
///   not hold the pod.
/// - `first.past`, with 1000 and 1003, where both points start at `NOV_2023_NANOS`: the count 3. The series starts
///   before the receiver, so the setting `auto` reports the difference 3 and not the first value 1000.
/// - `first.future`, with 2000 and 2005, where both points start at `YEAR_2100_NANOS`: the count 2005. The series
///   starts after the receiver, so the setting `auto` reports the first value 2000 and the difference 5. Unlike the
///   other probes, its points are at `YEAR_2100_NANOS` plus the time of point `n` after `NOV_2023_NANOS`, so each
///   point is after its start time, as the OTLP data model asks. Both points have one start time, so point 2 continues
///   the sequence.
/// - `cum.nonmono`, a non-monotonic cumulative sum of 5 and 3: the gauge 3.
/// - `delta.mono`, a delta sum of 1, 2 and 4: the count 7.
/// - `delta.nonmono`, a non-monotonic delta sum of 8 and -2: the count 6.
/// - `delta.no_recorded`, a delta sum of 1, 64 and 2, where point 2 has the flag that says it records no value: the
///   count 3.
/// - `delta.exemplar`, a delta sum of 16 with an exemplar of the value 999: the count 16. The exemplar changes nothing.
/// - `gauge.no_value`, a gauge with one point that has no value: the gauge 0.
/// - `gauge.last`, a gauge of 1 and 2: the gauge 2, the latest value.
/// - `sum.unspecified`, a sum of 1 whose temporality is unspecified: no series.
/// - Each name of `RATE_AS_GAUGE_NAMES`, a cumulative monotonic sum of 100, 110 and 130: the gauge 2, the latest of the
///   rates 1 and 2 per second.
/// - `summary`, a summary with the counts 10 and 25, the sums 100 and 260, and the quantiles 0.5, 0.99 and 1 of
///   12.5, 25 and 26 in point 1, and of 14, 30 and 31 in point 2: the series `summary.count`, a count of 15, and
///   `summary.sum`, a count of 160. The series `summary.quantile` holds a gauge for each quantile, with the latest
///   value and the tag `quantile:0.5`, `quantile:0.99` or `quantile:1.0`: 14, 30 and 31.
/// - `histogram`, a delta histogram with the bounds 1 and 10, the buckets 1, 2 and 3, count 6, and sum 23.5: one
///   sketch. The default profile sends the sketch only, with no `.count` or `.sum` series.
pub fn sums_probes() -> Vec<ResourceMetrics> {
    use AggregationTemporality::{Cumulative, Delta};

    let start = NOV_2023_NANOS;
    let one_second_after_point_2 = point_time(2) + ONE_SECOND_NANOS;
    let cumulative = |probe: &str, points: Vec<NumberDataPoint>| monotonic_sum(&name(probe), Cumulative, points);

    let mut metrics = vec![
        cumulative_sum(&name("cum.basic"), &[100.0, 101.0, 103.0, 107.0]),
        cumulative(
            "cum.reset_value",
            cumulative_points(&[(start, 1, 100.0), (start, 2, 108.0), (start, 3, 4.0), (start, 4, 20.0)]),
        ),
        cumulative(
            "cum.reset_start",
            cumulative_points(&[
                (start, 1, 100.0),
                (start, 2, 132.0),
                (one_second_after_point_2, 3, 140.0),
                (one_second_after_point_2, 4, 204.0),
            ]),
        ),
        cumulative(
            "cum.start_eq_time",
            cumulative_points(&[
                (point_time(2), 1, 100.0),
                (point_time(2), 2, 200.0),
                (point_time(2), 3, 232.0),
            ]),
        ),
        cumulative(
            "cum.zero_start",
            cumulative_points(&[
                (start, 1, 100.0),
                (0, 2, 101.0),
                (0, 3, 103.0),
                (0, 4, 3.0),
                (0, 5, 11.0),
            ]),
        ),
        cumulative(
            "cum.out_of_order",
            cumulative_points(&[
                (start, 1, 100.0),
                (start, 3, 102.0),
                (start, 2, 101.0),
                (start, 4, 106.0),
            ]),
        ),
        cumulative(
            "cum.dup_ts",
            cumulative_points(&[
                (start, 1, 100.0),
                (start, 2, 116.0),
                (start, 2, 999.0),
                (start, 3, 148.0),
            ]),
        ),
        cumulative(
            "cum.int",
            cumulative_points(&[(start, 1, 100.0), (start, 2, 164.0)])
                .into_iter()
                .map(into_int)
                .collect(),
        ),
        cumulative(
            "first.past",
            cumulative_points(&[(start, 1, 1000.0), (start, 2, 1003.0)]),
        ),
        cumulative(
            "first.future",
            [(1, 2000.0), (2, 2005.0)]
                .into_iter()
                .map(|(number, value)| NumberDataPoint {
                    start_time_unix_nano: YEAR_2100_NANOS,
                    ..point(YEAR_2100_NANOS + number * POINT_STEP_NANOS, value, vec![])
                })
                .collect(),
        ),
        non_monotonic_sum(
            &name("cum.nonmono"),
            Cumulative,
            cumulative_points(&[(start, 1, 5.0), (start, 2, 3.0)]),
        ),
        monotonic_sum(&name("delta.mono"), Delta, delta_points(&[1.0, 2.0, 4.0])),
        non_monotonic_sum(&name("delta.nonmono"), Delta, delta_points(&[8.0, -2.0])),
        {
            let mut points = delta_points(&[1.0, 64.0, 2.0]);
            points[1].flags = DataPointFlags::NoRecordedValueMask as u32;
            monotonic_sum(&name("delta.no_recorded"), Delta, points)
        },
        {
            let mut points = delta_points(&[16.0]);
            points[0].exemplars = vec![Exemplar {
                time_unix_nano: point_time(1),
                value: Some(exemplar::Value::AsDouble(999.0)),
                span_id: vec![1; 8],
                trace_id: vec![2; 16],
                ..Default::default()
            }];
            monotonic_sum(&name("delta.exemplar"), Delta, points)
        },
        gauge(
            &name("gauge.no_value"),
            vec![NumberDataPoint {
                time_unix_nano: point_time(1),
                ..Default::default()
            }],
        ),
        gauge(
            &name("gauge.last"),
            vec![point(point_time(1), 1.0, vec![]), point(point_time(2), 2.0, vec![])],
        ),
        monotonic_sum(
            &name("sum.unspecified"),
            AggregationTemporality::Unspecified,
            cumulative_points(&[(start, 1, 1.0)]),
        ),
    ];
    metrics.extend(
        RATE_AS_GAUGE_NAMES
            .iter()
            .map(|rate_name| cumulative_sum(rate_name, &[100.0, 110.0, 130.0])),
    );
    metrics.push(summary_probe());
    metrics.push(delta_histogram(&name("histogram"), start, point_time(1)));

    let mut resources = vec![resource_metrics(None, None, metrics)];
    let pod_points = [(0, 1, 100.0), (1, 2, 200.0), (0, 3, 104.0), (1, 4, 208.0)];
    resources.extend(
        pod_points
            .iter()
            .map(|&(pod, number, value)| pod_resource(POD_UIDS[pod], number, value)),
    );
    resources
}

/// The two sums of the case that compares the types of cumulative sums: the resource `service.name: otlp-test`, with
/// ten seconds between the two points of each sum.
///
/// The Agent reports `raymond.test.cumulative.as.gauge` as a count of the difference, 30. ADP reports it as a gauge of
/// the rate, 3, because its list of sums to report as a gauge of their rate has a name that the Agent's list does not.
/// Both receivers report `otlp.cumulative.monotonic` as the count 15. The points are one second and eleven seconds
/// after the epoch, and have no start time.
fn type_gap_sums() -> ResourceMetrics {
    let sum = |name, first, second| {
        monotonic_sum(
            name,
            AggregationTemporality::Cumulative,
            vec![
                point(ONE_SECOND_NANOS, first, vec![]),
                point(11 * ONE_SECOND_NANOS, second, vec![]),
            ],
        )
    };
    resource_metrics(
        resource(vec![kv("service.name", string("otlp-test"))]),
        None,
        vec![
            sum("otlp.cumulative.monotonic", 10.0, 25.0),
            sum("raymond.test.cumulative.as.gauge", 100.0, 130.0),
        ],
    )
}

/// One request with the two sums of `type_gap_sums` and the probes of `sums_probes`.
pub fn cumulative_monotonic_fixture() -> Vec<u8> {
    let mut resources = vec![type_gap_sums()];
    resources.extend(sums_probes());
    request(resources)
}

/// The name of a probe of the `datadog.metric.as_type` corpus.
fn as_type_name(probe: &str) -> String {
    format!("otlpprobe.astype.{}", probe)
}

/// The attributes of a point that asks for the metric type `value`.
fn as_type(value: AnyValue) -> Vec<KeyValue> {
    vec![kv("datadog.metric.as_type", value)]
}

/// The delta sum `otlp.rate.sum`, with one point of 5 that asks for a rate, in the resource `service.name: otlp-test`.
fn rate_sum() -> ResourceMetrics {
    resource_metrics(
        resource(vec![kv("service.name", string("otlp-test"))]),
        None,
        vec![monotonic_sum(
            "otlp.rate.sum",
            AggregationTemporality::Delta,
            vec![point(ONE_SECOND_NANOS, 5.0, as_type(string("rate")))],
        )],
    )
}

/// The probes of the `datadog.metric.as_type` attribute, each with a total of 5. A receiver reads the attribute on a
/// data point only. The attribute turns a delta sum into a rate, and changes nothing else. A receiver compares the
/// value of the attribute without regard to case.
///
/// Both receivers send these outputs, each with the attribute of its point as a tag:
///
/// - `rate_mixed_case`, a delta sum with the value `RaTe`: the rate 5.
/// - `count`, a delta sum with the value `count`: the count 5.
/// - `gauge`, a delta sum with the value `gauge`: the count 5. The value `gauge` asks for no change, so the sum stays a
///   count.
/// - `unknown`, a delta sum with the value `bogus`: the count 5.
/// - `non_string`, a delta sum with the integer 1: the count 5.
/// - `on_gauge`, a gauge of 5 with the value `rate`: the gauge 5.
/// - `on_cumulative`, a cumulative monotonic sum of 100 and 105, with the value `rate` on both points: the count 5,
///   from the difference.
/// - `on_nonmono`, a non-monotonic cumulative sum of 5 with the value `rate`: the gauge 5.
/// - `resource_level`, a delta sum of 5 without an attribute on its point, in a resource that has the attribute with
///   the value `rate`: the count 5.
pub fn as_type_probes() -> Vec<ResourceMetrics> {
    use AggregationTemporality::{Cumulative, Delta};

    let rate = || as_type(string("rate"));
    let delta = |probe: &str, attributes: Vec<KeyValue>| {
        monotonic_sum(&as_type_name(probe), Delta, vec![point(point_time(1), 5.0, attributes)])
    };
    let mut cumulative = cumulative_points(&[(NOV_2023_NANOS, 1, 100.0), (NOV_2023_NANOS, 2, 105.0)]);
    for point in &mut cumulative {
        point.attributes = rate();
    }
    let on_nonmono = NumberDataPoint {
        start_time_unix_nano: NOV_2023_NANOS,
        ..point(point_time(1), 5.0, rate())
    };

    let metrics = vec![
        delta("rate_mixed_case", as_type(string("RaTe"))),
        delta("count", as_type(string("count"))),
        delta("gauge", as_type(string("gauge"))),
        delta("unknown", as_type(string("bogus"))),
        delta("non_string", as_type(int(1))),
        gauge(&as_type_name("on_gauge"), vec![point(point_time(1), 5.0, rate())]),
        monotonic_sum(&as_type_name("on_cumulative"), Cumulative, cumulative),
        non_monotonic_sum(&as_type_name("on_nonmono"), Cumulative, vec![on_nonmono]),
    ];
    vec![
        resource_metrics(None, None, metrics),
        resource_metrics(resource(rate()), None, vec![delta("resource_level", vec![])]),
    ]
}

/// One request with the sum of `rate_sum` and the probes of `as_type_probes`.
pub fn as_type_rate_fixture() -> Vec<u8> {
    let mut resources = vec![rate_sum()];
    resources.extend(as_type_probes());
    request(resources)
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::{
        collector::metrics::v1::ExportMetricsServiceRequest,
        metrics::v1::{Gauge, Sum},
    };
    use prost::Message as _;

    use super::*;

    /// Every metric of the resources, with the resource that holds it.
    fn metrics_of(resources: &[ResourceMetrics]) -> Vec<(&ResourceMetrics, &Metric)> {
        resources
            .iter()
            .flat_map(|resource| {
                resource
                    .scope_metrics
                    .iter()
                    .flat_map(move |scope| scope.metrics.iter().map(move |metric| (resource, metric)))
            })
            .collect()
    }

    /// The only metric of the probes with this name, which is not `cum.pods`.
    fn probe(probe_name: &str) -> Metric {
        let resources = sums_probes();
        let found: Vec<_> = metrics_of(&resources)
            .into_iter()
            .filter(|(_, metric)| metric.name == name(probe_name) || metric.name == probe_name)
            .map(|(_, metric)| metric.clone())
            .collect();
        assert_eq!(found.len(), 1, "expected one metric named {probe_name}");
        found[0].clone()
    }

    fn sum_of(probe_name: &str) -> Sum {
        match probe(probe_name).data {
            Some(Data::Sum(sum)) => sum,
            other => panic!("{probe_name} is not a sum: {other:?}"),
        }
    }

    fn times(points: &[NumberDataPoint]) -> Vec<u64> {
        points.iter().map(|point| point.time_unix_nano).collect()
    }

    fn doubles(points: &[NumberDataPoint]) -> Vec<f64> {
        points
            .iter()
            .map(|point| match point.value {
                Some(number_data_point::Value::AsDouble(value)) => value,
                other => panic!("not a double: {other:?}"),
            })
            .collect()
    }

    #[test]
    fn every_name_is_unique_except_the_pods_and_none_is_a_prefix_of_another() {
        let request = ExportMetricsServiceRequest::decode(cumulative_monotonic_fixture().as_slice()).unwrap();
        let mut names: Vec<String> = metrics_of(&request.resource_metrics)
            .into_iter()
            .map(|(_, metric)| metric.name.clone())
            .collect();

        let pods = name("cum.pods");
        assert_eq!(names.iter().filter(|name| **name == pods).count(), 4);
        names.retain(|name| *name != pods);
        names.push(pods);

        for (index, one) in names.iter().enumerate() {
            for other in &names[index + 1..] {
                assert!(
                    !one.starts_with(other.as_str()) && !other.starts_with(one.as_str()),
                    "{one} and {other}"
                );
            }
        }
        for probe_name in &names {
            assert!(
                probe_name.starts_with("otlpprobe.msum.")
                    || RATE_AS_GAUGE_NAMES.contains(&probe_name.as_str())
                    || ["otlp.cumulative.monotonic", "raymond.test.cumulative.as.gauge"].contains(&probe_name.as_str()),
                "{probe_name} is not a name of the corpus"
            );
        }
    }

    #[test]
    fn the_first_resource_holds_cumulative_monotonic_sums_with_no_start_time() {
        let request = ExportMetricsServiceRequest::decode(cumulative_monotonic_fixture().as_slice()).unwrap();
        let metrics = &request.resource_metrics[0].scope_metrics[0].metrics;
        assert!(!metrics.is_empty());
        for metric in metrics {
            let Some(Data::Sum(sum)) = &metric.data else {
                panic!("{} is not a sum", metric.name);
            };
            assert!(sum.is_monotonic);
            assert_eq!(sum.aggregation_temporality, AggregationTemporality::Cumulative as i32);
            assert!(sum.data_points.iter().all(|point| point.start_time_unix_nano == 0));
        }
    }

    #[test]
    fn the_reset_probes_reset_for_the_reason_that_they_name() {
        let reset_start = sum_of("cum.reset_start").data_points;
        // The value rises at the new start time, so only the new start time can reset the series.
        assert!(doubles(&reset_start).windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(reset_start[0].start_time_unix_nano, reset_start[1].start_time_unix_nano);
        assert!(reset_start[2].start_time_unix_nano > reset_start[1].start_time_unix_nano);
        assert_eq!(reset_start[2].start_time_unix_nano, reset_start[3].start_time_unix_nano);
        assert!(reset_start[2].start_time_unix_nano < reset_start[2].time_unix_nano);

        let start_eq_time = sum_of("cum.start_eq_time").data_points;
        let same_start_and_time: Vec<_> = start_eq_time
            .iter()
            .filter(|point| point.start_time_unix_nano == point.time_unix_nano)
            .collect();
        assert_eq!(same_start_and_time.len(), 1);
        assert_eq!(start_eq_time[1].start_time_unix_nano, start_eq_time[1].time_unix_nano);
        // The start time of point 2 is not new, so only the rule for a point that starts at its own time resets it.
        assert!(start_eq_time
            .iter()
            .all(|point| point.start_time_unix_nano == start_eq_time[1].time_unix_nano));
        assert!(start_eq_time[2].time_unix_nano > start_eq_time[2].start_time_unix_nano);

        let reset_value = sum_of("cum.reset_value").data_points;
        assert!(reset_value.windows(2).any(|pair| doubles(pair)[1] < doubles(pair)[0]));
        assert!(reset_value
            .iter()
            .all(|point| point.start_time_unix_nano == NOV_2023_NANOS));

        // The start time of point 2 differs from the start time of point 1, so that only the rule for an unknown start
        // time keeps point 2 in the sequence.
        let zero_start = sum_of("cum.zero_start").data_points;
        assert_eq!(zero_start[0].start_time_unix_nano, NOV_2023_NANOS);
        assert!(zero_start[1..].iter().all(|point| point.start_time_unix_nano == 0));
    }

    #[test]
    fn the_first_value_probes_start_before_and_after_the_receivers_and_continue_their_sequence() {
        let past = sum_of("first.past").data_points;
        let future = sum_of("first.future").data_points;

        // Point 2 continues the sequence of point 1: one start time, which is no point's own time, and a rising value.
        for points in [&past, &future] {
            assert!(points
                .iter()
                .all(|point| point.start_time_unix_nano == points[0].start_time_unix_nano));
            assert!(points
                .iter()
                .all(|point| point.start_time_unix_nano != point.time_unix_nano));
            assert!(doubles(points).windows(2).all(|pair| pair[0] < pair[1]));
        }

        // A receiver starts after `NOV_2023_NANOS` and before `YEAR_2100_NANOS`. Each point of `first.future` is after
        // its start time, so that a receiver that checks the order of the two times keeps the point.
        assert_eq!(past[0].start_time_unix_nano, NOV_2023_NANOS);
        assert_eq!(future[0].start_time_unix_nano, YEAR_2100_NANOS);
        assert!(future.iter().all(|point| point.time_unix_nano > YEAR_2100_NANOS));
    }

    #[test]
    fn the_order_probes_hold_an_old_point_and_a_point_of_the_same_time() {
        let out_of_order = times(&sum_of("cum.out_of_order").data_points);
        assert!(out_of_order.windows(2).any(|pair| pair[1] < pair[0]));
        let mut sorted = out_of_order.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), out_of_order.len(), "no two points have the same time");

        let dup_ts = sum_of("cum.dup_ts").data_points;
        assert_eq!(dup_ts[1].time_unix_nano, dup_ts[2].time_unix_nano);
        assert_ne!(doubles(&dup_ts)[1], doubles(&dup_ts)[2]);
        assert!(dup_ts[3].time_unix_nano > dup_ts[2].time_unix_nano);
    }

    #[test]
    fn the_pods_alternate_between_two_uids_and_a_series_of_both_pods_would_fall() {
        let resources = sums_probes();
        let pods: Vec<_> = resources[1..]
            .iter()
            .map(|resource| {
                let Some(Data::Sum(sum)) = &resource.scope_metrics[0].metrics[0].data else {
                    panic!("cum.pods is not a sum");
                };
                let point = &sum.data_points[0];
                (
                    &resource.resource.as_ref().unwrap().attributes,
                    doubles(&sum.data_points)[0],
                    point.time_unix_nano,
                )
            })
            .collect();
        let [(uid_a, a, time_a), (uid_b, b, time_b), (uid_a_again, a_again, time_a_again), (uid_b_again, b_again, time_b_again)] =
            pods.as_slice()
        else {
            panic!("expected four pods");
        };
        assert_eq!(uid_a, uid_a_again);
        assert_eq!(uid_b, uid_b_again);
        assert_ne!(uid_a, uid_b);
        assert!(a < a_again && b < b_again, "each pod rises");
        assert!(b > a_again, "one series that holds both pods falls");
        assert!(time_a < time_b && time_b < time_a_again && time_a_again < time_b_again);
    }

    #[test]
    fn the_rate_as_gauge_probes_are_cumulative_monotonic_sums_that_rise_and_not_the_raymond_name() {
        let mut names = RATE_AS_GAUGE_NAMES.to_vec();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), RATE_AS_GAUGE_NAMES.len());
        assert!(!names.contains(&"raymond.test.cumulative.as.gauge"));

        for rate_name in RATE_AS_GAUGE_NAMES {
            let sum = sum_of(rate_name);
            assert!(sum.is_monotonic);
            assert_eq!(sum.aggregation_temporality, AggregationTemporality::Cumulative as i32);
            assert!(doubles(&sum.data_points).windows(2).all(|pair| pair[0] < pair[1]));
        }
    }

    #[test]
    fn the_probes_hold_a_flag_an_exemplar_integers_and_a_missing_value() {
        let flagged = sum_of("delta.no_recorded")
            .data_points
            .iter()
            .filter(|point| point.flags & DataPointFlags::NoRecordedValueMask as u32 != 0)
            .count();
        assert_eq!(flagged, 1);

        let point = &sum_of("delta.exemplar").data_points[0];
        let Some(exemplar::Value::AsDouble(exemplar_value)) = point.exemplars[0].value else {
            panic!("the exemplar is not a double");
        };
        assert_ne!(doubles(std::slice::from_ref(point))[0], exemplar_value);

        let ints = sum_of("cum.int").data_points;
        assert!(!ints.is_empty());
        assert!(ints
            .iter()
            .all(|point| matches!(point.value, Some(number_data_point::Value::AsInt(_)))));

        let Some(Data::Gauge(Gauge { data_points })) = probe("gauge.no_value").data else {
            panic!("gauge.no_value is not a gauge");
        };
        assert!(!data_points.is_empty());
        assert!(data_points.iter().all(|point| point.value.is_none()));
    }

    #[test]
    fn the_histogram_is_valid_and_the_summary_rises() {
        let Some(Data::Summary(summary)) = probe("summary").data else {
            panic!("summary is not a summary");
        };
        assert!(summary
            .data_points
            .windows(2)
            .all(|pair| pair[0].count < pair[1].count && pair[0].sum < pair[1].sum));

        let Some(Data::Histogram(histogram)) = probe("histogram").data else {
            panic!("histogram is not a histogram");
        };
        let [point] = histogram.data_points.as_slice() else {
            panic!("expected one point");
        };
        assert_eq!(point.bucket_counts.len(), point.explicit_bounds.len() + 1);
        assert_eq!(point.bucket_counts.iter().sum::<u64>(), point.count);
    }

    #[test]
    fn the_probes_use_no_resource_attribute_except_the_pod_uid() {
        let resources = sums_probes();
        assert!(resources[0].resource.is_none());
        let attributes: Vec<&Vec<KeyValue>> = resources[1..]
            .iter()
            .map(|resource| &resource.resource.as_ref().unwrap().attributes)
            .collect();
        assert!(attributes
            .iter()
            .all(|attributes| attributes.len() == 1 && attributes[0].key == "k8s.pod.uid"));
    }

    #[test]
    fn no_name_of_the_as_type_request_is_a_prefix_of_another() {
        let request = ExportMetricsServiceRequest::decode(as_type_rate_fixture().as_slice()).unwrap();
        let names: Vec<String> = metrics_of(&request.resource_metrics)
            .into_iter()
            .map(|(_, metric)| metric.name.clone())
            .collect();
        assert!(names
            .iter()
            .all(|name| name == "otlp.rate.sum" || name.starts_with("otlpprobe.astype.")));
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
    fn each_as_type_probe_has_the_attribute_once_on_its_points_or_on_its_resource_and_not_both() {
        let count = |attributes: &[KeyValue]| {
            attributes
                .iter()
                .filter(|key| key.key == "datadog.metric.as_type")
                .count()
        };
        let mut on_resources = 0;
        for resource in as_type_probes() {
            let on_resource = resource
                .resource
                .as_ref()
                .map_or(0, |resource| count(&resource.attributes));
            on_resources += on_resource;
            for metric in &resource.scope_metrics[0].metrics {
                let points = match &metric.data {
                    Some(Data::Sum(sum)) => &sum.data_points,
                    Some(Data::Gauge(Gauge { data_points })) => data_points,
                    other => panic!("{} has no number points: {other:?}", metric.name),
                };
                for point in points {
                    assert_eq!(on_resource + count(&point.attributes), 1, "{}", metric.name);
                }
            }
        }
        assert!(on_resources > 0, "a probe has the attribute on its resource");
    }
}
