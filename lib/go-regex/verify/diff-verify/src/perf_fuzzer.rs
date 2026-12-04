//! `--perf-fuzz <N>` mode: an adversarial, evolutionary performance and memory fuzzing harness with automatic counterexample
//! shrinking and regression export.
//!
//! Every evaluated `(pattern, input, replacement)` tuple is first checked for correctness equivalence (Rust <-> Go,
//! plus Lean when an oracle is attached); any disagreement is a hard failure. Tuples both engines accept are then
//! measured on the seven dominance metrics (`compile_cpu`, `compile_alloc`, `compile_live`, `match_cpu`,
//! `match_alloc`, `replace_cpu`, `replace_alloc`) as the median over `reps` runs, and the Rust / Go ratio drives a
//! per-metric elite corpus. Fresh grammar-generated tuples (`tuple_gen`) are mixed with targeted adversarial
//! mutations of elite entries (hill climbing). Afterwards each metric whose worst confirmed ratio exceeds
//! [`REGRESSION_RATIO`] is minimised by a bounded delta-debugging shrinker that preserves the regression (at least
//! half of its confirmed excess) and the correctness equivalence, and the minimal tuples are exported as regression cases.
//!
//! The closed-loop feedback corpus seeds the elite corpus before the search starts, and every confirmed, minimised
//! regression is appended back to it (deduplicated) as a `perf` entry.

use std::collections::HashSet;
use std::io::Write;

use go_regex::{Limits, RegexBuilder};

use crate::tuple_gen::{self, Tuple, TupleKind};
use crate::{
    eval_rust, measure_rust, BenchResp, Differential, Feedback, FeedbackEntry, FeedbackKind, FeedbackOrigin, Req,
    GO_NESTING, PERF_METRICS,
};

/// A metric is a regression counterexample when its median Rust / Go ratio exceeds this value.
const REGRESSION_RATIO: f64 = 1.05;
/// Elite entries kept per metric.
const ELITE_CAP: usize = 8;
/// Percent of search iterations that use a fresh grammar tuple instead of mutating an elite one (when one exists).
const FRESH_PERCENT: usize = 30;
const MAX_INPUT_BYTES: usize = 16 * 1024;
const MAX_PATTERN_BYTES: usize = 2048;
/// Candidate evaluations the shrinker may spend per metric.
const SHRINK_BUDGET: usize = 120;
/// Longest tuple component printed in tables (the JSON export is never truncated).
const SHOW_CHARS: usize = 100;
/// Correctness failures printed in full.
const FAILURE_REPORT_LIMIT: usize = 25;
const METRICS: usize = PERF_METRICS.len();

pub(crate) struct Config {
    pub(crate) evals: usize,
    pub(crate) seed: u64,
    /// Repeated measurements per tuple; the median of each metric is kept on both sides.
    pub(crate) reps: usize,
    /// Optional path receiving the minimised counterexamples as JSON lines.
    pub(crate) export: Option<std::ffi::OsString>,
}

pub(crate) struct Summary {
    /// Evaluated tuples (feedback seeds, search, confirmation and shrinking) with any oracle disagreement.
    pub(crate) correctness_failures: usize,
    /// Confirmed, minimised regressions newly appended to the feedback corpus.
    pub(crate) perf_appended: usize,
}

// ---------- Random source ----------
/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        ((u128::from(self.next()) * n as u128) >> 64) as usize
    }

    fn range(&mut self, lo: usize, hi: usize) -> usize {
        lo + self.below(hi - lo + 1)
    }

    fn percent(&mut self, p: usize) -> bool {
        self.below(100) < p
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }
}

