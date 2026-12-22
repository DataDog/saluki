//! `intake_has_metric`: an intake holds a metric that meets every criterion.
//!
//! A metric context is a metric name plus its normalized tag set, with the host as a `host:` tag. Each poll
//! normalizes what the intake's `dump` holds per metric context and type, so a value split across flushes is compared
//! as its total. The step passes once one metric context meets every criterion by itself; contexts are never combined.
//!
//! The step decodes the whole `dump` of the intake. The mock intake keeps a NaN or an infinite point value, and the step
//! reads it back, but without `points` the step reads finite values only: a non-finite point in any metric of the
//! intake makes it error at once, so a case fails on a value that it did not expect. A dump that does not decode makes
//! the step error at once too. A later dump holds the same data in both cases. A dump that does not arrive does not: the
//! step tries again until `timeout`.
//!
//! To check the finite points of a metric on an intake that holds non-finite points, set `points: finite`. The step then
//! selects the metrics that `name` or `select` selects, and leaves out their non-finite points before it normalizes
//! them. A non-finite point of a metric that the step does not select does not fail it:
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
//! A sketch is not a scalar point, so a NaN or an infinity in its summary never makes the step error, with or without
//! `points`.
//!
//! The options of the step:
//!
//! - `on`: the intake participant.
//! - `name`: the name of the metric. Give `name` or `select`.
//! - `select`: a metric selector in place of `name`, as `intake_from` takes it, without `sender`: the dump keeps no
//!   headers of the requests. The selector needs `name`, `name_prefix`, `name_regex` or `tags`. The step passes once
//!   one selected context meets the other criteria.
//! - `metric_type`, `value`, `tags` and `tags_match`: the other criteria. A tag may hold
//!   references to the endpoint or the identity of a participant, such as `container_id:{{ sender.container_id }}`. The
//!   step fills them in when it runs, so a tag can name a value that exists only then. The other fields hold none.
//! - `points`: only `finite`. Leaves out the points of the selected metrics whose value is not finite, and lets other
//!   metrics have such points.
//! - `timeout`: how long to wait for a metric that meets the criteria.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::time::{sleep_until, Instant};

use super::intake::metrics::{get_formatted_metric_value, MetricType, NormalizationFailure, NormalizedMetrics};
use super::intake::points::{first_non_finite, Points, Selected};
use super::intake::{CollectedData, MetricCriteria, MetricSelector, TagMatch};
use super::stopped;
use crate::core::case::Timeout;
use crate::core::handle::HandleError;
use crate::core::probe::{POLL_INTERVAL, PROBE_TIMEOUT};
use crate::core::record::StepStatus;
use crate::core::step::{Need, Step, StepContext, StepFactory, StepFields, StepReport};
use crate::core::template::Template;

/// The operation the step calls on its participant.
const DUMP: &str = "dump";

/// Most selected metric contexts, and most other metric names, a failure message lists.
const MAX_LISTED: usize = 10;

pub(super) struct IntakeHasMetricFactory;

