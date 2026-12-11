//! Unit tests that keep the saved Agent configuration recordings usable by Rust compatibility tests.
//!
//! The Go program in `lib/datadog-agent/config-recorder/` runs the Agent's configuration code with
//! test inputs and records its stream values and configuration method results. That collection of
//! recordings, the **corpus**, is checked in as `config-recorder/corpus.jsonl`.
//!
//! These tests use [`crate::read`] to validate the file, then compare its Agent commit, input hashes,
//! and covered settings with the vendored schema and recorder files. They
//! also check size limits, recorded environment sources, and unique identities for recorded reads.
//! Failures identify stale or invalid recordings before other tests use them to judge ADP behavior.
//!
//! All checks read local files; they need neither Go nor Docker. They belong in this crate because
//! they validate the recordings, not ADP's configuration types or its agreement with the Agent.

#![allow(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use datadog_agent_config_overlay_model::schema_gen::{load_schema_from_value, EnvBinding};
use datadog_agent_config_overlay_model::{load_resolved_schema, Files};
use sha2::{Digest, Sha256};

use crate::{Case, Corpus, Group, Inputs, KeyLine, Outcome, Source, REVIEWED_AT_AGENT_COMMIT};

const SIZE_CAP: usize = 560_000;

/// The most bytes of corpus lines the `depth` group may take, summed over its case and key lines.
const DEPTH_BUDGET: usize = 80_000;

/// The command that regenerates the corpus, named in every staleness failure.
const REGENERATE: &str = "make build-agent-config-corpus";

/// Added to failures that regeneration may not fix.
const DISAGREE: &str = "if it still fails after regenerating, the reader's lists or the generator disagree with the \
                        contract";

/// Keys an env-only `breadth` or `unsupported` case may stream from a source other than
/// `environment-variable`, each with the reason.
const ENV_SOURCE_EXCEPTIONS: &[(&str, &str)] = &[];

/// `lib/datadog-agent/config-corpus/`, where this crate lives.
fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// `lib/datadog-agent/config-recorder/`.
fn recorder_dir() -> PathBuf {
    crate_dir().join("..").join("config-recorder")
}

/// `lib/datadog-agent/config/`, which holds the vendored schema pin. This crate cannot depend on it directly.
fn config_dir() -> PathBuf {
    crate_dir().join("..").join("config")
}

fn corpus_bytes() -> Vec<u8> {
    let path = recorder_dir().join("corpus.jsonl");
    std::fs::read(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}; run `{REGENERATE}`", path.display()))
}

/// The corpus model, or `None` when it breaks the format. `corpus_lines_read_strictly` reports
/// that case, so the other checks step aside and each break fails exactly one test.
fn corpus() -> Option<Corpus> {
    match crate::read(&corpus_bytes()) {
        Ok(c) => Some(c),
        Err(v) => {
            eprintln!(
                "skipped: the corpus breaks {} format rule(s); see corpus_lines_read_strictly",
                v.len()
            );
            None
        }
    }
}

#[test]
fn corpus_lines_read_strictly() {
    let Err(violations) = crate::read(&corpus_bytes()) else {
        return;
    };
    let shown: Vec<String> = violations.iter().map(ToString::to_string).collect();
    panic!(
        "corpus.jsonl breaks {} format rule(s); regenerate it with `{REGENERATE}`; {DISAGREE}:\n{}",
        violations.len(),
        shown.join("\n")
    );
}

#[test]
fn corpus_within_size_cap() {
    let len = corpus_bytes().len();
    assert!(
        len <= SIZE_CAP,
        "corpus.jsonl is {len} bytes, over the {SIZE_CAP}-byte cap; shrink the cases and run `{REGENERATE}`"
    );
}

