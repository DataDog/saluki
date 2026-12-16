//! Metric fixtures shared by the tests of the code that reads a dump.

use serde_json::{json, Value};
use stele::{Metric, MetricValue};

/// A point value as the mock intake writes it, so a value that is not finite is a string.
fn written(value: MetricValue) -> Value {
    serde_json::to_value(value).expect("a metric value should serialize")
}

pub(crate) fn count(value: f64) -> Value {
    written(MetricValue::Count { value })
}

pub(crate) fn rate(value: f64) -> Value {
    written(MetricValue::Rate { interval: 10, value })
}

pub(crate) fn gauge(value: f64) -> Value {
    written(MetricValue::Gauge { value })
}

/// A sketch point with one observation and the average `avg`, as the mock intake writes it.
pub(crate) fn sketch(avg: f64) -> Value {
    sketch_of(1, &[(1, 1)], avg)
}

/// A sketch point with the count `count`, the bins `bins` as keys and populations, and the average `avg`, as the mock
/// intake writes it.
pub(crate) fn sketch_of(count: u64, bins: &[(i16, u32)], avg: f64) -> Value {
    let bins: Vec<Value> = bins.iter().map(|(k, n)| json!({"k": k, "n": n})).collect();
    json!({"mtype": "Sketch", "sketch": {
        "bins": bins, "count": count, "min": 1.0, "max": 1.0, "sum": 1.0, "avg": gauge(avg)["value"],
    }})
}

/// A sketch point with one observation and the summary `min`, `max`, `sum` and `avg`, as the mock intake writes it.
pub(crate) fn sketch_with_summary(min: f64, max: f64, sum: f64, avg: f64) -> Value {
    json!({"mtype": "Sketch", "sketch": {
        "bins": [{"k": 1, "n": 1}], "count": 1, "min": gauge(min)["value"], "max": gauge(max)["value"],
        "sum": gauge(sum)["value"], "avg": gauge(avg)["value"],
    }})
}

/// Builds a dump entry as JSON, its values stamped in order starting at zero.
pub(crate) fn metric_json(name: &str, tags: &[&str], values: &[Value]) -> Value {
    json!({
        "context": {
            "name": name,
            "tags": tags,
        },
        "values": values
            .iter()
            .enumerate()
            .map(|(idx, value)| json!([idx as u64, value]))
            .collect::<Vec<_>>(),
    })
}

pub(crate) fn metric(name: &str, tags: &[&str], values: &[Value]) -> Metric {
    serde_json::from_value(metric_json(name, tags, values)).expect("metric should deserialize")
}
