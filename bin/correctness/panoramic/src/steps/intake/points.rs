//! The classes of the points of the metrics that an intake holds.
//!
//! The mock intake keeps a NaN or an infinite point value as an `f64`, and a step decodes it back to the same value.
//! A step that reads points by class looks at the decoded value of each point: a number is finite, and NaN, positive
//! infinity and negative infinity are each their own non-finite value.
//!
//! A case that does not expect a non-finite value must still fail when one arrives. So a step reads non-finite values
//! only if its case asks for them with `points`. Without `points`, a step errors when it decodes a non-finite value in
//! any metric of the intake, see [`first_non_finite`].
//!
//! A sketch is not a scalar point: a NaN or an infinity in its summary does not make it non-finite.

use std::collections::BTreeSet;
use std::fmt;

use serde::Deserialize;
use stele::{Metric, MetricValue};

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

impl Kind {
    fn of(value: f64) -> Self {
        if value.is_nan() {
            Self::Nan
        } else if value == f64::INFINITY {
            Self::PositiveInfinity
        } else if value == f64::NEG_INFINITY {
            Self::NegativeInfinity
        } else {
            Self::Finite
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Finite => "finite",
            Self::Nan => "NaN",
            Self::PositiveInfinity => "positive infinity",
            Self::NegativeInfinity => "negative infinity",
        })
    }
}

/// The value of a scalar point, or `None` for a sketch.
fn scalar(value: &MetricValue) -> Option<f64> {
    match value {
        MetricValue::Count { value } | MetricValue::Rate { value, .. } | MetricValue::Gauge { value } => Some(*value),
        MetricValue::Sketch { .. } => None,
    }
}

/// Whether `value` is a scalar point whose value is not finite.
fn is_non_finite(value: &MetricValue) -> bool {
    scalar(value).is_some_and(|value| !value.is_finite())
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

    /// The name of the class as it describes data points in a message, such as `non-finite`.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Finite => "finite",
            Self::NonFinite => "non-finite",
            Self::Nan => "NaN",
            Self::PositiveInfinity => "positive-infinity",
            Self::NegativeInfinity => "negative-infinity",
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

    /// Counts the points of this class in the metrics of `metrics` whose name starts with `prefix`.
    ///
    /// # Errors
    ///
    /// Returns an error if a selected metric has a point that is a sketch.
    pub(crate) fn count_in(self, metrics: &[Metric], prefix: &str) -> Result<u64, String> {
        let mut count = 0;
        for metric in metrics {
            let name = metric.context().name();
            if !name.starts_with(prefix) {
                continue;
            }
            for (_, value) in metric.values() {
                let value = scalar(value).ok_or_else(|| sketch_error(name))?;
                count += u64::from(self.admits(Kind::of(value)));
            }
        }
        Ok(count)
    }
}

/// A point of a metric whose value is not finite.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct NonFinite {
    name: String,
    kind: Kind,
}

impl NonFinite {
    /// Names the metric and the value of the point, such as `the metric 'app.count' has a point whose value is NaN`.
    pub(crate) fn point(&self) -> String {
        format!("the metric '{}' has a point whose value is {}", self.name, self.kind)
    }
}

impl fmt::Display for NonFinite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}, and a step without `points` reads finite values only. Set `points` on a step that reads an intake \
             that is known to hold one",
            self.point()
        )
    }
}

/// Finds the first point of `metrics` whose value is not finite. A step without `points`, or a `compare` step without
/// `allow_non_finite`, errors on it.
pub(crate) fn first_non_finite<'a>(metrics: impl IntoIterator<Item = &'a Metric>) -> Option<NonFinite> {
    metrics.into_iter().find_map(|metric| {
        let kind = metric
            .values()
            .iter()
            .filter_map(|(_, value)| scalar(value).map(Kind::of))
            .find(|kind| *kind != Kind::Finite)?;
        Some(NonFinite {
            name: metric.context().name().to_string(),
            kind,
        })
    })
}

/// What a read of the metrics of a dump left of them.
#[derive(Debug)]
pub(crate) struct Selected {
    /// The metrics named as the read asked.
    pub(crate) metrics: Vec<Metric>,
    /// The names of the other metrics.
    pub(crate) other_names: BTreeSet<String>,
    /// How many non-finite points the read left out of the metrics.
    pub(crate) left_out: usize,
}