/// The `depth` group's lines must fit its budget. Count every line for the variant's case or one
/// of its single-key parts (`<variant>--<key>`), including newlines.
#[test]
fn depth_group_within_budget() {
    let Some(corpus) = corpus() else {
        return;
    };
    let depth: BTreeSet<&str> = corpus
        .cases
        .iter()
        .filter(|c| c.group == Group::Depth)
        .map(|c| c.name.as_str())
        .collect();
    let bytes = corpus_bytes();
    let mut per_variant: BTreeMap<String, usize> = BTreeMap::new();
    // A key line has no `case` member: it belongs to the case line before it (record.md §5).
    let mut open_case = String::new();
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        let value: serde_json::Value =
            serde_json::from_slice(line).unwrap_or_else(|e| panic!("corpus line is not JSON: {e}"));
        match value.get("type").and_then(serde_json::Value::as_str) {
            Some("case") => {
                open_case = value
                    .get("case")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
            }
            Some("key") => {}
            _ => continue,
        }
        let case = open_case.as_str();
        if !depth.contains(case) {
            continue;
        }
        let variant = case.split_once("--").map_or(case, |(root, _)| root);
        *per_variant.entry(variant.to_string()).or_default() += line.len();
    }
    let total: usize = per_variant.values().sum();
    if total <= DEPTH_BUDGET {
        return;
    }
    let mut listed: Vec<(&String, &usize)> = per_variant.iter().collect();
    listed.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let shown: Vec<String> = listed.iter().map(|(v, n)| format!("{v}: {n}")).collect();
    panic!(
        "the depth group's corpus lines are {total} bytes, over the {DEPTH_BUDGET}-byte budget; cut variants from \
         the bottom of the depth variant table in lib/datadog-agent/config-recorder/docs/case.md §3.2.1 and run \
         `{REGENERATE}`. Bytes per variant:\n{}",
        shown.join("\n")
    );
}

/// Checks the corpus commit and reviewed-lists commit independently against the schema pin, so a
/// schema bump reports both mismatches rather than hiding the reviewed-lists check behind the
/// staleness one. `recorded` is `None` when the corpus breaks the format;
/// `corpus_lines_read_strictly` reports that error.
fn pin_problems(recorded: Option<&str>, reviewed: &str, pin: &str) -> Vec<String> {
    let mut problems = Vec::new();
    if let Some(recorded) = recorded {
        if recorded != pin {
            problems.push(format!(
                "the corpus was recorded at Agent commit {recorded}, but _version.txt pins {pin}; the corpus is \
                 stale; run `{REGENERATE}`"
            ));
        }
    }
    if reviewed != pin {
        problems.push(format!(
            "_version.txt pins Agent commit {pin}, but the corpus reader's lists of sources, getters and groups \
             were reviewed at {reviewed}; re-check them in datadog-agent-config-corpus against \
             pkg/config/model/types.go at the new pin, then bump REVIEWED_AT_AGENT_COMMIT"
        ));
    }
    problems
}

#[test]
fn corpus_pin_matches_vendored_schema() {
    let path = config_dir().join("schema").join("core").join("_version.txt");
    let pin = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let pin = pin.trim();
    let recorded = corpus().map(|c| c.header.agent_commit);
    let problems = pin_problems(recorded.as_deref(), REVIEWED_AT_AGENT_COMMIT, pin);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[cfg(test)]
mod pin_problems_tests {
    use super::pin_problems;

    #[test]
    fn both_facts_are_named_when_both_are_wrong() {
        let problems = pin_problems(Some("aaa"), "bbb", "ccc");
        assert_eq!(problems.len(), 2, "{problems:#?}");
        assert!(problems[0].contains("corpus is"), "{problems:#?}");
        assert!(problems[0].contains("make build-agent-config-corpus"), "{problems:#?}");
        assert!(problems[1].contains("re-check them"), "{problems:#?}");
    }

    #[test]
    fn no_problems_when_both_facts_agree() {
        assert!(pin_problems(Some("aaa"), "aaa", "aaa").is_empty());
    }

    #[test]
    fn missing_corpus_skips_only_the_staleness_check() {
        assert_eq!(pin_problems(None, "aaa", "aaa").len(), 0);
        assert_eq!(pin_problems(None, "bbb", "aaa").len(), 1);
    }
}

/// Collects regular files below `dir`, skipping any path component that starts with `.`.
fn collect_files(root: &Path, rel: &str, out: &mut Vec<String>) {
    let dir = root.join(rel);
    let entries = std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("cannot list {}: {e}", dir.display()));
    for entry in entries {
        let entry = entry.unwrap_or_else(|e| panic!("cannot list {}: {e}", dir.display()));
        let name = entry.file_name().into_string().expect("recorder paths are UTF-8");
        if name.starts_with('.') {
            continue;
        }
        let path = format!("{rel}/{name}");
        // `find -type f` does not follow symlinks, so neither does this.
        let kind = entry.file_type().expect("file type");
        if kind.is_dir() {
            collect_files(root, &path, out);
        } else if kind.is_file() {
            out.push(path);
        }
    }
}

