//! Compares every replay result with the hand-edited expectation table in `expected.rs`.
//!
//! The default expectation is that ADP matches the recorded Agent. A check is one comparison,
//! identified by [`CheckKey`]: the case's stable origin (`Case::check_origin`), the tier, the
//! checkpoint (or, for a translation check, the semantic update key and its occurrence), the
//! getter, and the setting key. An [`Expectation`] names one check and the exact ADP result
//! that is expected today. Each entry is used exactly once: a check with no entry fails, an entry
//! with no check (or two entries for one check) fails, and so does an entry whose result changed.
//!
//! The corpus alone decides which checks exist; ADP's current support decides only their results.
//! The leaf and bootstrap tiers check the key lines whose key is in the recorded surface, the key
//! set of the baseline case (`Corpus::surface`). The deserialize, translate and validate tiers check
//! every operation the case records, whether or not ADP models its key.
//!
//! A check only exists where a comparison was actually performed. A recorded read whose getter no
//! leaf kind stands for, an explicit-only read, a read of another getter than the one compared, or
//! a read of a leaf whose type has no comparison rule produces no check at all: an expectation that
//! names it is unused, never an improvement. A recorded result whose shape does not match its
//! getter is a corpus fault and always fails.
//!
//! The deserialize, translate and validate tiers check every operation of a replayed stream (an
//! update's setting, or each setting a snapshot carries), under the key the case recorded, at each
//! stage that actually ran, and record successes too: a key that passes gets a check that passes,
//! so an expectation pinning a rejection becomes "this check now passes" the moment the rejection
//! is fixed, while a removed key or a check that never runs again stays "no check has this
//! identity." A stage that did not run because an earlier one failed yields no check and is never
//! inferred to have succeeded. Validation is compared with the contract in `expected_validation`,
//! which is stated from the streamed `api_key`, not read back from the validator. Two results that
//! share one identity are an ambiguous check and fail; none is merged away.
//!
//! A recorded panic or case fault abandons the checks its case had left, and always fails. Its report
//! lists every expectation for a key that case holds, in the abandoned tiers, whose check did not run:
//! the identity, the expected ADP result and where the entry is written. Each such expectation is
//! listed by the first abandonment that covers it and is not reported again as unused; the listing
//! says only that the check did not run, not why.
//!
//! Two kinds of entry exist:
//!
//! - [`Status::KnownBug`]: ADP is wrong today; the desired result is the Agent's. The entry pins
//!   today's result, and fails with "remove this check's known-bug expectation" once ADP matches.
//! - [`Status::Intentional`]: ADP deliberately differs, or the difference cannot be removed by ADP
//!   (the Agent's wire format loses a number, the Agent writes a value only at startup). The entry
//!   pins the exact result and the reason.
//!
//! A panic in a production call is not an expected result: it always fails.
//!
//! For bootstrap (loading YAML and environment before the Agent stream arrives), `platform_defaults`
//! computes intentional entries from the schema and recording. A duplicate handwritten entry fails;
//! neither entry replaces the other.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::panic::Location;

use datadog_agent_config_corpus::{Case, Corpus, Getter, GetterResult, GoFloat, GoValue, Outcome};
use saluki_config::dynamic::ConfigUpdate;
use serde_json::Value as JsonValue;

use super::bootstrap::corpus_bootstrap;
use super::compare::{Reason, Verdict};
use super::derived::corpus_derived_rows;
use super::driver::{case_updates, replay_updates, Commit, Stage, StepRecord, Validation};
use super::leaf_replay::{corpus_rows, lookup, Checkpoint, Fault, Isolator, RowResult};
use super::platform_defaults::PlatformDefaults;
use super::{guard, Panicked};
use crate::source::SourceTree;

/// The directory of the handwritten case files, relative to the repository root.
const CASES_DIR: &str = "lib/datadog-agent/config-recorder/cases";

/// The generated corpus, relative to the repository root.
const CORPUS_FILE: &str = "lib/datadog-agent/config-recorder/corpus.jsonl";

/// Which replay produced a check.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Tier {
    /// A streamed setting deserialized in isolation, against a recorded getter.
    Leaf,
    /// A value ADP computes from several settings, against a recorded getter.
    Derived,
    /// What ADP's own `datadog.yaml` and environment reader reads, against a recorded getter.
    Bootstrap,
    /// Whether the whole configuration still deserializes after a streamed update, by operation:
    /// the update's setting, or each setting a snapshot carries.
    Deserialize,
    /// Whether a streamed update translates: each operation it carries, against the Agent's
    /// acceptance of the same update.
    Translate,
    /// The typed result of validating what an update translated to, by operation. The contract is
    /// stated in [`expected_validation`], not read back from the validator.
    Validate,
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Tier::Leaf => "leaf",
            Tier::Derived => "derived",
            Tier::Bootstrap => "bootstrap",
            Tier::Deserialize => "deserialize",
            Tier::Translate => "translate",
            Tier::Validate => "validate",
        })
    }
}

impl Tier {
    /// Tiers that one replay produces together: a panic abandons the rest of all of them.
    fn family(self) -> u8 {
        match self {
            Tier::Leaf => 0,
            Tier::Derived => 1,
            Tier::Bootstrap => 2,
            Tier::Deserialize | Tier::Translate | Tier::Validate => 3,
        }
    }
}

/// The identity of one check.
///
/// `at` is `snapshot`, `final`, or `update <key> #<n>` (the nth update of that key in the case).
/// `getter` is the recorded getter, or `-` for a translation check.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct CheckKey {
    pub(crate) origin: String,
    pub(crate) tier: Tier,
    pub(crate) at: String,
    pub(crate) getter: String,
    pub(crate) key: String,
}

impl fmt::Display for CheckKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "origin {} / {} / {} / getter {} / key {}",
            self.origin, self.tier, self.at, self.getter, self.key
        )
    }
}

/// What ADP produced for a check whose result is not a match.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Adp {
    /// ADP computed this value, rendered exactly.
    Value(String),
    /// ADP returned exactly this error text.
    Error(String),
    /// A production call panicked. Cannot be an expected result.
    Panic(String),
    /// The recorded result does not have its getter's shape, so no comparison is possible. A corpus
    /// fault that cannot be an expected result.
    Corpus(String),
}

impl Adp {
    /// ADP computed this value, rendered exactly.
    pub(crate) fn value(v: impl Into<String>) -> Adp {
        Adp::Value(v.into())
    }

    /// ADP returned exactly this error text.
    pub(crate) fn error(e: impl Into<String>) -> Adp {
        Adp::Error(e.into())
    }
}

impl fmt::Display for Adp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Adp::Value(v) => write!(f, "value {v}"),
            Adp::Error(e) => write!(f, "error {e:?}"),
            Adp::Panic(p) => write!(f, "PANIC {p}"),
            Adp::Corpus(c) => write!(f, "malformed recorded result: {c}"),
        }
    }
}

/// Why an expectation exists.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cause {
    pub(crate) name: &'static str,
    pub(crate) why: &'static str,
    /// The Saluki issue tracking this difference.
    pub(crate) issue: Option<u32>,
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.name, self.why)?;
        if let Some(issue) = self.issue {
            write!(f, "\nTracking issue: https://github.com/DataDog/saluki/issues/{issue}")?;
        }
        Ok(())
    }
}

/// How an expectation treats a difference.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Status {
    /// ADP is wrong today; the desired result is the Agent's.
    KnownBug,
    /// ADP deliberately differs, or cannot do otherwise.
    Intentional,
}

/// The identity and expected result of one table entry, as `expected.rs` writes it.
#[derive(Debug)]
pub(crate) struct Entry {
    /// The stable origin of the cases the check comes from.
    pub(crate) origin: &'static str,
    pub(crate) tier: Tier,
    /// `snapshot`, `final`, or `update <key> #<n>`.
    pub(crate) at: &'static str,
    /// The recorded getter, or `-` for a translation check.
    pub(crate) getter: &'static str,
    /// The setting key the check is about.
    pub(crate) key: &'static str,
    /// The exact ADP result expected today.
    pub(crate) adp: Adp,
    pub(crate) cause: Cause,
}

