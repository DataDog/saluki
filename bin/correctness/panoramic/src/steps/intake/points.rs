//! The narrow read of metrics: a step selects the items of an intake's answer before it decodes them, and reads the JSON
//! value of each point.
//!
//! The mock intake keeps a NaN or an infinite point value as an `f64`, and writes it as the string `"NaN"`,
//! `"Infinity"` or `"-Infinity"`. The metric types of `stele` decode a number only, so decoding a whole answer into them
//! fails on the first such string, even if the step selects only finite siblings. A narrow read decodes only the
//! selected items, and only as far as the step needs:
//!
//! - A step that reads the points by class reads the JSON value of each point of a selected item: a number is finite,
//!   and each of the three strings is its own non-finite value. It reads nothing else of the item.
//! - A step that checks a value decodes the selected items as metrics, after it leaves out their non-finite points.
//!
//! A step reads narrow only if its case asks for it with `points`. Without `points`, a step decodes the whole answer, so
//! a non-finite value anywhere in it is an error.
//!
//! A response that is not what the mock intake writes is an error, not a point of a class: a missing name, a missing
//! value, a value that is neither a number nor one of the three strings, or a request that failed.

use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::Value;
use stele::{non_finite, Metric};

/// Which data points of the selected metrics a step reads.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Points {
    /// The points whose value is a number.
    Finite,
    /// The points whose value is NaN or an infinity.
    NonFinite,
    /// The points whose value is NaN.
    Nan,
    /// The points whose value is positive infinity.
    PositiveInfinity,
    /// The points whose value is negative infinity.
    NegativeInfinity,
}

/// The kind of the value of a scalar point.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Finite,
    Nan,
    PositiveInfinity,
    NegativeInfinity,
}

/// A point of a selected metric.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Shape {
    Scalar(Kind),
    Sketch,
}

impl Points {
    /// The name of the class, as a case writes it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Finite => "finite",
            Self::NonFinite => "non_finite",
            Self::Nan => "nan",
            Self::PositiveInfinity => "positive_infinity",
            Self::NegativeInfinity => "negative_infinity",
        }
    }

    /// The other classes that hold every point of this class.
    pub(crate) fn wider(self) -> &'static [Points] {
        match self {
            Self::Nan | Self::PositiveInfinity | Self::NegativeInfinity => &[Self::NonFinite],
            Self::Finite | Self::NonFinite => &[],
        }
    }

    fn admits(self, kind: Kind) -> bool {
        match self {
            Self::Finite => kind == Kind::Finite,
            Self::NonFinite => kind != Kind::Finite,
            Self::Nan => kind == Kind::Nan,
            Self::PositiveInfinity => kind == Kind::PositiveInfinity,
            Self::NegativeInfinity => kind == Kind::NegativeInfinity,
        }
    }

    /// Counts the points of this class in the items of `items` whose metric name starts with `prefix`.
    ///
    /// # Errors
    ///
    /// Returns an error if an item has no name, or a selected item has no list of points, a point that is a sketch or
    /// has no value, or a point whose value is not what the mock intake writes.
    pub(crate) fn count_in(self, items: &[Value], prefix: &str) -> Result<u64, String> {
        let mut count = 0;
        for item in items {
            let name = item_name(item)?;
            if !name.starts_with(prefix) {
                continue;
            }
            for point in points_of(item, name)? {
                match shape(point, name)? {
                    Shape::Scalar(kind) => count += u64::from(self.admits(kind)),
                    Shape::Sketch => return Err(sketch_error(name)),
                }
            }
        }
        Ok(count)
    }
}

/// What a read of the metrics of a dump left of them.
#[derive(Debug)]
pub(crate) struct Selected {
    /// The metrics named as the read asked, decoded.
    pub(crate) metrics: Vec<Metric>,
    /// The names of the other metrics.
    pub(crate) other_names: BTreeSet<String>,
    /// How many non-finite points the read left out of the metrics.
    pub(crate) left_out: usize,
}