/// Lists the recorder files the inputs digest covers, sorted by relative path as bytes.
fn digest_input_files(root: &Path) -> Vec<String> {
    let mut files = vec!["agent_codegen.py".to_string(), "pins.env".to_string()];
    collect_files(root, "go", &mut files);
    collect_files(root, "cases", &mut files);
    files.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    files
}

/// Reports whether a line of `accepted_inputs_digests.txt` pairs `current` with `recorded`. Each
/// line is the current inputs digest, the corpus header's `inputs_digest` and a reason. Blank lines
/// and lines starting with `#` are skipped.
fn digest_accepted(accepted: &str, current: &str, recorded: &str) -> bool {
    accepted
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .any(|line| {
            let mut fields = line.split_whitespace();
            fields.next() == Some(current) && fields.next() == Some(recorded)
        })
}

#[cfg(test)]
mod digest_accepted_tests {
    use super::digest_accepted;

    #[test]
    fn a_line_must_pair_both_digests() {
        let accepted = "# comment\n\nsha256:new sha256:old the corpus is unaffected\n";
        assert!(digest_accepted(accepted, "sha256:new", "sha256:old"));
        assert!(!digest_accepted(accepted, "sha256:new", "sha256:rerecorded"));
        assert!(!digest_accepted(accepted, "sha256:other", "sha256:old"));
        assert!(!digest_accepted(
            "# sha256:new sha256:old\n",
            "sha256:new",
            "sha256:old"
        ));
    }
}

