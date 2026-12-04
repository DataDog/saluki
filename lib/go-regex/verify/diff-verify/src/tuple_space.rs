//! `--tuple-space <N>` mode: the correctness oracle (Lean <-> Go <-> Rust) and the CPU & memory dominance check
//! (Rust <= Go) both run over arbitrary generated `(pattern, input, replacement)` tuples instead of fixed examples. The
//! tuple stream mixes grammar, unrestricted UTF-8 and full-Unicode tuples; a deterministic sweep then covers every Go
//! Unicode category, script, category alias, case-fold orbit and `0x1000`-scalar block.
//!
//! Every mode first replays the closed-loop feedback corpus ([`replay_feedback`]) through the same oracle.

use go_regex::{Limits, RegexBuilder};

use crate::round_trip::RoundTrip;
use crate::tuple_gen::{self, Tuple, TupleKind};
use crate::{
    eval_rust, measure_rust, BenchResp, Differential, EvalDiff, EvalOutcome, Feedback, FeedbackKind, Req, GO_NESTING,
    PERF_METRICS, THREE_WAY_CLASSES,
};

/// Number of Go<->Rust differences printed in full; the counts below cover all of them.
const REPORT_LIMIT: usize = 25;

pub(crate) struct Config {
    pub(crate) tuples: usize,
    pub(crate) seed: u64,
    /// Maximum number of compiled-valid tuples that also get the CPU & memory dominance check.
    pub(crate) perf_samples: usize,
    /// Match and replace passes per tuple for both sides (`bench` op `iters`).
    pub(crate) perf_iters: usize,
    /// Repeated measurements per tuple; the minimum of each metric is kept on both sides.
    pub(crate) perf_reps: usize,
}

pub(crate) struct Summary {
    pub(crate) tuples: usize,
    /// Tuples where at least one oracle pair disagreed.
    pub(crate) correctness_failures: usize,
    pub(crate) sweep_tuples: usize,
    /// Sweep tuples where at least one oracle pair disagreed.
    pub(crate) sweep_failures: usize,
    pub(crate) perf_sampled: usize,
    /// Sampled tuples where Rust exceeded Go on at least one metric.
    pub(crate) perf_violations: usize,
}

#[derive(Default)]
struct DiffCounts {
    compile: usize,
    captures: usize,
    semantic: usize,
}

impl DiffCounts {
    fn record(&mut self, diff: Option<EvalDiff>) {
        match diff {
            None => {}
            Some(EvalDiff::Compile) => self.compile += 1,
            Some(EvalDiff::Captures) => self.captures += 1,
            Some(EvalDiff::Input(_)) => self.semantic += 1,
        }
    }

    fn total(&self) -> usize {
        self.compile + self.captures + self.semantic
    }
}

#[derive(Clone, Copy, Default)]
struct KindCounts {
    total: usize,
    go_valid: usize,
    failed: usize,
}

#[derive(Default)]
struct Correctness {
    /// Per [`TupleKind::ALL`] entry.
    kinds: [KindCounts; TupleKind::ALL.len()],
    total: usize,
    go_valid: usize,
    rust_valid: usize,
    lean_valid: usize,
    both_valid: usize,
    both_invalid: usize,
    /// Go and Rust both compiled the pattern and Go found at least one match in the haystack.
    matched: usize,
    failed: usize,
    rust_go: DiffCounts,
    lean_go: DiffCounts,
    lean_rust: DiffCounts,
}

impl Correctness {
    /// Records one tuple; returns whether any oracle pair disagreed.
    fn record(&mut self, kind: TupleKind, outcome: &EvalOutcome, rust_ok: bool) -> bool {
        let failed = self.record_outcome(outcome, rust_ok);
        let counts = &mut self.kinds[TupleKind::ALL.iter().position(|&k| k == kind).expect("kind is in ALL")];
        counts.total += 1;
        counts.go_valid += usize::from(outcome.go_ok);
        counts.failed += usize::from(failed);
        failed
    }

