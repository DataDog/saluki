//! `intake_has_log`: every log of an intake that a selection picks holds the expected fields and tags.
//!
//! A log's fields are its semantic view (see `stele::Log::semantic_view`): the envelope fields, the other top-level keys
//! and the content properties, in one map. `select` picks the logs whose fields equal its values. The step needs at
//! least one picked log, or exactly `count` when the step sets it. Every picked log must hold each field of `fields`
//! with its value, and each tag of `tags` in its `ddtags`. A picked log that misses one fails the step. So a log that
//! a side sent before it resolved its origin's tags fails the step too.
//!
//! The values can hold references, such as `{{ load.container_id }}`, so a case can expect values that exist only
//! when it runs.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::num::NonZeroUsize;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use stele::Log;
use tokio::time::{sleep_until, Instant};

use super::intake::CollectedData;
use super::stopped;
use crate::core::case::Timeout;
use crate::core::handle::HandleError;
use crate::core::probe::{POLL_INTERVAL, PROBE_TIMEOUT};
use crate::core::record::StepStatus;
use crate::core::step::{Need, Step, StepContext, StepFactory, StepFields, StepReport};
use crate::core::template::Template;

/// The operation the step calls on its participant.
const DUMP: &str = "dump";

/// The fields that may hold references.
const TEMPLATE_FIELDS: &[&str] = &["select", "fields", "tags"];

/// Most picked logs, and most values of a selection field, that a failure message lists.
const MAX_LISTED: usize = 10;

pub(super) struct IntakeHasLogFactory;

impl StepFactory for IntakeHasLogFactory {
    fn name(&self) -> &'static str {
        "intake_has_log"
    }

    fn template_fields(&self) -> &'static [&'static str] {
        TEMPLATE_FIELDS
    }

    fn build(&self, fields: &StepFields) -> Result<Box<dyn Step>, String> {
        let step: IntakeHasLog = fields.decode()?;
        if step.select.is_empty() {
            return Err("`select` needs at least one field: it picks the logs that the step checks".to_string());
        }
        if step.fields.is_empty() && step.tags.is_empty() {
            return Err("the step needs `fields` or `tags`: what every picked log must hold".to_string());
        }
        Ok(Box::new(step))
    }
}

/// Passes once the intake holds a log that `select` picks, and every log that it picks holds `fields` and `tags`,
/// within `timeout`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IntakeHasLog {
    on: String,
    select: BTreeMap<String, Template>,
    #[serde(default)]
    fields: BTreeMap<String, Template>,
    #[serde(default)]
    tags: Vec<Template>,
    #[serde(default)]
    count: Option<NonZeroUsize>,
    timeout: Timeout,
}

/// The step's fields with each reference filled in.
struct Expected {
    select: BTreeMap<String, String>,
    fields: BTreeMap<String, String>,
    tags: Vec<String>,
    count: Option<NonZeroUsize>,
}

impl Expected {
    /// Returns whether `select` picks `view`.
    fn picks(&self, view: &BTreeMap<String, Value>) -> bool {
        self.select
            .iter()
            .all(|(key, expected)| view.get(key).is_some_and(|value| as_text(value) == *expected))
    }

    /// Returns how `log` fails `fields` and `tags`, one entry for each field or tag. The list is empty when it holds
    /// them all.
    fn mismatches(&self, log: &Log, view: &BTreeMap<String, Value>) -> Vec<String> {
        let fields = self.fields.iter().filter_map(|(key, expected)| match view.get(key) {
            None => Some(format!("`{}` is missing", key)),
            Some(value) if as_text(value) != *expected => {
                Some(format!("`{}` is `{}`, not `{}`", key, as_text(value), expected))
            }
            Some(_) => None,
        });
        let tags = self
            .tags
            .iter()
            .filter(|tag| !log.ddtags().contains(tag.as_str()))
            .map(|tag| format!("tag `{}` is missing", tag));
        fields.chain(tags).collect()
    }

    /// Writes the selection as `key=value` pairs.
    fn describe_select(&self) -> String {
        self.select
            .iter()
            .map(|(key, value)| format!("{}={}", key, value))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Checks the logs of one dump.
    fn check<'a>(&self, logs: impl Iterator<Item = &'a Log>) -> Outcome {
        let mut picked = 0;
        let mut failed = 0;
        let mut failures = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let first_key = self.select.keys().next().map(String::as_str).unwrap_or_default();
        for log in logs {
            let view = log.semantic_view();
            if !self.picks(&view) {
                if let Some(value) = view.get(first_key) {
                    seen.insert(as_text(value));
                }
                continue;
            }
            picked += 1;
            let mismatches = self.mismatches(log, &view);
            if !mismatches.is_empty() {
                failed += 1;
                *failures.entry(mismatches.join(", ")).or_insert(0) += 1;
            }
        }
        match (picked, failures.is_empty()) {
            (0, _) => Outcome::NonePicked { seen },
            (picked, true) if self.count.is_some_and(|count| count.get() != picked) => Outcome::OtherCount { picked },
            (picked, true) => Outcome::Met { picked },
            (picked, false) => Outcome::Unmet {
                picked,
                failed,
                failures,
            },
        }
    }
}