/// The exact ADP result required for a check identified by [`CheckKey`].
#[derive(Debug)]
pub(crate) struct Expectation {
    pub(crate) check: CheckKey,
    pub(crate) status: Status,
    pub(crate) adp: Adp,
    pub(crate) cause: Cause,
    /// The source to inspect when the check fails.
    pub(crate) at: Basis,
}

/// Where an expectation comes from.
#[derive(Debug)]
pub(crate) enum Basis {
    /// Location of the handwritten entry in `expected.rs`.
    Table(&'static Location<'static>),
    /// How the schema and recording determine the expected host default.
    PlatformDefault(String),
}

impl fmt::Display for Basis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Basis::Table(location) => write!(f, "{location}"),
            Basis::PlatformDefault(evidence) => f.write_str(evidence),
        }
    }
}

/// Builds a known-bug expectation: ADP is wrong today, and the desired result is the Agent's.
#[track_caller]
pub(crate) fn known_bug(entry: Entry) -> Expectation {
    expectation(Status::KnownBug, entry)
}

/// Builds an intentional expectation: ADP deliberately differs, or cannot do otherwise.
#[track_caller]
pub(crate) fn intentional(entry: Entry) -> Expectation {
    expectation(Status::Intentional, entry)
}

#[track_caller]
fn expectation(
    status: Status,
    Entry {
        origin,
        tier,
        at,
        getter,
        key,
        adp,
        cause,
    }: Entry,
) -> Expectation {
    Expectation {
        check: CheckKey {
            origin: origin.into(),
            tier,
            at: at.into(),
            getter: getter.into(),
            key: key.into(),
        },
        status,
        adp,
        cause,
        at: Basis::Table(Location::caller()),
    }
}

/// The result of a check that did not match the Agent.
#[derive(Debug)]
pub(crate) struct Mismatch {
    pub(crate) adp: Adp,
}

/// One check: its identity, where it came from, and what both sides produced.
#[derive(Debug)]
pub(crate) struct CheckResult {
    pub(crate) key: CheckKey,
    pub(crate) case: String,
    /// The streamed value the check saw, rendered.
    pub(crate) streamed: String,
    /// What the Agent recorded for this check, rendered. The desired result.
    pub(crate) agent: String,
    /// `None` when ADP matched the Agent (or translated successfully, for the translate tier).
    pub(crate) mismatch: Option<Mismatch>,
    /// Whether the schema explains a platform difference, shown on failure.
    pub(crate) note: Option<String>,
}

/// Every check of the corpus, and every case-level fault that stopped a case from being replayed.
#[derive(Debug, Default)]
pub(crate) struct Collected {
    pub(crate) results: Vec<CheckResult>,
    /// Schema-generated expectations, checked alongside the handwritten table.
    pub(crate) platform_defaults: Vec<Expectation>,
    /// Faults that abandoned a case or tier state (a stream that cannot be built, a panic in a
    /// fold), as `case: text`. The remaining cases are still replayed.
    pub(crate) faults: Vec<String>,
}

/// Whether a recorded read was deliberately never compared: no leaf kind stands for its getter, it
/// is an explicit-only read, it is of another getter than the compared one, or the leaf's type has
/// no comparison rule. Such a row is no check at all, so an expectation naming it is unused.
fn skipped(verdict: &Verdict) -> bool {
    matches!(
        verdict,
        Verdict::NotCompared {
            reason: Reason::NotEmulated { .. }
                | Reason::ExplicitOnly
                | Reason::OtherGetter { .. }
                | Reason::UncomparableLeafType,
        }
    )
}

/// A performed comparison as a check outcome, with the Agent's rendered result as the desired one.
fn mismatch_of(verdict: &Verdict) -> Option<Mismatch> {
    match verdict {
        Verdict::Match => None,
        Verdict::Differs { adp, .. } => Some(Mismatch {
            adp: Adp::Value(adp.clone()),
        }),
        Verdict::AdpRejects { error } => Some(Mismatch {
            adp: Adp::Error(error.clone()),
        }),
        Verdict::Panicked { operation, message } => Some(Mismatch {
            adp: Adp::Panic(format!("{operation}: {message}")),
        }),
        // The corpus reader rules this shape out; seeing it means the corpus is broken.
        Verdict::NotCompared {
            reason: Reason::ResultShape,
        } => Some(Mismatch {
            adp: Adp::Corpus("the result does not have its getter's shape".into()),
        }),
        Verdict::NotCompared { .. } => None,
    }
}

fn at_name(checkpoint: Checkpoint) -> &'static str {
    match checkpoint {
        Checkpoint::Snapshot => "snapshot",
        Checkpoint::Final => "final",
    }
}

/// Renders what the Agent recorded for `getter` of `key` at `checkpoint`, exactly and readably:
/// the same text the comparison rules render the Agent's side with, so a failure shows two
/// comparable results instead of a `Debug` dump of the corpus type.
fn recorded_agent(case: &Case, checkpoint: Checkpoint, key: &str, getter: Getter) -> String {
    let Outcome::Started(started) = &case.outcome else {
        return "<startup failed>".into();
    };
    started
        .keys
        .iter()
        .filter(|line| line.key == key)
        .filter_map(|line| match checkpoint {
            Checkpoint::Snapshot => Some(&line.reads.snapshot),
            Checkpoint::Final => line.reads.final_.as_ref(),
        })
        .flat_map(|read| &read.getters)
        .find(|read| read.getter == getter)
        .map_or("<no such read>".into(), |read| render_result(&read.result))
}