    /// Records one case without a generator kind; returns whether any oracle pair disagreed.
    fn record_outcome(&mut self, outcome: &EvalOutcome, rust_ok: bool) -> bool {
        self.total += 1;
        self.go_valid += usize::from(outcome.go_ok);
        self.rust_valid += usize::from(rust_ok);
        self.both_valid += usize::from(outcome.go_ok && rust_ok);
        self.both_invalid += usize::from(!outcome.go_ok && !rust_ok);
        self.matched += usize::from(outcome.go_ok && rust_ok && outcome.go_matches > 0);
        self.rust_go.record(outcome.go_rust);
        let mut failed = outcome.go_rust.is_some();
        if let Some(lean) = &outcome.lean {
            self.lean_valid += usize::from(lean.ok);
            self.lean_go.record(lean.go);
            self.lean_rust.record(lean.rust);
            failed |= lean.go.is_some() || lean.rust.is_some();
        }
        self.failed += usize::from(failed);
        failed
    }
}

fn pct(part: usize, whole: usize) -> f64 {
    if whole == 0 {
        0.0
    } else {
        100.0 * part as f64 / whole as f64
    }
}

struct Worst {
    ratio: f64,
    rust: f64,
    go: f64,
    index: usize,
    tuple: Tuple,
}

#[derive(Default)]
struct PerfStats {
    sampled: usize,
    sampled_with_match: usize,
    violations: usize,
    bench_failures: usize,
    match_count_diffs: usize,
    /// Per-metric Rust/Go ratios for every sampled tuple.
    ratios: [Vec<f64>; PERF_METRICS.len()],
    /// Per-metric count of sampled tuples where Rust <= Go.
    pass: [usize; PERF_METRICS.len()],
    worst: [Option<Worst>; PERF_METRICS.len()],
}

fn elementwise_min(acc: &mut [f64; PERF_METRICS.len()], next: [f64; PERF_METRICS.len()]) {
    for (acc, next) in acc.iter_mut().zip(next) {
        *acc = acc.min(next);
    }
}

fn sample_perf(diff: &mut Differential<'_>, config: &Config, limits: Limits, index: usize, tuple: &Tuple, perf: &mut PerfStats) {
    let inputs = [tuple.input.as_str()];
    let mut go_metrics = [f64::INFINITY; PERF_METRICS.len()];
    let mut rust_metrics = [f64::INFINITY; PERF_METRICS.len()];
    let mut go_match_count = 0;
    let mut rust_match_count = 0;
    for _ in 0..config.perf_reps {
        let go: BenchResp = diff.go.call(&Req {
            op: "bench",
            pattern: Some(&tuple.pattern),
            inputs: Some(&inputs),
            repl: Some(&tuple.replacement),
            iters: Some(config.perf_iters),
        });
        let Ok(rust) = measure_rust(&tuple.pattern, limits, &inputs, &tuple.replacement, config.perf_iters) else {
            perf.bench_failures += 1;
            return;
        };
        if !go.ok {
            perf.bench_failures += 1;
            return;
        }
        elementwise_min(&mut go_metrics, go.metrics());
        elementwise_min(&mut rust_metrics, rust.metrics());
        go_match_count = go.match_count;
        rust_match_count = rust.match_count;
    }

    perf.sampled += 1;
    perf.sampled_with_match += usize::from(go_match_count > 0);
    if go_match_count != rust_match_count {
        perf.match_count_diffs += 1;
        println!(
            "  [PERF MATCH-COUNT DIFF] tuple#{index} {tuple}: Go is_match count={go_match_count}, Rust={rust_match_count}"
        );
    }
    let mut dominated = true;
    for metric in 0..PERF_METRICS.len() {
        let (rust, go) = (rust_metrics[metric], go_metrics[metric]);
        let ratio = rust / go.max(1.0);
        perf.ratios[metric].push(ratio);
        if rust <= go {
            perf.pass[metric] += 1;
        } else {
            dominated = false;
        }
        if perf.worst[metric].as_ref().is_none_or(|worst| ratio > worst.ratio) {
            perf.worst[metric] = Some(Worst { ratio, rust, go, index, tuple: tuple.clone() });
        }
    }
    perf.violations += usize::from(!dominated);
}

