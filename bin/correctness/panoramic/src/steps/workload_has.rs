//! `workload_has`: a participant's workload state holds entities with tags, and External Data entries.
//!
//! The step reads the `workload_tags` operation, and the `workload_external_data` operation when it checks External
//! Data. `agent-adp` offers both, and `agent` offers only `workload_tags`, so the plan rejects `external_data` on
//! `agent`. A case uses the step to wait until both sides know a workload, before it sends telemetry that each side
//! enriches with the tags of that workload.
//!
//! The tags of an entity are matched against its low-cardinality set, which is what the OTLP logs path reads. On
//! `agent`, the tagger list has no cardinality, so the set is every tag of the entity, and a match only shows that the
//! tag is there.

use std::time::Duration;

use async_trait::async_trait;
use futures::future::join_all;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::time::{sleep_until, timeout_at, Instant};

use super::{stopped, ATTEMPT, EXEC_SLACK};
use crate::core::case::Timeout;
use crate::core::handle::HandleError;
use crate::core::record::StepStatus;
use crate::core::step::{Need, Step, StepContext, StepFactory, StepFields, StepReport};
use crate::core::template::Template;

/// The operation that answers with the tags of each entity, as `{entities: {<id>: {low: [...], all: [...]}}}`.
const WORKLOAD_TAGS: &str = "workload_tags";

/// The operation that answers with the External Data entries, as `{entries: [{pod_uid, container_name,
/// container_id}]}`.
const WORKLOAD_EXTERNAL_DATA: &str = "workload_external_data";

/// How often the step reads the workload state again. Each read runs a command in the participant.
const INTERVAL: Duration = Duration::from_secs(1);

pub(super) struct WorkloadHasFactory;

impl StepFactory for WorkloadHasFactory {
    fn name(&self) -> &'static str {
        "workload_has"
    }

    fn template_fields(&self) -> &'static [&'static str] {
        &["entities", "external_data"]
    }

    fn build(&self, fields: &StepFields) -> Result<Box<dyn Step>, String> {
        let step = fields.decode::<WorkloadHas>()?;
        if step.entities.is_empty() && step.external_data.is_empty() {
            return Err("the step needs `entities` or `external_data`: it would check nothing".to_string());
        }
        Ok(Box::new(step))
    }
}

/// An entity that must exist with every tag of `tags`. It can hold more tags.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedEntity {
    id: Template,
    #[serde(default)]
    tags: Vec<Template>,
}

/// An External Data entry that must exist with these fields. `container_id` has no `container_id://` prefix.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedExternalData {
    pod_uid: Template,
    container_name: Template,
    container_id: Template,
}

/// Passes once every entity of `entities` and every entry of `external_data` is in the workload state of `on`, within
/// `timeout`. An attempt that fails, such as a command that errors while the participant starts, counts as unmet.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkloadHas {
    on: String,
    #[serde(default)]
    entities: Vec<ExpectedEntity>,
    #[serde(default)]
    external_data: Vec<ExpectedExternalData>,
    timeout: Timeout,
}

/// What the step looks for, with every reference filled in.
#[derive(Debug)]
struct Wanted {
    entities: Vec<(String, Vec<String>)>,
    external_data: Vec<Value>,
}

