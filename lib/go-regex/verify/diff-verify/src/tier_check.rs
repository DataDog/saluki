//! Fail-closed execution-tier differential checks for `--check-tiers`.
//!
//! Only a reported execution of the requested backend counts as coverage.

use std::collections::BTreeMap;

use go_regex::{Limits, Regex, RegexBuilder};


use crate::{
    eval_rust, minimize_semantic_with, Differential, EvalResp, Feedback, FeedbackEntry, FeedbackKind,
    FeedbackOrigin, Req, ShrinkProbe, GO_NESTING, MAX_FEEDBACK_APPENDS, MAX_FOUND,
};

/// A requested execution family. `Auto` is a reported outcome, never a forced request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Tier {
    Auto,
    PrefilterLazyDfa,
    LazyDfaOnly,
    TinyCacheLazyDfa,
    BitState,
    OnePass,
    PikeOnly,
}

impl Tier {
    pub(crate) const FORCED: [Self; 6] = [
        Self::PrefilterLazyDfa,
        Self::LazyDfaOnly,
        Self::TinyCacheLazyDfa,
        Self::BitState,
        Self::OnePass,
        Self::PikeOnly,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::PrefilterLazyDfa => "PrefilterLazyDfa",
            Self::LazyDfaOnly => "LazyDfaOnly",
            Self::TinyCacheLazyDfa => "TinyCacheLazyDfa",
            Self::BitState => "BitState",
            Self::OnePass => "OnePass",
            Self::PikeOnly => "PikeOnly",
        }
    }
}

/// Evidence returned by the adapter for one forced evaluation.
///
/// `executed_tier` is the engine Lane C says actually handled the search. In particular, a fallback is not evidence
/// that the requested tier ran. `cache_evictions` is the count reported for this evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TierOutcome {
    pub(crate) executed_tier: Tier,
    pub(crate) cache_evictions: usize,
}

#[derive(Debug)]
pub(crate) struct TierUnavailable {
    pub(crate) reason: String,
}

/// Single-site seam for wiring the forced-tier API into this verifier.
///
/// The Lane C integration should implement this method using the `go_regex::verify_tiers::Tier` variants and report
/// an outcome based on Lane C's actual `TierOutcome`, not on the requested variant. Return all fields used by
/// `EvalResp::difference`: compile acceptance, capture metadata, explicit `is_match`, FindAll group-0 spans, capture
/// rows, and replacement output. If execution evidence is unavailable, report `Tier::Auto` (or return
/// `TierUnavailable`) instead of claiming the requested family ran.
trait ForcedTierBackend {
    fn evaluate(
        &self,
        regex: &Regex,
        input: &str,
        replacement: &str,
        requested: Tier,
    ) -> Result<(EvalResp, TierOutcome), TierUnavailable>;
}

#[cfg(not(feature = "verify-tiers"))]
struct UnavailableBackend;

#[cfg(not(feature = "verify-tiers"))]
impl ForcedTierBackend for UnavailableBackend {
    fn evaluate(
        &self,
        _regex: &Regex,
        _input: &str,
        _replacement: &str,
        _requested: Tier,
    ) -> Result<(EvalResp, TierOutcome), TierUnavailable> {
        Err(TierUnavailable {
            reason: "rebuild diff-verify with --features verify-tiers".into(),
        })
    }
}

#[cfg(feature = "verify-tiers")]
struct LaneCBackend;

