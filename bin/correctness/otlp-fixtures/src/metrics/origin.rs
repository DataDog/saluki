//! The fixture of the `otlp-metrics-origin*` cases: metrics that get their origin metadata from their instrumentation
//! scope.

use otlp_protos::opentelemetry::proto::{
    common::v1::InstrumentationScope,
    metrics::v1::{
        exponential_histogram_data_point::Buckets, AggregationTemporality, ExponentialHistogramDataPoint, Metric,
        NumberDataPoint, ResourceMetrics, ScopeMetrics,
    },
};

use super::{
    delta_histogram, gauge, histograms::exponential_histogram, monotonic_sum, point, point_time, request,
    NOV_2023_NANOS,
};

/// The start of the scope name of each receiver of the OpenTelemetry Collector.
const RECEIVER_PREFIX: &str = "github.com/open-telemetry/opentelemetry-collector-contrib/receiver/";

fn name(probe: &str) -> String {
    format!("otlpprobe.origin.{}", probe)
}

/// A scope with the name `scope_name`, or no scope at all, that holds `metric`.
fn scoped(scope_name: Option<&str>, metric: Metric) -> ScopeMetrics {
    ScopeMetrics {
        scope: scope_name.map(|name| InstrumentationScope {
            name: name.to_string(),
            ..Default::default()
        }),
        metrics: vec![metric],
        ..Default::default()
    }
}

/// `metric` in a scope whose name is `path` after `RECEIVER_PREFIX`.
fn from_receiver(path: &str, metric: Metric) -> ScopeMetrics {
    scoped(Some(&format!("{}{}", RECEIVER_PREFIX, path)), metric)
}

/// A gauge of value 1 at the time of point `number`.
fn gauge_at(probe: &str, number: u64) -> Metric {
    gauge(&name(probe), vec![point(point_time(number), 1.0, vec![])])
}

/// A cumulative monotonic sum with one point of `value` at the time of point `number`.
fn cumulative_at(number: u64, value: f64) -> Metric {
    let data_point = NumberDataPoint {
        start_time_unix_nano: NOV_2023_NANOS,
        ..point(point_time(number), value, vec![])
    };
    monotonic_sum(
        &name("series.cumulative"),
        AggregationTemporality::Cumulative,
        vec![data_point],
    )
}

/// One resource without attributes, with one metric in each scope. The scopes that name a receiver give the service
/// number of that receiver, and every other scope gives the service 0. The product is 19 and the category is 0 for all.
///
/// - `series.known` and `series.subscope`: `hostmetricsreceiver`, and a package below it. Both give 224.
/// - `series.podman`: `podmanreceiver`, 521. Its number is not next to the numbers of the other receivers.
/// - `series.count`, a delta sum: `kubeletstatsreceiver`, 229.
/// - `series.unlisted`, `series.bare_prefix`, `series.no_prefix`, `series.empty` and `series.absent`: a receiver that
///   has no number, the prefix alone, a known receiver after another prefix, an empty scope name, and no scope. All
///   give 0.
/// - `series.shared`: one gauge at two times, from `hostmetricsreceiver`, 224, and from `redisreceiver`, 240.
/// - `series.cumulative`: one cumulative sum, 10 from `hostmetricsreceiver` and then 15 from `redisreceiver`. Each side
///   reports the difference 5 only, with the service 240 of the scope that completes it.
/// - `sketch.explicit`, a delta histogram: `prometheusreceiver`, 238.
/// - `sketch.exponential`, a delta exponential histogram: `statsdreceiver`, 248.
///
/// So each side sends 12 points of `series.*` and 2 points of `sketch.*`, in 13 series. A case must turn off the tags of
/// the scope. With them, the two scopes of `series.shared` and of `series.cumulative` send separate series.
pub fn origin_fixture() -> Vec<u8> {
    let count = monotonic_sum(
        &name("series.count"),
        AggregationTemporality::Delta,
        vec![point(point_time(1), 5.0, vec![])],
    );
    let exponential = exponential_histogram(
        &name("sketch.exponential"),
        ExponentialHistogramDataPoint {
            start_time_unix_nano: NOV_2023_NANOS,
            time_unix_nano: point_time(1),
            count: 3,
            sum: Some(7.5),
            positive: Some(Buckets {
                offset: 0,
                bucket_counts: vec![1, 2],
            }),
            ..Default::default()
        },
    );

    request(vec![ResourceMetrics {
        scope_metrics: vec![
            from_receiver("hostmetricsreceiver", gauge_at("series.known", 1)),
            from_receiver("hostmetricsreceiver/disk", gauge_at("series.subscope", 1)),
            from_receiver("podmanreceiver", gauge_at("series.podman", 1)),
            from_receiver("kubeletstatsreceiver", count),
            from_receiver("notareceiver", gauge_at("series.unlisted", 1)),
            from_receiver("", gauge_at("series.bare_prefix", 1)),
            scoped(Some("otelcol/kubeletstatsreceiver"), gauge_at("series.no_prefix", 1)),
            scoped(Some(""), gauge_at("series.empty", 1)),
            scoped(None, gauge_at("series.absent", 1)),
            from_receiver("hostmetricsreceiver", gauge_at("series.shared", 1)),
            from_receiver("redisreceiver", gauge_at("series.shared", 2)),
            from_receiver("hostmetricsreceiver", cumulative_at(1, 10.0)),
            from_receiver("redisreceiver", cumulative_at(2, 15.0)),
            from_receiver(
                "prometheusreceiver",
                delta_histogram(&name("sketch.explicit"), NOV_2023_NANOS, point_time(1)),
            ),
            from_receiver("statsdreceiver", exponential),
        ],
        ..Default::default()
    }])
}
