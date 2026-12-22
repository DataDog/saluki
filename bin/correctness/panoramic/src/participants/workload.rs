//! What `agent-adp` and `agent` answer about their workload: the tags of each entity, and, on ADP, the External Data
//! entries.
//!
//! Each operation runs a debug command of its participant with JSON output, and answers in one shape for both types,
//! so that a step reads ADP and the Agent the same way:
//!
//! - `workload_tags` answers `{entities: {<entity_id>: {low: [<tag>, ...], all: [<tag>, ...]}}}`. On ADP, `low` is the
//!   low-cardinality set, and `all` adds the orchestrator and high-cardinality sets. The Agent's `tagger-list` gives
//!   the tags of each source and no cardinality, so both sets are the union of the sources.
//! - `workload_external_data` answers `{entries: [{pod_uid, container_name, container_id}]}`, with the container ID
//!   without its `container_id://` prefix. Only ADP offers it: the Agent's debug commands do not list External Data.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::core::handle::{Handle, HandleError};
use crate::core::step::{Operation, Uses};

/// The operation that answers with the tags of each entity.
const WORKLOAD_TAGS: &str = "workload_tags";

/// The operation that answers with the External Data entries.
const WORKLOAD_EXTERNAL_DATA: &str = "workload_external_data";

/// The prefix of a container's entity ID.
const CONTAINER_ID_PREFIX: &str = "container_id://";

/// `workload_tags` of `agent-adp`, from `agent-data-plane debug workload tags --json`.
#[derive(Debug)]
pub(super) struct AdpWorkloadTags;

#[async_trait]
impl Operation for AdpWorkloadTags {
    fn name(&self) -> &'static str {
        WORKLOAD_TAGS
    }

    fn uses(&self) -> &'static [Uses] {
        &[Uses::Command("adp")]
    }

    async fn run(&self, on: &Handle<'_>, _args: Value, limit: Duration) -> Result<Value, HandleError> {
        let output = json_output(on, "adp", &["debug", "workload", "tags", "--json"], limit).await?;
        adp_tags(&output).map_err(HandleError::Software)
    }
}

/// `workload_external_data` of `agent-adp`, from `agent-data-plane debug workload external-data --json`.
#[derive(Debug)]
pub(super) struct AdpWorkloadExternalData;

#[async_trait]
impl Operation for AdpWorkloadExternalData {
    fn name(&self) -> &'static str {
        WORKLOAD_EXTERNAL_DATA
    }

    fn uses(&self) -> &'static [Uses] {
        &[Uses::Command("adp")]
    }

    async fn run(&self, on: &Handle<'_>, _args: Value, limit: Duration) -> Result<Value, HandleError> {
        let output = json_output(on, "adp", &["debug", "workload", "external-data", "--json"], limit).await?;
        adp_external_data(&output).map_err(HandleError::Software)
    }
}

/// `workload_tags` of `agent`, from `agent tagger-list --json`.
#[derive(Debug)]
pub(super) struct AgentWorkloadTags;

#[async_trait]
impl Operation for AgentWorkloadTags {
    fn name(&self) -> &'static str {
        WORKLOAD_TAGS
    }

    fn uses(&self) -> &'static [Uses] {
        &[Uses::Command("agent")]
    }

    async fn run(&self, on: &Handle<'_>, _args: Value, limit: Duration) -> Result<Value, HandleError> {
        let output = json_output(on, "agent", &["tagger-list", "--json"], limit).await?;
        agent_tags(&output).map_err(HandleError::Software)
    }
}

/// Runs the named command `command` with `args`, and returns its standard output. A command that exits with a code
/// other than 0 is a software error, which quotes the end of its output.
async fn json_output(on: &Handle<'_>, command: &str, args: &[&str], limit: Duration) -> Result<Vec<u8>, HandleError> {
    let args = args.iter().map(ToString::to_string).collect::<Vec<_>>();
    let exited = on.command(command, &args, &BTreeMap::new(), limit).await?;
    if exited.code != 0 {
        let message = format!("'{} {}' exited with code {}.", command, args.join(" "), exited.code);
        return Err(HandleError::Software(exited.with_output(message)));
    }
    Ok(exited.stdout)
}

#[derive(Deserialize)]
struct AdpEntity {
    entity_id: String,
    tags: AdpTags,
}

#[derive(Deserialize)]
struct AdpTags {
    #[serde(default)]
    low_cardinality: Vec<String>,
    #[serde(default)]
    orchestrator_cardinality: Vec<String>,
    #[serde(default)]
    high_cardinality: Vec<String>,
}