#[test]
fn corpus_inputs_digest_is_current() {
    let root = recorder_dir();
    let mut listing = String::new();
    for f in &digest_input_files(&root) {
        let bytes = std::fs::read(root.join(f)).unwrap_or_else(|e| panic!("cannot read {f}: {e}"));
        let hex: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
        listing.push_str(&format!("{hex}  {f}\n"));
    }
    let digest: String = Sha256::digest(listing.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let expected = format!("sha256:{digest}");
    let Some(corpus) = corpus() else { return };
    let recorded = corpus.header.inputs_digest;
    if recorded == expected {
        return;
    }
    let accepted_path = root.join("accepted_inputs_digests.txt");
    let accepted = std::fs::read_to_string(&accepted_path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", accepted_path.display()));
    assert!(
        digest_accepted(&accepted, &expected, &recorded),
        "the recorder's inputs (go/, cases/, agent_codegen.py, pins.env) changed since the corpus was \
         recorded; the corpus is stale, run `{REGENERATE}`. If the corpus is still correct, add \
         `{expected} {recorded} <reason>` to accepted_inputs_digests.txt instead"
    );
}

/// How a case sets its keys, from its `inputs`. YAML breadth cases also carry `set` updates.
fn input_source(inputs: &Inputs) -> &'static str {
    let other = inputs.fleet_policy.is_some() || !inputs.cli.is_empty();
    match (
        inputs.env.is_some(),
        inputs.yaml.is_some(),
        inputs.updates.is_empty(),
        other,
    ) {
        (false, false, true, false) => "none",
        (true, false, true, false) => "env",
        (false, true, _, false) => "yaml",
        _ => "other",
    }
}

/// The key lines of a case that started; a startup error records none.
fn key_lines(case: &Case) -> impl Iterator<Item = &KeyLine> {
    let keys = match &case.outcome {
        Outcome::Started(s) => s.keys.as_slice(),
        Outcome::StartupError(_) => &[],
    };
    keys.iter()
}

/// The recorded case groups are complete and consistent with the surface (the keys of the baseline
/// case) and the vendored schema. The check reads nothing that changes between recordings except the
/// schema pin, so a change to ADP's support for a key cannot fail it.
#[test]
fn corpus_groups_are_complete() {
    let Some(corpus) = corpus() else { return };
    let surface: BTreeSet<String> = corpus
        .surface()
        .expect("the baseline case did not start; run the recorder and read its startup error")
        .into_iter()
        .map(str::to_string)
        .collect();
    let files = Files::default();
    let schema = load_resolved_schema(&files.datadog_schema).unwrap_or_else(|e| panic!("schema: {e}"));
    let fields = load_schema_from_value(&schema);
    let leaves: BTreeSet<String> = fields.keys().map(|k| k.to_lowercase()).collect();
    let env_leaves: BTreeSet<String> = fields
        .iter()
        .filter(|(_, f)| !matches!(f.env, EnvBinding::None))
        .map(|(k, _)| k.to_lowercase())
        .collect();

    // (group, source) -> keys, and key -> the groups that record it.
    let mut sets: BTreeMap<(Group, &'static str), BTreeSet<String>> = BTreeMap::new();
    let mut groups_of: BTreeMap<String, BTreeSet<Group>> = BTreeMap::new();
    let mut problems = Vec::new();
    // Per group: (cases that started, cases with a startup error).
    let mut outcomes: BTreeMap<Group, (usize, usize)> = BTreeMap::new();
    for case in &corpus.cases {
        let source = input_source(&case.inputs);
        let expected_source = match case.group {
            Group::Baseline => Some(&["none"][..]),
            Group::Breadth | Group::Unsupported | Group::Excluded | Group::Unknown => Some(&["env", "yaml"][..]),
            Group::Depth | Group::Behavior => None,
        };
        if expected_source.is_some_and(|s| !s.contains(&source)) {
            problems.push(format!(
                "case {}: group {} with inputs of kind {source}",
                case.name, case.group
            ));
        }
        let counts = outcomes.entry(case.group).or_default();
        match case.outcome {
            Outcome::Started(_) => counts.0 += 1,
            Outcome::StartupError(_) => counts.1 += 1,
        }
        for line in key_lines(case) {
            let key = line.key.to_lowercase();
            groups_of.entry(key.clone()).or_default().insert(case.group);
            sets.entry((case.group, source)).or_default().insert(key);
        }
    }

    let recorded = |group: Group, source: &'static str| sets.get(&(group, source)).cloned().unwrap_or_default();
    let describe = |k: &str| {
        let actual = groups_of
            .get(k)
            .map(|g| g.iter().map(|g| g.as_str()).collect::<Vec<_>>().join(", "))
            .unwrap_or_else(|| "absent".into());
        format!("  {k}: recorded in {actual}")
    };
    let mut compare = |label: &str, expected: BTreeSet<String>, actual: BTreeSet<String>| {
        for (what, diff) in [
            ("missing from", &expected - &actual),
            ("unexpected in", &actual - &expected),
        ] {
            if !diff.is_empty() {
                let shown: Vec<String> = diff.iter().take(20).map(|k| describe(k)).collect();
                problems.push(format!("{} key(s) {what} {label}:\n{}", diff.len(), shown.join("\n")));
            }
        }
    };
    compare("breadth yaml cases", surface.clone(), recorded(Group::Breadth, "yaml"));
    compare(
        "breadth env cases",
        &surface & &env_leaves,
        recorded(Group::Breadth, "env"),
    );
    let unsupported_keys = &recorded(Group::Unsupported, "env") | &recorded(Group::Unsupported, "yaml");
    compare(
        "unsupported cases (keys in the baseline case)",
        BTreeSet::new(),
        &unsupported_keys & &surface,
    );
    let excluded_keys = &recorded(Group::Excluded, "env") | &recorded(Group::Excluded, "yaml");
    compare(
        "excluded cases (keys in the baseline case)",
        BTreeSet::new(),
        &excluded_keys & &surface,
    );
    let unknown_keys = &recorded(Group::Unknown, "env") | &recorded(Group::Unknown, "yaml");
    compare(
        "unknown cases (keys that are schema leaves)",
        BTreeSet::new(),
        &unknown_keys & &leaves,
    );
    let depth_keys: BTreeSet<String> = sets
        .iter()
        .filter(|((group, _), _)| *group == Group::Depth)
        .flat_map(|(_, keys)| keys.iter().cloned())
        .collect();
    compare(
        "depth cases (keys that are not in the baseline case)",
        &depth_keys & &surface,
        depth_keys.clone(),
    );
    for group in [Group::Unsupported, Group::Excluded, Group::Unknown] {
        let (started, failed) = outcomes.get(&group).copied().unwrap_or_default();
        if started == 0 {
            problems.push(format!("no case of group {group} started"));
        }
        if failed > 0 {
            problems.push(format!("{failed} case(s) of group {group} ended in a startup error"));
        }
    }
    let depth_cases: Vec<&str> = corpus
        .cases
        .iter()
        .filter(|case| case.group == Group::Depth)
        .map(|case| case.name.as_str())
        .collect();
    if depth_cases.is_empty() {
        problems.push("no case of group depth".to_string());
    }
    for name in depth_cases.iter().filter(|name| !name.starts_with("depth-")) {
        problems.push(format!(
            "case {name}: group depth, but the name does not start with `depth-`"
        ));
    }

    assert!(
        problems.is_empty(),
        "the corpus's case groups are incomplete or disagree with the vendored schema; if the Agent schema pin or \
         the recorder changed, run `{REGENERATE}`; {DISAGREE}:\n{}",
        problems.join("\n")
    );
}

#[test]
fn corpus_env_cases_stream_env_source() {
    let Some(corpus) = corpus() else { return };
    let mut env_cases = 0;
    let mut violations = BTreeMap::new();
    for case in &corpus.cases {
        let env_only = matches!(case.group, Group::Breadth | Group::Unsupported) && input_source(&case.inputs) == "env";
        if !env_only {
            continue;
        }
        env_cases += 1;
        for line in key_lines(case) {
            let source = line.snapshot.as_ref().map(|s| s.source);
            if source != Some(Source::EnvironmentVariable) {
                let shown = source.map_or("absent", Source::as_str);
                violations.insert(line.key.clone(), format!("case {}: streamed source {shown}", case.name));
            }
        }
    }
    assert!(
        env_cases > 0,
        "the corpus has no env-only breadth or unsupported case; run `{REGENERATE}`; {DISAGREE}"
    );
    let excepted: BTreeSet<&str> = ENV_SOURCE_EXCEPTIONS.iter().map(|(k, _)| *k).collect();
    let unexpected: Vec<String> = violations
        .iter()
        .filter(|(k, _)| !excepted.contains(k.as_str()))
        .map(|(k, v)| format!("  {k}: {v}"))
        .collect();
    let stale: Vec<&str> = excepted
        .iter()
        .filter(|k| !violations.contains_key(**k))
        .copied()
        .collect();
    assert!(
        unexpected.is_empty() && stale.is_empty(),
        "env-only breadth/unsupported keys must stream source environment-variable; check the key's env name \
         against the Agent and run `{REGENERATE}`:\n{}\nexceptions that no longer apply: {stale:?}",
        unexpected.join("\n")
    );
}

/// Batch splitting must not give two reads the same expectation identity.
#[test]
fn check_origins_uniquely_identify_reads() {
    let Some(corpus) = corpus() else { return };
    // (origin, key, checkpoint, getter) -> the case that recorded the read.
    let mut seen: BTreeMap<(String, &str, &'static str, String), &str> = BTreeMap::new();
    let mut duplicates = Vec::new();
    for case in &corpus.cases {
        let origin = case.check_origin();
        assert!(!origin.is_empty(), "case {}: empty check origin", case.name);
        for line in key_lines(case) {
            let mut checkpoints: Vec<(&str, &crate::Read)> = vec![("snapshot", &line.reads.snapshot)];
            if let Some(final_) = &line.reads.final_ {
                checkpoints.push(("final", final_));
            }
            for (checkpoint, read) in checkpoints {
                for getter in &read.getters {
                    let id = (
                        origin.to_string(),
                        line.key.as_str(),
                        checkpoint,
                        getter.getter.to_string(),
                    );
                    if let Some(first) = seen.insert(id, case.name.as_str()) {
                        duplicates.push(format!(
                            "  ({origin}, {}, {checkpoint}, {}): cases {first} and {}",
                            line.key, getter.getter, case.name
                        ));
                    }
                }
            }
        }
    }
    assert!(!seen.is_empty(), "the corpus has no recorded getter reads");
    assert!(
        duplicates.is_empty(),
        "{} read(s) share a (check origin, key, checkpoint, getter) identity:\n{}",
        duplicates.len(),
        duplicates.join("\n")
    );
}

/// A schema node: a setting or a section.
type SchemaNode = serde_json::Map<String, serde_json::Value>;

/// A schema shape that no config recorder case covers because the schema at the pin has no setting of that shape.
struct UnrecordedShape {
    /// Whether a setting node has the shape.
    matches: fn(&SchemaNode) -> bool,
    /// What the schema update that adds the shape must also do.
    message: &'static str,
}

const UNRECORDED_SHAPES: &[UnrecordedShape] = &[UnrecordedShape {
    matches: |setting| {
        let numeric = matches!(setting.get("type").and_then(|t| t.as_str()), Some("integer" | "number"));
        // Tags are a list in the schema today; accept a lone string too, so a malformed edit cannot hide the tag.
        let duration_tag = match setting.get("tags") {
            Some(serde_json::Value::Array(tags)) => tags.iter().any(|t| t.as_str() == Some("golang_type:duration")),
            Some(serde_json::Value::String(tag)) => tag == "golang_type:duration",
            _ => false,
        };
        numeric && duration_tag
    },
    message: "the schema now has integer or number settings tagged `golang_type:duration`; add a config recorder \
                  case that reads such a key with each duration spelling",
}];

/// The resolved vendored schema as JSON.
fn vendored_schema_json() -> serde_json::Value {
    let files = Files::default();
    let schema = load_resolved_schema(&files.datadog_schema).unwrap_or_else(|e| panic!("schema: {e}"));
    // The schema's mapping keys are all strings, so it converts to JSON losslessly for traversal.
    serde_json::to_value(&schema).unwrap_or_else(|e| panic!("schema as JSON: {e}"))
}

/// Collect every `node_type: setting` node under `properties`, with its dotted path.
fn collect_settings<'a>(properties: &'a SchemaNode, prefix: &str, out: &mut Vec<(String, &'a SchemaNode)>) {
    for (name, node) in properties {
        let Some(node) = node.as_object() else {
            continue;
        };
        let path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}.{name}")
        };
        if node.get("node_type").and_then(|t| t.as_str()) == Some("setting") {
            out.push((path, node));
        } else if let Some(children) = node.get("properties").and_then(|p| p.as_object()) {
            collect_settings(children, &path, out);
        }
    }
}

/// Every setting of the vendored schema, with its dotted path.
fn vendored_settings(schema: &serde_json::Value) -> Vec<(String, &SchemaNode)> {
    let properties = schema
        .get("properties")
        .and_then(|p| p.as_object())
        .expect("the vendored schema has a root `properties` mapping");
    let mut settings = Vec::new();
    collect_settings(properties, "", &mut settings);
    settings
}

#[test]
fn vendored_schema_has_no_unrecorded_shapes() {
    let schema = vendored_schema_json();
    let settings = vendored_settings(&schema);
    let mut problems = Vec::new();
    for shape in UNRECORDED_SHAPES {
        let found: Vec<&str> = settings
            .iter()
            .filter(|(_, setting)| (shape.matches)(setting))
            .map(|(path, _)| path.as_str())
            .collect();
        if !found.is_empty() {
            problems.push(format!("{}: {}", shape.message, found.join(", ")));
        }
    }
    assert!(
        problems.is_empty(),
        "{}\nwrite the cases in lib/datadog-agent/config-recorder/cases/, then run `{REGENERATE}`",
        problems.join("\n")
    );
}

/// A recorded `renamed-key-*` case, reduced to what rename coverage needs.
struct RenameCase<'a> {
    /// Whether the case sets environment variables.
    by_env: bool,
    /// Whether the case supplies a `datadog.yaml`.
    by_yaml: bool,
    /// The keys the case recorded.
    keys: BTreeSet<&'a str>,
}