#[cfg(feature = "verify-tiers")]
impl ForcedTierBackend for LaneCBackend {
    fn evaluate(&self, regex: &Regex, input: &str, replacement: &str, requested: Tier) -> Result<(EvalResp, TierOutcome), TierUnavailable> {
        use go_regex::verify_tiers::Tier as Forced;
        let forced = match requested {
            Tier::Auto => Forced::Auto,
            Tier::PrefilterLazyDfa => Forced::PrefilterLazyDfa,
            Tier::LazyDfaOnly => Forced::LazyDfaOnly,
            Tier::TinyCacheLazyDfa => Forced::TinyCacheLazyDfa,
            Tier::BitState => Forced::BitState,
            Tier::OnePass => Forced::OnePass,
            Tier::PikeOnly => Forced::PikeOnly,
        };
        let observed = |tier| match tier {
            Forced::Auto => Tier::Auto,
            Forced::PrefilterLazyDfa => Tier::PrefilterLazyDfa,
            Forced::LazyDfaOnly => Tier::LazyDfaOnly,
            Forced::TinyCacheLazyDfa => Tier::TinyCacheLazyDfa,
            Forced::BitState => Tier::BitState,
            Forced::OnePass => Tier::OnePass,
            Forced::PikeOnly => Tier::PikeOnly,
        };
        let (is_match, matched) = regex.is_match_with_tier_report(input, forced);
        let num_subexp = regex.num_subexp();
        let mut slots = vec![usize::MAX; (num_subexp + 1) * 2];
        let (_, captured) = regex.captures_read_with_tier_report(input, &mut slots, forced);
        // Both searches must attest the requested backend; a fallback on either reports the fallback.
        let executed_tier = if matched.executed_tier == captured.executed_tier {
            observed(matched.executed_tier)
        } else {
            Tier::Auto
        };
        let mut matches = Vec::new();
        let mut replaced = String::new();
        let mut template = go_regex::GoReplacement::new(replacement);
        let mut last = 0;
        for caps in regex.captures_iter_with_tier(input, forced) {
            matches.push((0..=num_subexp).flat_map(|i| caps.get(i).map_or([-1, -1], |m| [m.start() as i32, m.end() as i32])).collect());
            let whole = caps.get(0).expect("group 0 participates");
            replaced.push_str(&input[last..whole.start()]);
            template.replace_append(&caps, &mut replaced);
            last = whole.end();
        }
        replaced.push_str(&input[last..]);
        let find_all = regex.find_iter_with_tier(input, forced).map(|m| vec![m.start() as i32, m.end() as i32]).collect();
        let response = EvalResp {
            ok: true,
            err: None,
            num_subexp,
            subexp_names: regex.subexp_names().to_vec(),
            results: vec![crate::EvalMatch { is_match: Some(is_match), find_all: Some(find_all), matches, replaced }],
        };
        Ok((response, TierOutcome { executed_tier, cache_evictions: matched.cache_evictions.max(captured.cache_evictions) }))
    }
}

fn backend() -> Box<dyn ForcedTierBackend> {
    #[cfg(feature = "verify-tiers")]
    return Box::new(LaneCBackend);
    #[cfg(not(feature = "verify-tiers"))]
    Box::new(UnavailableBackend)
}

#[derive(Clone)]
struct Case {
    label: &'static str,
    pattern: String,
    input: String,
    replacement: String,
    cache_stress: bool,
    additional_tiers: &'static [Tier],
}

fn cases() -> Vec<Case> {
    let mut cases = vec![
        Case {
            label: "literal prefilter",
            pattern: "(quartz|ruby)[0-9]+".into(),
            input: "miss quartz42 and ruby7".into(),
            replacement: "<$0>".into(),
            cache_stress: false,
            additional_tiers: &[Tier::PrefilterLazyDfa],
        },
        Case {
            label: "lazy DFA",
            pattern: "a*b".into(),
            input: "aaaaab".into(),
            replacement: "$0!".into(),
            cache_stress: false,
            additional_tiers: &[Tier::TinyCacheLazyDfa],
        },
        Case {
            label: "large DFA replays captures before the end of input",
            pattern: r"(![ab]{130}c)\B".into(),
            input: format!("---!{}cX", "a".repeat(130)),
            replacement: "<$1>".into(),
            cache_stress: false,
            additional_tiers: &[],
        },
        Case {
            label: "anchored genuine replacement character",
            pattern: "^\u{fffd}(?:a|b)".into(),
            input: "\u{fffd}a!".into(),
            replacement: "<$0>".into(),
            cache_stress: false,
            additional_tiers: &[Tier::TinyCacheLazyDfa],
        },
        Case {
            label: "BitState",
            pattern: "((ab|ac|ad)+)z".into(),
            input: "abadacx".into(),
            replacement: "${1}:$2".into(),
            cache_stress: false,
            additional_tiers: &[],
        },
        Case {
            label: "OnePass",
            pattern: r"\A(?:(a)|(β))+\z".into(),
            input: "aβa".into(),
            replacement: "${1}-${2}".into(),
            cache_stress: false,
            additional_tiers: &[Tier::OnePass],
        },
        Case {
            label: "PikeVM",
            pattern: "((ab|c)d|ef)+x".into(),
            input: "abdcdxef".into(),
            replacement: "$0/$1/$2".into(),
            cache_stress: false,
            additional_tiers: &[],
        },
        Case {
            label: "unmatched and empty captures",
            pattern: "(a)?()b*".into(),
            input: "b abx".into(),
            replacement: "[$1][$2]".into(),
            cache_stress: false,
            additional_tiers: &[],
        },
    ];

    // This literal path fills and evicts the tiny cache without triggering its fallback limit.
    cases.push(Case {
        label: "tiny-cache eviction stress",
        pattern: "(abcde)".into(),
        input: "abcde".into(),
        replacement: "$0".into(),
        cache_stress: true,
        additional_tiers: &[Tier::TinyCacheLazyDfa],
    });
    cases
}