/// Renders a recorded getter result in the comparison's own terms.
pub(crate) fn render_result(result: &GetterResult) -> String {
    match result {
        GetterResult::Bool(b) | GetterResult::IsConfigured(b) => b.to_string(),
        GetterResult::String(s) => format!("{s:?}"),
        GetterResult::Int(n) => n.value.to_string(),
        GetterResult::Int32(n) => n.value.to_string(),
        GetterResult::SizeInBytes(n) => n.value.to_string(),
        GetterResult::Duration(n) => format!("{}ns", n.value),
        GetterResult::Float64(f) => render_go_float(f),
        GetterResult::Float64Slice(None) => "null".to_string(),
        GetterResult::Float64Slice(Some(fs)) => {
            format!("[{}]", fs.iter().map(render_go_float).collect::<Vec<_>>().join(", "))
        }
        GetterResult::StringSlice(None) => "null".to_string(),
        GetterResult::StringSlice(Some(v)) => format!("{v:?}"),
        GetterResult::StringMap(None) => "null".to_string(),
        GetterResult::StringMap(Some(m)) => render_go_map(m),
        GetterResult::StringMapString(None) => "null".to_string(),
        GetterResult::StringMapString(Some(m)) => format!("{m:?}"),
        GetterResult::StringMapStringSlice(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, v)| format!("{k:?}: {}", render_option(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        GetterResult::Get(v) => render_go(v),
        GetterResult::Section(m) => render_go_map(m),
    }
}

/// Renders `None` as the Go `nil` reading and a slice as its `Debug`, as the comparison does.
fn render_option(v: &Option<Vec<String>>) -> String {
    match v {
        None => "null".to_string(),
        Some(v) => format!("{v:?}"),
    }
}

/// Renders a Go float by its exact corpus token.
fn render_go_float(f: &GoFloat) -> String {
    match f {
        GoFloat::Finite(n) => n.token.clone(),
        GoFloat::NaN => "NaN".to_string(),
        GoFloat::PosInf => "+Inf".to_string(),
        GoFloat::NegInf => "-Inf".to_string(),
    }
}

/// Renders a Go value in JSON form, numbers by their exact corpus token.
fn render_go(v: &GoValue) -> String {
    match v {
        GoValue::Null => "null".to_string(),
        GoValue::Bool(b) => b.to_string(),
        GoValue::Int(n) => n.token.clone(),
        GoValue::Float(f) => render_go_float(f),
        GoValue::String(s) => JsonValue::String(s.clone()).to_string(),
        GoValue::List(items) => format!("[{}]", items.iter().map(render_go).collect::<Vec<_>>().join(",")),
        GoValue::Map(m) => render_go_map(m),
    }
}

fn render_go_map(m: &BTreeMap<String, GoValue>) -> String {
    format!(
        "{{{}}}",
        m.iter()
            .map(|(k, v)| format!("{}:{}", JsonValue::String(k.clone()), render_go(v)))
            .collect::<Vec<_>>()
            .join(",")
    )
}

/// Runs all replay tiers, collecting comparisons and successful translations as [`CheckResult`]s,
/// plus platform-default expectations for this host.
pub(crate) fn collect(corpus: &Corpus) -> Collected {
    collect_for(corpus, &PlatformDefaults::for_host())
}

/// Like [`collect`], but uses the supplied platform rules. ADP still runs on the real host.
pub(crate) fn collect_for(corpus: &Corpus, platform_defaults: &PlatformDefaults) -> Collected {
    let mut out = Collected::default();
    let case_of = |name: &str| corpus.case(name).expect("replay rows name corpus cases");
    let streamed = |v: &Option<serde_json::Value>| v.as_ref().map_or("<absent>".to_string(), ToString::to_string);

    // The value tiers compare only the keys of the recorded surface.
    let surface = corpus.surface().unwrap_or_else(|| {
        out.faults
            .push("the baseline case did not start, so the corpus records no surface to compare".into());
        BTreeSet::new()
    });

    let (rows, faults) = corpus_rows(corpus, &surface);
    out.faults.extend(faults);
    for row in rows {
        let (RowResult::Leaf(verdict), Some(getter)) = (&row.result, row.getter) else {
            continue;
        };
        if skipped(verdict) {
            continue;
        }
        let case = case_of(&row.case);
        out.results.push(CheckResult {
            key: CheckKey {
                origin: case.check_origin().into(),
                tier: Tier::Leaf,
                at: at_name(row.checkpoint).into(),
                getter: getter.to_string(),
                key: row.key.clone(),
            },
            case: row.case.clone(),
            streamed: streamed(&row.streamed),
            agent: recorded_agent(case, row.checkpoint, &row.key, getter),
            mismatch: mismatch_of(verdict),
            note: None,
        });
    }

    let (rows, faults) = corpus_derived_rows(corpus);
    out.faults.extend(faults);
    for row in rows {
        if skipped(&row.verdict) {
            continue;
        }
        let case = case_of(&row.case);
        out.results.push(CheckResult {
            key: CheckKey {
                origin: case.check_origin().into(),
                tier: Tier::Derived,
                at: at_name(row.checkpoint).into(),
                getter: row.getter.to_string(),
                key: row.key.into(),
            },
            case: row.case.clone(),
            streamed: streamed(&row.streamed),
            agent: recorded_agent(case, row.checkpoint, row.key, row.getter),
            mismatch: mismatch_of(&row.verdict),
            note: None,
        });
    }

    let bootstrap = corpus_bootstrap(corpus, &surface);
    for row in bootstrap.rows {
        let (RowResult::Leaf(verdict), Some(getter)) = (&row.result, row.getter) else {
            continue;
        };
        if skipped(verdict) {
            continue;
        }
        let case = case_of(&row.case);
        let key = CheckKey {
            origin: case.check_origin().into(),
            tier: Tier::Bootstrap,
            at: at_name(row.checkpoint).into(),
            getter: getter.to_string(),
            key: row.key.clone(),
        };
        // Determine the expected default without consulting ADP's result.
        let assessment = platform_defaults.assess(corpus, case, &key, row.kind);
        let note = assessment.map(|assessment| {
            out.platform_defaults.extend(assessment.expectation);
            assessment.note
        });
        out.results.push(CheckResult {
            key,
            case: row.case.clone(),
            streamed: streamed(&row.streamed),
            agent: recorded_agent(case, row.checkpoint, &row.key, getter),
            mismatch: mismatch_of(verdict),
            note,
        });
    }
    // A case whose bootstrap base cannot be built aborts ADP's boot; the Agent started.
    for (name, fault) in bootstrap.aborts {
        let case = case_of(&name);
        let adp = match fault {
            Fault::Error(error) => Adp::Error(error),
            Fault::Panic(Panicked { operation, message }) => Adp::Panic(format!("{operation}: {message}")),
        };
        out.results.push(CheckResult {
            key: CheckKey {
                origin: case.check_origin().into(),
                tier: Tier::Bootstrap,
                at: "snapshot".into(),
                getter: "-".into(),
                key: "<boot>".into(),
            },
            case: name,
            streamed: "<the case's YAML and environment>".into(),
            agent: "the Agent started".into(),
            mismatch: Some(Mismatch { adp }),
            note: None,
        });
    }

    for case in &corpus.cases {
        if matches!(case.outcome, Outcome::Started(_)) {
            collect_translation(corpus, case, &mut out);
        }
    }
    out
}

/// The validation a step must get, stated from the streamed `api_key` alone and not from the
/// validator: a missing, null or blank (whitespace-only) string key is the typed
/// [`Validation::MissingApiKey`]; any other key is accepted. Validation has no other rule, so no other
/// result is expected.
fn expected_validation(api_key: Option<&JsonValue>) -> Validation {
    let blank = match api_key {
        None | Some(JsonValue::Null) => true,
        Some(JsonValue::String(key)) => key.trim().is_empty(),
        Some(_) => false,
    };
    if blank {
        Validation::MissingApiKey
    } else {
        Validation::Valid
    }
}

fn describe_validation(validation: &Validation) -> String {
    match validation {
        Validation::Valid => "valid".into(),
        Validation::MissingApiKey => "MissingApiKey".into(),
        Validation::Rejected(error) => format!("rejected with {error:?}"),
    }
}

/// One check a replayed step yields, before it is tied to a case and an origin.
#[derive(Debug, PartialEq)]
struct StepCheck {
    tier: Tier,
    /// The operation's setting, or a `<marker>` for a step-level observation.
    key: String,
    /// What the desired result is, rendered.
    agent: String,
    /// `None` when the stage did what it should for this operation.
    adp: Option<Adp>,
}

const ACCEPTED: &str = "the Agent accepted the update";

/// Turns one replayed step into its checks, one per stage per operation.
///
/// An operation is a setting the step is about: an update's own setting, or each setting of a
/// snapshot the case itself exercises. Stages run in order and a later stage yields checks only if
/// it actually ran, so a stage that did not run is not inferred to have succeeded:
///
/// - deserialization: a failed update is one failing check on its setting carrying the exact
///   whole-configuration error. A failed snapshot has no single setting, so each operation reports
///   what `isolate` says about it, and the whole error must be one of those or it gets its own
///   `<whole tree>` check that nothing accepts silently;
/// - translation: each key the translator rejected fails with its errors, and every other
///   operation of a step whose translation ran passes, so fixing one of several errors is seen;
/// - validation: the typed result against [`expected_validation`].
fn step_checks(
    step: &StepRecord, is_snapshot: bool, operations: &[String], isolate: &mut dyn FnMut(&str) -> Option<Adp>,
) -> Vec<StepCheck> {
    let mut checks = Vec::new();
    let mut add = |tier: Tier, key: &str, agent: &str, adp: Option<Adp>| {
        checks.push(StepCheck {
            tier,
            key: key.into(),
            agent: agent.into(),
            adp,
        });
    };
    let failure = step.failure.as_ref();
    match failure.map(|f| f.stage) {
        Some(Stage::Panic) => {
            let error = &failure.expect("a panic is a failure").error;
            add(Tier::Translate, "<panic>", ACCEPTED, Some(Adp::Panic(error.clone())));
            return checks;
        }
        Some(Stage::Deserialize) => {
            let whole = &failure.expect("a deserialization failure is a failure").error;
            let mut explained = !is_snapshot;
            for operation in operations {
                let adp = if is_snapshot {
                    isolate(operation)
                } else {
                    Some(Adp::Error(whole.clone()))
                };
                explained |= adp == Some(Adp::Error(whole.clone()));
                add(Tier::Deserialize, operation, ACCEPTED, adp);
            }
            if !explained {
                add(
                    Tier::Deserialize,
                    "<whole tree>",
                    ACCEPTED,
                    Some(Adp::Error(whole.clone())),
                );
            }
            // Nothing after deserialization ran.
            return checks;
        }
        _ => {}
    }
    for operation in operations {
        add(Tier::Deserialize, operation, ACCEPTED, None);
    }

    let mut rejected: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    if let Some(failure) = failure.filter(|f| f.stage == Stage::Translate) {
        // One check per key: several errors on one key are joined, in recorded order.
        for (key, error) in &failure.translate_errors {
            rejected.entry(key).or_default().push(error);
        }
    }
    for (key, errors) in &rejected {
        add(Tier::Translate, key, ACCEPTED, Some(Adp::Error(errors.join("\n"))));
    }
    for operation in operations {
        if !rejected.contains_key(operation.as_str()) {
            add(Tier::Translate, operation, ACCEPTED, None);
        }
    }

    if let Some(actual) = &step.validation {
        let expected = expected_validation(step.api_key.as_ref());
        let agent = format!(
            "validation returns {} (the streamed api_key decides it)",
            describe_validation(&expected)
        );
        for operation in operations {
            let adp = (*actual != expected)
                .then(|| Adp::Error(format!("validation returned {}", describe_validation(actual))));
            add(Tier::Validate, operation, &agent, adp);
        }
    }
    checks
}

/// Replays `case` and turns each step of its stream into checks, see [`step_checks`].
///
/// Cases of one check origin stream the same baseline snapshot, so a snapshot's operations are only
/// the keys the case itself records in its first snapshot: the baseline keys every case streams
/// belong to the baseline case's own checks. Batched cases therefore never share a check identity,
/// and when two results do, the judge fails them as ambiguous instead of merging them.
fn collect_translation(corpus: &Corpus, case: &Case, out: &mut Collected) {
    let own: BTreeSet<&str> = match &case.outcome {
        Outcome::Started(started) => started
            .keys
            .iter()
            .filter(|line| line.snapshot.is_some())
            .map(|line| line.key.as_str())
            .collect(),
        Outcome::StartupError(_) => return,
    };
    let updates = match case_updates(corpus, &case.name) {
        Ok(updates) => updates,
        Err(error) => {
            out.faults.push(error);
            return;
        }
    };
    let steps = replay_updates(&updates, Commit::Translated);
    let Some(ConfigUpdate::Snapshot(settings)) = updates.first() else {
        unreachable!("case_updates requires a first snapshot")
    };
    let snapshot_tree = match guard("fold snapshot", || SourceTree::from_settings(settings).to_value()) {
        Ok(tree) => tree,
        Err(panic) => {
            out.faults.push(format!(
                "case {:?}: fold snapshot panicked: {}",
                case.name, panic.message
            ));
            return;
        }
    };
    let mut isolator = None;
    for (step, update) in steps.iter().zip(&updates) {
        let at = match &step.key {
            None => "snapshot".to_string(),
            Some(key) => format!("update {key} #{}", step.occurrence),
        };
        // What the step's stream held for a key: the update's value, or the snapshot's value for it.
        let streamed_of = |key: &str| match update {
            ConfigUpdate::Partial(setting) => setting.value.to_string(),
            ConfigUpdate::Snapshot(_) => {
                lookup(&snapshot_tree, key).map_or_else(|| "<absent>".to_string(), ToString::to_string)
            }
        };
        let operations: BTreeSet<String> = match update {
            ConfigUpdate::Snapshot(settings) => settings
                .iter()
                .map(|s| s.key.as_str())
                .filter(|k| own.contains(k))
                .map(str::to_string)
                .collect(),
            ConfigUpdate::Partial(setting) => std::iter::once(setting.key.clone()).collect(),
        };
        let operations: Vec<String> = operations.into_iter().collect();
        let mut isolate = |key: &str| {
            let isolator = isolator.get_or_insert_with(Isolator::new);
            let index = isolator.leaf_index(key)?;
            match &*isolator.isolate(index, &snapshot_tree) {
                Ok(_) => None,
                Err(Fault::Error(error)) => Some(Adp::Error(error.clone())),
                Err(Fault::Panic(Panicked { operation, message })) => {
                    Some(Adp::Panic(format!("{operation}: {message}")))
                }
            }
        };
        let is_snapshot = matches!(update, ConfigUpdate::Snapshot(_));
        for check in step_checks(step, is_snapshot, &operations, &mut isolate) {
            out.results.push(CheckResult {
                streamed: streamed_of(&check.key),
                key: CheckKey {
                    origin: case.check_origin().into(),
                    tier: check.tier,
                    at: at.clone(),
                    getter: "-".into(),
                    key: check.key,
                },
                case: case.name.clone(),
                agent: check.agent,
                mismatch: check.adp.map(|adp| Mismatch { adp }),
                note: None,
            });
        }
    }
}

/// Where a case's inputs are written: the handwritten YAML line of `name:`, or the corpus input line.
fn input_location(case: &Case) -> String {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    let file = format!("{CASES_DIR}/{}.yaml", case.name);
    match std::fs::read_to_string(format!("{root}/{file}")) {
        Ok(text) => {
            let line = text.lines().position(|l| l.starts_with("name:")).map_or(1, |n| n + 1);
            format!("{file}:{line}")
        }
        Err(_) => format!("{CORPUS_FILE}:{}", case.input_line),
    }
}

/// Renders the original inputs of a case that can produce a check.
fn original_input(case: &Case) -> String {
    let i = &case.inputs;
    let mut out = String::new();
    if let Some(yaml) = &i.yaml {
        let _ = write!(out, "yaml: {yaml:?}; ");
    }
    if let Some(env) = &i.env {
        let _ = write!(out, "env: {env:?}; ");
    }
    if let Some(fleet) = &i.fleet_policy {
        let _ = write!(out, "fleet policy: {fleet:?}; ");
    }
    if !i.cli.is_empty() {
        let _ = write!(out, "cli: {:?}; ", i.cli);
    }
    if !i.updates.is_empty() {
        let _ = write!(out, "updates: {:?}; ", i.updates);
    }
    if out.is_empty() {
        out.push_str("<none: the baseline defaults>");
    }
    out
}

/// The case a fault text names, if its name can be read back out of the text.
fn fault_case<'a>(corpus: &'a Corpus, fault: &str) -> Option<&'a Case> {
    let name = fault.strip_prefix("case \"")?;
    corpus.case(name.split('"').next()?)
}

