//! The name prefixes under which Agent Data Plane (ADP) may send its own telemetry.
//!
//! ADP publishes its own telemetry under `datadog.agent.`. It sent its liveness gauge as
//! `datadog.agent_data_plane.running` for a while, and must not use that prefix again. Each entry other than
//! `datadog.agent.` needs a comment that gives the reason that ADP does not send the name under `datadog.agent.`.
//! Approve one name in `APPROVED_NAMES` rather than a prefix, unless ADP sends a family of names under the prefix.
//!
//! Panoramic audits each case that runs ADP. When it plans the case, it appends an `intake_from` absence at each
//! `datadog-intake` that an `agent-adp` connects to as `intake`. The absence selects the names that ADP sends under
//! `datadog.` and that are not approved, and expects none. A case that sends such a name in its fixture lists it in
//! `telemetry_name_audit.allow`.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Value};

use crate::core::audit::NameAudit;
use crate::core::step::StepFields;

/// The name prefixes under which ADP may send its own telemetry.
const APPROVED_PREFIXES: &[&str] = &[
    "datadog.agent.",
    // ADP does the trace-agent's work when it runs the APM pipeline, and sends the trace-agent's own telemetry under
    // the trace-agent's names, so that what reads those names keeps working. See `docs/development/telemetry-matrix.md`.
    "datadog.trace_agent.",
];

/// The exact names that ADP may send outside the approved prefixes.
const APPROVED_NAMES: &[&str] = &[
    // The OTLP source sends this usage beacon under the name that the Agent's OTLP receiver uses, so that what reads
    // the beacon of the Agent reads the beacon of ADP too.
    "datadog.otel.gateway.configured",
];

/// The name prefixes of telemetry that ADP forwards from other senders and never makes itself. The audit does not
/// select them.
const FORWARDED_PREFIXES: &[&str] = &[
    // ADP's DogStatsD forwards the client telemetry of every DogStatsD client, such as the Go clients of the Agent's
    // other processes, so nearly every case that runs DogStatsD or APM holds these names.
    "datadog.dogstatsd.client.",
    // The process-agent sends its heartbeat and its host counts through DogStatsD. It runs beside ADP in the Agent's
    // installation on Windows.
    "datadog.process.",
];

/// The name prefix of the namespace that the audit checks. Fixtures seldom send names under it, so a name under it that
/// ADP sends is almost always ADP's own.
const NAMESPACE: &str = "datadog.";

/// How long the audit watches for a name after its first read. ADP aggregates in windows of 10 seconds and flushes
/// every 15 seconds, so a name that ADP makes in the last step of a case can take about 25 seconds to arrive.
const AUDIT_SETTLE: &str = "30s";

/// How long the audit may wait for a read that fails.
const AUDIT_TIMEOUT: &str = "1m";

/// The audit of the names of ADP's own telemetry.
pub(crate) struct TelemetryNameAudit;

impl NameAudit for TelemetryNameAudit {
    fn participant_type(&self) -> &'static str {
        "agent-adp"
    }

    fn connection(&self) -> &'static str {
        "intake"
    }

    fn target_type(&self) -> &'static str {
        "datadog-intake"
    }

    fn step(&self) -> &'static str {
        "intake_from"
    }

    fn fields(&self, on: &str, allow: &[String], dir: &Path) -> StepFields {
        audit_fields(on, allow, dir)
    }

    fn check_allowed(&self, name: &str) -> Result<(), String> {
        let covers = |prefixes: &[&'static str]| prefixes.iter().copied().find(|prefix| name.starts_with(prefix));
        if let Some(prefix) = covers(RETIRED_PREFIXES) {
            return Err(format!(
                "starts with the retired prefix '{}', which ADP must never use again",
                prefix
            ));
        }
        if !name.starts_with(NAMESPACE) {
            return Err(format!(
                "does not start with '{}', so the audit does not select it anyway",
                NAMESPACE
            ));
        }
        if APPROVED_NAMES.contains(&name) {
            return Err("is an approved name, which the audit does not select anyway".to_string());
        }
        match covers(APPROVED_PREFIXES).or_else(|| covers(FORWARDED_PREFIXES)) {
            Some(prefix) => Err(format!(
                "starts with '{}', which the audit does not select anyway",
                prefix
            )),
            None => Ok(()),
        }
    }
}