fn report_correctness(stats: &Correctness, three_way: bool) {
    let total = stats.total;
    println!("  Tuples generated: {total}");
    for (kind, counts) in TupleKind::ALL.iter().zip(&stats.kinds) {
        if counts.total > 0 {
            println!(
                "    {:<19} {:>7} tuples ({:.1}%), Go-valid {} ({:.1}%), with a disagreement {}",
                kind.name(),
                counts.total,
                pct(counts.total, total),
                counts.go_valid,
                pct(counts.go_valid, counts.total),
                counts.failed,
            );
        }
    }
    report_verdicts(stats, three_way);
}

/// Validity, compile-verdict and per-oracle-pair agreement lines shared by every correctness report.
fn report_verdicts(stats: &Correctness, three_way: bool) {
    let total = stats.total;
    println!(
        "  Go-valid: {} ({:.1}%), Rust-valid: {} ({:.1}%){}",
        stats.go_valid,
        pct(stats.go_valid, total),
        stats.rust_valid,
        pct(stats.rust_valid, total),
        if three_way {
            format!(", Lean-valid: {} ({:.1}%)", stats.lean_valid, pct(stats.lean_valid, total))
        } else {
            String::new()
        },
    );
    println!(
        "  Compile verdict (Go, Rust): both valid {}, both invalid {}, split {}",
        stats.both_valid,
        stats.both_invalid,
        total - stats.both_valid - stats.both_invalid,
    );
    println!(
        "  Valid tuples where the haystack matched at least once: {} ({:.1}% of valid)",
        stats.matched,
        pct(stats.matched, stats.both_valid),
    );
    let pair = |name: &str, counts: &DiffCounts| {
        println!(
            "  {name:<10} agree {}/{total} ({:.2}%), diffs {} (compile {}, num_subexp/names {}, matches/replace {})",
            total - counts.total(),
            pct(total - counts.total(), total),
            counts.total(),
            counts.compile,
            counts.captures,
            counts.semantic,
        );
    };
    pair("Rust<->Go", &stats.rust_go);
    if three_way {
        pair("Lean<->Go", &stats.lean_go);
        pair("Lean<->Rust", &stats.lean_rust);
    }
    println!(
        "  Tuples with no oracle disagreement: {}/{total} ({:.2}%); with a disagreement: {} ({:.2}%)",
        total - stats.failed,
        pct(total - stats.failed, total),
        stats.failed,
        pct(stats.failed, total),
    );
}

fn report_perf(perf: &PerfStats, config: &Config, compiled_valid: usize) {
    println!(
        "\n=== Tuple-space CPU & memory dominance (Rust go-regex <= Go regexp): {} sampled of {compiled_valid} \
         compiled-valid tuples (iters={}, reps={}) ===",
        perf.sampled, config.perf_iters, config.perf_reps,
    );
    if perf.sampled == 0 {
        println!("  No compiled-valid tuple was sampled.");
        return;
    }
    let sampled = perf.sampled;
    println!("  Sampled tuples where the haystack matched at least once: {}", perf.sampled_with_match);
    println!("  Bench failures (skipped): {}, is_match-count diffs: {}", perf.bench_failures, perf.match_count_diffs);
    println!(
        "  {:<14} | {:>16} | {:>10} | {:>10} | {:>14} | {:>14}",
        "Metric", "Rust<=Go pass", "Median R/G", "Worst R/G", "Rust @ worst", "Go @ worst",
    );
    println!("  {}", "-".repeat(96));
    for (metric, name) in PERF_METRICS.iter().enumerate() {
        let mut ratios = perf.ratios[metric].clone();
        ratios.sort_by(f64::total_cmp);
        let worst = perf.worst[metric].as_ref().expect("a sampled tuple sets every metric's worst case");
        println!(
            "  {name:<14} | {:>5}/{sampled:<4} {:>4.0}% | {:>9.2}x | {:>9.2}x | {:>14.1} | {:>14.1}",
            perf.pass[metric],
            pct(perf.pass[metric], sampled),
            ratios[ratios.len() / 2],
            worst.ratio,
            worst.rust,
            worst.go,
        );
    }
    println!(
        "  All 7 metrics Rust <= Go: {}/{sampled} ({:.1}%); at least one metric Rust > Go: {} ({:.1}%)",
        sampled - perf.violations,
        pct(sampled - perf.violations, sampled),
        perf.violations,
        pct(perf.violations, sampled),
    );
    println!("\n  Worst-case (pattern, input, replacement) per metric (CPU in ns/op, alloc and heap in bytes):");
    for (metric, name) in PERF_METRICS.iter().enumerate() {
        let worst = perf.worst[metric].as_ref().expect("checked above");
        println!(
            "    {name}: Rust/Go = {:.2}x (Rust {:.1}, Go {:.1}) at tuple#{} {}",
            worst.ratio, worst.rust, worst.go, worst.index, worst.tuple,
        );
    }
}