/// Normalizes the output of `agent-data-plane debug workload tags --json`.
fn adp_tags(output: &[u8]) -> Result<Value, String> {
    let listed: Vec<AdpEntity> = serde_json::from_slice(output)
        .map_err(|e| format!("the workload tags of agent-data-plane are not the expected JSON: {}", e))?;
    let entities = listed
        .into_iter()
        .map(|entity| {
            let low = entity.tags.low_cardinality.iter().cloned().collect::<BTreeSet<_>>();
            let all = [
                entity.tags.low_cardinality,
                entity.tags.orchestrator_cardinality,
                entity.tags.high_cardinality,
            ]
            .into_iter()
            .flatten()
            .collect::<BTreeSet<_>>();
            (entity.entity_id, json!({"low": low, "all": all}))
        })
        .collect::<serde_json::Map<_, _>>();
    Ok(json!({ "entities": entities }))
}

#[derive(Deserialize)]
struct AdpExternalData {
    pod_uid: String,
    container_name: String,
    container_id: String,
}

/// Normalizes the output of `agent-data-plane debug workload external-data --json`.
fn adp_external_data(output: &[u8]) -> Result<Value, String> {
    let listed: Vec<AdpExternalData> = serde_json::from_slice(output)
        .map_err(|e| format!("the External Data of agent-data-plane is not the expected JSON: {}", e))?;
    let entries = listed
        .into_iter()
        .map(|entry| {
            let container_id = entry
                .container_id
                .strip_prefix(CONTAINER_ID_PREFIX)
                .unwrap_or(&entry.container_id);
            json!({
                "pod_uid": entry.pod_uid,
                "container_name": entry.container_name,
                "container_id": container_id,
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({ "entries": entries }))
}

#[derive(Deserialize)]
struct AgentTaggerList {
    #[serde(rename = "Entities")]
    entities: BTreeMap<String, AgentEntity>,
}

#[derive(Deserialize)]
struct AgentEntity {
    #[serde(default)]
    tags: BTreeMap<String, Vec<String>>,
}

/// Normalizes the output of `agent tagger-list --json`.
fn agent_tags(output: &[u8]) -> Result<Value, String> {
    let listed: AgentTaggerList = serde_json::from_slice(output)
        .map_err(|e| format!("the tagger list of the Agent is not the expected JSON: {}", e))?;
    let entities = listed
        .entities
        .into_iter()
        .map(|(entity_id, entity)| {
            let tags = entity.tags.into_values().flatten().collect::<BTreeSet<_>>();
            (entity_id, json!({"low": tags, "all": tags}))
        })
        .collect::<serde_json::Map<_, _>>();
    Ok(json!({ "entities": entities }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adp_tags_keep_the_low_cardinality_set_apart() {
        let output = br#"[
            {"entity_id": "container_id://abc", "alias": "x", "tags": {
                "low_cardinality": ["b:1", "a:1"], "orchestrator_cardinality": ["pod_name:p"],
                "high_cardinality": ["container_id:abc"]}},
            {"entity_id": "kubernetes_pod_uid://u", "tags": {"low_cardinality": []}}
        ]"#;
        assert_eq!(
            adp_tags(output).unwrap(),
            json!({"entities": {
                "container_id://abc": {"low": ["a:1", "b:1"], "all": ["a:1", "b:1", "container_id:abc", "pod_name:p"]},
                "kubernetes_pod_uid://u": {"low": [], "all": []},
            }})
        );
    }

    #[test]
    fn adp_external_data_drops_the_container_id_prefix() {
        let output = br#"[
            {"pod_uid": "u", "container_name": "load", "container_id": "container_id://abc"},
            {"pod_uid": "v", "container_name": "app", "container_id": "def"}
        ]"#;
        assert_eq!(
            adp_external_data(output).unwrap(),
            json!({"entries": [
                {"pod_uid": "u", "container_name": "load", "container_id": "abc"},
                {"pod_uid": "v", "container_name": "app", "container_id": "def"},
            ]})
        );
    }

    #[test]
    fn agent_tags_join_the_sources() {
        let output = br#"{"Entities": {
            "container_id://abc": {"tags": {"workloadmeta-container": ["a:1"], "workloadmeta-kubernetes_pod": ["b:1", "a:1"]}}
        }}"#;
        assert_eq!(
            agent_tags(output).unwrap(),
            json!({"entities": {"container_id://abc": {"low": ["a:1", "b:1"], "all": ["a:1", "b:1"]}}})
        );
    }

    #[test]
    fn output_that_is_not_the_expected_json_is_an_error() {
        assert!(adp_tags(b"not json").unwrap_err().contains("agent-data-plane"));
        assert!(adp_tags(br#"{"entities": []}"#).is_err());
        assert!(adp_external_data(br#"[{"pod_uid": "u"}]"#).is_err());
        assert!(agent_tags(b"\"Entities\"").unwrap_err().contains("Agent"));
    }
}
