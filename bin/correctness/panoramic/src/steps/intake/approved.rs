//! The name prefixes under which Agent Data Plane (ADP) may send its own telemetry.
//!
//! ADP publishes its own telemetry under `datadog.agent.`. It sent its liveness gauge as
//! `datadog.agent_data_plane.running` for a while, and must not use that prefix again. Each entry other than
//! `datadog.agent.` needs a comment that gives the reason that ADP does not send the name under `datadog.agent.`.

/// The name prefixes under which ADP may send its own telemetry.
// TODO(telemetry-name-audit): the automatic audit reads the list. Until then, only tests do.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const APPROVED_PREFIXES: &[&str] = &[
    "datadog.agent.",
    // ADP does the trace-agent's work when it runs the APM pipeline, and sends the trace-agent's own telemetry under
    // the trace-agent's names, so that what reads those names keeps working. See `docs/development/telemetry-matrix.md`.
    "datadog.trace_agent.",
];

/// The prefixes that ADP must never use again.
#[cfg(test)]
const RETIRED_PREFIXES: &[&str] = &["datadog.agent_data_plane."];

#[cfg(test)]
mod tests {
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

    /// The idle case writes the approved prefixes in its YAML, so that the case reads on its own.
    const IDLE_CASE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../test/integration/cases/adp-self-telemetry-names/config.yaml"
    );

    #[test]
    fn the_idle_case_writes_the_approved_prefixes() {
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
        assert_eq!(keys(&strict[0]["select"]["not"]), ["name_prefix"]);
        let written: Vec<&str> = strict[0]["select"]["not"]["name_prefix"]
            .as_array()
            .unwrap()
            .iter()
            .map(|prefix| prefix.as_str().unwrap())
            .collect();
        assert_eq!(
            written, APPROVED_PREFIXES,
            "update {} to match APPROVED_PREFIXES",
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
}