pub(crate) fn run(diff: &mut Differential<'_>, round_trip: &mut RoundTrip, config: &Config) -> Summary {
    let three_way = diff.lean.is_some();
    println!(
        "=== Tuple-space differential: {} arbitrary (pattern, input, replacement) tuples, seed {} ({}) ===",
        config.tuples,
        config.seed,
        if three_way { "Lean <-> Go <-> Rust" } else { "Rust <-> Go" },
    );
    let limits = Limits { nesting: GO_NESTING, ..Limits::default() };
    let unicode_version_matches = tuple_gen::go_unicode_version() == "17.0.0";
    let mut unicode_version_deltas = 0usize;
    let mut correctness = Correctness::default();
    let mut perf = PerfStats::default();
    let mut compiled_valid = 0;
    let mut printed = 0;
    for index in 0..config.tuples {
        let tuple = tuple_gen::generate(config.seed, index as u64);
        let label = format!("tuple#{index} {tuple}");
        let re = round_trip.compile(&tuple.pattern, &label, limits);
        let inputs = [tuple.input.as_str()];
        let rust = eval_rust(re.as_ref(), &inputs, &tuple.replacement);
        let req = Req::eval(&tuple.pattern, &inputs, &tuple.replacement);
        let is_unicode_sensitive =
            !tuple.pattern.is_ascii() || !tuple.input.is_ascii() || tuple.pattern.contains("\\p") || tuple.pattern.contains("\\P");
        let outcome = diff.eval_outcome(&label, &req, &rust, unicode_version_matches && printed < REPORT_LIMIT);
        if !unicode_version_matches && outcome.go_rust.is_some() && is_unicode_sensitive {
            unicode_version_deltas += 1;
        } else {
            printed += usize::from(outcome.go_rust.is_some());
            correctness.record(tuple.kind, &outcome, rust.ok);
        }
        if outcome.go_ok && rust.ok {
            compiled_valid += 1;
            if perf.sampled + perf.bench_failures < config.perf_samples {
                sample_perf(diff, config, limits, index, &tuple, &mut perf);
            }
        }
    }
    if !unicode_version_matches {
        println!(
            "  Note: Go reports Unicode {} (lib/go-regex targets 17.0.0); {} Unicode-sensitive tuples excluded from failure count",
            tuple_gen::go_unicode_version(),
            unicode_version_deltas
        );
    }
    report_correctness(&correctness, three_way);
    if three_way {
        for (class, count) in THREE_WAY_CLASSES.iter().zip(diff.three_way_diffs) {
            println!("    {class}: {count}");
        }
    }
    report_perf(&perf, config, compiled_valid);
    let sweep = if unicode_version_matches {
        run_unicode_sweep(diff, round_trip, config.seed, limits, three_way)
    } else {
        println!(
            "\n=== Full-Unicode sweep skipped: Go reports Unicode {} (lib/go-regex targets 17.0.0) ===",
            tuple_gen::go_unicode_version()
        );
        Correctness::default()
    };
    Summary {
        tuples: correctness.total,
        correctness_failures: correctness.failed,
        sweep_tuples: sweep.total,
        sweep_failures: sweep.failed,
        perf_sampled: perf.sampled,
        perf_violations: perf.violations,
    }
}