/// Whether `case` records `key` or `key` is a `<marker>` that any of its steps can yield.
fn case_holds_key(case: &Case, key: &str) -> bool {
    let Outcome::Started(started) = &case.outcome else {
        return false;
    };
    key.starts_with('<') || started.keys.iter().any(|line| line.key == key)
}

/// The problems found, in a stable order, with the number of failed checks and distinct cases.
#[derive(Debug, Default)]
pub(crate) struct Judgement {
    pub(crate) problems: Vec<String>,
    pub(crate) failed_checks: usize,
    pub(crate) failed_cases: BTreeSet<String>,
}

impl Judgement {
    /// The failure message, or `None` if every check met its expectation.
    pub(crate) fn message(&self) -> Option<String> {
        if self.problems.is_empty() {
            return None;
        }
        Some(format!(
            "{} problem(s): {} failed check(s) in {} case(s)\n\n{}",
            self.problems.len(),
            self.failed_checks,
            self.failed_cases.len(),
            self.problems.join("\n\n")
        ))
    }
}

/// One problem in the making: a case fault sorts first, everything else by its check identity.
struct Pending {
    case_fault: bool,
    key: CheckKey,
    text: String,
}

/// Accumulates the problems of one judging run.
struct Acc {
    pending: Vec<Pending>,
    failed_checks: usize,
    failed_cases: BTreeSet<String>,
}

impl Acc {
    /// Records one problem. `cases` are the cases it happened in; a case fault is not a failed
    /// check, everything else is.
    fn problem(&mut self, case_fault: bool, key: CheckKey, text: String, cases: impl IntoIterator<Item = String>) {
        if !case_fault {
            self.failed_checks += 1;
        }
        self.failed_cases.extend(cases);
        self.pending.push(Pending { case_fault, key, text });
    }

    fn finish(mut self) -> Judgement {
        // Case faults first, each by their case; every check problem by its full check identity.
        self.pending
            .sort_by(|a, b| b.case_fault.cmp(&a.case_fault).then_with(|| a.key.cmp(&b.key)));
        Judgement {
            problems: self.pending.into_iter().map(|p| p.text).collect(),
            failed_checks: self.failed_checks,
            failed_cases: self.failed_cases,
        }
    }
}