/// The fields of the `intake_from` step that audits the names that ADP sends to the intake `on`. `allow` holds the
/// names that the case allows on top of the approved prefixes and names. `dir` is the case directory.
fn audit_fields(on: &str, allow: &[String], dir: &Path) -> StepFields {
    let mut not = vec![
        json!({"name_prefix": APPROVED_PREFIXES}),
        json!({"name": APPROVED_NAMES}),
        json!({"name_prefix": FORWARDED_PREFIXES}),
    ];
    if !allow.is_empty() {
        not.push(json!({"name": allow}));
    }
    let values: BTreeMap<String, Value> = [
        ("on", json!(on)),
        ("telemetry", json!("metrics")),
        ("select", json!({"sender": "adp", "name_prefix": NAMESPACE, "not": not})),
        ("count", json!(0)),
        ("settle", json!(AUDIT_SETTLE)),
        ("timeout", json!(AUDIT_TIMEOUT)),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect();
    StepFields {
        values,
        dir: dir.to_path_buf(),
    }
}

/// The prefixes that ADP must never use again. A case cannot allow a name under them.
const RETIRED_PREFIXES: &[&str] = &["datadog.agent_data_plane."];

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn each_approved_prefix_is_a_whole_segment_of_the_datadog_namespace() {
        for prefix in APPROVED_PREFIXES {
            assert!(prefix.starts_with("datadog."), "{}", prefix);
            // A prefix that ends in the middle of a segment, such as `datadog.agent`, also approves
            // `datadog.agent_data_plane.*`.
            assert!(prefix.ends_with('.'), "{}", prefix);
        }
    }

    #[test]
    fn no_approved_prefix_covers_a_retired_one() {
        for prefix in APPROVED_PREFIXES {
            for retired in RETIRED_PREFIXES {
                assert!(
                    !retired.starts_with(prefix) && !prefix.starts_with(retired),
                    "'{}' overlaps the retired '{}'",
                    prefix,
                    retired
                );
            }
        }
    }

    #[test]
    fn each_approved_name_is_sorted_and_no_prefix_covers_it() {
        assert!(APPROVED_NAMES.is_sorted());
        for name in APPROVED_NAMES {
            assert!(name.starts_with("datadog.") && !name.ends_with('.'), "{}", name);
            for prefix in APPROVED_PREFIXES
                .iter()
                .chain(FORWARDED_PREFIXES)
                .chain(RETIRED_PREFIXES)
            {
                assert!(!name.starts_with(prefix), "'{}' covers '{}'", prefix, name);
            }
        }
    }

    /// The idle case writes the approved prefixes and names in its YAML, so that the case reads on its own.
    const IDLE_CASE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../test/integration/cases/adp-self-telemetry-names/config.yaml"
    );

    #[test]
    fn the_idle_case_writes_the_approved_prefixes_and_names() {
        let text = std::fs::read_to_string(IDLE_CASE).unwrap();
        let case: serde_json::Value = serde_saphyr::from_str(&text).unwrap();
        let steps = case["procedure"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|entry| match entry["parallel"].as_array() {
                Some(members) => members.clone(),
                None => vec![entry.clone()],
            });
        let strict: Vec<_> = steps
            .filter(|step| step["count"] == 0 && step["select"]["sender"] == "adp")
            .collect();
        assert_eq!(strict.len(), 1, "the idle case has one strict absence of ADP");
        // Another field in the selector narrows it, and the strict rule then checks fewer names.
        let keys = |value: &serde_json::Value| {
            let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            keys
        };
        assert_eq!(keys(&strict[0]["select"]), ["not", "sender"]);
        assert_eq!(
            strict[0]["select"]["not"],
            json!([{"name_prefix": APPROVED_PREFIXES}, {"name": APPROVED_NAMES}]),
            "update {} to match APPROVED_PREFIXES and APPROVED_NAMES",
            IDLE_CASE
        );
    }

    #[test]
    fn the_approved_prefixes_are_sorted_and_do_not_overlap() {
        for pair in APPROVED_PREFIXES.windows(2) {
            assert!(pair[0] < pair[1], "'{}' comes before '{}'", pair[1], pair[0]);
        }
        for prefix in APPROVED_PREFIXES {
            for other in APPROVED_PREFIXES {
                assert!(
                    prefix == other || !other.starts_with(prefix),
                    "'{}' covers '{}'",
                    prefix,
                    other
                );
            }
        }
    }

    /// Plans a case with an `agent-adp` participant `adp` that connects to `intake` as its `intake`, another intake
    /// `other`, the top-level keys `extra` and the one step `step`. Returns the plan on Linux, or the problems.
    fn plan_case(extra: &str, connect: &str) -> Result<crate::core::plan::CasePlan, Vec<String>> {
        let suite = tempfile::tempdir().unwrap();
        let dir = suite.path().join("case");
        std::fs::create_dir(&dir).unwrap();
        let config = format!(
            "
timeout: 1m
subject_os: [linux]
{}
participants:
  adp:
    type: agent-adp
    subject: true
    {}
  intake: {{type: datadog-intake}}
  other: {{type: datadog-intake}}
procedure:
  - {{step: process_stable_for, on: adp, duration: 1s}}
",
            extra, connect
        );
        std::fs::write(dir.join(crate::core::case::CASE_FILE), config).unwrap();
        crate::load_and_plan(&dir, &std::collections::BTreeMap::new())
            .map(|mut plans| plans.remove(&crate::core::participant::Os::Linux).unwrap())
            .map_err(|errors| errors.iter().map(ToString::to_string).collect())
    }

    const CONNECTED: &str = "connect: {intake: intake.api}";

    #[test]
    fn the_audit_is_the_last_entry_of_a_case_where_adp_sends_to_an_intake() {
        let plan = plan_case("", CONNECTED).unwrap();
        assert_eq!(plan.procedure.len(), 2);
        let crate::core::step::ProcedureNode::Step(audit) = &plan.procedure[1] else {
            panic!("the audit is one step");
        };
        assert!(audit.audit);
        assert!(!plan.procedure[0].steps()[0].audit);
        assert_eq!(audit.name, "intake_from");
        assert_eq!(audit.fields.values["on"], json!("intake"));
        assert_eq!(audit.fields.values["count"], json!(0));
        assert_eq!(
            audit.fields.values["select"],
            json!({"sender": "adp", "name_prefix": "datadog.", "not": [
                {"name_prefix": APPROVED_PREFIXES},
                {"name": APPROVED_NAMES},
                {"name_prefix": FORWARDED_PREFIXES},
            ]})
        );
        // The audit needs no earlier delivery, and runs on its own budget.
        assert_eq!(
            plan.audit_budget,
            audit.step.budget() + crate::core::lifecycle::STEP_SLACK
        );
        // The plan shows it.
        let json = serde_json::to_value(&plan).unwrap();
        assert_eq!(json["procedure"][1]["step"]["audit"], json!(true));
        assert!(json["procedure"][0]["step"].get("audit").is_none());
    }

    #[test]
    fn allowed_names_are_an_exception_of_their_own() {
        let plan = plan_case("telemetry_name_audit: {allow: [datadog.example.fixture]}", CONNECTED).unwrap();
        let audit = &plan.procedure[1].steps()[0];
        assert_eq!(
            audit.fields.values["select"]["not"],
            json!([
                {"name_prefix": APPROVED_PREFIXES},
                {"name": APPROVED_NAMES},
                {"name_prefix": FORWARDED_PREFIXES},
                {"name": ["datadog.example.fixture"]},
            ])
        );
    }

    #[test]
    fn a_case_without_adp_sending_to_an_intake_or_with_the_audit_off_has_no_audit() {
        for (extra, connect) in [
            ("", ""),
            (
                "telemetry_name_audit: {enabled: false, reason: 'the case checks the old name'}",
                CONNECTED,
            ),
        ] {
            let plan = plan_case(extra, connect).unwrap();
            assert_eq!(plan.procedure.len(), 1, "{} {}", extra, connect);
            assert_eq!(plan.audit_budget, Duration::ZERO);
        }
    }

    #[test]
    fn settings_that_cannot_be_honored_are_rejected() {
        for (extra, error) in [
            (
                "telemetry_name_audit: {allow: [datadog.dogstatsd.client.metrics]}",
                "starts with 'datadog.dogstatsd.client.', which the audit does not select",
            ),
            (
                "telemetry_name_audit: {allow: [datadog.process.agent]}",
                "starts with 'datadog.process.', which the audit does not select",
            ),
            (
                "telemetry_name_audit: {allow: [datadog.agent_data_plane.running]}",
                "starts with the retired prefix 'datadog.agent_data_plane.'",
            ),
            (
                "telemetry_name_audit: {enabled: false}",
                "'enabled: false' needs a 'reason'",
            ),
            (
                "telemetry_name_audit: {enabled: false, reason: ' '}",
                "'enabled: false' needs a 'reason'",
            ),
            (
                "telemetry_name_audit: {reason: because}",
                "'reason' says why the audit is off",
            ),
            (
                "telemetry_name_audit: {enabled: false, reason: r, allow: [datadog.x]}",
                "'allow' is not an option when the audit is off",
            ),
            (
                "telemetry_name_audit: {allow: [app.count]}",
                "does not start with 'datadog.'",
            ),
            (
                "telemetry_name_audit: {allow: [datadog.agent.running]}",
                "starts with 'datadog.agent.', which the audit does not select",
            ),
            (
                "telemetry_name_audit: {allow: [datadog.otel.gateway.configured]}",
                "is an approved name, which the audit does not select",
            ),
            ("telemetry_name_audit: {allowed: []}", "unknown field `allowed`"),
        ] {
            let errors = plan_case(extra, CONNECTED).unwrap_err();
            assert!(
                errors.iter().any(|e| e.contains(error)),
                "'{}' is not in: {:?}",
                error,
                errors
            );
        }
    }
}