impl StepFactory for IntakeHasMetricFactory {
    fn name(&self) -> &'static str {
        "intake_has_metric"
    }

    fn template_fields(&self) -> &'static [&'static str] {
        &["tags"]
    }

    fn build(&self, fields: &StepFields) -> Result<Box<dyn Step>, String> {
        let fields: Fields = fields.decode()?;
        if let Some(points) = fields.points.filter(|points| *points != Points::Finite) {
            return Err(format!(
                "'points: {}' is not an option here: the step checks the finite points of a metric, so the only option is \
                 'points: finite'. Count the points of another class with 'intake_from'",
                points.name()
            ));
        }
        let selection = match (fields.name, fields.select) {
            (Some(name), None) => Selection::Name(name),
            (None, Some(select)) => {
                let selector = MetricSelector::parse(select).map_err(|e| format!("in 'select': {}", e))?;
                if selector.names_sender() {
                    return Err(
                        "'select' cannot name a sender here: the step reads the dump of the intake, which keeps no \
                         headers of the requests. Check the sender with 'intake_from'"
                            .to_string(),
                    );
                }
                if !selector.narrows() {
                    return Err(
                        "'select' needs 'name', 'name_prefix', 'name_regex' or 'tags': without them it selects every \
                         series, so any metric on the intake can meet the step"
                            .to_string(),
                    );
                }
                Selection::Selector(selector)
            }
            (Some(_), Some(_)) => {
                return Err("give 'name' or 'select', not both: 'select' takes 'name' as a field".to_string())
            }
            (None, None) => return Err("'name' or 'select' is required".to_string()),
        };
        // The criteria hold no tags, because a tag can hold a reference. `run` adds the filled tags. This checks the
        // combination of the other fields. With a selector, the criteria have no name: the step tries them with each
        // selected name.
        let label = match &selection {
            Selection::Name(name) => name.clone(),
            Selection::Selector(_) => "the selected series".to_string(),
        };
        let criteria = MetricCriteria::new(
            Some(label),
            Vec::new(),
            fields.tags_match,
            fields.metric_type,
            fields.value,
            Vec::new(),
        )?;
        let criteria = match &selection {
            Selection::Name(_) => criteria,
            Selection::Selector(_) => criteria.with_name(None),
        };
        Ok(Box::new(IntakeHasMetric {
            on: fields.on,
            selection,
            criteria,
            tags: fields.tags,
            finite_only: fields.points == Some(Points::Finite),
            timeout: fields.timeout,
        }))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    on: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    select: Option<Value>,
    #[serde(default)]
    metric_type: Option<MetricType>,
    #[serde(default)]
    value: Option<f64>,
    #[serde(default)]
    tags: Vec<Template>,
    #[serde(default)]
    tags_match: TagMatch,
    #[serde(default)]
    points: Option<Points>,
    timeout: Timeout,
}

/// How the step selects the metrics that it reads.
#[derive(Debug)]
enum Selection {
    /// The metrics with this name.
    Name(String),
    /// The metrics that the selector selects. The step tries the criteria with each of their names.
    Selector(MetricSelector),
}