/// The context every check failure shows first: the case, its input, the check's identity, and the
/// streamed value it compared.
fn check_context(result: &CheckResult, case: &Case) -> String {
    let mut context = format!(
        "Case: {}\nInput file: {}\nCheck: {}\nInput: {}\nStreamed value: {}",
        result.case,
        input_location(case),
        result.key,
        original_input(case),
        result.streamed
    );
    if let Some(note) = &result.note {
        let _ = write!(context, "\nPlatform default: {note}");
    }
    context
}

/// The cases of an origin with their input locations, or why there are none.
fn origin_summary(cases_of_origin: &BTreeMap<&str, Vec<&Case>>, origin: &str) -> String {
    cases_of_origin.get(origin).map_or_else(
        || "no corpus case has this origin".to_string(),
        |cases| {
            cases
                .iter()
                .map(|c| format!("{} ({})", c.name, input_location(c)))
                .collect::<Vec<_>>()
                .join(", ")
        },
    )
}

/// A recorded panic or case fault, which abandoned the checks its case had left.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Abandonment {
    /// The case fault at this index of [`Collected::faults`].
    Fault(usize),
    /// The panic result at this index of [`Collected::results`].
    Panic(usize),
}

/// Lists `expectations`, whose checks did not run, for the report of the abandonment that covers
/// them.
fn unrun(expectations: &[&Expectation]) -> String {
    let mut out = String::new();
    let _ = write!(
        out,
        "\n\nExpectations for this case's keys in the abandoned tiers whose checks did not run ({}):",
        expectations.len()
    );
    for e in expectations {
        let _ = write!(
            out,
            "\n- Check: {}\n  Expected ADP ({:?}): {}\n  Expectation: {}",
            e.check, e.status, e.adp, e.at
        );
    }
    out
}

/// Checks results against both handwritten and schema-generated expectations.
#[track_caller]
pub(crate) fn judge(corpus: &Corpus, collected: &Collected, table: &[Expectation]) -> Judgement {
    let assertion = Location::caller();
    let mut acc = Acc {
        pending: Vec::new(),
        failed_checks: 0,
        failed_cases: BTreeSet::new(),
    };
    let mut cases_of_origin: BTreeMap<&str, Vec<&Case>> = BTreeMap::new();
    for case in &corpus.cases {
        cases_of_origin.entry(case.check_origin()).or_default().push(case);
    }
    let cases_of = |origin: &str| -> Vec<String> {
        cases_of_origin
            .get(origin)
            .map(|cases| cases.iter().map(|c| c.name.clone()).collect())
            .unwrap_or_default()
    };

    // Index the table; a check with two entries, or an entry for an unknown origin, is a problem.
    let mut by_check: BTreeMap<&CheckKey, Vec<&Expectation>> = BTreeMap::new();
    for e in table.iter().chain(&collected.platform_defaults) {
        by_check.entry(&e.check).or_default().push(e);
    }
    for (check, entries) in &by_check {
        if entries.len() > 1 {
            let places: Vec<String> = entries.iter().map(|e| e.at.to_string()).collect();
            acc.problem(
                false,
                (*check).clone(),
                format!(
                    "DUPLICATE EXPECTATION: this check is written {} times.\n\nCheck: {}\nCases: {}\nWritten at: {}\n\nKeep exactly one expectation per check. If a handwritten entry duplicates an automatic platform-default expectation, remove the handwritten entry or investigate the schema and recorded inputs.",
                    entries.len(),
                    check,
                    origin_summary(&cases_of_origin, &check.origin),
                    places.join(" and ")
                ),
                cases_of(&check.origin),
            );
        }
        if !cases_of_origin.contains_key(check.origin.as_str()) {
            acc.problem(
                false,
                (*check).clone(),
                format!(
                    "UNKNOWN ORIGIN: no corpus case has this check origin.\n\nCheck: {}\nExpected ADP: {}\nCause: {}\nExpectation: {}\n\nThe expectation names cases that no longer exist; remove it or fix its origin.",
                    check,
                    entries[0].adp,
                    entries[0].cause,
                    entries[0].at
                ),
                Vec::new(),
            );
        }
    }

    // A recorded panic or case fault abandoned the checks its case had left. Every expectation whose
    // check did not run and that an abandonment covers is listed in that abandonment's report, by the
    // first one that covers it; only the expectations no abandonment covers are reported as unused.
    // Only entries for keys the abandoned case holds are covered, not those of other cases sharing its
    // origin.
    let mut abandonments: Vec<(Abandonment, &Case, Option<u8>)> = Vec::new();
    for (index, fault) in collected.faults.iter().enumerate() {
        if let Some(case) = fault_case(corpus, fault) {
            abandonments.push((Abandonment::Fault(index), case, None));
        }
    }
    for (index, result) in collected.results.iter().enumerate() {
        if matches!(result.mismatch, Some(Mismatch { adp: Adp::Panic(_) })) {
            if let Some(case) = corpus.case(&result.case) {
                abandonments.push((Abandonment::Panic(index), case, Some(result.key.tier.family())));
            }
        }
    }
    let ran: BTreeSet<&CheckKey> = collected.results.iter().map(|r| &r.key).collect();
    let mut unused: Vec<&Expectation> = Vec::new();
    let mut did_not_run: BTreeMap<Abandonment, Vec<&Expectation>> = BTreeMap::new();
    for (check, entries) in &by_check {
        if ran.contains(check) || !cases_of_origin.contains_key(check.origin.as_str()) {
            continue;
        }
        let covering = abandonments.iter().find(|(_, case, family)| {
            case.check_origin() == check.origin
                && family.is_none_or(|family| family == check.tier.family())
                && case_holds_key(case, &check.key)
        });
        match covering {
            Some((abandonment, _, _)) => did_not_run.entry(*abandonment).or_default().push(entries[0]),
            None => unused.push(entries[0]),
        }
    }
    // Empty for an abandonment that covers no expectation.
    let unrun_listing = |abandonment: Abandonment| {
        did_not_run
            .get(&abandonment)
            .map_or_else(String::new, |expectations| unrun(expectations))
    };

    for (index, fault) in collected.faults.iter().enumerate() {
        let listing = unrun_listing(Abandonment::Fault(index));
        match fault_case(corpus, fault) {
            Some(case) => {
                let key = CheckKey {
                    origin: case.name.clone(),
                    tier: Tier::Leaf,
                    at: String::new(),
                    getter: String::new(),
                    key: String::new(),
                };
                acc.problem(
                    true,
                    key,
                    format!(
                        "CASE ABANDONED (the remaining cases still ran): {fault}\n\nCase: {}\nInput file: {}\nInput: {}{listing}",
                        case.name,
                        input_location(case),
                        original_input(case)
                    ),
                    [case.name.clone()],
                );
            }
            None => {
                let key = CheckKey {
                    origin: fault.clone(),
                    tier: Tier::Leaf,
                    at: String::new(),
                    getter: String::new(),
                    key: String::new(),
                };
                acc.problem(true, key, format!("CASE ABANDONED: {fault}"), Vec::new())
            }
        }
    }

    let mut seen: BTreeMap<&CheckKey, &CheckResult> = BTreeMap::new();
    for (index, result) in collected.results.iter().enumerate() {
        // Empty unless this result is a panic whose abandonment covers an expectation.
        let listing = unrun_listing(Abandonment::Panic(index));
        if let Some(first) = seen.insert(&result.key, result) {
            acc.problem(
                false,
                result.key.clone(),
                format!(
                    "AMBIGUOUS CHECK: two replay results share one identity.\n\nCases: {} and {}\nCheck: {}\n\nA check must have one identity; the judge cannot tell which result an expectation applies to.{listing}",
                    first.case, result.case, result.key
                ),
                [first.case.clone(), result.case.clone()],
            );
            continue;
        }
        let case = corpus.case(&result.case).expect("results name corpus cases");
        let expected = by_check.get(&result.key).and_then(|entries| entries.first().copied());
        let context = check_context(result, case);
        let recorded = if result.key.tier == Tier::Validate {
            "the Agent started; this validation requirement belongs to ADP"
        } else {
            &result.agent
        };
        match (&result.mismatch, expected) {
            // The default: ADP matches the Agent and nobody pinned anything.
            (None, None) => {}
            // The pinned difference is gone: the check now does what the Agent does.
            (None, Some(e)) => {
                let (now, actual) = if matches!(result.key.tier, Tier::Deserialize | Tier::Translate | Tier::Validate) {
                    (
                        "This check now passes: the stage does what the Agent (or the contract) expects.",
                        "the stage succeeded".to_string(),
                    )
                } else {
                    ("This check now matches the Agent.", result.agent.clone())
                };
                let advice = match (&e.at, e.status) {
                    (Basis::PlatformDefault(_), _) => "This expectation is derived from the schema's platform default for this host, not a table entry to edit. ADP returned the recorded value instead of this host's default. Check ADP's default selection, the schema, and the recorded operating system and container/Fargate flags shown above.",
                    (Basis::Table(_), Status::KnownBug) => "This is an improvement for this check only, not evidence that the bug is fixed everywhere. Remove this check's known-bug expectation so it asserts the recorded Agent result directly.",
                    (Basis::Table(_), Status::Intentional) => "This expectation pins deliberate ADP behavior, so its disappearance is unexpected, not an improvement. Restore the deliberate behavior; only if the behavior is being deliberately revised, change or remove this expectation and its explanation in the same change.",
                };
                acc.problem(
                    false,
                    result.key.clone(),
                    format!(
                        "{context}\n\n{now}\n\nExpected current ADP ({:?}): {}\nActual ADP: {}\nRecorded Agent: {}\n\n{advice}\nCause: {}\nExpectation: {}",
                        e.status, e.adp, actual, result.agent, e.cause, e.at
                    ),
                    [result.case.clone()],
                );
            }
            (Some(m), None) => {
                acc.problem(
                    false,
                    result.key.clone(),
                    format!(
                        "{context}\n\nUNEXPECTED RESULT: ADP did not meet this check's expectation.\n\nExpected ADP: {}\nActual ADP: {}\nRecorded Agent: {}\n\nDecide whether ADP is wrong (add a known-bug entry) or deliberately different (add an intentional entry).\nExpectation: add one in corpus_replay/expected.rs; the failing assertion is at {assertion}.{listing}",
                        result.agent, m.adp, recorded
                    ),
                    [result.case.clone()],
                );
            }
            (Some(m), Some(e)) if e.adp == m.adp && !matches!(m.adp, Adp::Panic(_) | Adp::Corpus(_)) => {}
            (Some(m), Some(e)) => {
                let never = if matches!(m.adp, Adp::Panic(_) | Adp::Corpus(_)) {
                    "\nA panic, or a result whose recorded shape is malformed, is not an expected result: fix the code or the corpus, not the table."
                } else {
                    ""
                };
                acc.problem(
                    false,
                    result.key.clone(),
                    format!(
                        "{context}\n\nCHANGED RESULT ({:?}): the expectation no longer describes ADP.\n\nExpected current ADP: {}\nDesired (recorded Agent): {}\nActual ADP: {}\n\nCause: {}{never}\nExpectation: {}{listing}",
                        e.status, e.adp, result.agent, m.adp, e.cause, e.at
                    ),
                    [result.case.clone()],
                );
            }
        }
    }

    // An entry whose check never ran and that no abandonment covers. A comparison that was never
    // performed is not an improvement.
    for e in unused {
        let check = &e.check;
        acc.problem(
            false,
            check.clone(),
            format!(
                "UNUSED EXPECTATION: no replay produced a check with this identity.\n\nCases: {}\nCheck: {}\nExpected ADP: {}\nCause: {}\n\nThe check may have stopped running: a removed key, a different checkpoint, getter or key, or a deserialization that blocks its translation. Remove this expectation, or fix the check it names.\nExpectation: {}",
                origin_summary(&cases_of_origin, &check.origin),
                check,
                e.adp,
                e.cause,
                e.at
            ),
            cases_of(&check.origin),
        );
    }
    acc.finish()
}

