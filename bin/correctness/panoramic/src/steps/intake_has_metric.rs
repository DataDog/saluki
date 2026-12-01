//! `intake_has_metric`: an intake holds a metric that meets every criterion.
//!
//! A metric context is a metric name plus its normalized tag set, with the host as a `host:` tag. Each poll
//! normalizes what the intake's `dump` holds per metric context and type, so a value split across flushes is compared
//! as its total. The step passes once one metric context meets every criterion by itself; contexts are never combined.
//!
//! The step decodes the whole `dump` of the intake. The mock intake writes a NaN or an infinite point value as the
//! string `"NaN"`, `"Infinity"` or `"-Infinity"`, and a whole dump decodes every value as a number, so a non-finite
//! point in any metric of the intake is an error. A dump that does not decode makes the step error at once, because a
//! later dump holds the same data. A dump that does not arrive does not: the step tries again until `timeout`.
//!
//! To check the finite points of a metric on an intake that holds non-finite points, set `points: finite`. The step then
//! decodes only the metrics that have the name of the criterion, so a metric with another name cannot fail it. It leaves
//! the non-finite points of the selected metrics out before it normalizes them. A selected metric that is a sketch, or
//! that has a point value of another kind, is still an error:
//!
//! ```yaml
//! - step: intake_has_metric
//!   on: intake-agent
//!   name: app.overflow
//!   metric_type: count
//!   value: 5.0e307
//!   points: finite
//!   timeout: 2m
//! ```
//!
//! The options of the step:
//!
//! - `on`: the intake participant.
//! - `name`, `metric_type`, `value`, `tags` and `tags_match`: the criteria. Only `name` is required.
//! - `points`: only `finite`. Reads only the metrics that have the name of the criterion, and leaves out the points
//!   whose value is not finite. A selected sketch is an error with it.
//! - `timeout`: how long to wait for a metric that meets the criteria.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::time::{sleep_until, Instant};

use super::intake::metrics::{get_formatted_metric_value, MetricType, NormalizationFailure, NormalizedMetrics};
use super::intake::points::{select_by_name, Points, Selected};
use super::intake::{CollectedData, MetricCriteria, TagMatch};
use super::stopped;
use crate::core::case::Timeout;
use crate::core::handle::HandleError;
use crate::core::probe::{POLL_INTERVAL, PROBE_TIMEOUT};
use crate::core::record::StepStatus;
use crate::core::step::{Need, Step, StepContext, StepFactory, StepFields, StepReport};

/// The operation the step calls on its participant.
const DUMP: &str = "dump";

/// Most metric contexts with the expected name, and most other metric names, a failure message lists.
const MAX_LISTED: usize = 10;

pub(super) struct IntakeHasMetricFactory;

impl StepFactory for IntakeHasMetricFactory {
    fn name(&self) -> &'static str {
        "intake_has_metric"
    }

    fn build(&self, fields: &StepFields) -> Result<Box<dyn Step>, String> {
        let fields: Fields = fields.decode()?;
        if let Some(points) = fields.points.filter(|points| *points != Points::Finite) {
            return Err(format!(
                "'points: {}' is not an option here: a value criterion never meets a point that is not finite, so the only \
                 option is 'points: finite'",
                points.name()
            ));
        }
        let criteria = MetricCriteria::new(
            fields.name,
            fields.tags,
            fields.tags_match,
            fields.metric_type,
            fields.value,
        )?;
        Ok(Box::new(IntakeHasMetric {
            on: fields.on,
            criteria,
            finite_only: fields.points == Some(Points::Finite),
            timeout: fields.timeout,
        }))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    on: String,
    name: String,
    #[serde(default)]
    metric_type: Option<MetricType>,
    #[serde(default)]
    value: Option<f64>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    tags_match: TagMatch,
    #[serde(default)]
    points: Option<Points>,
    timeout: Timeout,
}

/// Passes once a metric context the intake holds meets every criterion within `timeout`.
#[derive(Debug)]
struct IntakeHasMetric {
    on: String,
    criteria: MetricCriteria,
    /// Whether to read only the selected metrics, and leave out the points whose value is NaN or an infinity. Without it,
    /// the step decodes the whole dump.
    finite_only: bool,
    timeout: Timeout,
}