impl Selected {
    /// Selects the metrics named `name` from metrics that a read of the whole dump decoded, and lists the names of the
    /// others.
    pub(crate) fn from_decoded(metrics: Vec<Metric>, name: &str) -> Self {
        let mut selected = Self {
            metrics: Vec::new(),
            other_names: BTreeSet::new(),
            left_out: 0,
        };
        for metric in metrics {
            if metric.context().name() == name {
                selected.metrics.push(metric);
            } else {
                selected.other_names.insert(metric.context().name().to_string());
            }
        }
        selected
    }
}

/// Decodes the metrics named `name` in the `metrics` list of `dump`, and lists the names of the others.
///
/// A point whose value is not finite is left out, and a metric with no other point is left out too.
///
/// # Errors
///
/// Returns an error if the dump has no list of metrics, a metric has no name, a metric named `name` does not decode, or
/// a point of one has a value that is not what the mock intake writes, or is a sketch.
pub(crate) fn select_by_name(dump: &Value, name: &str) -> Result<Selected, String> {
    let items = dump
        .get("metrics")
        .and_then(Value::as_array)
        .ok_or_else(|| "the dump has no list `metrics`".to_string())?;
    let mut selected = Selected {
        metrics: Vec::new(),
        other_names: BTreeSet::new(),
        left_out: 0,
    };
    for item in items {
        let item_name = item_name(item)?;
        if item_name != name {
            selected.other_names.insert(item_name.to_string());
            continue;
        }
        let mut item = item.clone();
        let mut kept = Vec::new();
        for point in points_of(&item, name)? {
            match shape(point, name)? {
                Shape::Scalar(Kind::Finite) => kept.push(point.clone()),
                Shape::Scalar(_) => selected.left_out += 1,
                Shape::Sketch => return Err(sketch_error(name)),
            }
        }
        if kept.is_empty() {
            continue;
        }
        item["values"] = Value::Array(kept);
        let metric =
            serde_json::from_value(item).map_err(|e| format!("the metric '{}' does not decode: {}", name, e))?;
        selected.metrics.push(metric);
    }
    Ok(selected)
}

fn item_name(item: &Value) -> Result<&str, String> {
    item.pointer("/context/name")
        .and_then(Value::as_str)
        .ok_or_else(|| "a metric has no name at `context.name`".to_string())
}

fn points_of<'a>(item: &'a Value, name: &str) -> Result<&'a [Value], String> {
    item.get("values")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| format!("the metric '{}' has no list of points at `values`", name))
}

/// Reads the shape of a point, which the mock intake writes as `[timestamp, {"mtype": ..., "value": ...}]`.
fn shape(point: &Value, name: &str) -> Result<Shape, String> {
    let value = point
        .get(1)
        .filter(|value| value.is_object())
        .ok_or_else(|| format!("a point of the metric '{}' is not a timestamp and a value", name))?;
    match value.get("value") {
        Some(Value::Number(_)) => Ok(Shape::Scalar(Kind::Finite)),
        Some(Value::String(text)) if text == non_finite::NAN => Ok(Shape::Scalar(Kind::Nan)),
        Some(Value::String(text)) if text == non_finite::INFINITY => Ok(Shape::Scalar(Kind::PositiveInfinity)),
        Some(Value::String(text)) if text == non_finite::NEG_INFINITY => Ok(Shape::Scalar(Kind::NegativeInfinity)),
        Some(other) => Err(format!(
            "a point of the metric '{}' has the value {}, which is neither a number nor \"{}\", \"{}\" or \"{}\"",
            name,
            other,
            non_finite::NAN,
            non_finite::INFINITY,
            non_finite::NEG_INFINITY
        )),
        None if value.get("mtype").and_then(Value::as_str) == Some("Sketch") => Ok(Shape::Sketch),
        None => Err(format!("a point of the metric '{}' has no `value`", name)),
    }
}