#[cfg(test)]
mod tests {
    use datadog_agent_config_corpus::Outcome;
    use saluki_config::dynamic::{ConfigSetting, ConfigUpdate};
    use serde_json::json;

    use super::super::compare::Reason;
    use super::super::corpus;
    use super::super::driver::{Commit, Replay, Validation};
    use super::super::expected::expectations;
    use super::*;

    /// Replays the whole corpus and requires every check to match the Agent or its expectation.
    #[test]
    fn corpus_replay_matches_the_agent_or_its_expectation() {
        let corpus = corpus();
        let collected = collect(corpus);
        assert!(collected.results.len() > 1000, "the corpus produces checks");
        assert!(
            collected
                .results
                .iter()
                .any(|r| r.key.tier == Tier::Translate && r.mismatch.is_none()),
            "the translate tier records successful translations, not only failures"
        );
        let table = expectations();
        for expectation in &table {
            assert!(
                expectation.status != Status::KnownBug || expectation.cause.issue.is_some(),
                "known difference {} needs a tracking issue at {}",
                expectation.check,
                expectation.at
            );
        }
        if let Some(message) = judge(corpus, &collected, &table).message() {
            panic!("{message}");
        }
    }

    /// A started case that records at least one key, and its first key.
    fn case_and_key() -> (&'static Case, &'static str) {
        corpus()
            .cases
            .iter()
            .find_map(|case| match &case.outcome {
                Outcome::Started(started) => started.keys.first().map(|line| (case, line.key.as_str())),
                Outcome::StartupError(_) => None,
            })
            .expect("the corpus has a started case with a key line")
    }

    /// A known-bug expectation for `key` of `case` in `tier`, written at the caller.
    #[track_caller]
    fn pinned(case: &'static Case, tier: Tier, getter: &'static str, key: &'static str) -> Expectation {
        known_bug(Entry {
            origin: case.check_origin(),
            tier,
            at: "snapshot",
            getter,
            key,
            adp: Adp::error("pinned rejection"),
            cause: Cause {
                name: "judge test",
                why: "a check that did not run",
                issue: Some(1),
            },
        })
    }