// ---------- Mutations ----------
const CLASS_SNIPPETS: &[&str] = &[
    "\\p{L}",
    "[^\\p{^Lu}]",
    "[[:^space:]]",
    "\\pN",
    "\\p{Greek}",
    "[\\p{Lu}\\p{Ll}]",
    "[[:alpha:][:digit:]]",
    "\\w",
    "\\S",
    "[^a-z]",
    "\\p{Han}",
    "\\PL",
    "(?i:[k-s])",
    "[[:^word:]]",
    ".",
];
const ANCHOR_SNIPPETS: &[&str] = &["^", "$", "\\b", "\\B", "\\A", "\\z", "(?m:^)", "(?m:$)"];
const REPEATS: &[&str] = &["{0,50}", "{100}", "{2,}", "{0,1000}", "{1,10}", "*", "+", "*?", "+?", "?"];
const FLAG_WRAPS: &[&str] = &["(?i)", "(?U)", "(?m)", "(?s)", "(?is)", "(?mU)"];
const MULTIBYTE: &[&str] = &["é", "\u{212A}", "ſ", "😀", "中", "ǅ"];
const ALT_SNIPPETS: &[&str] = &["a", "ab", "\\d+", "[a-z]+", ".*", "\\s", "é", "\\p{L}+", "(?i:k)"];
const REPL_SNIPPETS: &[&str] = &["$0", "$1", "${1}", "${name}", "${x}", "$$", "REDACTED", "<$0>", "${0}${0}", "$2", "\\"];