/// Passes once a metric context the intake holds meets every criterion within `timeout`.
#[derive(Debug)]
struct IntakeHasMetric {
    on: String,
    /// What selects the metrics that the step reads.
    selection: Selection,
    /// The criteria without the expected tags, which `tags` holds until the step fills them in.
    criteria: MetricCriteria,
    /// The expected tags as the case writes them, with their references not filled in yet.
    tags: Vec<Template>,
    /// Whether to leave out the points of the selected metrics whose value is NaN or an infinity. Without it, a point
    /// with such a value in any metric of the dump is an error.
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
            let tags = self
                .tags
                .iter()
                .map(|tag| cx.fill(tag, false))
                .collect::<Result<_, _>>()?;
            let criteria = self.criteria.with_tags(tags);
            // The last dump that succeeded, normalized, and the error of the last dump if that one failed.
            let mut snapshot = None;
            let mut failed;
            loop {
                let limit = PROBE_TIMEOUT.min(cx.deadline.saturating_duration_since(Instant::now()));
                match handle.op(DUMP, json!(["metrics"]), limit).await {
                    Ok(dump) => {
                        let selected = self.select(dump)?;
                        let (metrics, failures) = NormalizedMetrics::from_stele_metrics(&selected.metrics);
                        if let Some(met) = self.met(&criteria, &metrics) {
                            let message = format!("'{}' holds a metric matching {}.", self.on, met);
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
                self.describe_criteria(&criteria),
                self.on,
                self.timeout.text
            );
            match (snapshot, failed) {
                (Some(snapshot), failed) => {
                    let mut message = summary;
                    if let Some(e) = failed {
                        let _ = write!(message, "\nThe last dump failed: {}", e);
                    }
                    self.describe(&criteria, &snapshot, &mut message);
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
    /// Selects the metrics that `name` or `select` selects from `dump`. With `points: finite`, leaves out their
    /// points whose value is not finite.
    ///
    /// # Errors
    ///
    /// Returns an error if the dump does not decode, or, without `points`, if any metric of it has a point whose value
    /// is not finite. A later dump holds the same data, so the error does not clear.
    fn select(&self, dump: Value) -> Result<Selected, HandleError> {
        let collected: CollectedData = serde_json::from_value(dump)
            .map_err(|e| HandleError::Harness(format!("the dump of '{}' does not decode: {}", self.on, e)))?;
        let select = |metrics| match &self.selection {
            Selection::Name(name) => Selected::by_name(metrics, name),
            Selection::Selector(selector) => Selected::by(metrics, |metric| selector.selects(metric)),
        };
        let selected = if self.finite_only {
            select(collected.metrics).finite()
        } else {
            if let Some(non_finite) = first_non_finite(&collected.metrics) {
                return Err(HandleError::Harness(format!(
                    "the step cannot read the dump of '{}': {}",
                    self.on, non_finite
                )));
            }
            select(collected.metrics)
        };
        Ok(selected)
    }

    /// The description of the criteria that a context meets, if one in `metrics` meets `criteria`. With a selector,
    /// tries the criteria with each name in `metrics`, which holds only selected metrics. A criterion with a name also
    /// matches the series of an Agent check, which a criterion without a name leaves out, so the selector can select
    /// them as `name` can.
    fn met(&self, criteria: &MetricCriteria, metrics: &NormalizedMetrics) -> Option<String> {
        match &self.selection {
            Selection::Name(_) => criteria.is_met_by(metrics).then(|| criteria.describe()),
            Selection::Selector(selector) => {
                let names: BTreeSet<&str> = metrics.metrics().iter().map(|metric| metric.context().name()).collect();
                names
                    .into_iter()
                    .map(|name| criteria.with_name(Some(name)))
                    .find(|named| named.is_met_by(metrics))
                    .map(|named| format!("{}, among the {}", named.describe(), selector.describe()))
            }
        }
    }

    /// Describes `criteria` with what selects the metrics, for a message.
    fn describe_criteria(&self, criteria: &MetricCriteria) -> String {
        match &self.selection {
            Selection::Name(_) => criteria.describe(),
            Selection::Selector(selector) => format!("{} among the {}", criteria.describe(), selector.describe()),
        }
    }

    /// What a message calls the selected metrics, such as `named 'app.count'`.
    fn selected_label(&self) -> String {
        match &self.selection {
            Selection::Name(name) => format!("named '{}'", name),
            Selection::Selector(_) => "that 'select' selects".to_string(),
        }
    }

    /// Lists, into `out`, the selected contexts and why each fails, or else the other names observed.
    fn describe(&self, criteria: &MetricCriteria, snapshot: &Snapshot, out: &mut String) {
        let selected = self.selected_label();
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
                    criteria
                        .mismatch(metric)
                        .map(|mismatch| criteria.describe_mismatch(mismatch, metric))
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
                "\nThe step left out {} point(s) of {} that are not finite.",
                snapshot.left_out,
                match &self.selection {
                    Selection::Name(name) => format!("'{}'", name),
                    Selection::Selector(_) => "the selected metrics".to_string(),
                }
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
                "\nNo context {}. Other names ({}): {}",
                selected,
                snapshot.other_names.len(),
                listed.join(", ")
            );
            return;
        }
        let _ = write!(out, "\nContexts {} ({}):", selected, candidates.len());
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
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::super::scripted::{observation, run, Scripted, DUMP_FILE};
    use super::*;
    use crate::steps::intake::fixtures::{count, gauge, sketch};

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
            report.message.contains(
                "the step cannot read the dump of 'app': the metric 'app.gauge' has a point whose value is NaN"
            ),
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
    async fn a_value_that_is_neither_a_number_nor_a_non_finite_value_errors_at_once_with_finite_points() {
        for value in [json!(null), json!("nan")] {
            let dump = dump_of(json!([{
                "context": {"name": "app.count", "tags": []},
                "values": [[1, {"mtype": "Count", "value": value}]],
            }]));
            let fields = "{on: app, name: app.count, points: finite, timeout: 2s}";
            let (report, elapsed) = timed(fields, &dump).await;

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
    async fn a_sketch_with_a_non_finite_summary_is_not_a_non_finite_point() {
        let dump = dump_of(json!([
            {"context": {"name": "app.count", "tags": []}, "values": [[1, count(3.0)]]},
            {"context": {"name": "app.sketch", "tags": []}, "values": [[1, sketch(f64::NAN)]]},
        ]));
        for fields in [FIELDS, "{on: app, name: app.sketch, points: finite, timeout: 2s}"] {
            let report = run(&IntakeHasMetricFactory, fields, &dump, &observation()).await;
            assert_eq!(report.status, StepStatus::Passed, "{}", report.message);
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

    /// A dump with one gauge, `app.gauge`, with the tags `tags`.
    fn gauge_with_tags(tags: &[&str]) -> Scripted {
        dump_of(json!([{
            "context": {"name": "app.gauge", "tags": tags},
            "values": [[1, gauge(1.0)]],
        }]))
    }

    /// The fields of a step whose tags hold a reference to the endpoint `api` of `app`, which listens on the port 8080.
    fn fields_with_reference(tags_match: &str) -> String {
        format!(
            r#"{{on: app, name: app.gauge, tags: ["port:{{{{ app.endpoints.api.port }}}}", "kind:test"], tags_match: {}, timeout: 2s}}"#,
            tags_match
        )
    }

    #[tokio::test(start_paused = true)]
    async fn a_reference_in_a_tag_is_filled_in_when_the_step_runs() {
        let dump = gauge_with_tags(&["kind:test", "port:8080"]);
        for tags_match in ["subset", "exact"] {
            let report = run(
                &IntakeHasMetricFactory,
                &fields_with_reference(tags_match),
                &dump,
                &observation(),
            )
            .await;

            assert_eq!(report.status, StepStatus::Passed, "{}: {}", tags_match, report.message);
            assert!(report.message.contains("port:8080"), "{}", report.message);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_tag_with_another_value_than_its_reference_fails_and_the_message_shows_the_filled_tag() {
        let dump = gauge_with_tags(&["kind:test", "port:9999"]);
        let report = run(
            &IntakeHasMetricFactory,
            &fields_with_reference("exact"),
            &dump,
            &observation(),
        )
        .await;

        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(
            report.message.contains("missing [port:8080]") && report.message.contains("unexpected [port:9999]"),
            "{}",
            report.message
        );
        assert!(!report.message.contains("{{"), "{}", report.message);
    }

    #[tokio::test(start_paused = true)]
    async fn a_reference_with_no_value_errors_the_step_at_once() {
        // The scripted participants have no container ID.
        let fields = r#"{on: app, name: app.gauge, tags: ["container_id:{{ peer.container_id }}"], timeout: 2s}"#;
        let (report, elapsed) = timed(fields, &gauge_with_tags(&["container_id:abc"])).await;

        assert_eq!(report.status, StepStatus::Errored, "{}", report.message);
        assert!(report.message.contains("has no value yet"), "{}", report.message);
        assert!(elapsed < POLL_INTERVAL, "{:?}", elapsed);
    }

    /// Plans a case with the participants `sender` and `intake`, and the one step that has `fields`. Returns the
    /// problems the plan finds.
    fn plan_with(fields: &str) -> Result<(), Vec<String>> {
        let suite = tempfile::tempdir().unwrap();
        let dir = suite.path().join("case");
        std::fs::create_dir(&dir).unwrap();
        let config = format!(
            "
timeout: 1m
subject_os: [linux]
participants:
  sender:
    subject: true
    image: alpine:3.20
  intake:
    type: datadog-intake
procedure:
  - {{step: intake_has_metric, on: intake, timeout: 5s, {}}}
",
            fields
        );
        std::fs::write(dir.join(crate::core::case::CASE_FILE), config).unwrap();
        crate::load_and_plan(&dir, &BTreeMap::new())
            .map(|_| ())
            .map_err(|errors| errors.iter().map(ToString::to_string).collect::<Vec<_>>())
    }

    #[test]
    fn the_plan_accepts_a_reference_to_a_participant_in_a_tag() {
        let fields = r#"name: app.gauge, tags: ["container_id:{{ sender.container_id }}"]"#;
        assert_eq!(plan_with(fields), Ok(()));
    }

    #[test]
    fn the_plan_rejects_a_reference_in_a_tag_that_names_nothing_a_step_can_read() {
        for (reference, problem) in [
            (
                "nobody.container_id",
                "names participant 'nobody', which the case does not have",
            ),
            (
                "sender.endpoints.api.port",
                "names endpoint 'api', which participant 'sender' does not have",
            ),
            ("self.container_id", "names 'self', and a step has none"),
        ] {
            let fields = format!(r#"name: app.gauge, tags: ["id:{{{{ {} }}}}"]"#, reference);
            let errors = plan_with(&fields).unwrap_err();

            assert_eq!(errors.len(), 1, "{}: {:#?}", reference, errors);
            assert!(
                errors[0].contains("step 1: intake_has_metric: tags: ") && errors[0].contains(problem),
                "{}: {}",
                reference,
                errors[0]
            );
        }
    }

    #[test]
    fn the_plan_rejects_a_reference_in_a_field_other_than_the_tags() {
        let errors = plan_with("name: 'app.{{ sender.container_id }}'").unwrap_err();

        assert_eq!(errors.len(), 1, "{:#?}", errors);
        assert!(
            errors[0].contains("intake_has_metric: 'name' holds no references, so it cannot contain '{{'"),
            "{}",
            errors[0]
        );
    }

    /// A dump with three gauges of value 1: `app.count` and `app.rate` with the tag `env:test`, and `app.count_extra`
    /// with `env:prod`.
    fn three_gauges() -> Scripted {
        dump_of(json!([
            {"context": {"name": "app.count", "tags": ["env:test"]}, "values": [[1, gauge(1.0)]]},
            {"context": {"name": "app.rate", "tags": ["env:test"]}, "values": [[1, gauge(2.0)]]},
            {"context": {"name": "app.count_extra", "tags": ["env:prod"]}, "values": [[1, gauge(3.0)]]},
        ]))
    }

    #[tokio::test(start_paused = true)]
    async fn a_selector_passes_when_one_selected_series_meets_the_criteria() {
        let fields =
            r"{on: app, select: {name_regex: '^app\.(count|rate)$'}, value: 2, tags: ['env:test'], timeout: 2s}";
        let report = run(&IntakeHasMetricFactory, fields, &three_gauges(), &observation()).await;
        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);
        assert!(report.message.contains("name=app.rate"), "{}", report.message);
        assert!(
            report
                .message
                .contains("among the metric data points with a name that matches"),
            "{}",
            report.message
        );

        // `app.rate` meets the same criteria, but this selector leaves it out.
        let fields = "{on: app, select: {name: app.count}, value: 2, tags: ['env:test'], timeout: 2s}";
        let report = run(&IntakeHasMetricFactory, fields, &three_gauges(), &observation()).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
    }

    #[tokio::test(start_paused = true)]
    async fn a_selector_fails_when_only_series_that_it_does_not_select_meet_the_criteria() {
        // `app.count_extra` holds the value 3, but the selector leaves it out.
        let fields = "{on: app, select: {name_prefix: app., not: {name: app.count_extra}}, value: 3, timeout: 2s}";
        let report = run(&IntakeHasMetricFactory, fields, &three_gauges(), &observation()).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(
            report.message.contains("Contexts that 'select' selects (2):"),
            "{}",
            report.message
        );
        assert!(!report.message.contains("app.count_extra["), "{}", report.message);

        let fields = "{on: app, select: {tags: ['team:a']}, timeout: 2s}";
        let report = run(&IntakeHasMetricFactory, fields, &three_gauges(), &observation()).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(
            report
                .message
                .contains("No context that 'select' selects. Other names (3)"),
            "{}",
            report.message
        );
    }

    #[test]
    fn a_selection_that_cannot_be_honored_is_rejected() {
        for (fields, error) in [
            ("{on: app, timeout: 2s}", "'name' or 'select' is required"),
            (
                "{on: app, name: a, select: {name: a}, timeout: 2s}",
                "give 'name' or 'select', not both",
            ),
            (
                "{on: app, select: {sender: adp}, timeout: 2s}",
                "'select' cannot name a sender here",
            ),
            (
                "{on: app, select: {}, timeout: 2s}",
                "'select' needs 'name', 'name_prefix'",
            ),
            (
                "{on: app, select: {not: {name: a}}, value: 1, timeout: 2s}",
                "'select' needs 'name', 'name_prefix'",
            ),
            (
                "{on: app, select: {name_regex: '('}, timeout: 2s}",
                "in 'select': 'name_regex' does not compile",
            ),
            (
                "{on: app, select: {name: a}, metric_type: sketch, value: 1, timeout: 2s}",
                "can't combine `value` with `metric_type: sketch`",
            ),
        ] {
            let fields = StepFields::of(serde_saphyr::from_str(fields).unwrap());
            let error_text = IntakeHasMetricFactory.build(&fields).unwrap_err();
            assert!(error_text.contains(error), "'{}' is not in: {}", error, error_text);
        }
        // A selector needs no tags, unlike criteria without a name.
        let fields =
            StepFields::of(serde_saphyr::from_str("{on: app, select: {name_prefix: app.}, timeout: 2s}").unwrap());
        assert!(IntakeHasMetricFactory.build(&fields).is_ok());
    }
}