    /// Returns the problems whose text names `expectation`'s check.
    fn naming<'a>(judgement: &'a Judgement, expectation: &Expectation) -> Vec<&'a String> {
        let check = expectation.check.to_string();
        judgement.problems.iter().filter(|p| p.contains(&check)).collect()
    }

    /// Asserts that `problem` lists `expectation` as one whose check did not run, with its identity,
    /// expected ADP result and location.
    #[track_caller]
    fn assert_lists_unrun(problem: &str, expectation: &Expectation) {
        assert!(problem.contains("whose checks did not run"), "{problem}");
        let entry = format!(
            "- Check: {}\n  Expected ADP ({:?}): {}\n  Expectation: {}",
            expectation.check, expectation.status, expectation.adp, expectation.at
        );
        assert!(problem.contains(&entry), "{problem}\n\nlacks:\n{entry}");
    }

    /// A panic fails, and its report lists each expectation of its tiers whose check did not run for
    /// a key its case holds. An expectation outside those tiers is reported as unused instead, and
    /// neither is reported twice.
    #[test]
    fn a_panic_report_lists_the_expectations_of_its_tiers_that_did_not_run() {
        let (case, key) = case_and_key();
        let panic = CheckResult {
            key: CheckKey {
                origin: case.check_origin().into(),
                tier: Tier::Translate,
                at: "snapshot".into(),
                getter: "-".into(),
                key: "<panic>".into(),
            },
            case: case.name.clone(),
            streamed: "<absent>".into(),
            agent: ACCEPTED.into(),
            mismatch: Some(Mismatch {
                adp: Adp::Panic("translate: boom".into()),
            }),
            note: None,
        };
        let collected = Collected {
            results: vec![panic],
            ..Collected::default()
        };
        let table = [
            pinned(case, Tier::Validate, "-", key),
            pinned(case, Tier::Leaf, "GetString", key),
        ];
        let (unrun, other) = (&table[0], &table[1]);

        let judgement = judge(corpus(), &collected, &table);
        assert!(judgement.message().is_some(), "a panic always fails");
        assert_eq!(judgement.problems.len(), 2, "{:#?}", judgement.problems);

        let listed = naming(&judgement, unrun);
        assert_eq!(listed.len(), 1, "{listed:#?}");
        assert!(listed[0].contains("PANIC translate: boom"), "{}", listed[0]);
        assert_lists_unrun(listed[0], unrun);

        let unused = naming(&judgement, other);
        assert_eq!(unused.len(), 1, "{unused:#?}");
        assert!(unused[0].starts_with("UNUSED EXPECTATION"), "{}", unused[0]);
    }

    /// A case fault fails, and its report lists every expectation for a key its case holds whose check
    /// did not run, in any tier, instead of reporting them as unused.
    #[test]
    fn a_case_fault_report_lists_the_expectations_that_did_not_run() {
        let (case, key) = case_and_key();
        let collected = Collected {
            faults: vec![format!("case {:?}: the stream cannot be built", case.name)],
            ..Collected::default()
        };
        let table = [
            pinned(case, Tier::Leaf, "GetString", key),
            pinned(case, Tier::Translate, "-", key),
        ];

        let judgement = judge(corpus(), &collected, &table);
        assert!(judgement.message().is_some(), "a case fault always fails");
        assert_eq!(judgement.problems.len(), 1, "{:#?}", judgement.problems);
        let report = &judgement.problems[0];
        assert!(report.starts_with("CASE ABANDONED"), "{report}");
        for expectation in &table {
            assert_lists_unrun(report, expectation);
        }
    }

    /// Startup follows the process's rule: a snapshot is adopted exactly when validation accepts it,
    /// and validation says exactly what [`expected_validation`] states for the streamed `api_key`.
    /// The corpus baseline streams `api_key: ""`, so nearly every case is rejected here and its later
    /// events are never applied (see `Commit::Accepted`). The per-operation validate checks of
    /// [`collect`] cover every other translated step.
    #[test]
    fn startup_adopts_a_snapshot_exactly_when_validation_accepts_it() {
        let corpus = corpus();
        let mut problems = Vec::new();
        let (mut rejected, mut accepted) = (0, 0);
        for case in corpus.cases.iter().filter(|c| matches!(c.outcome, Outcome::Started(_))) {
            let updates = case_updates(corpus, &case.name).expect("the case loads");
            let steps = replay_updates(&updates, Commit::Accepted);
            let first = &steps[0];
            let Some(validation) = &first.validation else {
                continue;
            };
            let valid = *validation == Validation::Valid;
            if *validation != expected_validation(first.api_key.as_ref())
                || first.committed != valid
                || (!valid && steps.len() != 1)
            {
                problems.push(format!(
                    "case {} ({}): api_key {:?}, validation {validation:?}, committed {}, {} step(s) replayed",
                    case.name,
                    input_location(case),
                    first.api_key,
                    first.committed,
                    steps.len()
                ));
            }
            if valid {
                accepted += 1;
            } else {
                rejected += 1;
            }
        }
        assert!(problems.is_empty(), "{}", problems.join("\n"));
        assert!(
            rejected > 100 && accepted >= 1,
            "{rejected} rejected, {accepted} accepted"
        );
    }

    /// The keys the baseline case recorded.
    fn surface() -> BTreeSet<&'static str> {
        corpus().surface().expect("the baseline case started")
    }

    /// Every key of the recorded surface is compared (Match or Differs) by at least one case. A key
    /// ADP stops supporting, or whose type no rule compares, fails here.
    #[test]
    fn every_surface_key_is_compared_by_a_real_comparison() {
        let surface = surface();
        let (rows, faults) = corpus_rows(corpus(), &surface);
        assert!(faults.is_empty(), "{faults:#?}");
        let compared: BTreeSet<&str> = rows
            .iter()
            .filter(|row| matches!(row.result, RowResult::Leaf(Verdict::Match | Verdict::Differs { .. })))
            .map(|row| row.key.as_str())
            .collect();
        let uncompared: Vec<&str> = surface.iter().copied().filter(|k| !compared.contains(k)).collect();
        assert!(uncompared.is_empty(), "surface keys no case compares: {uncompared:#?}");
    }

    /// Every leaf and bootstrap check is about a key of the recorded surface, so ADP's current
    /// support cannot add a value check. The bootstrap `<boot>` check is exempt: it is about the
    /// whole case, whose base failed to build, not about a key.
    #[test]
    fn per_key_checks_are_limited_to_the_surface() {
        let surface = surface();
        let collected = collect(corpus());
        let mut checked = 0;
        let outside: Vec<String> = collected
            .results
            .iter()
            .filter(|r| matches!(r.key.tier, Tier::Leaf | Tier::Bootstrap))
            .filter(|r| !(r.key.tier == Tier::Bootstrap && r.key.key == "<boot>"))
            .inspect(|_| checked += 1)
            .filter(|r| !surface.contains(r.key.key.as_str()))
            .map(|r| r.key.to_string())
            .collect();
        assert!(checked > 0, "the corpus produces leaf and bootstrap checks");
        assert!(outside.is_empty(), "checks outside the surface: {outside:#?}");
    }

    /// The emulation list decides every recorded (leaf kind, getter) pair of the corpus: a getter
    /// the kind stands for is compared, a getter it does not stand for is reported as not
    /// emulated, and no recorded result has a shape its getter cannot have.
    #[test]
    fn the_emulation_list_decides_every_recorded_getter_pair() {
        let corpus = corpus();
        let (rows, _) = corpus_rows(corpus, &surface());
        let (derived, _) = corpus_derived_rows(corpus);
        let mut disagreements = Vec::new();
        for row in rows.iter().filter(|r| r.kind.is_some() && r.getter.is_some()) {
            let RowResult::Leaf(verdict) = &row.result else {
                continue;
            };
            let (kind, getter) = (row.kind.expect("filtered"), row.getter.expect("filtered"));
            let emulated = kind.emulated().contains(&getter);
            let compared = !matches!(verdict, Verdict::NotCompared { .. });
            if emulated != compared {
                disagreements.push(format!(
                    "{row}: the emulation list says {getter} {} by a {kind:?} leaf",
                    if emulated { "is emulated" } else { "is not emulated" }
                ));
            }
        }
        for row in derived.iter().filter(|r| {
            matches!(
                r.verdict,
                Verdict::NotCompared {
                    reason: Reason::ResultShape
                }
            )
        }) {
            disagreements.push(format!("{row}: the recorded result does not have its getter's shape"));
        }
        assert!(
            disagreements.is_empty(),
            "the emulation list and the recorded pairs disagree:\n{}",
            disagreements.join("\n")
        );
    }

    /// The translate tier records the keys that translate, so a fixed rejection becomes an
    /// improvement on its exact check and a removed key becomes an unused expectation.
    #[test]
    fn translation_checks_record_successes_too() {
        let collected = collect(corpus());
        let mut by_at: BTreeMap<String, Vec<&CheckResult>> = BTreeMap::new();
        for result in collected.results.iter().filter(|r| r.key.tier == Tier::Translate) {
            if result.key.origin == "valid-stream-updates" {
                by_at.entry(result.key.at.clone()).or_default().push(result);
            }
        }
        let of = |at: &str| by_at.get(at).map(|rs| rs.as_slice()).unwrap_or(&[]);
        assert!(
            of("update dogstatsd_tag_cardinality #1").len() == 1
                && of("update dogstatsd_tag_cardinality #1")[0].mismatch.is_none(),
            "the accepted `high` update has a passing check: {:?}",
            of("update dogstatsd_tag_cardinality #1")
        );
        assert!(
            of("update dogstatsd_tag_cardinality #2").len() == 1
                && of("update dogstatsd_tag_cardinality #2")[0]
                    .mismatch
                    .as_ref()
                    .is_some_and(|m| matches!(m.adp, Adp::Error(_))),
            "the rejected `bogus` update has the pinned error check: {:?}",
            of("update dogstatsd_tag_cardinality #2")
        );
        assert!(
            of("update dogstatsd_tag_cardinality #3").len() == 1
                && of("update dogstatsd_tag_cardinality #3")[0].mismatch.is_none(),
            "the recovering `orchestrator` update has a passing check: {:?}",
            of("update dogstatsd_tag_cardinality #3")
        );
    }

    fn translate_one(settings: &[(&str, serde_json::Value)]) -> agent_data_plane_config::SalukiConfiguration {
        let mut replay = Replay::new(Commit::Accepted);
        let update = ConfigUpdate::snapshot(settings.iter().map(|(k, v)| ConfigSetting::explicit(*k, v.clone())));
        replay.apply(&update).1.expect("the snapshot translates")
    }

    /// The translated `api_key` keeps its whitespace, while a whitespace-only key is still the typed
    /// `MissingApiKey`: validation trims only to decide emptiness. Trimming what is sent is not
    /// observable through a getter (see the `api_key` limitation in `expected.rs`).
    #[test]
    fn api_key_whitespace_is_kept_but_a_whitespace_only_key_is_missing() {
        let config = translate_one(&[("api_key", json!(" cr-key "))]);
        assert_eq!(config.shared.endpoints.api_key, " cr-key ");

        let mut replay = Replay::new(Commit::Accepted);
        let blank = ConfigUpdate::snapshot([ConfigSetting::explicit("api_key", json!("  "))]);
        let failure = replay
            .apply(&blank)
            .0
            .failure
            .expect("a whitespace-only key is rejected");
        assert!(failure.missing_api_key);
    }

    /// ADP keeps `proxy.no_proxy` as streamed; the Agent's cloud-metadata entries arrive in the stream.
    #[test]
    fn no_proxy_is_translated_as_streamed() {
        let config = translate_one(&[
            ("api_key", json!("k")),
            ("proxy.no_proxy", json!(["a", "169.254.169.254"])),
        ]);
        assert_eq!(config.shared.endpoints.proxy.no_proxy, ["a", "169.254.169.254"]);
    }

    fn no_isolation(_: &str) -> Option<Adp> {
        None
    }

    fn checks_of(
        step: &StepRecord, is_snapshot: bool, operations: &[&str], isolate: &mut dyn FnMut(&str) -> Option<Adp>,
    ) -> Vec<(Tier, String, Option<Adp>)> {
        let operations: Vec<String> = operations.iter().map(ToString::to_string).collect();
        step_checks(step, is_snapshot, &operations, isolate)
            .into_iter()
            .map(|c| (c.tier, c.key, c.adp))
            .collect()
    }

    fn set(key: &str, value: serde_json::Value) -> ConfigUpdate {
        ConfigUpdate::Partial(ConfigSetting::explicit(key, value))
    }

    fn snapshot_of(settings: &[(&str, serde_json::Value)]) -> ConfigUpdate {
        ConfigUpdate::snapshot(settings.iter().map(|(k, v)| ConfigSetting::explicit(*k, v.clone())))
    }

    fn only(checks: &[(Tier, String, Option<Adp>)], tier: Tier) -> Vec<(&str, Option<&Adp>)> {
        checks
            .iter()
            .filter(|c| c.0 == tier)
            .map(|c| (c.1.as_str(), c.2.as_ref()))
            .collect()
    }

    /// With several translator errors in one step, every key the translator did handle still gets
    /// its check, and fixing one error turns that key's check into a passing one while the other
    /// stays a failing check.
    #[test]
    fn a_step_with_several_translate_errors_checks_every_key() {
        let keys = ["dogstatsd_tag_cardinality", "log_level", "dogstatsd_log_file_max_size"];
        let step_of = |cardinality: &str, size: &str| {
            Replay::new(Commit::Translated)
                .apply(&snapshot_of(&[
                    ("api_key", json!("k")),
                    (keys[0], json!(cardinality)),
                    (keys[1], json!("error")),
                    (keys[2], json!(size)),
                ]))
                .0
        };
        let checks = checks_of(&step_of("bogus", "cr-a"), true, &keys, &mut no_isolation);
        let translate = only(&checks, Tier::Translate);
        assert_eq!(translate.len(), 3, "{translate:?}");
        for (key, adp) in &translate {
            match *key {
                "log_level" => assert_eq!(*adp, None),
                _ => assert!(matches!(adp, Some(Adp::Error(e)) if e.contains(key)), "{key}: {adp:?}"),
            }
        }
        assert!(only(&checks, Tier::Validate).is_empty(), "validation never ran");

        let fixed = checks_of(&step_of("high", "cr-a"), true, &keys, &mut no_isolation);
        let translate = only(&fixed, Tier::Translate);
        assert_eq!(translate.len(), 3);
        assert_eq!(translate.iter().filter(|(_, adp)| adp.is_none()).count(), 2);
        assert!(translate
            .iter()
            .any(|(key, adp)| *key == keys[2] && matches!(adp, Some(Adp::Error(_)))));
    }

    /// A rejected whole-configuration update is one exact failing deserialize check on the update's
    /// setting, and nothing after deserialization is inferred to have run.
    #[test]
    fn a_rejected_update_fails_its_own_deserialize_check_and_nothing_after() {
        let mut replay = Replay::new(Commit::Translated);
        replay.apply(&snapshot_of(&[("api_key", json!("k"))]));
        let (step, _) = replay.apply(&set("allow_arbitrary_tags", json!("on")));
        let checks = checks_of(&step, false, &["allow_arbitrary_tags"], &mut no_isolation);
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert_eq!(checks[0].0, Tier::Deserialize);
        assert_eq!(checks[0].1, "allow_arbitrary_tags");
        assert_eq!(
            checks[0].2,
            Some(Adp::error(
                "invalid value: string \"on\", expected a boolean, a boolean string, or a number"
            ))
        );

        // An accepted update passes deserialization and reaches the later stages.
        let (step, _) = replay.apply(&set("allow_arbitrary_tags", json!(true)));
        let checks = checks_of(&step, false, &["allow_arbitrary_tags"], &mut no_isolation);
        assert_eq!(
            checks.iter().map(|c| c.0).collect::<Vec<_>>(),
            [Tier::Deserialize, Tier::Translate, Tier::Validate]
        );
        assert!(checks.iter().all(|c| c.2.is_none()), "{checks:?}");
    }

    /// An operation on a key the typed configuration does not model still gets a translate check,
    /// which passes when the translator does not reject it.
    #[test]
    fn an_unmodeled_operation_gets_a_translate_check() {
        // Not a schema key, so no support change can make it a leaf.
        let key = "corpus_replay_test.unmodeled_key";
        assert!(
            Isolator::new().leaf_index(key).is_none(),
            "{key} is not a supported leaf"
        );
        let mut replay = Replay::new(Commit::Translated);
        replay.apply(&snapshot_of(&[("api_key", json!("k"))]));
        let (step, _) = replay.apply(&set(key, json!(false)));
        let checks = checks_of(&step, false, &[key], &mut no_isolation);
        assert_eq!(only(&checks, Tier::Translate), [(key, None)], "{checks:?}");
    }

    /// A snapshot's whole-configuration error is attributed to the settings that reject in isolation,
    /// and an error no setting accounts for gets a `<whole tree>` check instead of passing silently.
    #[test]
    fn a_snapshot_deserialize_error_no_setting_explains_gets_its_own_check() {
        let step = Replay::new(Commit::Translated)
            .apply(&snapshot_of(&[("allow_arbitrary_tags", json!("on"))]))
            .0;
        let whole = "invalid value: string \"on\", expected a boolean, a boolean string, or a number";
        let explained = checks_of(&step, true, &["allow_arbitrary_tags"], &mut |_| Some(Adp::error(whole)));
        assert_eq!(
            explained,
            [(
                Tier::Deserialize,
                "allow_arbitrary_tags".into(),
                Some(Adp::error(whole))
            )]
        );

        let other = checks_of(&step, true, &["allow_arbitrary_tags"], &mut |_| {
            Some(Adp::error("another error"))
        });
        assert_eq!(other.len(), 2, "{other:?}");
        assert!(other.contains(&(Tier::Deserialize, "<whole tree>".into(), Some(Adp::error(whole)))));
    }

    /// Validation is checked against the stated contract, not against itself: a blank key must be the
    /// typed `MissingApiKey`, any other key must be accepted, and any other result fails.
    #[test]
    fn validation_is_checked_per_operation_against_the_api_key_contract() {
        for (api_key, expected) in [
            (json!(""), Validation::MissingApiKey),
            (json!(" \t"), Validation::MissingApiKey),
            (json!("k"), Validation::Valid),
        ] {
            let step = Replay::new(Commit::Translated)
                .apply(&snapshot_of(&[("api_key", api_key.clone())]))
                .0;
            assert_eq!(step.validation, Some(expected), "{api_key}");
            let checks = checks_of(&step, true, &["api_key"], &mut no_isolation);
            let validation = only(&checks, Tier::Validate);
            assert_eq!(validation, [("api_key", None)], "{api_key}");
        }
    }
}