/// What one dump shows.
enum Outcome {
    /// The selection picks no log. `seen` holds the values of the first selection field among the other logs.
    NonePicked { seen: BTreeSet<String> },

    /// Every one of `picked` logs holds what the step expects.
    Met { picked: usize },

    /// Every one of `picked` logs holds what the step expects, but the step expects another number of logs.
    OtherCount { picked: usize },

    /// Of `picked` logs, `failed` miss what the step expects. `failures` holds each distinct description of what a
    /// log misses, with the number of logs that it describes.
    Unmet {
        picked: usize,
        failed: usize,
        failures: BTreeMap<String, usize>,
    },
}

/// Writes a field value as the step compares it: a string as itself, and any other value as JSON.
fn as_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

#[async_trait]
impl Step for IntakeHasLog {
    fn name(&self) -> &'static str {
        "intake_has_log"
    }

    fn needs(&self) -> Vec<Need> {
        vec![Need::Operation(self.on.clone(), DUMP.to_string())]
    }

    fn budget(&self) -> Duration {
        self.timeout.duration
    }

    async fn run(&self, cx: &StepContext<'_>) -> StepReport {
        let polled = async {
            let expected = self.filled(cx)?;
            let handle = cx.handle(&self.on)?;
            // The outcome of the last dump that succeeded, and the error of the last dump if that one failed.
            let mut outcome = None;
            let mut failed;
            loop {
                let limit = PROBE_TIMEOUT.min(cx.deadline.saturating_duration_since(Instant::now()));
                let dumped = handle.op(DUMP, json!(["log_requests"]), limit).await.and_then(|dump| {
                    serde_json::from_value::<CollectedData>(dump)
                        .map_err(|e| HandleError::Harness(format!("the dump of '{}' does not decode: {}", self.on, e)))
                });
                match dumped {
                    Ok(collected) => match expected.check(collected.logs()) {
                        Outcome::Met { picked } => {
                            let message = format!(
                                "'{}' holds {} log(s) with {}, and each holds what the step expects.",
                                self.on,
                                picked,
                                expected.describe_select()
                            );
                            return Ok(StepReport {
                                status: StepStatus::Passed,
                                message,
                            });
                        }
                        other => {
                            outcome = Some(other);
                            failed = None;
                        }
                    },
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
                "'{}' holds no logs with {} that all hold what the step expects within {}.",
                self.on,
                expected.describe_select(),
                self.timeout.text
            );
            match (outcome, failed) {
                (Some(outcome), failed) => {
                    let mut message = summary;
                    if let Some(e) = failed {
                        let _ = write!(message, "\nThe last dump failed: {}", e);
                    }
                    describe(&expected, outcome, &mut message);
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

impl IntakeHasLog {
    /// Returns the step's fields with each reference filled in.
    fn filled(&self, cx: &StepContext<'_>) -> Result<Expected, HandleError> {
        let fill_map = |map: &BTreeMap<String, Template>| {
            map.iter()
                .map(|(key, value)| Ok((key.clone(), cx.fill(value, false)?)))
                .collect::<Result<BTreeMap<_, _>, HandleError>>()
        };
        Ok(Expected {
            select: fill_map(&self.select)?,
            fields: fill_map(&self.fields)?,
            tags: self
                .tags
                .iter()
                .map(|tag| cx.fill(tag, false))
                .collect::<Result<_, _>>()?,
            count: self.count,
        })
    }
}

/// Writes, into `out`, what the last dump showed.
fn describe(expected: &Expected, outcome: Outcome, out: &mut String) {
    match outcome {
        Outcome::NonePicked { seen } => {
            let key = expected.select.keys().next().map(String::as_str).unwrap_or_default();
            let listed: Vec<&str> = seen.iter().take(MAX_LISTED).map(String::as_str).collect();
            let _ = write!(
                out,
                "\nNo log has {}. Values of `{}` among the other logs ({}): {}",
                expected.describe_select(),
                key,
                seen.len(),
                listed.join(", ")
            );
        }
        Outcome::Unmet {
            picked,
            failed,
            failures,
        } => {
            let _ = write!(
                out,
                "\n{} of {} picked log(s) miss what the step expects:",
                failed, picked
            );
            for (failure, logs) in failures.iter().take(MAX_LISTED) {
                let _ = write!(out, "\n  - {} log(s): {}", logs, failure);
            }
            if failures.len() > MAX_LISTED {
                let _ = write!(out, "\n  (+{} more)", failures.len() - MAX_LISTED);
            }
        }
        Outcome::OtherCount { picked } => {
            let count = expected.count.map(NonZeroUsize::get).unwrap_or_default();
            let _ = write!(
                out,
                "\nEach picked log holds what the step expects, but the intake holds {} picked log(s), not {}.",
                picked, count
            );
        }
        Outcome::Met { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use stele::LogsRequest;

    use super::super::scripted::{observation, run, Scripted, DUMP_FILE};
    use super::*;

    const FIELDS: &str = "{on: app, select: {fixture_id: pod}, fields: {container.id: abc, service: svc}, \
                          tags: ['kube_namespace:ns'], timeout: 2s}";

    /// A dump that holds the logs of `payload`, a logs intake payload.
    fn holds(payload: &str) -> Scripted {
        let logs = Log::try_from_payload(payload.as_bytes()).unwrap();
        let dump = json!({"log_requests": [LogsRequest::new("/api/v2/logs", [], logs)]}).to_string();
        Scripted {
            files: [(DUMP_FILE, Ok(dump.into_bytes()))].into(),
            ..Scripted::default()
        }
    }

    fn log(fixture_id: &str, container_id: &str, ddtags: &str) -> String {
        format!(
            r#"{{"message": "{{\"fixture_id\":\"{fixture_id}\",\"container.id\":\"{container_id}\"}}", "service": "svc", "ddtags": "{ddtags}"}}"#
        )
    }

    #[tokio::test(start_paused = true)]
    async fn passes_when_every_picked_log_holds_the_fields_and_tags() {
        let payload = format!(
            "[{}, {}, {}]",
            log("pod", "abc", "kube_namespace:ns,env:prod"),
            log("pod", "abc", "kube_namespace:ns"),
            log("other", "", "")
        );

        let report = run(&IntakeHasLogFactory, FIELDS, &holds(&payload), &observation()).await;

        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);
        assert!(report.message.contains("2 log(s)"), "{}", report.message);
    }

    #[tokio::test(start_paused = true)]
    async fn fails_when_one_picked_log_misses_a_field_or_tag() {
        let payload = format!(
            "[{}, {}, {}]",
            log("pod", "abc", "kube_namespace:ns"),
            log("pod", "", "env:prod"),
            log("pod", "", "env:prod")
        );

        let report = run(&IntakeHasLogFactory, FIELDS, &holds(&payload), &observation()).await;

        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(report.message.contains("2 of 3 picked log(s)"), "{}", report.message);
        assert!(
            report.message.contains("- 2 log(s): `container.id` is ``, not `abc`"),
            "{}",
            report.message
        );
        assert!(
            report.message.contains("tag `kube_namespace:ns` is missing"),
            "{}",
            report.message
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fails_when_no_log_is_picked_and_lists_the_other_values() {
        let payload = format!("[{}]", log("other", "abc", "kube_namespace:ns"));

        let report = run(&IntakeHasLogFactory, FIELDS, &holds(&payload), &observation()).await;

        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(
            report.message.contains("No log has fixture_id=pod"),
            "{}",
            report.message
        );
        assert!(report.message.contains(": other"), "{}", report.message);
    }

    #[tokio::test(start_paused = true)]
    async fn with_a_count_fails_until_the_intake_holds_that_many_picked_logs() {
        let payload = format!(
            "[{}, {}]",
            log("pod", "abc", "kube_namespace:ns"),
            log("pod", "abc", "kube_namespace:ns")
        );
        let counted = |count| FIELDS.replace("timeout: 2s", &format!("count: {count}, timeout: 2s"));

        let report = run(&IntakeHasLogFactory, &counted(3), &holds(&payload), &observation()).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(
            report.message.contains("holds 2 picked log(s), not 3"),
            "{}",
            report.message
        );

        let report = run(&IntakeHasLogFactory, &counted(2), &holds(&payload), &observation()).await;
        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);
    }

    #[test]
    fn rejects_a_step_without_a_selection_or_without_expectations() {
        let build = |fields: &str| IntakeHasLogFactory.build(&StepFields::of(serde_saphyr::from_str(fields).unwrap()));

        let error = build("{on: app, select: {}, fields: {service: svc}, timeout: 2s}")
            .err()
            .unwrap();
        assert!(error.contains("`select`"), "{}", error);
        let error = build("{on: app, select: {fixture_id: pod}, timeout: 2s}")
            .err()
            .unwrap();
        assert!(error.contains("`fields` or `tags`"), "{}", error);
    }
}