#[derive(Default)]
struct TierStats {
    attempts: usize,
    unavailable: usize,
    executed: usize,
    fallback: usize,
    unverified: usize,
    mismatches: usize,
    cache_evictions: usize,
}

pub(crate) struct Summary {
    pub(crate) controls_passed: bool,
    pub(crate) oracle_diffs: usize,
    pub(crate) forced_mismatches: usize,
    pub(crate) unavailable: usize,
    pub(crate) fallback: usize,
    pub(crate) unverified: usize,
    pub(crate) executed_tiers: usize,
    pub(crate) tiny_cache_evictions: usize,
    pub(crate) tiny_cache_stress_executed: bool,
    pub(crate) feedback_appended: usize,
}

impl Summary {
    pub(crate) fn passed(&self) -> bool {
        self.controls_passed
            && self.oracle_diffs == 0
            && self.forced_mismatches == 0
            && self.unavailable == 0
            && self.fallback == 0
            && self.unverified == 0
            && self.executed_tiers == Tier::FORCED.len()
            && self.tiny_cache_stress_executed
            && self.tiny_cache_evictions > 0
    }
}

fn oracle_disagreed(outcome: &crate::EvalOutcome) -> bool {
    outcome.go_rust.is_some()
        || outcome.lean.as_ref().is_some_and(|lean| lean.go.is_some() || lean.rust.is_some())
}

/// Planted control: reports that BitState executed, then swaps capture groups 1 and 2 of the first row (a
/// capture-slot swap) or, without two groups, inverts `is_match`.
fn mutation_control(mut response: EvalResp) -> Option<EvalResp> {
    let result = response.results.first_mut()?;
    match result.matches.first_mut() {
        Some(row) if row.len() >= 6 && row[2..4] != row[4..6] => {
            let (one, two) = row.split_at_mut(4);
            one[2..4].swap_with_slice(&mut two[..2]);
        }
        _ => result.is_match = Some(!result.effective_is_match()),
    }
    Some(response)
}

struct PlantedBackend;

impl ForcedTierBackend for PlantedBackend {
    fn evaluate(&self, regex: &Regex, input: &str, replacement: &str, requested: Tier) -> Result<(EvalResp, TierOutcome), TierUnavailable> {
        let auto = eval_rust(Ok(regex), &[input], replacement);
        let forced = if requested == Tier::BitState { mutation_control(auto.clone()).unwrap_or(auto) } else { auto };
        Ok((forced, TierOutcome { executed_tier: requested, cache_evictions: usize::from(requested == Tier::TinyCacheLazyDfa) }))
    }
}

/// Positive equality control and a planted explicit-MatchString mutation, both through the production comparator and
/// semantic shrinker. This function intentionally has no access to `Feedback::record`.
fn run_deterministic_self_test(diff: &mut Differential<'_>) -> bool {
    let pattern = "(a+)(b*)";
    let input = "xaab";
    let replacement = "<$1|$2>";
    let regex = RegexBuilder::new(pattern).limits(Limits { nesting: GO_NESTING, ..Limits::default() }).build();
    let Ok(regex) = regex else {
        println!("  [TIER SELF-TEST FAIL] fixed positive-control regex did not compile");
        return false;
    };
    let inputs = [input];
    let auto = eval_rust(Ok(&regex), &inputs, replacement);
    let equal = auto.difference(&auto).is_none();

    // Exercise both independent live oracles before tier dispatch. The feedback floor alone is insufficient when it
    // is empty, so this request is mandatory in --check-tiers mode.
    let req = Req::eval(pattern, &inputs, replacement);
    let oracle = diff.eval_outcome("tier self-test equal control", &req, &auto, true);
    let oracle_equal = !oracle_disagreed(&oracle);

    let planted = PlantedBackend;
    let mutation_caught = Tier::FORCED.iter().all(|&tier| {
        let forced = planted.evaluate(&regex, input, replacement, tier).expect("planted backend always runs");
        (tier == Tier::BitState) == auto.difference(&forced.0).is_some()
    });
    let found = FeedbackEntry {
        pattern: pattern.into(),
        input: input.into(),
        replacement: replacement.into(),
        kind: FeedbackKind::Semantic,
        origin: FeedbackOrigin::DiffVerify,
        note: "planted BitState tier mismatch (capture-slot swap)".into(),
    };
    let minimized = minimize_semantic_with(diff, &found, ShrinkProbe::PlantedMutation);
    let shrunk_mutation_caught = planted_mutation_disagrees(
        &minimized.pattern,
        &minimized.input,
        &minimized.replacement,
    );

    let passed = equal && oracle_equal && mutation_caught && shrunk_mutation_caught;
    println!(
        "  Tier deterministic self-test: equal control={equal}, independent Go/Lean={oracle_equal}, planted tier mismatch caught={mutation_caught}, shrinker retained it={shrunk_mutation_caught} ({:?}, {:?}, {:?}); {}",
        minimized.pattern, minimized.input, minimized.replacement,
        if passed { "PASS" } else { "FAIL" },
    );
    passed
}