impl Wanted {
    /// Returns a line for each entity and entry that `tags` and `external_data`, the answers of the operations, leave
    /// unmet. An answer that the step does not read is `None`.
    fn unmet(&self, tags: Option<&Value>, external_data: Option<&Value>) -> Vec<String> {
        let mut unmet = Vec::new();
        if let Some(tags) = tags {
            for (id, wanted) in &self.entities {
                match tags["entities"].get(id) {
                    None => unmet.push(format!("entity '{}' is missing", id)),
                    Some(entity) => {
                        let held = strings(&entity["low"]);
                        let missing = wanted.iter().filter(|tag| !held.contains(tag)).collect::<Vec<_>>();
                        if !missing.is_empty() {
                            unmet.push(format!(
                                "entity '{}' holds no tags [{}] among its tags [{}]",
                                id,
                                join(missing),
                                join(&held)
                            ));
                        }
                    }
                }
            }
        }
        if let Some(external_data) = external_data {
            let entries = external_data["entries"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            for wanted in &self.external_data {
                if entries.contains(wanted) {
                    continue;
                }
                let same_pod = entries
                    .iter()
                    .filter(|entry| entry["pod_uid"] == wanted["pod_uid"])
                    .map(Value::to_string)
                    .collect::<Vec<_>>();
                let held = if same_pod.is_empty() {
                    "no entry has that pod UID".to_string()
                } else {
                    format!("the entries of that pod UID are {}", same_pod.join(", "))
                };
                unmet.push(format!("External Data entry {} is missing: {}", wanted, held));
            }
        }
        unmet
    }
}

/// The strings of `value`, a JSON array.
fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|values| values.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

fn join<T: AsRef<str>>(values: impl IntoIterator<Item = T>) -> String {
    values
        .into_iter()
        .map(|value| value.as_ref().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

impl WorkloadHas {
    /// Fills in the references of what the step looks for.
    fn wanted(&self, cx: &StepContext<'_>) -> Result<Wanted, HandleError> {
        let entities = self
            .entities
            .iter()
            .map(|entity| {
                let tags = entity
                    .tags
                    .iter()
                    .map(|tag| cx.fill(tag, false))
                    .collect::<Result<_, _>>()?;
                Ok((cx.fill(&entity.id, false)?, tags))
            })
            .collect::<Result<_, HandleError>>()?;
        let external_data = self
            .external_data
            .iter()
            .map(|entry| {
                Ok(json!({
                    "pod_uid": cx.fill(&entry.pod_uid, false)?,
                    "container_name": cx.fill(&entry.container_name, false)?,
                    "container_id": cx.fill(&entry.container_id, false)?,
                }))
            })
            .collect::<Result<_, HandleError>>()?;
        Ok(Wanted {
            entities,
            external_data,
        })
    }
}

#[async_trait]
impl Step for WorkloadHas {
    fn name(&self) -> &'static str {
        "workload_has"
    }

    fn needs(&self) -> Vec<Need> {
        let mut needs = Vec::new();
        if !self.entities.is_empty() {
            needs.push(Need::Operation(self.on.clone(), WORKLOAD_TAGS.to_string()));
        }
        if !self.external_data.is_empty() {
            needs.push(Need::Operation(self.on.clone(), WORKLOAD_EXTERNAL_DATA.to_string()));
        }
        needs
    }

    fn budget(&self) -> Duration {
        self.timeout.duration
    }

    async fn run(&self, cx: &StepContext<'_>) -> StepReport {
        let looked = async {
            let handle = cx.handle(&self.on)?;
            let wanted = self.wanted(cx)?;
            let operations = self.needs().into_iter().filter_map(|need| match need {
                Need::Operation(_, operation) => Some(operation),
                _ => None,
            });
            let operations = operations.collect::<Vec<_>>();
            let mut last_unmet = Vec::new();
            let mut last_error = None;
            loop {
                if Instant::now() >= cx.deadline {
                    break;
                }
                let started = Instant::now();
                let attempt_end = (started + ATTEMPT).min(cx.deadline);
                let limit = attempt_end.saturating_duration_since(started) + EXEC_SLACK;
                // The reads run at the same time, so each one has the whole attempt.
                let reads = operations
                    .iter()
                    .map(|operation| timeout_at(attempt_end, handle.op(operation, Value::Null, limit)));
                let mut answers = Vec::new();
                let mut failed = None;
                for (operation, result) in operations.iter().zip(join_all(reads).await) {
                    match result {
                        Ok(Ok(answer)) => answers.push((operation.as_str(), answer)),
                        Ok(Err(HandleError::Software(message))) => failed = failed.or(Some(message)),
                        Ok(Err(e)) => return Err(e),
                        Err(_) if attempt_end < cx.deadline => {
                            let message = format!("'{}' gave no answer within {}s", operation, ATTEMPT.as_secs());
                            failed = failed.or(Some(message));
                        }
                        Err(_) => {}
                    }
                }
                if let Some(message) = failed {
                    last_error = Some(message);
                } else if answers.len() == operations.len() {
                    let answer = |name| answers.iter().find(|(op, _)| *op == name).map(|(_, answer)| answer);
                    last_unmet = wanted.unmet(answer(WORKLOAD_TAGS), answer(WORKLOAD_EXTERNAL_DATA));
                    last_error = None;
                    if last_unmet.is_empty() {
                        return Ok(StepReport {
                            status: StepStatus::Passed,
                            message: format!("The workload state of '{}' holds everything the step checks.", self.on),
                        });
                    }
                }
                sleep_until((started + INTERVAL).min(cx.deadline)).await;
            }
            let mut message = format!(
                "The workload state of '{}' did not hold everything the step checks within {}.",
                self.on, self.timeout.text
            );
            match last_error {
                Some(error) => message.push_str(&format!(" The last attempt failed: {}", error)),
                None if last_unmet.is_empty() => message.push_str(" No attempt got an answer."),
                None => {
                    for line in &last_unmet {
                        message.push_str(&format!("\n- {}", line));
                    }
                }
            }
            Ok::<_, HandleError>(StepReport {
                status: StepStatus::Failed,
                message,
            })
        };
        looked.await.unwrap_or_else(stopped)
    }
}

#[cfg(test)]
mod tests {
    use super::super::scripted::{observation, run, Scripted, WORKLOAD_EXTERNAL_DATA_FILE, WORKLOAD_TAGS_FILE};
    use super::*;

    const TAGS: &[u8] = br#"{"entities": {
        "container_id://abc": {"low": ["kube_container_name:load", "service:s"], "all": []},
        "kubernetes_pod_uid://u": {"low": ["pod_phase:running"], "all": []}
    }}"#;