/// Evaluates the deterministic full-Unicode sweep (every property name, fold orbit and scalar block).
fn run_unicode_sweep(
    diff: &mut Differential<'_>,
    round_trip: &mut RoundTrip,
    seed: u64,
    limits: Limits,
    three_way: bool,
) -> Correctness {
    let sweep = tuple_gen::unicode_sweep(seed);
    println!(
        "\n=== Full-Unicode sweep ({}): {} categories, {} scripts, {} category aliases, {} case-fold orbits, {} scalar \
         range patterns -> {} tuples ===",
        if three_way { "Lean <-> Go <-> Rust" } else { "Rust <-> Go" },
        sweep.categories,
        sweep.scripts,
        sweep.aliases,
        sweep.orbits,
        sweep.scalar_patterns,
        sweep.tuples.len(),
    );
    let mut correctness = Correctness::default();
    let mut printed = 0;
    for (index, tuple) in sweep.tuples.iter().enumerate() {
        let label = format!("sweep#{index} {tuple}");
        let re = round_trip.compile(&tuple.pattern, &label, limits);
        let inputs = [tuple.input.as_str()];
        let rust = eval_rust(re.as_ref(), &inputs, &tuple.replacement);
        let req = Req::eval(&tuple.pattern, &inputs, &tuple.replacement);
        let outcome = diff.eval_outcome(&label, &req, &rust, printed < REPORT_LIMIT);
        printed += usize::from(outcome.go_rust.is_some());
        correctness.record(tuple.kind, &outcome, rust.ok);
    }
    report_correctness(&correctness, three_way);
    correctness
}

pub(crate) struct FloorSummary {
    pub(crate) entries: usize,
    /// Entries where at least one oracle pair disagreed.
    pub(crate) failures: usize,
}

/// Replays every feedback-corpus entry through the full oracle before anything else runs: the mandatory regression
/// floor of the closed loop. Every entry, semantic or performance, must agree across all oracles.
pub(crate) fn replay_feedback(diff: &mut Differential<'_>, feedback: &Feedback) -> FloorSummary {
    let three_way = diff.lean.is_some();
    let perf = feedback.entries.iter().filter(|entry| entry.kind == FeedbackKind::Perf).count();
    println!(
        "=== Feedback regression floor (replayed first): {} entries ({} semantic, {perf} perf) from {} ({}) ===",
        feedback.entries.len(),
        feedback.entries.len() - perf,
        feedback.path.display(),
        if three_way { "Lean <-> Go <-> Rust" } else { "Rust <-> Go" },
    );
    let mut origins = std::collections::BTreeMap::<&str, usize>::new();
    for entry in &feedback.entries {
        *origins.entry(entry.origin.name()).or_default() += 1;
    }
    let origins: Vec<String> = origins.iter().map(|(origin, count)| format!("{origin} {count}")).collect();
    println!("  Origins: {}", if origins.is_empty() { "none".to_owned() } else { origins.join(", ") });

    let limits = Limits { nesting: GO_NESTING, ..Limits::default() };
    let mut correctness = Correctness::default();
    let mut printed = 0;
    for (index, entry) in feedback.entries.iter().enumerate() {
        let label = format!(
            "feedback#{index} [{} {:?}] (pattern={:?}, input={:?}, replacement={:?})",
            entry.origin.name(),
            entry.kind,
            entry.pattern,
            entry.input,
            entry.replacement,
        );
        let re = RegexBuilder::new(&entry.pattern).limits(limits).build();
        let inputs = [entry.input.as_str()];
        let rust = eval_rust(re.as_ref(), &inputs, &entry.replacement);
        let req = Req::eval(&entry.pattern, &inputs, &entry.replacement);
        let outcome = diff.eval_outcome(&label, &req, &rust, printed < REPORT_LIMIT);
        if correctness.record_outcome(&outcome, rust.ok) {
            printed += 1;
            if printed <= REPORT_LIMIT {
                println!("  [FLOOR REGRESSION] {label}: {}", entry.note);
            }
        }
    }
    if correctness.total > 0 {
        report_verdicts(&correctness, three_way);
    }
    println!(
        "  Feedback floor: {} entries replayed, {} with any oracle disagreement ({})\n",
        correctness.total,
        correctness.failed,
        if correctness.failed == 0 { "PASS" } else { "REGRESSION" },
    );
    FloorSummary { entries: correctness.total, failures: correctness.failed }
}