fn sketch_error(name: &str) -> String {
    format!(
        "the metric '{}' holds a sketch, which has no scalar value: a step that reads points by class selects scalar \
         metrics only",
        name
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::steps::intake::fixtures::{count, gauge, metric_json};

    /// Every class of scalar points.
    const SCALAR: [Points; 5] = [
        Points::Finite,
        Points::NonFinite,
        Points::Nan,
        Points::PositiveInfinity,
        Points::NegativeInfinity,
    ];

    fn sketch() -> Value {
        json!({"mtype": "Sketch", "sketch": {"bins": [], "min": null}})
    }

    fn dump(items: Vec<Value>) -> Value {
        json!({"metrics": items})
    }

    #[test]
    fn a_class_counts_the_points_of_the_selected_items_by_their_value() {
        let items = [
            metric_json("fx.mixed", &[], &[count(1.0), gauge(f64::NAN), count(2.0)]),
            metric_json(
                "fx.infinite",
                &[],
                &[gauge(f64::INFINITY), gauge(f64::NEG_INFINITY), gauge(f64::INFINITY)],
            ),
            metric_json("fx.finite", &[], &[gauge(3.0)]),
            // A point of a metric that the prefix does not select does not count, whatever its value.
            metric_json("other", &[], &[gauge(f64::NAN), gauge(4.0)]),
        ];

        let counted = |points: Points, prefix: &str| points.count_in(&items, prefix).unwrap();

        assert_eq!(counted(Points::Finite, "fx."), 3);
        assert_eq!(counted(Points::NonFinite, "fx."), 4);
        assert_eq!(counted(Points::NonFinite, "fx.mixed"), 1);
        assert_eq!(counted(Points::Nan, "fx."), 1);
        assert_eq!(counted(Points::PositiveInfinity, "fx."), 2);
        assert_eq!(counted(Points::NegativeInfinity, "fx."), 1);
        assert_eq!(counted(Points::Finite, "absent."), 0);
    }

    #[test]
    fn a_non_finite_value_in_an_unselected_item_does_not_fail_the_read_of_a_selected_one() {
        let items = [
            metric_json("unrelated", &[], &[gauge(f64::NAN)]),
            // An unselected sketch with a null summary does not fail the read either.
            json!({"context": {"name": "unrelated.sketch", "tags": []}, "values": [[0, sketch()]]}),
            metric_json("fx.count", &[], &[count(2.0)]),
        ];

        for points in SCALAR {
            assert!(points.count_in(&items, "fx.").is_ok());
        }
        assert_eq!(Points::Finite.count_in(&items, "fx.").unwrap(), 1);
    }

    #[test]
    fn an_item_that_is_not_what_the_intake_writes_is_an_error_and_not_a_point_of_a_class() {
        let valid = metric_json("fx.count", &[], &[count(1.0)]);
        let cases = [
            (
                json!({"context": {"tags": []}, "values": []}),
                "a metric has no name at `context.name`",
            ),
            (
                json!({"context": {"name": "fx.a", "tags": []}}),
                "the metric 'fx.a' has no list of points at `values`",
            ),
            (
                json!({"context": {"name": "fx.a", "tags": []}, "values": [[0, {"mtype": "Gauge"}]]}),
                "a point of the metric 'fx.a' has no `value`",
            ),
            (
                json!({"context": {"name": "fx.a", "tags": []}, "values": [[0, {"mtype": "Gauge", "value": null}]]}),
                "a point of the metric 'fx.a' has the value null, which is neither a number nor \"NaN\", \"Infinity\" \
                 or \"-Infinity\"",
            ),
            (
                json!({"context": {"name": "fx.a", "tags": []}, "values": [[0, {"mtype": "Gauge", "value": "nan"}]]}),
                "a point of the metric 'fx.a' has the value \"nan\", which is neither a number nor",
            ),
            (
                json!({"context": {"name": "fx.a", "tags": []}, "values": [0]}),
                "a point of the metric 'fx.a' is not a timestamp and a value",
            ),
        ];
        for (item, message) in cases {
            for points in SCALAR {
                let error = points.count_in(&[valid.clone(), item.clone()], "fx.").unwrap_err();
                assert!(error.contains(message), "'{}' is not in: {}", message, error);
            }
        }
    }

    #[test]
    fn a_selected_sketch_is_an_error_for_every_class() {
        let items = [json!({"context": {"name": "fx.sketch", "tags": []}, "values": [[0, sketch()]]})];

        for points in SCALAR {
            let error = points.count_in(&items, "fx.").unwrap_err();
            assert!(error.contains("the metric 'fx.sketch' holds a sketch"), "{}", error);
        }
    }

    #[test]
    fn a_selection_by_name_decodes_only_the_metrics_of_that_name() {
        let dump = dump(vec![
            metric_json("fx.a", &["env:x"], &[gauge(1.0)]),
            // A non-finite value in another metric does not fail the selection.
            metric_json("fx.b", &[], &[gauge(f64::NAN)]),
            metric_json("fx.a", &[], &[gauge(2.0)]),
        ]);

        let selected = select_by_name(&dump, "fx.a").unwrap();

        assert_eq!(selected.metrics.len(), 2);
        assert!(selected.metrics.iter().all(|metric| metric.context().name() == "fx.a"));
        assert_eq!(selected.other_names, BTreeSet::from(["fx.b".to_string()]));
        assert_eq!(selected.left_out, 0);
    }

    #[test]
    fn a_selection_by_name_leaves_out_the_non_finite_points_of_a_selected_metric() {
        let dump = dump(vec![metric_json(
            "fx.a",
            &[],
            &[
                gauge(1.0),
                gauge(f64::NAN),
                gauge(f64::INFINITY),
                gauge(f64::NEG_INFINITY),
            ],
        )]);

        let selected = select_by_name(&dump, "fx.a").unwrap();

        assert_eq!(selected.left_out, 3);
        assert_eq!(selected.metrics.len(), 1);
        assert_eq!(selected.metrics[0].values().len(), 1);
    }

    #[test]
    fn a_selection_by_name_leaves_out_a_metric_with_no_finite_point_and_keeps_the_other_entries() {
        let dump = dump(vec![
            metric_json("fx.a", &[], &[gauge(f64::INFINITY)]),
            metric_json("fx.a", &[], &[gauge(5.0)]),
        ]);

        let selected = select_by_name(&dump, "fx.a").unwrap();

        assert_eq!(selected.left_out, 1);
        assert_eq!(selected.metrics.len(), 1);
        assert!(selected.other_names.is_empty());
    }

    #[test]
    fn a_selected_sketch_is_an_error_in_a_selection_by_name() {
        let dump = dump(vec![json!({
            "context": {"name": "fx.sketch", "tags": []},
            "values": [[0, {"mtype": "Sketch", "sketch": {
                "bins": [], "count": 0, "min": 1.0, "max": 1.0, "sum": 0.0, "avg": 0.0,
            }}]],
        })]);

        let error = select_by_name(&dump, "fx.sketch").unwrap_err();
        assert!(error.contains("the metric 'fx.sketch' holds a sketch"), "{}", error);
    }

    #[test]
    fn a_dump_that_is_not_what_the_intake_writes_is_an_error() {
        assert!(select_by_name(&json!({}), "fx.a")
            .unwrap_err()
            .contains("no list `metrics`"));
        assert!(select_by_name(&json!({"metrics": [{"values": []}]}), "fx.a")
            .unwrap_err()
            .contains("has no name"));
        let undecodable = json!({"metrics": [{"context": {"name": "fx.a", "tags": []}, "values": [[0, {"mtype": "Nope", "value": 1.0}]]}]});
        assert!(select_by_name(&undecodable, "fx.a")
            .unwrap_err()
            .contains("the metric 'fx.a' does not decode"));
    }

    #[test]
    fn metrics_that_a_whole_dump_decoded_split_into_the_selected_name_and_the_names_of_the_others() {
        let metrics = vec![
            serde_json::from_value(metric_json("fx.a", &["env:x"], &[gauge(1.0)])).unwrap(),
            serde_json::from_value(metric_json("fx.b", &[], &[gauge(2.0)])).unwrap(),
            serde_json::from_value(metric_json("fx.a", &[], &[gauge(3.0)])).unwrap(),
        ];

        let selected = Selected::from_decoded(metrics, "fx.a");

        assert_eq!(selected.metrics.len(), 2);
        assert_eq!(selected.other_names, BTreeSet::from(["fx.b".to_string()]));
        assert_eq!(selected.left_out, 0);
    }
}