    const EXTERNAL_DATA: &[u8] = br#"{"entries": [
        {"pod_uid": "u", "container_name": "load", "container_id": "abc"},
        {"pod_uid": "u", "container_name": "side", "container_id": "def"}
    ]}"#;

    fn holding(tags: &'static [u8], external_data: &'static [u8]) -> Scripted {
        Scripted {
            files: [
                (WORKLOAD_TAGS_FILE, Ok(tags.to_vec())),
                (WORKLOAD_EXTERNAL_DATA_FILE, Ok(external_data.to_vec())),
            ]
            .into(),
            ..Scripted::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_workload_that_holds_every_entity_and_entry_passes() {
        let fields = "{on: app, entities: [{id: 'container_id://abc', tags: [service:s]}, \
                      {id: 'kubernetes_pod_uid://u'}], \
                      external_data: [{pod_uid: u, container_name: load, container_id: abc}], timeout: 5s}";
        let report = run(
            &WorkloadHasFactory,
            fields,
            &holding(TAGS, EXTERNAL_DATA),
            &observation(),
        )
        .await;
        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unmet_workload_says_what_each_entity_and_entry_holds() {
        let fields = "{on: app, entities: [{id: 'container_id://abc', tags: [service:s, env:e]}, \
                      {id: 'container_id://zzz'}], \
                      external_data: [{pod_uid: u, container_name: load, container_id: xyz}], timeout: 5s}";
        let report = run(
            &WorkloadHasFactory,
            fields,
            &holding(TAGS, EXTERNAL_DATA),
            &observation(),
        )
        .await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        for expected in [
            "entity 'container_id://abc' holds no tags [env:e] among its tags [kube_container_name:load, service:s]",
            "entity 'container_id://zzz' is missing",
            r#"External Data entry {"container_id":"xyz","container_name":"load","pod_uid":"u"} is missing: the entries of that pod UID are"#,
        ] {
            assert!(report.message.contains(expected), "{}", report.message);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_timeout_after_failed_attempts_quotes_the_last_error() {
        let fields = "{on: app, entities: [{id: 'container_id://abc'}], timeout: 5s}";
        let report = run(
            &WorkloadHasFactory,
            fields,
            &holding(b"not json", b"{}"),
            &observation(),
        )
        .await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(
            report.message.contains("The last attempt failed:"),
            "{}",
            report.message
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_attempt_is_tried_again() {
        let fields = "{on: app, entities: [{id: 'container_id://abc', tags: [service:s]}], timeout: 5s}";
        let recovering = holding(TAGS, EXTERNAL_DATA);
        recovering
            .first_reads
            .lock()
            .unwrap()
            .push((WORKLOAD_TAGS_FILE, b"not json".to_vec()));
        let report = run(&WorkloadHasFactory, fields, &recovering, &observation()).await;
        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);
        assert!(recovering.first_reads.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn references_are_filled_in() {
        // `app` has the endpoint `api` on port 8080.
        let tags: &[u8] = br#"{"entities": {"container_id://8080": {"low": ["port:8080"], "all": []}}}"#;
        let fields = "{on: app, entities: [{id: 'container_id://{{ app.endpoints.api.port }}', \
                      tags: ['port:{{ app.endpoints.api.port }}']}], timeout: 5s}";
        let report = run(&WorkloadHasFactory, fields, &holding(tags, b"{}"), &observation()).await;
        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);
    }

    #[test]
    fn a_step_that_checks_nothing_is_rejected_and_needs_follow_its_fields() {
        let error = WorkloadHasFactory
            .build(&StepFields::of(
                serde_saphyr::from_str("{on: app, timeout: 1s}").unwrap(),
            ))
            .unwrap_err();
        assert!(error.contains("would check nothing"), "{}", error);

        let step = WorkloadHasFactory
            .build(&StepFields::of(
                serde_saphyr::from_str(
                    "{on: app, external_data: [{pod_uid: u, container_name: c, container_id: i}], timeout: 1s}",
                )
                .unwrap(),
            ))
            .unwrap();
        assert_eq!(
            step.needs(),
            vec![Need::Operation("app".to_string(), WORKLOAD_EXTERNAL_DATA.to_string())]
        );
    }

    /// Plans a case with an `agent-adp` participant `adp`, an `agent` participant `agent`, and the one step `step`.
    /// Returns the problems the plan finds.
    fn plan_with(step: &str) -> Result<(), Vec<String>> {
        let suite = tempfile::tempdir().unwrap();
        let dir = suite.path().join("case");
        std::fs::create_dir(&dir).unwrap();
        let config = format!(
            "
timeout: 1m
subject_os: [linux]
participants:
  adp: {{type: agent-adp, subject: true}}
  agent: {{type: agent}}
procedure:
  - {}
",
            step
        );
        std::fs::write(dir.join(crate::core::case::CASE_FILE), config).unwrap();
        crate::load_and_plan(&dir, &std::collections::BTreeMap::new())
            .map(|_| ())
            .map_err(|errors| errors.iter().map(ToString::to_string).collect::<Vec<_>>())
    }

    #[test]
    fn the_plan_checks_the_operations_and_references_of_each_side() {
        let external_data = "external_data: [{pod_uid: u, container_name: c, container_id: i}]";
        let entities = "entities: [{id: 'container_id://{{ agent.container_id }}'}]";
        assert_eq!(
            plan_with(&format!(
                "{{step: workload_has, on: adp, {}, {}, timeout: 1m}}",
                entities, external_data
            )),
            Ok(())
        );
        assert_eq!(
            plan_with(&format!("{{step: workload_has, on: agent, {}, timeout: 1m}}", entities)),
            Ok(())
        );

        let errors = plan_with(&format!(
            "{{step: workload_has, on: agent, {}, timeout: 1m}}",
            external_data
        ))
        .unwrap_err();
        assert_eq!(errors.len(), 1, "{:#?}", errors);
        assert!(errors[0].contains("workload_external_data"), "{}", errors[0]);

        let errors =
            plan_with("{step: workload_has, on: adp, entities: [{id: '{{ nobody.container_id }}'}], timeout: 1m}")
                .unwrap_err();
        assert_eq!(errors.len(), 1, "{:#?}", errors);
        assert!(errors[0].contains("nobody"), "{}", errors[0]);
    }
}