/// Runs one-case Auto and forced evaluations over a deterministic tier-focused corpus. The checker succeeds only when
/// every forced tier is observed at least once, no request silently falls back, and the tiny-cache stress case reports
/// at least one cache eviction.
pub(crate) fn run(diff: &mut Differential<'_>, feedback: &mut Feedback) -> Summary {
    diff.origin = None;
    let feedback_before_self_test = feedback.entries.len();
    let controls_passed = run_deterministic_self_test(diff);
    let planted_feedback_clean = feedback.entries.len() == feedback_before_self_test;
    if !planted_feedback_clean {
        println!("  [TIER SELF-TEST FAIL] planted control entered the real feedback corpus");
    }

    let adapter = backend();
    let mut stats = BTreeMap::<Tier, TierStats>::new();
    for tier in Tier::FORCED {
        stats.insert(tier, TierStats::default());
    }
    let mut oracle_diffs = 0;
    let mut forced_mismatches = 0;
    let mut findings = Vec::<(Tier, FeedbackEntry)>::new();
    let mut tiny_cache_stress_executed = false;
    let mut tiny_cache_evictions = 0;

    for (index, case) in cases().into_iter().enumerate() {
        let label = format!("tier case {} ({})", index + 1, case.label);
        let regex = RegexBuilder::new(&case.pattern).limits(Limits { nesting: GO_NESTING, ..Limits::default() }).build();
        let Ok(regex) = regex else {
            println!("  [TIER CASE ERROR] {label}: Auto compilation failed");
            oracle_diffs += 1;
            continue;
        };
        let inputs = [case.input.as_str()];
        let auto = eval_rust(Ok(&regex), &inputs, &case.replacement);
        let req = Req::eval(&case.pattern, &inputs, &case.replacement);
        let oracle = diff.eval_outcome(&label, &req, &auto, oracle_diffs < 10);
        if oracle_disagreed(&oracle) {
            oracle_diffs += 1;
        }

        for tier in [Tier::LazyDfaOnly, Tier::BitState, Tier::PikeOnly]
            .into_iter()
            .chain(case.additional_tiers.iter().copied())
        {
            let tier_stats = stats.get_mut(&tier).expect("all forced tiers have stats");
            tier_stats.attempts += 1;
            match adapter.evaluate(&regex, &case.input, &case.replacement, tier) {
                Err(unavailable) => {
                    tier_stats.unavailable += 1;
                    if tier_stats.unavailable == 1 {
                        println!("  [TIER UNAVAILABLE] {}: {}", tier.label(), unavailable.reason);
                    }
                }
                Ok((forced, outcome)) => {
                    if let Some(difference) = auto.difference(&forced) {
                        tier_stats.mismatches += 1;
                        forced_mismatches += 1;
                        println!(
                            "  [TIER DIFF] requested={} executed={}: {label}; Auto={difference:?}; forced-vs-Auto result differs",
                            tier.label(),
                            outcome.executed_tier.label(),
                        );
                        if outcome.executed_tier == tier && findings.len() < MAX_FOUND {
                            findings.push((
                                tier,
                                FeedbackEntry {
                                    pattern: case.pattern.clone(),
                                    input: case.input.clone(),
                                    replacement: case.replacement.clone(),
                                    kind: FeedbackKind::Semantic,
                                    origin: FeedbackOrigin::DiffVerify,
                                    note: format!(
                                        "forced {} execution differs from Auto; observed executed tier {}",
                                        tier.label(),
                                        outcome.executed_tier.label(),
                                    ),
                                },
                            ));
                        }
                    }
                    if outcome.executed_tier == tier {
                        tier_stats.executed += 1;
                        tier_stats.cache_evictions = tier_stats.cache_evictions.saturating_add(outcome.cache_evictions);
                        if tier == Tier::TinyCacheLazyDfa && case.cache_stress {
                            tiny_cache_stress_executed = true;
                            tiny_cache_evictions = outcome.cache_evictions;
                        }
                    } else if outcome.executed_tier == Tier::Auto {
                        tier_stats.unverified += 1;
                    } else {
                        tier_stats.fallback += 1;
                        println!("  [TIER FALLBACK] {label}: requested={}, executed={}", tier.label(), outcome.executed_tier.label());
                    }
                }
            }
        }
    }

    let mut feedback_appended = 0;
    for (tier, found) in findings.iter().take(MAX_FEEDBACK_APPENDS) {
        let minimized = minimize_semantic_with(diff, found, ShrinkProbe::Tier(*tier));
        let rendered = serde_json::to_string(&minimized).expect("feedback entries serialize");
        match feedback.record(minimized) {
            Ok(true) => {
                feedback_appended += 1;
                println!("  [FEEDBACK +semantic] {rendered}");
            }
            Ok(false) => println!("  [FEEDBACK duplicate] {rendered}"),
            Err(error) => println!("  [FEEDBACK WRITE ERROR] {error}"),
        }
    }

    let mut unavailable = 0;
    let mut fallback = 0;
    let mut unverified = 0;
    let mut executed_tiers = 0;
    println!("  Forced-tier evidence (only `executed_tier == requested` counts as execution):");
    for tier in Tier::FORCED {
        let tier_stats = stats.get(&tier).expect("all forced tiers have stats");
        unverified += tier_stats.unverified;
        unavailable += tier_stats.unavailable;
        fallback += tier_stats.fallback;
        if tier_stats.executed == 0 {
            unverified += 1;
        } else {
            executed_tiers += 1;
        }
        println!(
            "    {}: attempts={}, executed={}, unsupported={}, fallback={}, unverified={}, mismatches={}, cache_evictions={}",
            tier.label(),
            tier_stats.attempts,
            tier_stats.executed,
            tier_stats.unavailable,
            tier_stats.fallback,
            tier_stats.unverified,
            tier_stats.mismatches,
            tier_stats.cache_evictions,
        );
    }
    if !tiny_cache_stress_executed {
        println!("  [TIER COVERAGE FAIL] TinyCacheLazyDfa did not execute on its eviction-stress fixture");
    } else if tiny_cache_evictions == 0 {
        println!("  [TIER COVERAGE FAIL] TinyCacheLazyDfa executed on the stress fixture but reported no cache evictions");
    }
    if !planted_feedback_clean {
        oracle_diffs += 1;
    }
    diff.report();

    let summary = Summary {
        controls_passed: controls_passed && planted_feedback_clean,
        oracle_diffs,
        forced_mismatches,
        unavailable,
        fallback,
        unverified,
        executed_tiers,
        tiny_cache_evictions,
        tiny_cache_stress_executed,
        feedback_appended,
    };
    println!(
        "  Tier check summary: controls={}, Go/Lean diffs={}, forced mismatches={}, unavailable={}, fallback={}, unverified tiers={}, executed tiers={}/{}, tiny-cache stress execution={}, evictions={}, feedback appended={}",
        summary.controls_passed,
        summary.oracle_diffs,
        summary.forced_mismatches,
        summary.unavailable,
        summary.fallback,
        summary.unverified,
        summary.executed_tiers,
        Tier::FORCED.len(),
        summary.tiny_cache_stress_executed,
        summary.tiny_cache_evictions,
        summary.feedback_appended,
    );
    summary
}