impl Selected {
    /// Selects the metrics named `name` from `metrics`, and lists the names of the others.
    pub(crate) fn by_name(metrics: Vec<Metric>, name: &str) -> Self {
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

    /// Leaves the points whose value is not finite out of the selected metrics, and leaves out a metric with no other
    /// point. A sketch stays.
    pub(crate) fn finite(mut self) -> Self {
        for metric in &mut self.metrics {
            let before = metric.values().len();
            metric.retain_values(|value| !is_non_finite(value));
            self.left_out += before - metric.values().len();
        }
        self.metrics.retain(|metric| !metric.values().is_empty());
        self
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
    use super::*;
    use crate::steps::intake::fixtures::{count, gauge, metric, rate, sketch};

    /// Every class of scalar points.
    const SCALAR: [Points; 5] = [
        Points::Finite,
        Points::NonFinite,
        Points::Nan,
        Points::PositiveInfinity,
        Points::NegativeInfinity,
    ];

    /// A metric with one sketch point whose average is `avg`.
    fn sketch_metric(name: &str, avg: f64) -> Metric {
        metric(name, &[], &[sketch(avg)])
    }

    #[test]
    fn a_class_counts_the_points_of_the_selected_metrics_by_their_value() {
        let metrics = [
            metric("fx.mixed", &[], &[count(1.0), rate(f64::NAN), count(2.0)]),
            metric(
                "fx.infinite",
                &[],
                &[gauge(f64::INFINITY), gauge(f64::NEG_INFINITY), gauge(f64::INFINITY)],
            ),
            metric("fx.finite", &[], &[gauge(3.0)]),
            // A point of a metric that the prefix does not select does not count, whatever its value.
            metric("other", &[], &[gauge(f64::NAN), gauge(4.0)]),
            // Neither does a sketch that the prefix does not select.
            sketch_metric("other.sketch", f64::NAN),
        ];

        let counted = |points: Points, prefix: &str| points.count_in(&metrics, prefix).unwrap();

        assert_eq!(counted(Points::Finite, "fx."), 3);
        assert_eq!(counted(Points::NonFinite, "fx."), 4);
        assert_eq!(counted(Points::NonFinite, "fx.mixed"), 1);
        assert_eq!(counted(Points::Nan, "fx."), 1);
        assert_eq!(counted(Points::PositiveInfinity, "fx."), 2);
        assert_eq!(counted(Points::NegativeInfinity, "fx."), 1);
        assert_eq!(counted(Points::Finite, "absent."), 0);
    }

    #[test]
    fn a_selected_sketch_is_an_error_for_every_class() {
        let metrics = [sketch_metric("fx.sketch", 1.0)];

        for points in SCALAR {
            let error = points.count_in(&metrics, "fx.").unwrap_err();
            assert!(error.contains("the metric 'fx.sketch' holds a sketch"), "{}", error);
        }
    }

    #[test]
    fn the_first_non_finite_point_names_its_metric_and_its_value() {
        for (value, kind, text) in [
            (f64::NAN, Kind::Nan, "NaN"),
            (f64::INFINITY, Kind::PositiveInfinity, "positive infinity"),
            (f64::NEG_INFINITY, Kind::NegativeInfinity, "negative infinity"),
        ] {
            let metrics = [
                metric("fx.finite", &[], &[gauge(1.0)]),
                metric("fx.other", &[], &[count(2.0), count(value)]),
            ];
            let found = first_non_finite(&metrics).unwrap();
            assert_eq!(
                found,
                NonFinite {
                    name: "fx.other".to_string(),
                    kind
                }
            );
            let message = found.to_string();
            assert!(
                message.contains(&format!("the metric 'fx.other' has a point whose value is {},", text)),
                "{}",
                message
            );
        }
    }

    #[test]
    fn a_sketch_with_a_non_finite_summary_is_not_a_non_finite_point() {
        let metrics = [
            sketch_metric("fx.sketch", f64::NAN),
            metric("fx.finite", &[], &[gauge(1.0)]),
        ];

        assert_eq!(first_non_finite(&metrics), None);
    }

    #[test]
    fn a_selection_by_name_keeps_the_metrics_of_that_name_and_lists_the_others() {
        let metrics = vec![
            metric("fx.a", &["env:x"], &[gauge(1.0)]),
            metric("fx.b", &[], &[gauge(f64::NAN)]),
            metric("fx.a", &[], &[gauge(2.0)]),
        ];

        let selected = Selected::by_name(metrics, "fx.a");

        assert_eq!(selected.metrics.len(), 2);
        assert!(selected.metrics.iter().all(|metric| metric.context().name() == "fx.a"));
        assert_eq!(selected.other_names, BTreeSet::from(["fx.b".to_string()]));
        assert_eq!(selected.left_out, 0);
    }

    #[test]
    fn the_finite_points_of_a_selection_leave_out_the_non_finite_points_and_keep_a_sketch() {
        let metrics = vec![
            metric(
                "fx.a",
                &[],
                &[
                    gauge(1.0),
                    gauge(f64::NAN),
                    gauge(f64::INFINITY),
                    gauge(f64::NEG_INFINITY),
                ],
            ),
            // A metric with only non-finite points is left out as a whole.
            metric("fx.a", &["env:x"], &[gauge(f64::INFINITY)]),
            sketch_metric("fx.a", f64::INFINITY),
        ];

        let selected = Selected::by_name(metrics, "fx.a").finite();

        assert_eq!(selected.left_out, 4);
        assert_eq!(selected.metrics.len(), 2);
        assert_eq!(selected.metrics[0].values().len(), 1);
        assert!(matches!(selected.metrics[1].values()[0].1, MetricValue::Sketch { .. }));
        assert!(selected.other_names.is_empty());
    }
}