/// One problem per renamed setting that lacks an env or a YAML `renamed-key-*` case recording it and all its
/// former names.
fn rename_coverage_problems(renamed: &BTreeMap<String, Vec<String>>, cases: &[RenameCase<'_>]) -> Vec<String> {
    let mut problems = Vec::new();
    for (key, formers) in renamed {
        let covering: Vec<&RenameCase<'_>> = cases
            .iter()
            .filter(|case| {
                std::iter::once(key)
                    .chain(formers)
                    .all(|k| case.keys.contains(k.as_str()))
            })
            .collect();
        let missing: Vec<&str> = [
            ("env", covering.iter().any(|c| c.by_env)),
            ("YAML", covering.iter().any(|c| c.by_yaml)),
        ]
        .into_iter()
        .filter(|(_, covered)| !covered)
        .map(|(input, _)| input)
        .collect();
        if !missing.is_empty() {
            problems.push(format!(
                "  {key} (renamed from {}): no {} case",
                formers.join(", "),
                missing.join(" or ")
            ));
        }
    }
    problems
}

/// Every setting the vendored schema renames (`renamed_from`) has `renamed-key-*` cases, one by env and one by
/// YAML, that record it and all its former names. A schema update that renames another setting must add them.
#[test]
fn renamed_settings_have_recorder_cases() {
    let Some(corpus) = corpus() else { return };
    let schema = vendored_schema_json();
    let renamed: BTreeMap<String, Vec<String>> = vendored_settings(&schema)
        .into_iter()
        .filter_map(|(path, setting)| {
            let formers = setting.get("renamed_from")?.as_object()?;
            Some((path, formers.keys().cloned().collect()))
        })
        .collect();
    let cases: Vec<RenameCase<'_>> = corpus
        .cases
        .iter()
        .filter(|case| case.name.starts_with("renamed-key-"))
        .map(|case| RenameCase {
            by_env: case.inputs.env.is_some(),
            by_yaml: case.inputs.yaml.is_some(),
            keys: key_lines(case).map(|line| line.key.as_str()).collect(),
        })
        .collect();
    let problems = rename_coverage_problems(&renamed, &cases);
    assert!(
        problems.is_empty(),
        "renamed settings without config recorder cases:\n{}\nadd `renamed-key-*` cases in \
         lib/datadog-agent/config-recorder/cases/ that set each one under its current and former names, by env and \
         by YAML, and record all of those names, then run `{REGENERATE}`",
        problems.join("\n")
    );
}

#[cfg(test)]
mod rename_coverage_problems_tests {
    use std::collections::BTreeMap;

    use super::{rename_coverage_problems, RenameCase};

    fn renamed() -> BTreeMap<String, Vec<String>> {
        BTreeMap::from([("new_key".to_string(), vec!["old_key".to_string()])])
    }

    fn case(by_env: bool, by_yaml: bool, keys: &[&'static str]) -> RenameCase<'static> {
        RenameCase {
            by_env,
            by_yaml,
            keys: keys.iter().copied().collect(),
        }
    }

    #[test]
    fn env_and_yaml_cases_cover_a_rename() {
        let cases = [
            case(true, false, &["new_key", "old_key"]),
            case(false, true, &["new_key", "old_key"]),
        ];
        assert!(rename_coverage_problems(&renamed(), &cases).is_empty());
    }

    #[test]
    fn a_missing_input_is_named() {
        let cases = [case(false, true, &["new_key", "old_key"])];
        let problems = rename_coverage_problems(&renamed(), &cases);
        assert_eq!(problems, ["  new_key (renamed from old_key): no env case"]);
    }

    #[test]
    fn a_case_must_record_the_former_name() {
        let cases = [case(true, true, &["new_key"])];
        let problems = rename_coverage_problems(&renamed(), &cases);
        assert_eq!(problems, ["  new_key (renamed from old_key): no env or YAML case"]);
    }
}
