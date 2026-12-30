//! Runs the witness generator on a small overlay.
//!
//! Cargo doesn't run tests inside a build script, so this test includes the generator's source and calls the entry
//! point that `build.rs` calls.

use datadog_agent_config::{InitialRecovery, LocalRecovery, RecoveryPolicy, UpdateRecovery};
use datadog_agent_config_overlay_model::SchemaOverlay;
use serde_json::json;

#[path = "../build/generated_file.rs"]
mod generated_file;
#[path = "../build/witness_gen.rs"]
mod witness_gen;

/// Returns the source text of a policy. The compiler checks the policy, so the generator can't agree with a text that
/// doesn't compile.
macro_rules! policy_source {
    ($policy:expr) => {{
        const _: RecoveryPolicy = $policy;
        stringify!($policy)
    }};
}

/// Removes the differences that `rustfmt` makes, so that sources compare by their tokens.
fn compact(source: &str) -> String {
    source.split_whitespace().collect::<String>().replace(",}", "}")
}

#[test]
fn generated_leaves_carry_the_declared_recovery_policy() {
    let overlay: SchemaOverlay = serde_json::from_value(json!({
        "inventory": {
            "defers": {
                "support": "partial",
                "pipelines": ["dogstatsd"],
                "description": "D",
                "documentation": "D",
                "recovery": { "local": "defer", "initial": "use_local_or_default", "update": "keep_previous" },
            },
            "rejects": {
                "support": "full",
                "pipelines": ["dogstatsd"],
                "description": "R",
                "recovery": { "local": "reject", "initial": "reject", "update": "reject_update" },
            },
            "section.falls_back": {
                "support": "full",
                "pipelines": ["dogstatsd"],
                "description": "F",
                "recovery": {
                    "local": "use_schema_default",
                    "initial": "use_local_or_default",
                    "update": "use_local_or_default",
                },
            },
            "undeclared": { "support": "full", "pipelines": ["dogstatsd"], "description": "U" },
        },
        "excluded": {},
    }))
    .expect("the overlay deserializes");

    // The generator reads each setting's type from the generated configuration structs.
    let dir = tempfile::tempdir().expect("a temporary directory is created");
    let generated = dir.path().join("src/generated");
    std::fs::create_dir_all(&generated).expect("the generated source directory is created");
    std::fs::write(
        generated.join("datadog_configuration.rs"),
        "pub struct DatadogConfiguration { pub defers: i64, pub rejects: i64, pub section: Section, pub undeclared: i64 }
         pub struct Section { pub falls_back: String }",
    )
    .expect("the configuration structs are written");

    witness_gen::generate(&overlay, dir.path(), dir.path());

    let leaves = compact(&std::fs::read_to_string(dir.path().join("leaves.rs")).expect("the leaves are generated"));
    for (constant, policy) in [
        (
            "DEFERS",
            policy_source!(RecoveryPolicy {
                local: LocalRecovery::Defer,
                initial: InitialRecovery::UseLocalOrDefault,
                update: UpdateRecovery::KeepPrevious
            }),
        ),
        (
            "REJECTS",
            policy_source!(RecoveryPolicy {
                local: LocalRecovery::Reject,
                initial: InitialRecovery::Reject,
                update: UpdateRecovery::RejectUpdate
            }),
        ),
        (
            "SECTION_FALLS_BACK",
            policy_source!(RecoveryPolicy {
                local: LocalRecovery::UseSchemaDefault,
                initial: InitialRecovery::UseLocalOrDefault,
                update: UpdateRecovery::UseLocalOrDefault
            }),
        ),
        ("UNDECLARED", policy_source!(RecoveryPolicy::REJECT)),
    ] {
        let start = format!("pubconst{constant}:Leaf=");
        let leaf = leaves
            .split(';')
            .find(|item| item.contains(&start))
            .unwrap_or_else(|| panic!("no `{constant}` in:\n{leaves}"));
        let expected = format!("recovery:{}", compact(policy));
        assert!(leaf.contains(&expected), "missing `{expected}` in `{leaf}`");
    }
}
