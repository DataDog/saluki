//! `intake_has_tags`: one metric context of an intake holds every expected tag, whatever the name of its metric.
//!
//! Use it when a case cannot name its metrics in advance, as with random load, and a tag shows what the case is about,
//! such as a tag that origin detection adds to the metrics of a sender. When both sides of a comparison leave out such a
//! tag, they still agree, so `compare` cannot detect the missing tag.
//!
//! The tags of a context include the host as a `host:` tag. The step reads the tags and not the points, so a point
//! whose value is not finite does not make it error. A dump that does not decode makes the step error at once, because
//! a later dump holds the same data. A dump that does not arrive does not: the step tries again until `timeout`.
//!
//! The options of the step:
//!
//! - `on`: the intake participant.
//! - `tags`: the tags that one context must hold. The context can hold other tags too. A tag may hold a reference to the
//!   identity of a participant, such as `container_id:{{ load.container_id }}`, which the step fills in when it runs.
//! - `timeout`: how long to wait for a context that holds the tags.
//!
//! When no context holds the tags, the message lists, for each expected tag, the tags with the same key that the intake
//! holds, so that a wrong value is easy to see.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use stele::Metric;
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

/// Most tags of one key that a failure message lists.
const MAX_LISTED: usize = 10;

pub(super) struct IntakeHasTagsFactory;

impl StepFactory for IntakeHasTagsFactory {
    fn name(&self) -> &'static str {
        "intake_has_tags"
    }

    fn template_fields(&self) -> &'static [&'static str] {
        &["tags"]
    }

    fn build(&self, fields: &StepFields) -> Result<Box<dyn Step>, String> {
        let fields: Fields = fields.decode()?;
        if fields.tags.is_empty() {
            return Err("'tags' is empty: every metric context holds no tags, so name at least one".to_string());
        }
        Ok(Box::new(IntakeHasTags {
            on: fields.on,
            tags: fields.tags,
            timeout: fields.timeout,
        }))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    on: String,
    tags: Vec<Template>,
    timeout: Timeout,
}

/// Passes once one metric context that the intake holds has every expected tag within `timeout`.
#[derive(Debug)]
struct IntakeHasTags {
    on: String,
    /// The expected tags as the case writes them, with their references not filled in yet.
    tags: Vec<Template>,
    timeout: Timeout,
}

#[async_trait]
impl Step for IntakeHasTags {
    fn name(&self) -> &'static str {
        "intake_has_tags"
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
            let tags: Vec<String> = self
                .tags
                .iter()
                .map(|tag| cx.fill(tag, false))
                .collect::<Result<_, _>>()?;
            // The metrics of the last dump that succeeded, and the error of the last dump if that one failed.
            let mut snapshot = None;
            let mut failed;
            loop {
                let limit = PROBE_TIMEOUT.min(cx.deadline.saturating_duration_since(Instant::now()));
                match handle.op(DUMP, json!(["metrics"]), limit).await {
                    Ok(dump) => {
                        let collected: CollectedData = serde_json::from_value(dump).map_err(|e| {
                            HandleError::Harness(format!("the dump of '{}' does not decode: {}", self.on, e))
                        })?;
                        let held = collected.metrics.iter().any(|metric| {
                            let held = metric.context().tags();
                            tags.iter().all(|tag| held.contains(tag))
                        });
                        if held {
                            return Ok(StepReport {
                                status: StepStatus::Passed,
                                message: format!("'{}' holds a metric with the tags [{}].", self.on, tags.join(", ")),
                            });
                        }
                        snapshot = Some(collected.metrics);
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
                "No metric with the tags [{}] reached '{}' within {}.",
                tags.join(", "),
                self.on,
                self.timeout.text
            );
            match (snapshot, failed) {
                (Some(metrics), failed) => {
                    let mut message = summary;
                    if let Some(e) = failed {
                        let _ = write!(message, "\nThe last dump failed: {}", e);
                    }
                    describe(&tags, &metrics, &mut message);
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

/// Lists, into `out`, how many contexts `metrics` holds, and for each tag of `tags`, the tags of `metrics` with the same
/// key.
fn describe(tags: &[String], metrics: &[Metric], out: &mut String) {
    let contexts: BTreeSet<_> = metrics.iter().map(Metric::context).collect();
    let _ = write!(out, "\nThe intake holds {} metric context(s).", contexts.len());
    for tag in tags {
        let key = key_of(tag);
        let held: BTreeSet<&str> = contexts
            .iter()
            .flat_map(|context| context.tags())
            .filter(|held| key_of(held) == key)
            .map(String::as_str)
            .collect();
        if held.is_empty() {
            let _ = write!(out, "\nNo context holds a tag with the key '{}'.", key);
            continue;
        }
        let listed: Vec<&str> = held.iter().copied().take(MAX_LISTED).collect();
        let _ = write!(
            out,
            "\nTags with the key '{}' ({}): {}",
            key,
            held.len(),
            listed.join(", ")
        );
    }
}

/// The key of `tag`: the part before the first `:`, or the whole tag if it has none.
fn key_of(tag: &str) -> &str {
    tag.split_once(':').map_or(tag, |(key, _)| key)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::scripted::{observation, run, Scripted, DUMP_FILE};
    use super::*;
    use crate::steps::intake::fixtures::{count, gauge};

    /// A dump with a gauge `app.a` with the tags `a` and a count `app.b` with the tags `b`. The count is NaN, which the
    /// step does not read.
    fn dump_of(a: &[&str], b: &[&str]) -> Scripted {
        let dump = json!({"metrics": [
            {"context": {"name": "app.a", "tags": a}, "values": [[1, gauge(1.0)]]},
            {"context": {"name": "app.b", "tags": b}, "values": [[1, count(f64::NAN)]]},
        ]});
        Scripted {
            files: [(DUMP_FILE, Ok(dump.to_string().into_bytes()))].into(),
            ..Scripted::default()
        }
    }

    const FIELDS: &str =
        r#"{on: app, tags: ["kube_container_name:load", "port:{{ app.endpoints.api.port }}"], timeout: 2s}"#;

    #[tokio::test(start_paused = true)]
    async fn a_context_of_any_name_that_holds_every_tag_passes() {
        let dump = dump_of(&["env:x"], &["env:x", "kube_container_name:load", "port:8080"]);
        let report = run(&IntakeHasTagsFactory, FIELDS, &dump, &observation()).await;

        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);
        assert!(report.message.contains("port:8080"), "{}", report.message);
    }

    #[tokio::test(start_paused = true)]
    async fn tags_that_no_one_context_holds_fail_and_the_message_lists_the_tags_of_each_key() {
        let dump = dump_of(
            &["kube_container_name:load", "port:9999"],
            &["kube_container_name:other", "port:8080"],
        );
        let report = run(&IntakeHasTagsFactory, FIELDS, &dump, &observation()).await;

        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(
            report.message.contains(
                "Tags with the key 'kube_container_name' (2): kube_container_name:load, kube_container_name:other"
            ),
            "{}",
            report.message
        );
        assert!(
            report
                .message
                .contains("Tags with the key 'port' (2): port:8080, port:9999"),
            "{}",
            report.message
        );

        let report = run(&IntakeHasTagsFactory, FIELDS, &dump_of(&[], &[]), &observation()).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(
            report
                .message
                .contains("No context holds a tag with the key 'kube_container_name'."),
            "{}",
            report.message
        );
    }
}