/// Shrinker predicate used by `Differential` for a real forced-tier mismatch. Only a confirmed execution of the
/// requested family is retained; fallback or unavailable outcomes do not masquerade as a tier-specific witness.
pub(crate) fn reproduces_tier_mismatch(tier: Tier, pattern: &str, input: &str, replacement: &str) -> bool {
    let regex = RegexBuilder::new(pattern).limits(Limits { nesting: GO_NESTING, ..Limits::default() }).build();
    let Ok(regex) = regex else {
        return false;
    };
    let inputs = [input];
    let auto = eval_rust(Ok(&regex), &inputs, replacement);
    backend()
        .evaluate(&regex, input, replacement, tier)
        .is_ok_and(|(forced, outcome)| outcome.executed_tier == tier && auto.difference(&forced).is_some())
}

/// The self-test's single-field mutation follows the same EvalResp comparator used for tier results.
pub(crate) fn planted_mutation_disagrees(pattern: &str, input: &str, replacement: &str) -> bool {
    let regex = RegexBuilder::new(pattern).limits(Limits { nesting: GO_NESTING, ..Limits::default() }).build();
    let Ok(regex) = regex else {
        return false;
    };
    let auto = eval_rust(Ok(&regex), &[input], replacement);
    PlantedBackend.evaluate(&regex, input, replacement, Tier::BitState).is_ok_and(|(forced, _)| auto.difference(&forced).is_some())
}