/// What the last successful dump held of the metrics that the step selects.
struct Snapshot {
    metrics: NormalizedMetrics,
    failures: Vec<NormalizationFailure>,
    /// The names of the metrics that the step does not select.
    other_names: BTreeSet<String>,
    /// How many points that are not finite the step left out.
    left_out: usize,
}

#[async_trait]
impl Step for IntakeHasMetric {
    fn name(&self) -> &'static str {
        "intake_has_metric"
    }

    fn needs(&self) -> Vec<Need> {
        vec![Need::Operation(self.on.clone(), DUMP.to_string())]
    }

    fn budget(&self) -> Duration {
        self.timeout.duration
    }

    async fn run(&self, cx: &StepContext<'_>) -> StepReport {
        let polled = async {
            let handle = cx.handle(&self.on)?;
            // The last dump that succeeded, normalized, and the error of the last dump if that one failed.
            let mut snapshot = None;
            let mut failed;
            loop {
                let limit = PROBE_TIMEOUT.min(cx.deadline.saturating_duration_since(Instant::now()));
                match handle.op(DUMP, json!(["metrics"]), limit).await {
                    Ok(dump) => {
                        let selected = self.select(dump).map_err(|e| {
                            HandleError::Harness(format!("the dump of '{}' does not decode: {}", self.on, e))
                        })?;
                        let (metrics, failures) = NormalizedMetrics::from_stele_metrics(&selected.metrics);
                        if self.criteria.is_met_by(&metrics) {
                            let message =
                                format!("'{}' holds a metric matching {}.", self.on, self.criteria.describe());
                            return Ok(StepReport {
                                status: StepStatus::Passed,
                                message,
                            });
                        }
                        snapshot = Some(Snapshot {
                            metrics,
                            failures,
                            other_names: selected.other_names,
                            left_out: selected.left_out,
                        });
                        failed = None;
                    }
                    Err(e) => failed = Some(e),
                }
                // A dump started just before the deadline would only time out.
                let next = Instant::now() + POLL_INTERVAL;
                if next >= cx.deadline {
                    break;
                }
                sleep_until(next).await;
            }
            let summary = format!(
                "No metric matching {} reached '{}' within {}.",
                self.criteria.describe(),
                self.on,
                self.timeout.text
            );
            match (snapshot, failed) {
                (Some(snapshot), failed) => {
                    let mut message = summary;
                    if let Some(e) = failed {
                        let _ = write!(message, "\nThe last dump failed: {}", e);
                    }
                    self.describe(&snapshot, &mut message);
                    Ok(StepReport {
                        status: StepStatus::Failed,
                        message,
                    })
                }
                (None, Some(HandleError::Harness(e))) => {
                    Err(HandleError::Harness(format!("{} No dump succeeded: {}", summary, e)))
                }
                (None, Some(HandleError::Software(e))) => {
                    Err(HandleError::Software(format!("{} No dump succeeded: {}", summary, e)))
                }
                (None, None) => Err(HandleError::Harness(format!("{} No dump completed.", summary))),
            }
        };
        polled.await.unwrap_or_else(stopped)
    }
}

impl IntakeHasMetric {
    /// Selects the metrics that have the name of the criterion from `dump`.
    ///
    /// # Errors
    ///
    /// Returns an error if the dump does not decode. A later dump holds the same data, so the error does not clear.
    fn select(&self, dump: Value) -> Result<Selected, String> {
        let name = self.criteria.name();
        if self.finite_only {
            return select_by_name(&dump, name);
        }
        let collected: CollectedData = serde_json::from_value(dump).map_err(|e| e.to_string())?;
        Ok(Selected::from_decoded(collected.metrics, name))
    }