fn truncate_bytes(text: &mut String, max: usize) {
    if text.len() > max {
        let mut cut = max;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
}

fn insert_at(text: &str, char_pos: usize, snippet: &str) -> String {
    let at = text.char_indices().nth(char_pos).map_or(text.len(), |(i, _)| i);
    format!("{}{}{}", &text[..at], snippet, &text[at..])
}

fn char_slice(text: &str, lo: usize, hi: usize) -> String {
    text.chars().skip(lo).take(hi.saturating_sub(lo)).collect()
}

fn mutate_pattern(rng: &mut Rng, pattern: &str, input: &str) -> String {
    let len = pattern.chars().count();
    let mutated = match rng.below(16) {
        0 => format!("{}{pattern}", rng.pick(FLAG_WRAPS)),
        1 => format!("(?:{pattern})|{}", rng.pick(ALT_SNIPPETS)),
        2 => format!("{}|(?:{pattern})", rng.pick(ALT_SNIPPETS)),
        3 => insert_at(pattern, rng.range(0, len), rng.pick(CLASS_SNIPPETS)),
        4 => format!("(?:{pattern}){}", rng.pick(REPEATS)),
        5 => {
            let class = rng.pick(CLASS_SNIPPETS);
            let rep = rng.pick(REPEATS);
            insert_at(pattern, rng.range(0, len), &format!("{class}{rep}"))
        }
        6 => match rng.below(3) {
            0 => format!("({pattern})"),
            1 => format!("((({pattern})))"),
            _ => format!("(?P<name>{pattern})"),
        },
        7 => {
            let literal: String = input.chars().filter(|&c| c != '\\').take(rng.range(1, 8)).collect();
            let literal = if literal.is_empty() { "abc".to_string() } else { literal };
            insert_at(pattern, rng.range(0, len), &format!("\\Q{literal}\\E"))
        }
        8 => insert_at(pattern, rng.range(0, len), rng.pick(ANCHOR_SNIPPETS)),
        9 if len > 1 => {
            let lo = rng.below(len);
            let hi = rng.range(lo + 1, len);
            format!("{}{}", char_slice(pattern, 0, lo), char_slice(pattern, hi, len))
        }
        10 if len > 1 => {
            let keep_from = rng.below(len / 2 + 1);
            let keep_to = len - rng.below(len / 2 + 1);
            char_slice(pattern, keep_from, keep_to.max(keep_from))
        }
        11 => format!("(?:{pattern}){}", rng.pick(&["*", "+?", "*?", "+"])),
        12 => format!("{}{pattern}", rng.pick(&[".*", ".*?", "(?s).*", "(?s).*?", "[^\\n]*"])),
        13 => format!("{pattern}{pattern}"),
        14 => format!("(?:{pattern}){}(?:{pattern})", rng.pick(&["?", "*", "{0,3}"])),
        _ => format!("{}{pattern}", rng.pick(ANCHOR_SNIPPETS)),
    };
    if mutated.len() > MAX_PATTERN_BYTES {
        pattern.to_string()
    } else {
        mutated
    }
}

/// Longest ASCII alphabetic run of the pattern, used to craft haystacks that match a long prefix and then fail.
fn pattern_literal(pattern: &str) -> String {
    let mut best = String::new();
    let mut run = String::new();
    let mut escaped = false;
    for ch in pattern.chars().chain(std::iter::once('\0')) {
        if !escaped && ch.is_ascii_alphabetic() {
            run.push(ch);
        } else {
            if run.len() > best.len() {
                best = std::mem::take(&mut run);
            }
            run.clear();
        }
        escaped = !escaped && ch == '\\';
    }
    if best.len() < 2 {
        "ab".to_string()
    } else {
        best.chars().take(8).collect()
    }
}

fn mutate_input(rng: &mut Rng, input: &str, pattern: &str) -> String {
    let len = input.chars().count();
    let mut mutated = match rng.below(9) {
        0 | 1 => {
            let base = if input.is_empty() { "abc xyz" } else { input };
            base.repeat(rng.pick(&[2, 4, 8, 16]))
        }
        2 => {
            let lit = pattern_literal(pattern);
            let prefix: String = lit.chars().take(lit.chars().count() - 1).collect();
            let tiles = rng.range(1, (MAX_INPUT_BYTES / prefix.len().max(1)).clamp(1, 4096));
            format!("{}x", prefix.repeat(tiles))
        }
        3 => insert_at(input, rng.range(0, len), rng.pick(MULTIBYTE)),
        4 => rng.pick(MULTIBYTE).repeat(rng.range(1, 2048)),
        5 => char_slice(input, 0, rng.range(0, len.min(16))),
        6 if len > 1 => {
            let lo = rng.below(len);
            let hi = rng.range(lo + 1, len);
            let piece = char_slice(input, lo, hi);
            insert_at(input, rng.range(0, len), &piece.repeat(rng.range(2, 8)))
        }
        7 => rng.pick(&[" ", "a", "ab", "a\n", "aaaa b", "é ", "\n"]).repeat(rng.range(1, 4096)),
        _ => {
            let lit = pattern_literal(pattern);
            format!("{}{input}{}", lit.repeat(rng.range(1, 64)), rng.pick(MULTIBYTE))
        }
    };
    truncate_bytes(&mut mutated, MAX_INPUT_BYTES);
    mutated
}

fn mutate_replacement(rng: &mut Rng, replacement: &str) -> String {
    let mut mutated = match rng.below(6) {
        0 => String::new(),
        1 => format!("{replacement}{replacement}"),
        2 | 3 => format!("{replacement}{}", rng.pick(REPL_SNIPPETS)),
        4 => format!("{}{replacement}", rng.pick(REPL_SNIPPETS)),
        _ => rng.pick(REPL_SNIPPETS).repeat(rng.range(1, 24)),
    };
    truncate_bytes(&mut mutated, 4096);
    mutated
}

/// Weights (pattern, input, replacement) for the mutation category, by the metric being climbed.
fn category_weights(metric: usize) -> [usize; 3] {
    match metric {
        0..=2 => [90, 5, 5],
        3 | 4 => [55, 45, 0],
        _ => [35, 35, 30],
    }
}

fn mutate(rng: &mut Rng, base: &Tuple, metric: usize) -> Tuple {
    let mut tuple = base.clone();
    let weights = category_weights(metric);
    for _ in 0..rng.range(1, 3) {
        let roll = rng.below(100);
        if roll < weights[0] {
            tuple.pattern = mutate_pattern(rng, &tuple.pattern, &tuple.input);
        } else if roll < weights[0] + weights[1] {
            tuple.input = mutate_input(rng, &tuple.input, &tuple.pattern);
        } else {
            tuple.replacement = mutate_replacement(rng, &tuple.replacement);
        }
    }
    tuple
}

// ---------- Evaluation ----------
#[derive(Clone, Copy)]
struct Measured {
    ratios: [f64; METRICS],
    rust: [f64; METRICS],
    go: [f64; METRICS],
}

#[derive(Clone)]
struct Entry {
    tuple: Tuple,
    m: Measured,
}

enum Verdict {
    /// Both engines reject the pattern, or a benchmark could not run.
    Skipped,
    /// Rust, Go (or Lean) disagree.
    Diff,
    Measured(Measured),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Feedback-corpus entries measured to seed the elite corpus.
    Seed,
    Search,
    Refine,
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn short(text: &str) -> String {
    if text.chars().count() <= SHOW_CHARS {
        format!("{text:?}")
    } else {
        let head: String = text.chars().take(SHOW_CHARS).collect();
        format!("{head:?}… ({} bytes)", text.len())
    }
}

fn short_tuple(tuple: &Tuple) -> String {
    format!(
        "(pattern={}, input={}, replacement={})",
        short(&tuple.pattern),
        short(&tuple.input),
        short(&tuple.replacement),
    )
}

#[derive(Default)]
struct Counters {
    seed_evals: usize,
    seeds_accepted: usize,
    search_evals: usize,
    refine_evals: usize,
    fresh: usize,
    mutants: usize,
    fresh_accepted: usize,
    mutants_accepted: usize,
    measured: usize,
    skipped: usize,
    bench_failures: usize,
    rust_go_diffs: usize,
    lean_diffs: usize,
}

struct Fuzzer<'a, 'b> {
    diff: &'a mut Differential<'b>,
    limits: Limits,
    reps: usize,
    counters: Counters,
}

impl Fuzzer<'_, '_> {
    /// Correctness equivalence first, then the seven-metric Rust / Go measurement (median over `reps`).
    fn evaluate(&mut self, tuple: &Tuple, phase: Phase) -> Verdict {
        match phase {
            Phase::Seed => self.counters.seed_evals += 1,
            Phase::Search => self.counters.search_evals += 1,
            Phase::Refine => self.counters.refine_evals += 1,
        }
        let c = &self.counters;
        let label = format!("fuzz#{} {}", c.seed_evals + c.search_evals + c.refine_evals, short_tuple(tuple));
        let inputs = [tuple.input.as_str()];
        let re = RegexBuilder::new(&tuple.pattern).limits(self.limits).build();
        let rust = eval_rust(re.as_ref(), &inputs, &tuple.replacement);
        let req = Req::eval(&tuple.pattern, &inputs, &tuple.replacement);
        let report = self.counters.rust_go_diffs + self.counters.lean_diffs < FAILURE_REPORT_LIMIT;
        let outcome = self.diff.eval_outcome(&label, &req, &rust, report);
        let lean_diff = outcome.lean.as_ref().is_some_and(|lean| lean.go.is_some() || lean.rust.is_some());
        if outcome.go_rust.is_some() || lean_diff {
            if outcome.go_rust.is_some() {
                self.counters.rust_go_diffs += 1;
            } else {
                self.counters.lean_diffs += 1;
            }
            if report {
                println!("  [CORRECTNESS FAILURE] {label}");
            }
            return Verdict::Diff;
        }
        if !(outcome.go_ok && rust.ok) {
            self.counters.skipped += 1;
            return Verdict::Skipped;
        }

        let iters = ((1usize << 18) / tuple.input.len().max(1)).clamp(3, 300);
        let mut go: [Vec<f64>; METRICS] = Default::default();
        let mut rs: [Vec<f64>; METRICS] = Default::default();
        for _ in 0..self.reps {
            let go_bench: BenchResp = self.diff.go.call(&Req {
                op: "bench",
                pattern: Some(&tuple.pattern),
                inputs: Some(&inputs),
                repl: Some(&tuple.replacement),
                iters: Some(iters),
            });
            let rust_bench = measure_rust(&tuple.pattern, self.limits, &inputs, &tuple.replacement, iters);
            let Ok(rust_bench) = rust_bench else {
                self.counters.bench_failures += 1;
                return Verdict::Skipped;
            };
            if !go_bench.ok {
                self.counters.bench_failures += 1;
                return Verdict::Skipped;
            }
            for (metric, (g, r)) in go_bench.metrics().into_iter().zip(rust_bench.metrics()).enumerate() {
                go[metric].push(g);
                rs[metric].push(r);
            }
        }
        let mut m = Measured { ratios: [0.0; METRICS], rust: [0.0; METRICS], go: [0.0; METRICS] };
        for metric in 0..METRICS {
            m.go[metric] = median(&mut go[metric]);
            m.rust[metric] = median(&mut rs[metric]);
            m.ratios[metric] = m.rust[metric] / m.go[metric].max(1.0);
        }
        self.counters.measured += 1;
        Verdict::Measured(m)
    }
}

// ---------- Elite corpus ----------
/// Inserts `entry` into the metric's elite list when it is new and beats the weakest elite. Returns whether it entered.
fn offer(corpus: &mut Vec<Entry>, metric: usize, entry: &Entry) -> bool {
    if corpus.iter().any(|e| {
        e.tuple.pattern == entry.tuple.pattern
            && e.tuple.input == entry.tuple.input
            && e.tuple.replacement == entry.tuple.replacement
    }) {
        return false;
    }
    let ratio = entry.m.ratios[metric];
    if corpus.len() >= ELITE_CAP {
        if ratio <= corpus[ELITE_CAP - 1].m.ratios[metric] {
            return false;
        }
        corpus.pop();
    }
    corpus.push(entry.clone());
    corpus.sort_by(|a, b| b.m.ratios[metric].total_cmp(&a.m.ratios[metric]));
    true
}

// ---------- Delta-debugging shrinker ----------
#[derive(Clone, Copy)]
enum Field {
    Pattern,
    Input,
    Replacement,
}

impl Field {
    fn get(self, t: &Tuple) -> &str {
        match self {
            Self::Pattern => &t.pattern,
            Self::Input => &t.input,
            Self::Replacement => &t.replacement,
        }
    }

    fn with(self, t: &Tuple, value: String) -> Tuple {
        let mut t = t.clone();
        match self {
            Self::Pattern => t.pattern = value,
            Self::Input => t.input = value,
            Self::Replacement => t.replacement = value,
        }
        t
    }
}

struct Shrink {
    metric: usize,
    /// Smallest median Rust / Go ratio a candidate may have: the regression threshold, raised to half of the
    /// confirmed excess so that shrinking cannot trade a large regression for a marginal one.
    floor: f64,
    budget: usize,
    tried: HashSet<(String, String, String)>,
    best: Measured,
}

/// Delta-debugging minimization over characters: repeatedly removes chunks of decreasing size while `test` keeps passing.
pub(crate) fn ddmin(mut chars: Vec<char>, test: &mut dyn FnMut(&[char]) -> bool) -> Vec<char> {
    let mut n = 2;
    while chars.len() >= 2 {
        let chunk = chars.len().div_ceil(n);
        let mut reduced = false;
        let mut start = 0;
        while start < chars.len() {
            let end = (start + chunk).min(chars.len());
            let mut candidate = Vec::with_capacity(chars.len() - (end - start));
            candidate.extend_from_slice(&chars[..start]);
            candidate.extend_from_slice(&chars[end..]);
            if test(&candidate) {
                chars = candidate;
                n = n.saturating_sub(1).max(2);
                reduced = true;
                break;
            }
            start = end;
        }
        if !reduced {
            if n >= chars.len() {
                break;
            }
            n = (n * 2).min(chars.len());
        }
    }
    chars
}

fn matching_paren(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Structure-aware simplifications of a pattern: unwrap or drop groups and flag directives, drop counted repeats and
/// `\Q...\E` markers. Invalid results are rejected by the compile check in the predicate.
pub(crate) fn pattern_candidates(pattern: &str) -> Vec<String> {
    let chars: Vec<char> = pattern.chars().collect();
    let build = |parts: &[&[char]]| -> String { parts.iter().flat_map(|p| p.iter()).collect() };
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            '(' => {
                if let Some(close) = matching_paren(&chars, i) {
                    let inner = if chars.get(i + 1) == Some(&'?') {
                        (i + 2..close).find(|&k| chars[k] == ':' || chars[k] == '>').map_or(close, |k| k + 1)
                    } else {
                        i + 1
                    };
                    out.push(build(&[&chars[..i], &chars[inner..close], &chars[close + 1..]]));
                    out.push(build(&[&chars[..i], &chars[close + 1..]]));
                }
            }
            '{' => {
                if let Some(close) = (i + 1..chars.len()).find(|&k| chars[k] == '}') {
                    if chars[i + 1..close].iter().all(|c| c.is_ascii_digit() || *c == ',') {
                        out.push(build(&[&chars[..i], &chars[close + 1..]]));
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    if pattern.contains("\\Q") || pattern.contains("\\E") {
        out.push(pattern.replace("\\Q", "").replace("\\E", ""));
    }
    out
}

impl Fuzzer<'_, '_> {
    /// Accepts `candidate` when it still compiles, agrees everywhere and keeps the metric regression above the floor.
    fn keeps_regression(&mut self, shrink: &mut Shrink, candidate: &Tuple) -> bool {
        if shrink.budget == 0 {
            return false;
        }
        let key = (candidate.pattern.clone(), candidate.input.clone(), candidate.replacement.clone());
        if !shrink.tried.insert(key) {
            return false;
        }
        shrink.budget -= 1;
        match self.evaluate(candidate, Phase::Refine) {
            Verdict::Measured(m) if m.ratios[shrink.metric] > shrink.floor => {
                shrink.best = m;
                true
            }
            _ => false,
        }
    }

    fn shrink_field(&mut self, shrink: &mut Shrink, current: &mut Tuple, field: Field) {
        if field.get(current).is_empty() {
            return;
        }
        let emptied = field.with(current, String::new());
        if self.keeps_regression(shrink, &emptied) {
            *current = emptied;
            return;
        }
        let base = current.clone();
        let chars: Vec<char> = field.get(&base).chars().collect();
        let reduced = ddmin(chars, &mut |candidate| {
            let tuple = field.with(&base, candidate.iter().collect());
            self.keeps_regression(shrink, &tuple)
        });
        *current = field.with(&base, reduced.into_iter().collect());
    }

    fn shrink(&mut self, metric: usize, start: &Tuple, start_m: Measured) -> (Tuple, Measured) {
        let floor = REGRESSION_RATIO.max(1.0 + (start_m.ratios[metric] - 1.0) / 2.0);
        let mut shrink = Shrink { metric, floor, budget: SHRINK_BUDGET, tried: HashSet::new(), best: start_m };
        let mut current = start.clone();
        loop {
            let before = current.pattern.len() + current.input.len() + current.replacement.len();
            self.shrink_field(&mut shrink, &mut current, Field::Replacement);
            self.shrink_field(&mut shrink, &mut current, Field::Input);
            for candidate in pattern_candidates(&current.pattern) {
                let tuple = Field::Pattern.with(&current, candidate);
                if self.keeps_regression(&mut shrink, &tuple) {
                    current = tuple;
                    break;
                }
            }
            self.shrink_field(&mut shrink, &mut current, Field::Pattern);
            let after = current.pattern.len() + current.input.len() + current.replacement.len();
            if after >= before || shrink.budget == 0 {
                break;
            }
        }
        (current, shrink.best)
    }
}

// ---------- Report ----------
struct Finding {
    raw: Entry,
    /// Re-measurement of the raw tuple, `None` when the search-time ratio did not exceed the threshold.
    confirmed: Option<Measured>,
    minimized: Option<(Tuple, Measured)>,
}

fn unit(metric: usize) -> &'static str {
    if metric == 0 || metric == 3 || metric == 5 {
        "ns/op"
    } else {
        "bytes"
    }
}

fn numbers(m: &Measured, metric: usize) -> String {
    format!("Rust {:.1} vs Go {:.1} {} (R/G {:.2}x)", m.rust[metric], m.go[metric], unit(metric), m.ratios[metric])
}

fn report(config: &Config, three_way: bool, counters: &Counters, findings: &[Option<Finding>]) {
    let c = counters;
    println!("\n=== Adversarial perf & memory fuzzer summary (seed {}, reps {}) ===", config.seed, config.reps);
    println!(
        "Correctness oracle: {}",
        if three_way { "Lean <-> Go <-> Rust" } else { "Rust <-> Go" },
    );
    println!(
        "Total evaluations: {} feedback seeds + {} search + {} confirm/shrink = {}",
        c.seed_evals,
        c.search_evals,
        c.refine_evals,
        c.seed_evals + c.search_evals + c.refine_evals,
    );
    println!("  Feedback seeds accepted into an elite corpus: {}/{}", c.seeds_accepted, c.seed_evals);
    println!(
        "  Search tuples: {} fresh (grammar), {} mutated; measured {}, skipped (invalid in both) {}, bench failures {}",
        c.fresh, c.mutants, c.measured, c.skipped, c.bench_failures,
    );
    println!(
        "  Mutations accepted into an elite corpus: {}/{} mutants ({} fresh tuples accepted)",
        c.mutants_accepted, c.mutants, c.fresh_accepted,
    );
    println!(
        "Correctness diffs (must be 0): Rust<->Go {}{}",
        c.rust_go_diffs,
        if three_way { format!(", Lean involved {}", c.lean_diffs) } else { String::new() },
    );

    println!(
        "\n  {:<14} | {:>10} | {:>10} | {:>10} | {:>13} | {:>13}",
        "Metric", "Worst R/G", "Confirmed", "Minimized", "Rust (min)", "Go (min)",
    );
    println!("  {}", "-".repeat(86));
    for (metric, name) in PERF_METRICS.iter().enumerate() {
        let Some(finding) = &findings[metric] else {
            println!("  {name:<14} | {:>10} |", "n/a");
            continue;
        };
        let cell = |m: Option<&Measured>| m.map_or("-".to_string(), |m| format!("{:.2}x", m.ratios[metric]));
        let shown = finding.minimized.as_ref().map_or(finding.raw.m, |(_, m)| *m);
        println!(
            "  {name:<14} | {:>9.2}x | {:>10} | {:>10} | {:>13.1} | {:>13.1}",
            finding.raw.m.ratios[metric],
            cell(finding.confirmed.as_ref()),
            cell(finding.minimized.as_ref().map(|(_, m)| m)),
            shown.rust[metric],
            shown.go[metric],
        );
    }

    println!("\nPer-metric worst-case counterexamples (CPU ns/op, alloc and heap bytes):");
    for (metric, name) in PERF_METRICS.iter().enumerate() {
        let Some(finding) = &findings[metric] else {
            println!("  {name}: no tuple was measured");
            continue;
        };
        println!("  {name}: worst Rust/Go {:.2}x", finding.raw.m.ratios[metric]);
        println!("    raw       {}", short_tuple(&finding.raw.tuple));
        println!("      {}", numbers(&finding.raw.m, metric));
        match (&finding.confirmed, &finding.minimized) {
            (None, _) => println!("    <= {REGRESSION_RATIO}x at search time: no counterexample"),
            (Some(m), None) => println!(
                "    NOT CONFIRMED on re-measurement ({}): treated as noise, no counterexample",
                numbers(m, metric),
            ),
            (Some(_), Some((tuple, m))) => {
                println!("    minimized {}", short_tuple(tuple));
                println!("      {}", numbers(m, metric));
            }
        }
    }
}

fn export(config: &Config, findings: &[Option<Finding>]) {
    let mut lines = Vec::new();
    for (metric, name) in PERF_METRICS.iter().enumerate() {
        let Some(Finding { minimized: Some((tuple, m)), .. }) = &findings[metric] else {
            continue;
        };
        lines.push(
            serde_json::json!({
                "metric": name,
                "pattern": tuple.pattern,
                "input": tuple.input,
                "replacement": tuple.replacement,
                "rust": m.rust[metric],
                "go": m.go[metric],
                "ratio": m.ratios[metric],
                "seed": config.seed,
            })
            .to_string(),
        );
    }
    println!("\nRegression export ({} minimized counterexamples, JSON lines):", lines.len());
    for line in &lines {
        println!("  {line}");
    }
    if let Some(path) = &config.export {
        let write = std::fs::File::create(path).and_then(|mut file| {
            for line in &lines {
                writeln!(file, "{line}")?;
            }
            Ok(())
        });
        match write {
            Ok(()) => println!("  Wrote {} regression cases to {path:?}", lines.len()),
            Err(err) => println!("  Could not write {path:?}: {err}"),
        }
    }
}

/// Appends every confirmed, minimised regression to the feedback corpus as a `perf` entry; returns how many were new.
fn feed_back(config: &Config, findings: &[Option<Finding>], feedback: &mut Feedback) -> usize {
    let mut appended = 0;
    for (metric, name) in PERF_METRICS.iter().enumerate() {
        let Some(Finding { minimized: Some((tuple, m)), .. }) = &findings[metric] else {
            continue;
        };
        let entry = FeedbackEntry {
            pattern: tuple.pattern.clone(),
            input: tuple.input.clone(),
            replacement: tuple.replacement.clone(),
            kind: FeedbackKind::Perf,
            origin: FeedbackOrigin::PerfFuzz,
            note: format!("{name}: {} (fuzz seed {}, reps {})", numbers(m, metric), config.seed, config.reps),
        };
        match feedback.record(entry) {
            Ok(true) => {
                appended += 1;
                println!("  [FEEDBACK +perf] {name}: {}", short_tuple(tuple));
            }
            Ok(false) => {}
            Err(err) => println!("  [FEEDBACK WRITE ERROR] {err}"),
        }
    }
    println!(
        "Feedback corpus: {appended} new confirmed perf counterexamples appended to {}",
        feedback.path.display(),
    );
    appended
}

// ---------- Driver ----------
pub(crate) fn run(diff: &mut Differential<'_>, config: &Config, feedback: &mut Feedback) -> Summary {
    let three_way = diff.lean.is_some();
    println!(
        "=== Adversarial perf & memory fuzz: {} evaluations, seed {}, reps {} ({}) ===",
        config.evals,
        config.seed,
        config.reps,
        if three_way { "Lean <-> Go <-> Rust" } else { "Rust <-> Go" },
    );
    let mut fuzzer = Fuzzer {
        diff,
        limits: Limits { nesting: GO_NESTING, ..Limits::default() },
        reps: config.reps,
        counters: Counters::default(),
    };
    let mut rng = Rng(config.seed ^ 0xA5A5_5A5A_1234_5678);
    let mut corpus: [Vec<Entry>; METRICS] = Default::default();

    // Every earlier counterexample competes for the elite corpus before the first fresh tuple, so hill climbing starts
    // from known weak spots.
    if !feedback.entries.is_empty() {
        println!("  Seeding the elite corpus from {} feedback entries in {}", feedback.entries.len(), feedback.path.display());
    }
    for entry in &feedback.entries {
        // The generator kind only labels tuple-space statistics; the fuzzer ignores it.
        let tuple = Tuple {
            pattern: entry.pattern.clone(),
            input: entry.input.clone(),
            replacement: entry.replacement.clone(),
            kind: TupleKind::Grammar,
        };
        if let Verdict::Measured(m) = fuzzer.evaluate(&tuple, Phase::Seed) {
            let entry = Entry { tuple, m };
            let mut accepted = false;
            for metric in 0..METRICS {
                accepted |= offer(&mut corpus[metric], metric, &entry);
            }
            fuzzer.counters.seeds_accepted += usize::from(accepted);
        }
    }

    for index in 0..config.evals {
        let elite_metrics: Vec<usize> = (0..METRICS).filter(|&m| !corpus[m].is_empty()).collect();
        let (tuple, mutated) = if elite_metrics.is_empty() || rng.percent(FRESH_PERCENT) {
            fuzzer.counters.fresh += 1;
            (tuple_gen::generate(config.seed, index as u64), false)
        } else {
            let metric = elite_metrics[rng.below(elite_metrics.len())];
            // Bias towards the strongest elites: the better of two random picks.
            let slot = rng.below(corpus[metric].len()).min(rng.below(corpus[metric].len()));
            fuzzer.counters.mutants += 1;
            (mutate(&mut rng, &corpus[metric][slot].tuple, metric), true)
        };
        if let Verdict::Measured(m) = fuzzer.evaluate(&tuple, Phase::Search) {
            let entry = Entry { tuple, m };
            let mut accepted = false;
            for metric in 0..METRICS {
                accepted |= offer(&mut corpus[metric], metric, &entry);
            }
            if accepted {
                if mutated {
                    fuzzer.counters.mutants_accepted += 1;
                } else {
                    fuzzer.counters.fresh_accepted += 1;
                }
            }
        }
        if (index + 1) % 100 == 0 {
            println!("  ... {}/{} evaluations", index + 1, config.evals);
        }
    }

    let mut findings: [Option<Finding>; METRICS] = Default::default();
    for metric in 0..METRICS {
        let Some(raw) = corpus[metric].first().cloned() else { continue };
        let mut finding = Finding { raw: raw.clone(), confirmed: None, minimized: None };
        if raw.m.ratios[metric] > REGRESSION_RATIO {
            if let Verdict::Measured(m) = fuzzer.evaluate(&raw.tuple, Phase::Refine) {
                finding.confirmed = Some(m);
                if m.ratios[metric] > REGRESSION_RATIO {
                    let (tuple, best) = fuzzer.shrink(metric, &raw.tuple, m);
                    finding.minimized = Some((tuple, best));
                }
            }
        }
        findings[metric] = Some(finding);
    }

    report(config, three_way, &fuzzer.counters, &findings);
    export(config, &findings);
    let perf_appended = feed_back(config, &findings, feedback);
    Summary { correctness_failures: fuzzer.counters.rust_go_diffs + fuzzer.counters.lean_diffs, perf_appended }
}