    /// Lists, into `out`, the contexts with the expected name and why each fails, or else the other names observed.
    fn describe(&self, snapshot: &Snapshot, out: &mut String) {
        let name = self.criteria.name();
        let mut candidates: Vec<String> = snapshot
            .metrics
            .metrics()
            .iter()
            .map(|metric| {
                format!(
                    "{} ({}): {} from {} point(s); fails {}",
                    metric.context(),
                    metric.value_type(),
                    get_formatted_metric_value(metric.normalized_value()),
                    metric.raw_values().len(),
                    self.criteria
                        .mismatch(metric)
                        .map(|mismatch| self.criteria.describe_mismatch(mismatch, metric))
                        .unwrap_or_default()
                )
            })
            .chain(snapshot.failures.iter().map(|failure| {
                format!(
                    "{} ({}): fails normalization: {:#}",
                    failure.context, failure.metric_type, failure.error
                )
            }))
            .collect();
        candidates.sort();
        if snapshot.left_out > 0 {
            let _ = write!(
                out,
                "\nThe step left out {} point(s) of '{}' that are not finite.",
                snapshot.left_out, name
            );
        }
        if candidates.is_empty() {
            let listed: Vec<&str> = snapshot
                .other_names
                .iter()
                .take(MAX_LISTED)
                .map(String::as_str)
                .collect();
            let _ = write!(
                out,
                "\nNo context named '{}'. Other names ({}): {}",
                name,
                snapshot.other_names.len(),
                listed.join(", ")
            );
            return;
        }
        let _ = write!(out, "\nContexts named '{}' ({}):", name, candidates.len());
        for candidate in candidates.iter().take(MAX_LISTED) {
            let _ = write!(out, "\n  - {}", candidate);
        }
        if candidates.len() > MAX_LISTED {
            let _ = write!(out, "\n  (+{} more)", candidates.len() - MAX_LISTED);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::scripted::{observation, run, Scripted, DUMP_FILE};
    use super::*;
    use crate::steps::intake::fixtures::{count, gauge};

    const FIELDS: &str = "{on: app, name: app.count, metric_type: count, value: 3, timeout: 2s}";

    #[tokio::test(start_paused = true)]
    async fn no_matching_metric_fails_and_a_dump_that_fails_errors() {
        let other = json!({"metrics": [{
            "context": {"name": "app.count", "tags": []},
            "values": [[1, {"mtype": "Count", "value": 2.0}]],
        }]})
        .to_string();
        let holds_another = Scripted {
            files: [(DUMP_FILE, Ok(other.as_bytes().to_vec()))].into(),
            ..Scripted::default()
        };
        let report = run(&IntakeHasMetricFactory, FIELDS, &holds_another, &observation()).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(report.message.contains("fails value"), "{}", report.message);

        let unreachable = Scripted {
            files: [(
                DUMP_FILE,
                Err(HandleError::Harness("Docker refused the exec".to_string())),
            )]
            .into(),
            ..Scripted::default()
        };
        let report = run(&IntakeHasMetricFactory, FIELDS, &unreachable, &observation()).await;
        assert_eq!(report.status, StepStatus::Errored, "{}", report.message);
        assert!(report.message.contains("Docker refused the exec"), "{}", report.message);
    }

    /// A dump that has the metrics `items`.
    fn dump_of(items: serde_json::Value) -> Scripted {
        Scripted {
            files: [(DUMP_FILE, Ok(json!({"metrics": items}).to_string().into_bytes()))].into(),
            ..Scripted::default()
        }
    }

    /// The dump of an Agent that sent a metric with a finite and a non-finite point, and a gauge that is non-finite.
    fn contaminated() -> Scripted {
        dump_of(json!([
            {
                "context": {"name": "app.count", "tags": []},
                "values": [[1, {"mtype": "Count", "value": 3.0}]],
            },
            {
                "context": {"name": "app.gauge", "tags": []},
                "values": [[1, gauge(f64::NAN)]],
            },
            {
                "context": {"name": "app.mixed", "tags": []},
                "values": [[1, count(f64::INFINITY)], [2, count(5.0)]],
            },
        ]))
    }

    /// Runs the step of `fields` against `dump`, and returns its report and how long the step took.
    async fn timed(fields: &str, dump: &Scripted) -> (StepReport, Duration) {
        let started = Instant::now();
        let report = run(&IntakeHasMetricFactory, fields, dump, &observation()).await;
        (report, started.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn a_non_finite_point_anywhere_in_the_dump_errors_at_once_without_points() {
        // `app.count` is finite and meets the criterion, but the dump holds non-finite values in other metrics.
        let (report, elapsed) = timed(FIELDS, &contaminated()).await;

        assert_eq!(report.status, StepStatus::Errored, "{}", report.message);
        assert!(
            report.message.contains("the dump of 'app' does not decode"),
            "{}",
            report.message
        );
        assert!(elapsed < POLL_INTERVAL, "{:?}", elapsed);

        // A non-finite value in the selected metric errors the same way.
        let fields = "{on: app, name: app.mixed, metric_type: count, value: 5, timeout: 2s}";
        let (report, elapsed) = timed(fields, &contaminated()).await;
        assert_eq!(report.status, StepStatus::Errored, "{}", report.message);
        assert!(elapsed < POLL_INTERVAL, "{:?}", elapsed);
    }

    #[tokio::test(start_paused = true)]
    async fn a_dump_that_does_not_decode_for_another_reason_errors_at_once_too() {
        let malformed =
            dump_of(json!([{"context": {"name": "app.count", "tags": []}, "values": [[1, {"mtype": "Nope"}]]}]));
        for fields in [FIELDS, "{on: app, name: app.count, points: finite, timeout: 2s}"] {
            let (report, elapsed) = timed(fields, &malformed).await;

            assert_eq!(report.status, StepStatus::Errored, "{}", report.message);
            assert!(
                report.message.contains("the dump of 'app' does not decode"),
                "{}",
                report.message
            );
            assert!(elapsed < POLL_INTERVAL, "{:?}", elapsed);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_finite_metric_passes_next_to_a_metric_with_a_non_finite_point_with_finite_points() {
        let fields = "{on: app, name: app.count, metric_type: count, value: 3, points: finite, timeout: 2s}";
        let report = run(&IntakeHasMetricFactory, fields, &contaminated(), &observation()).await;

        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);
    }

    #[tokio::test(start_paused = true)]
    async fn finite_points_errors_at_once_on_a_selected_sketch_or_a_value_that_is_not_a_number() {
        let sketch = json!({"mtype": "Sketch", "sketch": {"bins": [], "min": null}});
        let cases = [
            (json!([[1, sketch]]), "the metric 'app.count' holds a sketch"),
            (
                json!([[1, {"mtype": "Count", "value": null}]]),
                "which is neither a number nor \"NaN\"",
            ),
        ];
        for (values, why) in cases {
            let dump = dump_of(json!([{"context": {"name": "app.count", "tags": []}, "values": values}]));
            let fields = "{on: app, name: app.count, points: finite, timeout: 2s}";
            let (report, elapsed) = timed(fields, &dump).await;

            assert_eq!(report.status, StepStatus::Errored, "{}", report.message);
            assert!(report.message.contains(why), "'{}' is not in: {}", why, report.message);
            assert!(elapsed < POLL_INTERVAL, "{:?}", elapsed);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn finite_points_checks_the_finite_points_of_a_metric_that_also_has_a_non_finite_point() {
        let fields = "{on: app, name: app.mixed, metric_type: count, value: 5, points: finite, timeout: 2s}";
        let report = run(&IntakeHasMetricFactory, fields, &contaminated(), &observation()).await;
        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);

        // The value criterion applies to the finite points only, so it can still fail.
        let fields = "{on: app, name: app.mixed, metric_type: count, value: 6, points: finite, timeout: 2s}";
        let report = run(&IntakeHasMetricFactory, fields, &contaminated(), &observation()).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(report.message.contains("fails value"), "{}", report.message);
        assert!(
            report
                .message
                .contains("left out 1 point(s) of 'app.mixed' that are not finite"),
            "{}",
            report.message
        );
    }

    #[tokio::test(start_paused = true)]
    async fn finite_points_does_not_make_a_metric_of_only_non_finite_points_meet_a_criterion() {
        let fields = "{on: app, name: app.gauge, metric_type: gauge, value: 1, points: finite, timeout: 2s}";
        let report = run(&IntakeHasMetricFactory, fields, &contaminated(), &observation()).await;

        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(
            report.message.contains("No context named 'app.gauge'"),
            "{}",
            report.message
        );
    }

    #[test]
    fn only_finite_is_a_class_of_points_here() {
        let build = |points: &str| {
            let fields = format!("{{on: app, name: app.count, points: {}, timeout: 2s}}", points);
            let fields = StepFields::of(serde_saphyr::from_str(&fields).unwrap());
            IntakeHasMetricFactory.build(&fields).unwrap_err()
        };

        for points in ["non_finite", "nan", "positive_infinity", "negative_infinity"] {
            assert!(build(points).contains("is not an option here"), "{}", points);
        }
        assert!(build("inf").contains("unknown variant `inf`"));
    }
}
