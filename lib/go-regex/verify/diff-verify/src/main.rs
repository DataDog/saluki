use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};
use std::time::Instant;

use go_regex::{Limits, Regex, RegexBuilder};
use regex_syntax::hir::{Class, HirKind};
use serde::{Deserialize, Serialize};

mod round_trip;
use round_trip::RoundTrip;
mod perf_fuzzer;
mod smallcheck;
mod tuple_gen;
mod tuple_space;
mod tier_check;

// ---------- Exact Heap Allocation Tracker ----------
struct TrackingAlloc;

static TOTAL_ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_ALLOC_BYTES: AtomicIsize = AtomicIsize::new(0);

unsafe impl GlobalAlloc for TrackingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if !ptr.is_null() {
            TOTAL_ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
            LIVE_ALLOC_BYTES.fetch_add(layout.size() as isize, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_ALLOC_BYTES.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        System.dealloc(ptr, layout);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = System.realloc(ptr, layout, new_size);
        if !new_ptr.is_null() {
            if new_size > layout.size() {
                TOTAL_ALLOC_BYTES.fetch_add(new_size - layout.size(), Ordering::Relaxed);
            }
            LIVE_ALLOC_BYTES.fetch_add(new_size as isize - layout.size() as isize, Ordering::Relaxed);
        }
        new_ptr
    }
}

#[global_allocator]
static GLOBAL: TrackingAlloc = TrackingAlloc;

fn reset_total_alloc() -> usize {
    TOTAL_ALLOC_BYTES.swap(0, Ordering::SeqCst)
}

fn read_total_alloc() -> usize {
    TOTAL_ALLOC_BYTES.load(Ordering::SeqCst)
}

fn read_live_alloc() -> isize {
    LIVE_ALLOC_BYTES.load(Ordering::SeqCst)
}

// ---------- Oracle RPC ----------
struct Oracle {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

#[derive(Serialize)]
struct Req<'a> {
    op: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pattern: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inputs: Option<&'a [&'a str]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repl: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    iters: Option<usize>,
}

impl<'a> Req<'a> {
    fn eval(pattern: &'a str, inputs: &'a [&'a str], repl: &'a str) -> Self {
        Self {
            op: "eval",
            pattern: Some(pattern),
            inputs: Some(inputs),
            repl: Some(repl),
            iters: None,
        }
    }
}

#[derive(Deserialize, Debug)]
struct CharClassResp {
    ok: bool,
    err: Option<String>,
    #[serde(default)]
    ranges: Vec<[i32; 2]>,
}

#[derive(Clone, Deserialize, Debug, PartialEq, Eq)]
struct EvalMatch {
    /// Go provides MatchString independently; Lean omits it and uses the group-0 row projection below.
    #[serde(default)]
    is_match: Option<bool>,
    /// Go provides FindAllStringIndex independently; Lean's wire format carries submatch rows only.
    #[serde(default)]
    find_all: Option<Vec<Vec<i32>>>,
    matches: Vec<Vec<i32>>,
    replaced: String,
}

#[derive(Clone, Default, Deserialize, Debug)]
struct EvalResp {
    ok: bool,
    err: Option<String>,
    #[serde(default)]
    num_subexp: usize,
    #[serde(default)]
    subexp_names: Vec<String>,
    #[serde(default)]
    results: Vec<EvalMatch>,
}

#[derive(Deserialize, Debug)]
struct UnicodeAssignedResp {
    assigned: Vec<[i32; 2]>,
}

#[derive(Deserialize, Debug)]
struct BenchResp {
    ok: bool,
    err: Option<String>,
    #[serde(default)]
    compile_ns_per_op: f64,
    #[serde(default)]
    compile_alloc_bytes: u64,
    #[serde(default)]
    compile_live_bytes: i64,
    #[serde(default)]
    match_ns_per_op: f64,
    #[serde(default)]
    match_alloc_bytes: u64,
    #[serde(default)]
    replace_ns_per_op: f64,
    #[serde(default)]
    replace_alloc_bytes: u64,
    #[serde(default)]
    match_count: usize,
}

impl Oracle {
    fn spawn(bin_path: &OsStr) -> Self {
        let mut child = Command::new(bin_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap_or_else(|err| panic!("spawn oracle {bin_path:?}: {err}"));
        let stdin = BufWriter::new(child.stdin.take().unwrap());
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdin, stdout }
    }

    fn call<T: for<'de> Deserialize<'de>>(&mut self, req: &Req<'_>) -> T {
        serde_json::to_writer(&mut self.stdin, req).unwrap();
        self.stdin.write_all(b"\n").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).expect("decode oracle json")
    }
}

impl Drop for Oracle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------- Bitset over 0..=0x10FFFF ----------
const MAX_SCALAR: usize = 0x110000;

struct ScalarSet(Vec<u64>);

impl ScalarSet {
    fn new() -> Self {
        Self(vec![0u64; MAX_SCALAR / 64])
    }
    fn set(&mut self, cp: u32) {
        let i = cp as usize;
        self.0[i / 64] |= 1u64 << (i % 64);
    }
    fn contains(&self, cp: u32) -> bool {
        let i = cp as usize;
        (self.0[i / 64] & (1u64 << (i % 64))) != 0
    }
    fn set_range(&mut self, lo: u32, hi: u32) {
        for cp in lo..=hi {
            if !(0xD800..=0xDFFF).contains(&cp) {
                self.set(cp);
            }
        }
    }
    fn from_go_ranges(ranges: &[[i32; 2]]) -> Self {
        let mut s = Self::new();
        for &[lo, hi] in ranges {
            let lo = lo.max(0) as u32;
            let hi = hi.min(0x10FFFF) as u32;
            if lo <= hi {
                s.set_range(lo, hi);
            }
        }
        s
    }
}

fn rust_unicode16_assigned() -> ScalarSet {
    let hir = regex_syntax::parse(r"\p{Assigned}").unwrap();
    let mut s = ScalarSet::new();
    if let HirKind::Class(Class::Unicode(cls)) = hir.into_kind() {
        for r in cls.ranges() {
            s.set_range(r.start() as u32, r.end() as u32);
        }
    }
    s
}

fn rust_char_class_set(pat: &str) -> Result<ScalarSet, go_regex::Error> {
    let re = Regex::new(&format!("^(?:{pat})$"))?;
    let mut s = ScalarSet::new();
    let mut buf = [0u8; 4];
    for cp in 0..=0x10FFFFu32 {
        if let Some(ch) = char::from_u32(cp) {
            let st = ch.encode_utf8(&mut buf);
            if re.is_match(st) {
                s.set(cp);
            }
        }
    }
    Ok(s)
}

// ---------- Check 2A: Exact Character-Class Differential ----------
fn run_char_class_check(oracle: &mut Oracle) -> usize {
    println!("=== Check 2A: Exact Character-Class Differential (0..=0x10FFFF) ===");
    let go_assigned_resp: UnicodeAssignedResp = oracle.call(&Req {
        op: "unicode_assigned",
        pattern: None,
        inputs: None,
        repl: None,
        iters: None,
    });
    let go_assigned = ScalarSet::from_go_ranges(&go_assigned_resp.assigned);
    let rust_assigned = rust_unicode16_assigned();
    let mut u17_new = ScalarSet::new();
    let mut u17_count = 0usize;
    for cp in 0..=0x10FFFFu32 {
        if char::from_u32(cp).is_some() && go_assigned.contains(cp) != rust_assigned.contains(cp) {
            u17_new.set(cp);
            u17_count += 1;
        }
    }
    println!("Factored out Unicode 16.0 vs Go 1.27 (Unicode 17.0) newly-assigned scalar delta: {u17_count} code points");

    let mut patterns: Vec<String> = Vec::new();
    let perl = [r"\d", r"\D", r"\w", r"\W", r"\s", r"\S"];
    for p in perl {
        for prefix in ["", "(?i)"] {
            patterns.push(format!("{prefix}{p}"));
            patterns.push(format!("{prefix}[{p}]"));
            patterns.push(format!("{prefix}[^{p}]"));
        }
    }
    let posix = [
        "alnum", "alpha", "ascii", "blank", "cntrl", "digit", "graph",
        "lower", "print", "punct", "space", "upper", "word", "xdigit",
    ];
    for name in posix {
        for prefix in ["", "(?i)"] {
            patterns.push(format!("{prefix}[[:{name}:]]"));
            patterns.push(format!("{prefix}[[:^{name}:]]"));
            patterns.push(format!("{prefix}[^[:{name}:]]"));
            patterns.push(format!("{prefix}[^[:^{name}:]]"));
        }
    }
    let unicode_props = [
        "L", "Lu", "Ll", "Lt", "Lm", "Lo", "M", "Mn", "Mc", "Me",
        "N", "Nd", "Nl", "No", "P", "Pc", "Pd", "Ps", "Pe", "Pi", "Pf", "Po",
        "S", "Sm", "Sc", "Sk", "So", "Z", "Zs", "Zl", "Zp",
        "C", "Cc", "Cf", "Cs", "Co", "Cn",
        "ASCII", "Any", "Assigned", "Latin", "Greek", "Han", "Surrogate",
    ];
    for prop in unicode_props {
        for prefix in ["", "(?i)"] {
            patterns.push(format!(r"{prefix}\p{{{prop}}}"));
            patterns.push(format!(r"{prefix}\P{{{prop}}}"));
            patterns.push(format!(r"{prefix}\p{{^{prop}}}"));
            patterns.push(format!(r"{prefix}\P{{^{prop}}}"));
            patterns.push(format!(r"{prefix}[\p{{{prop}}}]"));
            patterns.push(format!(r"{prefix}[^\p{{{prop}}}]"));
        }
    }
    // Special folding / surrogate / range edge cases
    let specials = [
        r"[\x{D7FF}-\x{E000}]",
        r"[^\x{D800}-\x{DFFF}]",
        r"[\x{D800}]",
        r"[\x{D800}-\x{DFFF}]",
        r"(?i)[\x{D7FF}-\x{E000}]",
        r"(?i)[a-z]",
        r"(?i)[^a-z]",
        r"(?i)[A-Z]",
        r"(?i)[^A-Z]",
        r"(?i)[a-zA-Z]",
        r"(?i)[^a-zA-Z]",
        r"(?i)[k]",
        r"(?i)[^k]",
        r"(?i)[s]",
        r"(?i)[^s]",
        r"(?i)[\x00-\x7f]",
        r"(?i)[^\x00-\x7f]",
        r"(?i)a",
        r"(?i)k",
        r"(?i)s",
        r"(?i)\x{212A}",
        r"(?i)\x{017F}",
        r"(?i)[a-z\d]",
        r"(?i)[^a-z\d]",
        r"(?i)[\d\w\s]",
        r"(?i)[^\d\w\s]",
        r"[a-z&&[^aeiou]]", // Go flat class (NOT intersection!)
        r"[[a-z]]",
        r"[-a]",
        r"[a-]",
        r"[]a]",
        r"[^]a]",
        r".",
        r"(?s).",
        r"(?i).",
    ];
    for s in specials {
        patterns.push(s.to_string());
    }

    let mut real_diffs = 0usize;
    let mut u17_only_diffs = 0usize;
    let mut checked = 0usize;

    for pat in &patterns {
        let go_resp: CharClassResp = oracle.call(&Req {
            op: "char_class",
            pattern: Some(pat),
            inputs: None,
            repl: None,
            iters: None,
        });
        let rust_res = rust_char_class_set(pat);
        checked += 1;
        match (go_resp.ok, rust_res) {
            (false, Err(_)) => {}
            (true, Err(e)) => {
                real_diffs += 1;
                println!("  [COMPILE DIFF] {pat:?}: Go OK, Rust ERR: {e}");
            }
            (false, Ok(_)) => {
                real_diffs += 1;
                println!("  [COMPILE DIFF] {pat:?}: Go ERR ({:?}), Rust OK", go_resp.err);
            }
            (true, Ok(rust_set)) => {
                let go_set = ScalarSet::from_go_ranges(&go_resp.ranges);
                let mut non_u17_diff: Vec<(u32, bool, bool)> = Vec::new();
                let mut u17_diff_cnt = 0usize;
                for cp in 0..=0x10FFFFu32 {
                    if char::from_u32(cp).is_none() {
                        continue;
                    }
                    let g = go_set.contains(cp);
                    let r = rust_set.contains(cp);
                    if g != r {
                        if u17_new.contains(cp) {
                            u17_diff_cnt += 1;
                        } else {
                            non_u17_diff.push((cp, g, r));
                        }
                    }
                }
                if !non_u17_diff.is_empty() {
                    real_diffs += 1;
                    let sample: Vec<String> = non_u17_diff
                        .iter()
                        .take(8)
                        .map(|(cp, g, r)| format!("U+{cp:04X}(go={g},rust={r})"))
                        .collect();
                    println!(
                        "  [SCALAR DIFF] {pat:?}: {} non-U17 diffs (sample: {})",
                        non_u17_diff.len(),
                        sample.join(", ")
                    );
                } else if u17_diff_cnt > 0 {
                    u17_only_diffs += 1;
                }
            }
        }
    }
    println!(
        "Check 2A summary: {checked} character-class patterns checked across all 1,112,064 valid Unicode scalars; {real_diffs} non-Unicode17 diffs, {u17_only_diffs} Unicode-16-vs-17-only diffs.\n"
    );
    real_diffs
}

// ---------- Check 2B: Small-Scope Exhaustive Differential ----------
fn eval_rust(re: Result<&Regex, &go_regex::Error>, inputs: &[&str], repl: &str) -> EvalResp {
    let re = match re {
        Ok(re) => re,
        Err(err) => {
            return EvalResp {
                err: Some(err.to_string()),
                ..EvalResp::default()
            };
        }
    };
    let num_subexp = re.num_subexp();
    let mut results = Vec::with_capacity(inputs.len());
    for &inp in inputs {
        let is_match = re.is_match(inp);
        let find_all = re.find_iter(inp).map(|matched| vec![matched.start() as i32, matched.end() as i32]).collect();
        let mut matches = Vec::new();
        for caps in re.captures_iter(inp) {
            let mut row = Vec::with_capacity((num_subexp + 1) * 2);
            for i in 0..=num_subexp {
                if let Some(m) = caps.get(i) {
                    row.push(m.start() as i32);
                    row.push(m.end() as i32);
                } else {
                    row.push(-1);
                    row.push(-1);
                }
            }
            matches.push(row);
        }
        let replaced = re.replace_all(inp, repl).into_owned();
        results.push(EvalMatch { is_match: Some(is_match), find_all: Some(find_all), matches, replaced });
    }
    EvalResp {
        ok: true,
        err: None,
        num_subexp,
        subexp_names: re.subexp_names().to_vec(),
        results,
    }
}

#[derive(Clone, Copy, Debug)]
enum EvalDiff {
    Compile,
    Captures,
    Results,
    Input(usize),
}

impl EvalDiff {
    fn report(self, label: &str, inputs: &[&str], go: &EvalResp, rust: &EvalResp) {
        match self {
            Self::Compile => println!(
                "  [COMPILE DIFF] {label}: Go ok={} ({:?}), Rust ok={} ({:?})",
                go.ok, go.err, rust.ok, rust.err,
            ),
            Self::Captures => println!(
                "  [SUBEXP DIFF] {label}: Go=({}, {:?}), Rust=({}, {:?})",
                go.num_subexp, go.subexp_names, rust.num_subexp, rust.subexp_names,
            ),
            Self::Results => println!(
                "  [RESULT COUNT DIFF] {label}: Go={}, Rust={}",
                go.results.len(), rust.results.len(),
            ),
            Self::Input(idx) => println!(
                "  [SEMANTIC DIFF] {label} on {:?}:\n    Go   {:?}\n    Rust {:?}",
                inputs[idx], go.results[idx], rust.results[idx],
            ),
        }
    }
}

impl EvalMatch {
    fn effective_is_match(&self) -> bool {
        self.is_match.unwrap_or_else(|| !self.matches.is_empty())
    }

    fn effective_find_all(&self) -> Vec<Vec<i32>> {
        self.find_all.clone().unwrap_or_else(|| {
            self.matches
                .iter()
                .filter_map(|row| row.get(..2).map(|span| span.to_vec()))
                .collect()
        })
    }

    fn observable_eq(&self, other: &Self) -> bool {
        self.effective_is_match() == other.effective_is_match()
            && self.effective_find_all() == other.effective_find_all()
            && self.matches == other.matches
            && self.replaced == other.replaced
    }
}

impl EvalResp {
    fn difference(&self, other: &Self) -> Option<EvalDiff> {
        if self.ok != other.ok {
            return Some(EvalDiff::Compile);
        }
        // Error messages are implementation-specific; only acceptance is observable here.
        if !self.ok {
            return None;
        }
        if self.num_subexp != other.num_subexp || self.subexp_names != other.subexp_names {
            return Some(EvalDiff::Captures);
        }
        if self.results.len() != other.results.len() {
            return Some(EvalDiff::Results);
        }
        self.results
            .iter()
            .zip(&other.results)
            .position(|(left, right)| !left.observable_eq(right))
            .map(EvalDiff::Input)
    }
}

const THREE_WAY_CLASSES: [&str; 4] = [
    "Lean == Go != Rust (confirmed go-regex bug)",
    "Lean != Go == Rust (Lean spec gap)",
    "Lean == Rust != Go (documented boundary or Go quirk)",
    "all 3 disagree",
];

fn disagreement(lean_go_equal: bool, go_rust_equal: bool, lean_rust_equal: bool) -> Option<usize> {
    match (lean_go_equal, go_rust_equal, lean_rust_equal) {
        (true, true, true) => None,
        (true, false, false) => Some(0),
        (false, true, false) => Some(1),
        (false, false, true) => Some(2),
        (false, false, false) => Some(3),
        _ => unreachable!("outcome equality is transitive"),
    }
}

fn call_eval(oracle: &mut Oracle, req: &Req<'_>, name: &str) -> EvalResp {
    let resp: EvalResp = oracle.call(req);
    if resp.ok {
        assert_eq!(resp.results.len(), req.inputs.unwrap().len(), "{name} oracle returned the wrong result count");
        assert_eq!(
            resp.subexp_names.len().checked_sub(1),
            Some(resp.num_subexp),
            "{name} oracle returned the wrong capture count",
        );
        let row_width = 2 * (resp.num_subexp + 1);
        for result in &resp.results {
            assert!(result.matches.iter().all(|row| row.len() == row_width), "{name} oracle returned a malformed capture row");
            if let Some(find_all) = &result.find_all {
                assert!(find_all.iter().all(|span| span.len() == 2), "{name} oracle returned a malformed FindAll span");
            }
        }
    }
    resp
}

/// Differences observed for one evaluated case.
struct EvalOutcome {
    go_ok: bool,
    /// Total matches Go found across all inputs.
    go_matches: usize,
    go_rust: Option<EvalDiff>,
    lean: Option<LeanOutcome>,
}

struct LeanOutcome {
    ok: bool,
    go: Option<EvalDiff>,
    rust: Option<EvalDiff>,
}

#[derive(Clone, Copy)]
enum ShrinkProbe {
    OraclePairs,
    Tier(tier_check::Tier),
    PlantedMutation,
}
struct Differential<'a> {
    go: &'a mut Oracle,
    lean: Option<&'a mut Oracle>,
    three_way_checked: usize,
    three_way_diffs: [usize; THREE_WAY_CLASSES.len()],
    /// Feedback-corpus origin of newly found disagreements; `None` records nothing (the feedback floor itself and the
    /// report-only default checks).
    origin: Option<FeedbackOrigin>,
    /// Disagreeing cases, each narrowed to its first disagreeing haystack, awaiting minimization by [`feed_back`].
    found: Vec<FeedbackEntry>,
}

impl<'a> Differential<'a> {
    fn new(go: &'a mut Oracle, lean: Option<&'a mut Oracle>) -> Self {
        Self {
            go,
            lean,
            three_way_checked: 0,
            three_way_diffs: [0; THREE_WAY_CLASSES.len()],
            origin: None,
            found: Vec::new(),
        }
    }
}

impl Differential<'_> {
    fn eval(&mut self, label: &str, req: &Req<'_>, rust: &EvalResp, report_diff: bool) -> bool {
        self.eval_outcome(label, req, rust, report_diff).go_rust.is_some()
    }

    fn eval_outcome(&mut self, label: &str, req: &Req<'_>, rust: &EvalResp, report_diff: bool) -> EvalOutcome {
        let go = call_eval(self.go, req, "Go");
        let go_rust = go.difference(rust);
        if let Some(diff) = go_rust {
            if report_diff {
                diff.report(label, req.inputs.unwrap(), &go, rust);
            }
        }
        let mut lean_diffs = None;
        if let Some(lean) = &mut self.lean {
            let lean = call_eval(lean, req, "Lean");
            let lean_go = lean.difference(&go);
            let lean_rust = lean.difference(rust);
            self.three_way_checked += 1;
            if let Some(class) = disagreement(lean_go.is_none(), go_rust.is_none(), lean_rust.is_none()) {
                self.three_way_diffs[class] += 1;
                if self.three_way_diffs[class] <= 10 {
                    println!(
                        "  [3-WAY] {}: {label}; \
                         differences Lean/Go={lean_go:?}, Go/Rust={go_rust:?}, Lean/Rust={lean_rust:?}",
                        THREE_WAY_CLASSES[class],
                    );
                }
            }
            lean_diffs = Some(LeanOutcome { ok: lean.ok, go: lean_go, rust: lean_rust });
        }
        if let Some(origin) = self.origin {
            self.remember(origin, label, req, go_rust, lean_diffs.as_ref());
        }
        EvalOutcome {
            go_ok: go.ok,
            go_matches: go.results.iter().map(|result| result.matches.len()).sum(),
            go_rust,
            lean: lean_diffs,
        }
    }

    /// Keeps a disagreeing case for the feedback corpus, narrowed to its first disagreeing haystack.
    fn remember(
        &mut self,
        origin: FeedbackOrigin,
        label: &str,
        req: &Req<'_>,
        go_rust: Option<EvalDiff>,
        lean: Option<&LeanOutcome>,
    ) {
        let pairs = [("Go/Rust", go_rust), ("Lean/Go", lean.and_then(|l| l.go)), ("Lean/Rust", lean.and_then(|l| l.rust))];
        if pairs.iter().all(|(_, diff)| diff.is_none()) || self.found.len() >= MAX_FOUND {
            return;
        }
        let inputs = req.inputs.unwrap_or_default();
        let first = pairs.iter().find_map(|(_, diff)| match diff {
            Some(EvalDiff::Input(index)) => Some(*index),
            _ => None,
        });
        let described: Vec<String> =
            pairs.iter().filter_map(|(name, diff)| diff.map(|diff| format!("{name} {diff:?}"))).collect();
        let site = label.split(" (").next().unwrap_or(label);
        self.found.push(FeedbackEntry {
            pattern: req.pattern.unwrap_or_default().to_owned(),
            input: inputs.get(first.unwrap_or(0)).copied().unwrap_or_default().to_owned(),
            replacement: req.repl.unwrap_or_default().to_owned(),
            kind: FeedbackKind::Semantic,
            origin,
            note: format!("{} disagreement at {site}", described.join(", ")),
        });
    }

    fn report(&self) {
        if self.lean.is_some() {
            let unanimous = self.three_way_checked - self.three_way_diffs.iter().sum::<usize>();
            println!("  Three-way eval cases checked: {} ({unanimous} unanimous)", self.three_way_checked);
            for (class, count) in THREE_WAY_CLASSES.iter().zip(self.three_way_diffs) {
                println!("    {class}: {count}");
            }
        }
    }
}

// ---------- Closed-loop feedback corpus ----------
/// Default `--feedback-file`, relative to the `diff-verify` crate directory the `Makefile` runs from.
const DEFAULT_FEEDBACK_FILE: &str = "../corpus-feedback.jsonl";
/// Disagreeing cases kept per run for minimization.
const MAX_FOUND: usize = 64;
/// Disagreeing cases minimized and appended per run.
const MAX_FEEDBACK_APPENDS: usize = 16;
/// Oracle probes the semantic shrinker may spend per case.
const SEMANTIC_SHRINK_BUDGET: usize = 400;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum FeedbackKind {
    /// Lean, Go and Rust must agree on the case.
    Semantic,
    /// A confirmed CPU or memory regression of Rust against Go: it must stay correct and it seeds the performance fuzzing harness.
    Perf,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum FeedbackOrigin {
    DiffVerify,
    Smallcheck,
    PerfFuzz,
    SymbolicEquiv,
    SessionSeed,
}

impl FeedbackOrigin {
    /// The serialized `origin` value.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::DiffVerify => "diff-verify",
            Self::Smallcheck => "smallcheck",
            Self::PerfFuzz => "perf-fuzz",
            Self::SymbolicEquiv => "symbolic-equiv",
            Self::SessionSeed => "session-seed",
        }
    }
}

/// One line of `corpus-feedback.jsonl`; entries are unique by `(pattern, input, replacement)`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FeedbackEntry {
    pub(crate) pattern: String,
    pub(crate) input: String,
    pub(crate) replacement: String,
    pub(crate) kind: FeedbackKind,
    pub(crate) origin: FeedbackOrigin,
    pub(crate) note: String,
}

type FeedbackKey = (String, String, String);

impl FeedbackEntry {
    fn key(&self) -> FeedbackKey {
        (self.pattern.clone(), self.input.clone(), self.replacement.clone())
    }
}

/// The closed-loop corpus: every minimized counterexample a verifier found, replayed first by every later run.
pub(crate) struct Feedback {
    pub(crate) path: PathBuf,
    pub(crate) entries: Vec<FeedbackEntry>,
    keys: HashSet<FeedbackKey>,
    /// The file is non-empty and its last line lacks a newline.
    unterminated: bool,
}

impl Feedback {
    /// Loads the corpus; a missing file is an empty corpus that the first appended entry creates.
    fn load(path: PathBuf) -> Result<Self, String> {
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(format!("read feedback corpus {}: {err}", path.display())),
        };
        let mut feedback = Self {
            unterminated: !text.is_empty() && !text.ends_with('\n'),
            path,
            entries: Vec::new(),
            keys: HashSet::new(),
        };
        for (line_no, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let at = format!("{}:{}", feedback.path.display(), line_no + 1);
            let entry: FeedbackEntry =
                serde_json::from_str(line).map_err(|err| format!("{at}: invalid feedback entry: {err}"))?;
            if !feedback.keys.insert(entry.key()) {
                return Err(format!("{at}: duplicate (pattern, input, replacement) {:?}", entry.key()));
            }
            feedback.entries.push(entry);
        }
        Ok(feedback)
    }

    /// Appends `entry` to the file unless an entry with the same key exists; returns whether it was appended.
    pub(crate) fn record(&mut self, entry: FeedbackEntry) -> Result<bool, String> {
        let key = entry.key();
        if self.keys.contains(&key) {
            return Ok(false);
        }
        let mut line = String::from(if self.unterminated { "\n" } else { "" });
        line.push_str(&serde_json::to_string(&entry).expect("feedback entries serialize"));
        line.push('\n');
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut file| file.write_all(line.as_bytes()))
            .map_err(|err| format!("append to {}: {err}", self.path.display()))?;
        self.unterminated = false;
        self.keys.insert(key);
        self.entries.push(entry);
        Ok(true)
    }
}

impl Differential<'_> {
    /// Whether the selected disagreement predicate holds for one case. It records and reports nothing.
    fn disagrees_with(&mut self, probe: ShrinkProbe, pattern: &str, input: &str, replacement: &str) -> bool {
        match probe {
            ShrinkProbe::OraclePairs => {
                let inputs = [input];
                let re = RegexBuilder::new(pattern).limits(Limits { nesting: GO_NESTING, ..Limits::default() }).build();
                let rust = eval_rust(re.as_ref(), &inputs, replacement);
                let req = Req::eval(pattern, &inputs, replacement);
                let go = call_eval(self.go, &req, "Go");
                if go.difference(&rust).is_some() {
                    return true;
                }
                self.lean.as_mut().is_some_and(|lean| {
                    let lean = call_eval(lean, &req, "Lean");
                    lean.difference(&go).is_some() || lean.difference(&rust).is_some()
                })
            }
            ShrinkProbe::Tier(tier) => tier_check::reproduces_tier_mismatch(tier, pattern, input, replacement),
            ShrinkProbe::PlantedMutation => tier_check::planted_mutation_disagrees(pattern, input, replacement),
        }
    }
}

/// `[pattern, input, replacement]` of a case being minimized.
type Case = [String; 3];
const PATTERN: usize = 0;
const INPUT: usize = 1;
const REPLACEMENT: usize = 2;

/// Delta-debugging shrinker preserving the selected semantic disagreement predicate.
struct SemanticShrink<'d, 'o> {
    diff: &'d mut Differential<'o>,
    budget: usize,
    tried: HashSet<Case>,
    probe: ShrinkProbe,
}

impl SemanticShrink<'_, '_> {
    fn keeps(&mut self, case: &Case) -> bool {
        if self.budget == 0 || !self.tried.insert(case.clone()) {
            return false;
        }
        self.budget -= 1;
        self.diff.disagrees_with(self.probe, &case[PATTERN], &case[INPUT], &case[REPLACEMENT])
    }

    fn shrink_field(&mut self, case: &mut Case, field: usize) {
        if case[field].is_empty() {
            return;
        }
        let mut emptied = case.clone();
        emptied[field].clear();
        if self.keeps(&emptied) {
            *case = emptied;
            return;
        }
        if field == PATTERN {
            for simpler in perf_fuzzer::pattern_candidates(&case[PATTERN]) {
                let mut candidate = case.clone();
                candidate[PATTERN] = simpler;
                if self.keeps(&candidate) {
                    *case = candidate;
                    break;
                }
            }
        }
        let base = case.clone();
        let reduced = perf_fuzzer::ddmin(base[field].chars().collect(), &mut |chars| {
            let mut candidate = base.clone();
            candidate[field] = chars.iter().collect();
            self.keeps(&candidate)
        });
        case[field] = reduced.into_iter().collect();
    }
}

/// Shrinks a case while preserving the selected disagreement predicate.
fn minimize_semantic(diff: &mut Differential<'_>, found: &FeedbackEntry) -> FeedbackEntry {
    minimize_semantic_with(diff, found, ShrinkProbe::OraclePairs)
}

fn minimize_semantic_with(diff: &mut Differential<'_>, found: &FeedbackEntry, probe: ShrinkProbe) -> FeedbackEntry {
    let size = |case: &Case| case.iter().map(String::len).sum::<usize>();
    let mut shrink = SemanticShrink { diff, budget: SEMANTIC_SHRINK_BUDGET, tried: HashSet::new(), probe };
    let original: Case = [found.pattern.clone(), found.input.clone(), found.replacement.clone()];
    let mut case = original.clone();
    let reproduced = shrink.keeps(&case);
    while reproduced {
        let before = size(&case);
        for field in [REPLACEMENT, INPUT, PATTERN] {
            shrink.shrink_field(&mut case, field);
        }
        if size(&case) >= before || shrink.budget == 0 {
            break;
        }
    }
    let note = if reproduced {
        format!("{}; minimized from {} to {} bytes", found.note, size(&original), size(&case))
    } else {
        format!("{}; did not reproduce in isolation, kept unminimized", found.note)
    };
    let [pattern, input, replacement] = case;
    FeedbackEntry { pattern, input, replacement, kind: FeedbackKind::Semantic, origin: found.origin, note }
}

/// Minimizes the disagreements found so far and appends them to the feedback corpus; returns how many were appended.
fn feed_back(diff: &mut Differential<'_>, feedback: &mut Feedback) -> usize {
    let found = std::mem::take(&mut diff.found);
    if found.is_empty() {
        return 0;
    }
    println!(
        "\n=== Feedback corpus: minimizing up to {MAX_FEEDBACK_APPENDS} of {} disagreeing cases into {} ===",
        found.len(),
        feedback.path.display(),
    );
    let mut appended = 0;
    for case in found.iter().take(MAX_FEEDBACK_APPENDS) {
        let entry = minimize_semantic(diff, case);
        let shown = serde_json::to_string(&entry).expect("feedback entries serialize");
        match feedback.record(entry) {
            Ok(true) => {
                appended += 1;
                println!("  [FEEDBACK +semantic] {shown}");
            }
            Ok(false) => println!("  [FEEDBACK duplicate] {shown}"),
            Err(err) => println!("  [FEEDBACK WRITE ERROR] {err}"),
        }
    }
    appended
}

/// Replays the feedback corpus on a deep-stack thread (Go-depth nesting needs it) before anything else runs.
fn run_feedback_floor(oracle: &mut Oracle, lean: Option<&mut Oracle>, feedback: &Feedback) -> tuple_space::FloorSummary {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn_scoped(scope, || tuple_space::replay_feedback(&mut Differential::new(oracle, lean), feedback))
            .unwrap()
            .join()
            .unwrap()
    })
}

fn report_feedback(floor: &tuple_space::FloorSummary, feedback: &Feedback, appended: usize) {
    println!(
        "Feedback floor (replayed first): {} entries, {} with any oracle disagreement",
        floor.entries, floor.failures,
    );
    println!(
        "Feedback corpus: {appended} new counterexamples appended ({} entries in {})",
        feedback.entries.len(),
        feedback.path.display(),
    );
}

const GO_NESTING: u32 = 1000;

fn run_exhaustive_check(diff: &mut Differential<'_>, round_trip: &mut RoundTrip) -> usize {
    println!("=== Check 2B: Small-Scope Exhaustive Differential (ASTs, ReplaceAll, Limits) ===");
    let haystacks: &[&str] = &[
        "",
        "a",
        "A",
        "aa",
        "ab",
        "aA\nA",
        "kK\u{212A}sS\u{017F}",
        "é_1\n",
        "foo bar\nbaz",
        "0123",
        "éaé",
        "élan_9💡z",
        "e\u{301}é",
        "💡🦀",
        "\u{212A}a\u{017F}",
        "aaaA b AB Ab aB ab ac bc",
        r"[\w]",
        "\x1b",
    ];

    let mut patterns: BTreeSet<String> = BTreeSet::new();

    // 1. Flag + quantifier + \Q\E + separated-quantifier exhaustive matrix
    let flags = ["", "(?i)", "(?-i)", "(?m)", "(?s)", "(?U)", "(?-U)", "(?iU)", "(?U-i)"];
    let atoms = ["a", "a?", "a*", "a+", "a*?", "(a)", "(?:a)", "(?P<x>a)", "(?P<01>a)", r"\b", r"\B", "^a$", r"\w", r"\d"];
    let seps = ["", r"\Q\E", "(?i)", "(?U)", "(?-U)", "(?m)"];
    let quants = ["", "*", "+", "?", "*?", "+?", "{0}", "{0,0}", "{0,1}", "{1,2}", "{0,}"];

    for f in flags {
        for a in atoms {
            for s in seps {
                for q in quants {
                    patterns.insert(format!("{f}{a}{s}{q}"));
                }
            }
        }
    }

    // 2. Zero-count captures inside alternations, concats, loops, duplicate names
    let zero_cap_cases = [
        "(a){0}",
        "((a)(b)){0}",
        "((a)|(b)){0}",
        "((a)+){0}",
        "((a){0})+",
        "((a){0}){0}",
        "(?P<x>a){0}(?P<x>b)",
        "(?P<x>a)(?P<x>b){0}",
        "(?P<x>a){0}|(?P<x>b)",
        "(a{0})*",
        "((a){0,0}|b)*",
        "(?:(a){0}|(b)){1,2}",
        "((?P<1>a){0})(?P<1>b)",
        "((?P<01>a){0})(?P<01>b)",
        "(a){0}?",
        "(a){0,0}?",
    ];
    for p in zero_cap_cases {
        patterns.insert(p.to_string());
    }
    // 3. Nested quantifier / flag / group interactions
    let tricky_syntax = [
        r"(?U)(a+)(?-U)a+",
        r"(?U)(?:a+)+",
        r"(?U)a+\Q\E+",
        r"(?U)a+\Q\E+?",
        r"a+(?U)+",
        r"a+(?U)+?",
        r"(?U)a+(?-U)+",
        r"(?U)a+(?-U)+?",
        r"a+\Q\E+",
        r"a+\Q\E+?",
        r"(a+)(?U)+",
        r"(a+)(?U)+?",
        r"(?U)(a+)(?-U)+",
        r"(?U)(a+)(?-U)+?",
        r"(?U)a+\Q\E(?-U)+\Q\E?",
        r"(?U)(a+\Q\E+)(?-U)+",
        r"(?U)a+(?-U)+(?U)+",
        r"(?U)(a*)\Q\E?",
        r"((?U)a+)+",
        r"(?U)((?-U)a+)+",
        r"(?i:a)(?-i:a)",
        r"(?i:a)b",
        r"(?i)[^\w]",
        r"((?i)a|b)c",
        r"(?i:(a|(?-i)b)c)d",
        r"(?:(?i)a(?:(?-i)b|c)d)e",
        r"(?P<x>(?i)a|b)|(?P<y>(?-i)c|d)",
        r"(ab|a)b|(?:a|ab)c",
        r"\Q[\w]\E",
        r"\Qa|b(c)*+?\E+",
        r"\x1B",
        r"(?U:a+)+",
        r"(?U:a+)+?",
        r"a{01}",
        r"a{1,02}",
        r"a{,2}",
        r"a{2,1}",
        r"a{}",
        r"(?P<x>a)(?P<x>b)",
        r"(?P<x>a)|(?P<x>b)",
        r"(?P<1>a)(?P<2>b)",
        r"(?P<01>a)(?P<0>b)",
        r"(?P<_>a)(?P<a_1>b)",
        r"(?P<>a)",
        r"(?P<a-b>a)",
        r"\b",
        r"\B",
        r"(?i)\b",
        r"(?i)\B",
        r"\ba\b",
        r"\Bé\B",
        r"\b|\B",
        r"\b.",
        r".\b",
        r"\B.",
        r".\B",
        r"\b(\w+)\b",
        r"(?i)\b\w+\b",
        r"(\B.)|(.\b)",
        r"é\ba\bé",
        r"💡\b\w+\b",
        r"\B[^\w]+\B",
        r"(?m)^|$",
        r"(?m)^a?$",
        r"^$",
        r"\A|\z",
        r"\A|\Z",
        r"(?m)\A|\z",
        r"(?s)^.*$",
        r"(?m)(?s)^.*$",
        r"\Q\E",
        r"\Qabc\E+",
        r"\Qabc\E*?",
        r"(?U)\Qabc\E+",
        r"\Qa",
        r"\Q\",
        r"\Q\E*",
        r"a|\Q\E*",
        r"(?i)(?-i)*",
        r"(()*)*",
        r"(a|)*",
        r"(|a)*",
        r"(a?)*",
        r"(a*)*",
    ];
    for p in tricky_syntax {
        patterns.insert(p.to_string());
    }

    let mut diffs = 0usize;
    let go_limits = Limits { nesting: GO_NESTING, ..Limits::default() };
    let template = "[$0|$1|$x|$01]";
    for pat in &patterns {
        let label = format!("{pat:?}");
        let re = round_trip.compile(pat, &label, go_limits);
        let rust = eval_rust(re.as_ref(), haystacks, template);
        let req = Req::eval(pat, haystacks, template);
        diffs += usize::from(diff.eval(&label, &req, &rust, diffs < 25));
    }
    println!("  Exhaustive ASTs checked: {}, diffs: {diffs}", patterns.len());

    // 4. Exhaustive Replacement Template Matrix
    let repl_patterns = [
        r"(?P<x>a)(?P<y>b)",
        r"(?P<x>a)|(?P<x>b)",
        r"(?P<01>a)(?P<1>b)",
        r"(?P<0>a)(?P<00>b)",
        r"(?P<a_1>a)(b)?",
    ];
    let repl_inputs: &[&str] = &["ab", "a", "b", "aba"];
    let repl_tokens = [
        "$", "$$", "$0", "$00", "$01", "$1", "$2", "$9",
        "${0}", "${00}", "${01}", "${1}", "${2}",
        "$x", "${x}", "$y", "${y}", "$a_1", "${a_1}",
        "$é", "${é}", "$²", "${}", "${ 1}", "${a-b}", "${1",
        "$99999999", "$100000000", "${99999999}", "${100000000}",
        "$999999999", "${999999999}", "$x1", "$1x", "$0x",
    ];
    let mut repl_checked = 0usize;
    let mut repl_diffs = 0usize;
    for pat in repl_patterns {
        let re = round_trip.compile(pat, pat, go_limits);
        for &t1 in &repl_tokens {
            for &t2 in &["", "$", "x", "1", "}"] {
                let tpl = format!("{t1}{t2}");
                let label = format!("pat={pat:?} tpl={tpl:?}");
                let rust = eval_rust(re.as_ref(), repl_inputs, &tpl);
                let req = Req::eval(pat, repl_inputs, &tpl);
                repl_checked += 1;
                repl_diffs += usize::from(diff.eval(&label, &req, &rust, repl_diffs < 20));
            }
        }
    }
    println!("  Exhaustive Replacement templates checked: {repl_checked}, diffs: {repl_diffs}");

    // 5. Repeat count and repeat product limits.
    let limit_cases = [
        "a{1000}",
        "a{1001}",
        "a{0,1000}",
        "a{0,1001}",
        "a{1000,}",
        "a{1001,}",
        "(a{50}){20}",
        "(a{50}){21}",
        "(a{50}){0}",
        "((a{50}){0}){50}",
        "((a{50}){0}){21}",
        "(a{1001}){0}",
        "(a{0}){1001}",
        "((a{32}){32}){0}",
        "((a{10}){10}){10}",
        "((a{10}){10}){11}",
        "(a{0,1000}){2}",
        "(a{0,1000}){1}",
        "(a{1,500}){2}",
        "(a{1,500}){3}",
        "(a{0,}){1000}",
        "(a{0,}){1001}",
        "(a{1000}){0,}",
        "(a{1000}){0,1}",
        "(a{1000}){0,2}",
        "((a{100}){0,}){10}",
        "((a{100}){0,}){11}",
        "(a{500}|b{500}){2}",
        "(a{500}|b{501}){2}",
    ];
    let mut limit_diffs = 0usize;
    for pat in limit_cases {
        let label = format!("repeat limit {pat:?}");
        let re = round_trip.compile(pat, &label, go_limits);
        let rust = eval_rust(re.as_ref(), &[], "");
        limit_diffs += usize::from(diff.eval(&label, &Req::eval(pat, &[], ""), &rust, true));
    }
    println!("  Repeat boundary cases checked: {}, diffs: {limit_diffs}", limit_cases.len());
    let height_diffs = [Limits::default(), go_limits]
        .into_iter()
        .map(|limits| run_height_check(diff, round_trip, limits))
        .sum::<usize>();
    diff.report();

    diffs + repl_diffs + limit_diffs + height_diffs
}

fn capture_wrap(body: &str, captures: u32) -> String {
    let captures = captures as usize;
    format!("{}{body}{}", "(".repeat(captures), ")".repeat(captures))
}

fn run_height_check(diff: &mut Differential<'_>, round_trip: &mut RoundTrip, limits: Limits) -> usize {
    let nesting = limits.nesting;
    let mut checked = 0;
    let mut diffs = 0;
    let mut check = |pat: String, fixture: String| {
        let label = format!("height {nesting}: {fixture}");
        let re = round_trip.compile(&pat, &label, limits);
        checked += 1;
        if nesting == GO_NESTING {
            let rust = eval_rust(re.as_ref(), &[], "");
            diffs += usize::from(diff.eval(&label, &Req::eval(&pat, &[], ""), &rust, true));
        } else {
            // Go has no configurable maxHeight. Each added outer capture adds one to calcHeight.
            // Compare acceptance only: the extra captures intentionally change the metadata.
            let padded = capture_wrap(&pat, GO_NESTING - nesting);
            let go = call_eval(diff.go, &Req::eval(&padded, &[], ""), "Go");
            if go.ok != re.is_ok() {
                diffs += 1;
                println!(
                    "  [HEIGHT DIFF] {label}: padded Go ok={} ({:?}), Rust ok={} ({:?})",
                    go.ok, go.err, re.is_ok(), re.err(),
                );
            }
        }
    };
    let bodies = [
        "a", "ab", "abc", "a.", "a|b", "a|bc", "ab|ac", "(?i)a", "a(?m)b", "a(?i)b", "a|(?i)b",
        "(?i)a|b", "(?i)a|(?-i)bc", "(?:a)", "(?:ab)", "(?:a|b)", "(?:(?i)a)(?-i:b)", "(?:(?:a)|(?:bc))",
    ];
    for body in bodies {
        for captures in (nesting - 3)..=nesting {
            check(capture_wrap(body, captures), format!("{captures} captures around {body:?}"));
        }
    }
    let wrappers = (nesting / 2) as usize;
    let captures = nesting - 1;
    let inner = capture_wrap("a", captures);
    check(
        format!("{}{inner}{}", "(?:".repeat(wrappers), ")".repeat(wrappers)),
        format!("{wrappers} non-capturing wrappers around {captures} captures"),
    );
    check(format!("{}a", "(?i)".repeat(captures as usize)), format!("{captures} bare flags before a"));
    println!("  Height boundary cases (nesting={nesting}) checked: {checked}, diffs: {diffs}");
    diffs
}

const COMPILE_ITERS: usize = 50;

/// Short names of the seven dominance metrics, in the order of `metrics()`.
const PERF_METRICS: [&str; 7] = [
    "compile_cpu",
    "compile_alloc",
    "compile_live",
    "match_cpu",
    "match_alloc",
    "replace_cpu",
    "replace_alloc",
];

/// Rust-side counterpart of go-oracle's `bench` op.
struct RustBench {
    compile_ns: f64,
    compile_alloc: usize,
    compile_live: usize,
    match_ns: f64,
    match_alloc: usize,
    replace_ns: f64,
    replace_alloc: usize,
    match_count: usize,
}

impl RustBench {
    /// Compile ns, compile allocated B, live compiled heap B, match ns/op, match allocated B/op, replace ns/op, replace allocated B/op.
    fn metrics(&self) -> [f64; 7] {
        [
            self.compile_ns,
            self.compile_alloc as f64,
            self.compile_live as f64,
            self.match_ns,
            self.match_alloc as f64,
            self.replace_ns,
            self.replace_alloc as f64,
        ]
    }
}

impl BenchResp {
    /// Same order as [`RustBench::metrics`].
    fn metrics(&self) -> [f64; 7] {
        [
            self.compile_ns_per_op,
            self.compile_alloc_bytes as f64,
            self.compile_live_bytes as f64,
            self.match_ns_per_op,
            self.match_alloc_bytes as f64,
            self.replace_ns_per_op,
            self.replace_alloc_bytes as f64,
        ]
    }
}

/// Measures compile CPU, compile allocations, live compiled heap, match CPU/allocations and replace CPU/allocations exactly as go-oracle's
/// `bench` op does for Go, with `iters` match and replace passes over `inputs`.
fn measure_rust(
    pattern: &str,
    limits: Limits,
    inputs: &[&str],
    repl: &str,
    iters: usize,
) -> Result<RustBench, go_regex::Error> {
    let build = || RegexBuilder::new(pattern).limits(limits).build();
    drop(build()?);

    let live_before = read_live_alloc();
    reset_total_alloc();
    let t0 = Instant::now();
    let mut kept = Vec::with_capacity(COMPILE_ITERS);
    for _ in 0..COMPILE_ITERS {
        kept.push(build()?);
    }
    let compile_dur = t0.elapsed();
    let compile_alloc = read_total_alloc() / COMPILE_ITERS;
    let live_after = read_live_alloc();
    let compile_live = ((live_after - live_before).max(0) as usize) / COMPILE_ITERS;
    let compile_ns = compile_dur.as_nanos() as f64 / COMPILE_ITERS as f64;
    let re = kept.pop().unwrap();
    drop(kept);

    // Warmup match & replace.
    for &inp in inputs {
        std::hint::black_box(re.is_match(inp));
        std::hint::black_box(re.replace_all(inp, repl));
    }

    let total_ops = iters * inputs.len();
    reset_total_alloc();
    let t0 = Instant::now();
    let mut matched = 0usize;
    for _ in 0..iters {
        for &inp in inputs {
            if std::hint::black_box(re.is_match(inp)) {
                matched += 1;
            }
        }
    }
    let match_dur = t0.elapsed();
    let match_alloc = read_total_alloc() / total_ops;
    let match_ns = match_dur.as_nanos() as f64 / total_ops as f64;

    reset_total_alloc();
    let t0 = Instant::now();
    for _ in 0..iters {
        for &inp in inputs {
            std::hint::black_box(re.replace_all(inp, repl));
        }
    }
    let replace_dur = t0.elapsed();
    let replace_alloc = read_total_alloc() / total_ops;
    let replace_ns = replace_dur.as_nanos() as f64 / total_ops as f64;

    Ok(RustBench {
        compile_ns,
        compile_alloc,
        compile_live,
        match_ns,
        match_alloc,
        replace_ns,
        replace_alloc,
        match_count: matched / iters,
    })
}

// ---------- Part 3: CPU & Memory Differential Assertion ----------
fn run_perf_memory_assertion(oracle: &mut Oracle) -> usize {
    println!("=== Part 3: CPU & Memory Differential Assertion (Rust go-regex / ADP vs Go regexp) ===");
    let big_log = format!(
        "2026-12-04T12:00:00Z INFO service=payments host=prod-01 user_id=987654321 {} card=4111-2222-3333-4444 token=secret_abcdef1234567890 ip=10.24.19.88",
        "payload=ok ".repeat(400)
    );
    let big_nonmatch = "2026-12-04T12:00:00Z DEBUG healthcheck status=200 ok ".repeat(200);
    let many_matches = "a1b2c3d4e5 ".repeat(200);

    struct BenchCase<'a> {
        name: &'a str,
        pattern: &'a str,
        inputs: Vec<&'a str>,
        repl: &'a str,
        iters: usize,
    }

    let deep_pat = format!("{}abc{}", "(".repeat(200), ")".repeat(200));
    let cases = vec![
        BenchCase {
            name: "adp_exclude_literal",
            pattern: r"DEBUG healthcheck",
            inputs: vec![
                "2026-12-04 INFO request completed in 12ms",
                "2026-12-04 DEBUG healthcheck ok",
                big_log.as_str(),
                big_nonmatch.as_str(),
            ],
            repl: "",
            iters: 500,
        },
        BenchCase {
            name: "adp_mask_credit_card",
            pattern: r"\b(?:\d{4}[- ]?){3}\d{4}\b",
            inputs: vec![
                "user paid with 4111-2222-3333-4444 today",
                "no card here at all, just a normal log line",
                big_log.as_str(),
                big_nonmatch.as_str(),
            ],
            repl: "XXXX-XXXX-XXXX-XXXX",
            iters: 200,
        },
        BenchCase {
            name: "adp_mask_capture_secret",
            pattern: r"(token|api_key|password)=([A-Za-z0-9_]+)",
            inputs: vec![
                "auth failed token=secret_abcdef1234567890 retry=1",
                "normal request path=/v1/items status=200",
                big_log.as_str(),
            ],
            repl: "$1=REDACTED",
            iters: 300,
        },
        BenchCase {
            name: "adp_mask_named_capture",
            pattern: r"(?P<k>user_id)=(?P<v>\d+)",
            inputs: vec![
                "event user_id=12345 action=login",
                big_log.as_str(),
            ],
            repl: "${k}=***",
            iters: 300,
        },
        BenchCase {
            name: "adp_case_insensitive_unicode",
            pattern: r"(?i)(error|warn|fatal)\s+\p{L}+",
            inputs: vec![
                "2026-12-04 Error connection refused",
                "2026-12-04 INFO all systems nominal",
                big_log.as_str(),
            ],
            repl: "[$1]",
            iters: 200,
        },
        BenchCase {
            name: "adv_high_repeat_1000",
            pattern: r"a{1000}",
            inputs: vec![
                "aaaaaaaaaa",
                big_nonmatch.as_str(),
            ],
            repl: "X",
            iters: 200,
        },
        BenchCase {
            name: "adv_zero_count_captures",
            pattern: r"((a)(b)(c)(d)(e)){0}token=([a-z0-9_]+)",
            inputs: vec![
                "token=abc_123",
                big_log.as_str(),
            ],
            repl: "token=REDACTED",
            iters: 300,
        },
        BenchCase {
            name: "adv_many_matches_replace",
            pattern: r"([a-z])(\d)",
            inputs: vec![many_matches.as_str()],
            repl: "$2:$1",
            iters: 100,
        },
        BenchCase {
            name: "adv_deep_nesting_200",
            pattern: deep_pat.as_str(),
            inputs: vec!["xyz abc def", "no match here"],
            repl: "$1",
            iters: 200,
        },
    ];


    let mut violations = 0usize;

    println!(
        "{:<28} | {:>10} {:>10} | {:>10} {:>10} | {:>10} {:>10} | {:>9} {:>9} | {:>9} {:>9} | {:>9} {:>9} | {}",
        "Case",
        "CmpNs(R)", "CmpNs(G)",
        "CmpB(R)", "CmpB(G)",
        "LiveB(R)", "LiveB(G)",
        "MchNs(R)", "MchNs(G)",
        "RepNs(R)", "RepNs(G)",
        "RepB(R)", "RepB(G)",
        "Assertion"
    );
    println!("{}", "-".repeat(162));

    for c in &cases {
        let go: BenchResp = oracle.call(&Req {
            op: "bench",
            pattern: Some(c.pattern),
            inputs: Some(&c.inputs),
            repl: Some(c.repl),
            iters: Some(c.iters),
        });
        assert!(go.ok, "Go failed to compile {}: {:?}", c.name, go.err);

        let rust = measure_rust(c.pattern, Limits::default(), &c.inputs, c.repl, c.iters).expect("rust compile");
        assert_eq!(rust.match_count, go.match_count, "match count mismatch on {}", c.name);

        let worse: Vec<String> = PERF_METRICS
            .iter()
            .zip(rust.metrics().into_iter().zip(go.metrics()))
            .filter(|(_, (r, g))| r > g)
            .map(|(name, (r, g))| format!("{name}({:.1}x)", r / g.max(1.0)))
            .collect();

        let status = if worse.is_empty() {
            "PASS".to_string()
        } else {
            violations += 1;
            format!("FAIL: {}", worse.join(", "))
        };

        println!(
            "{:<28} | {:>10.0} {:>10.0} | {:>10} {:>10} | {:>10} {:>10} | {:>9.0} {:>9.0} | {:>9.0} {:>9.0} | {:>9} {:>9} | {}",
            c.name,
            rust.compile_ns, go.compile_ns_per_op,
            rust.compile_alloc, go.compile_alloc_bytes,
            rust.compile_live, go.compile_live_bytes,
            rust.match_ns, go.match_ns_per_op,
            rust.replace_ns, go.replace_ns_per_op,
            rust.replace_alloc, go.replace_alloc_bytes,
            status
        );
    }
    println!("\nPart 3 summary: {violations}/{} cases violated strict Rust <= Go CPU/memory assertion.\n", cases.len());
    violations
}

const USAGE: &str = "Usage: diff-verify [go-oracle] [--lean-oracle <path>] [--feedback-file <path>] \
                     [--tuple-space <N> [--seed <S>] [--perf-samples <M>] [--perf-iters <I>] [--perf-reps <R>]] \
                     [--smallcheck] \
                     [--check-tiers --lean-oracle <path>] \
                     [--perf-fuzz <N> [--fuzz-seed <S>] [--perf-reps <R>] [--perf-export <path>]]";

struct Cli {
    go_oracle: OsString,
    lean_oracle: Option<OsString>,
    /// Closed-loop corpus replayed first in every mode and extended with newly minimized counterexamples.
    feedback_file: PathBuf,
    tuple_space: Option<tuple_space::Config>,
    /// Exhaustive small-AST and small-template enumeration; combines with `--tuple-space`.
    smallcheck: bool,
    /// Verify forced execution tiers against Auto; requires an independent Lean oracle process.
    check_tiers: bool,
    perf_fuzz: Option<perf_fuzzer::Config>,
}

fn flag_value<T: std::str::FromStr>(
    flag: &str,
    slot: &mut Option<T>,
    args: &mut impl Iterator<Item = OsString>,
) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("{flag} can only be passed once"));
    }
    let raw = args.next().ok_or_else(|| format!("{flag} requires a value"))?;
    let raw = raw.into_string().map_err(|_| format!("{flag} value is not UTF-8"))?;
    *slot = Some(raw.parse().map_err(|_| format!("{flag}: invalid value {raw:?}"))?);
    Ok(())
}

fn parse_cli(mut args: impl Iterator<Item = OsString>) -> Result<Cli, String> {
    let mut go = None;
    let mut lean = None;
    let mut tuples = None::<usize>;
    let mut seed = None::<u64>;
    let mut perf_samples = None::<usize>;
    let mut perf_iters = None::<usize>;
    let mut perf_reps = None::<usize>;
    let mut perf_fuzz = None::<usize>;
    let mut fuzz_seed = None::<u64>;
    let mut perf_export = None::<OsString>;
    let mut smallcheck = false;
    let mut feedback_file = None::<OsString>;
    let mut check_tiers = false;
    while let Some(arg) = args.next() {
        let flag = arg.to_str().map(str::to_owned);
        match flag.as_deref() {
            Some("--feedback-file") => {
                if feedback_file.is_some() {
                    return Err("--feedback-file can only be passed once".into());
                }
                feedback_file = Some(args.next().ok_or("--feedback-file requires a path")?);
            }
            Some("--lean-oracle") => {
                if lean.is_some() {
                    return Err("--lean-oracle can only be passed once".into());
                }
                lean = Some(args.next().ok_or("--lean-oracle requires an executable path")?);
            }
            Some("--tuple-space") => flag_value("--tuple-space", &mut tuples, &mut args)?,
            Some("--seed") => flag_value("--seed", &mut seed, &mut args)?,
            Some("--perf-samples") => flag_value("--perf-samples", &mut perf_samples, &mut args)?,
            Some("--perf-iters") => flag_value("--perf-iters", &mut perf_iters, &mut args)?,
            Some("--perf-reps") => flag_value("--perf-reps", &mut perf_reps, &mut args)?,
            Some("--smallcheck") => {
                if smallcheck {
                    return Err("--smallcheck can only be passed once".into());
                }
                smallcheck = true;
            }
            Some("--check-tiers") => {
                if check_tiers {
                    return Err("--check-tiers can only be passed once".into());
                }
                check_tiers = true;
            }
            Some("--perf-fuzz") => flag_value("--perf-fuzz", &mut perf_fuzz, &mut args)?,
            Some("--fuzz-seed") => flag_value("--fuzz-seed", &mut fuzz_seed, &mut args)?,
            Some("--perf-export") => {
                if perf_export.is_some() {
                    return Err("--perf-export can only be passed once".into());
                }
                perf_export = Some(args.next().ok_or("--perf-export requires a path")?);
            }
            _ if go.is_some() || arg.as_encoded_bytes().starts_with(b"-") => {
                return Err(format!("unexpected argument {arg:?}"));
            }
            _ => go = Some(arg),
        }
    }
    if check_tiers {
        if lean.is_none() {
            return Err("--check-tiers requires an explicit --lean-oracle path".into());
        }
        if tuples.is_some() || smallcheck || perf_fuzz.is_some() {
            return Err("--check-tiers is a standalone mode and cannot be combined with --tuple-space, --smallcheck, or --perf-fuzz".into());
        }
    }
    if (tuples.is_some() || smallcheck) && perf_fuzz.is_some() {
        return Err("--tuple-space / --smallcheck and --perf-fuzz are mutually exclusive".into());
    }
    let perf_fuzz = match perf_fuzz {
        Some(0) => return Err("--perf-fuzz requires at least one evaluation".into()),
        Some(evals) => {
            if seed.is_some() || perf_samples.is_some() || perf_iters.is_some() {
                return Err("--seed, --perf-samples and --perf-iters require --tuple-space".into());
            }
            let reps = perf_reps.unwrap_or(3);
            if reps == 0 {
                return Err("--perf-reps must be at least 1".into());
            }
            Some(perf_fuzzer::Config { evals, seed: fuzz_seed.unwrap_or(42), reps, export: perf_export })
        }
        None => {
            if fuzz_seed.is_some() || perf_export.is_some() {
                return Err("--fuzz-seed and --perf-export require --perf-fuzz".into());
            }
            None
        }
    };
    let tuple_space = match tuples {
        Some(0) => return Err("--tuple-space requires at least one tuple".into()),
        Some(tuples) => {
            let config = tuple_space::Config {
                tuples,
                seed: seed.unwrap_or(42),
                perf_samples: perf_samples.unwrap_or(tuples.min(100)),
                perf_iters: perf_iters.unwrap_or(100),
                perf_reps: perf_reps.unwrap_or(1),
            };
            if config.perf_iters == 0 || config.perf_reps == 0 {
                return Err("--perf-iters and --perf-reps must be at least 1".into());
            }
            Some(config)
        }
        None => {
            let reps_only_for_fuzz = perf_reps.is_some() && perf_fuzz.is_some();
            if seed.is_some() || perf_samples.is_some() || perf_iters.is_some() || (perf_reps.is_some() && !reps_only_for_fuzz) {
                return Err("--seed and --perf-* require --tuple-space (or --perf-fuzz for --perf-reps)".into());
            }
            None
        }
    };
    Ok(Cli {
        go_oracle: go.unwrap_or_else(|| "../go-oracle/go-oracle".into()),
        lean_oracle: lean,
        feedback_file: feedback_file.map_or_else(|| DEFAULT_FEEDBACK_FILE.into(), PathBuf::from),
        tuple_space,
        smallcheck,
        check_tiers,
        perf_fuzz,
    })
}

/// Loads go-oracle's complete Unicode tables into the tuple generator.
fn install_unicode_tables(oracle: &mut Oracle) -> Result<(), String> {
    let resp: tuple_gen::UnicodeTablesResp =
        oracle.call(&Req { op: "unicode_tables", pattern: None, inputs: None, repl: None, iters: None });
    let tables = tuple_gen::install(resp)?;
    let header = include_str!("../../../src/unicode_tables.rs").lines().next().expect("Unicode table header");
    let (go, unicode) = header
        .split_once(" using ")
        .and_then(|(_, versions)| versions.split_once(", Unicode "))
        .expect("Unicode table versions");
    let unicode = unicode.strip_suffix(". DO NOT EDIT.").expect("Unicode table version suffix");
    if tables.go_version != go || tables.unicode_version != unicode {
        return Err(format!(
            "Go/Unicode version skew: go-oracle reports {} (Unicode {}); Rust tables target {go} (Unicode {unicode})",
            tables.go_version, tables.unicode_version,
        ));
    }
    println!(
        "Unicode tables from go-oracle ({}, Unicode {}): {} categories, {} scripts, {} category aliases, {} case-fold orbits",
        tables.go_version,
        tables.unicode_version,
        tables.categories.len(),
        tables.scripts.len(),
        tables.category_aliases.len(),
        tables.fold_orbits.len(),
    );
    Ok(())
}

/// Runs the arbitrary-tuple correctness and dominance check and/or the SmallCheck enumeration on a deep-stack thread
/// (Go-depth nesting needs it).
fn run_tuple_space(
    oracle: &mut Oracle,
    lean: Option<&mut Oracle>,
    config: Option<&tuple_space::Config>,
    smallcheck: bool,
    floor: &tuple_space::FloorSummary,
    feedback: &mut Feedback,
) -> ExitCode {
    let (summary, small, round_trip_diffs, appended) = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn_scoped(scope, || {
                let mut diff = Differential::new(oracle, lean);
                let mut round_trip = RoundTrip::default();
                diff.origin = Some(FeedbackOrigin::DiffVerify);
                let summary = config.map(|config| tuple_space::run(&mut diff, &mut round_trip, config));
                diff.origin = Some(FeedbackOrigin::Smallcheck);
                let small = smallcheck.then(|| smallcheck::run(&mut diff, &mut round_trip));
                let appended = feed_back(&mut diff, feedback);
                (summary, small, round_trip.finish(), appended)
            })
            .unwrap()
            .join()
            .unwrap()
    });
    let mut disagreements = 0;
    println!("=== OVERALL SUMMARY ===");
    report_feedback(floor, feedback, appended);
    if let (Some(summary), Some(config)) = (&summary, config) {
        println!("Tuple space (seed {}): {} tuples, {} with any oracle disagreement", config.seed, summary.tuples, summary.correctness_failures);
        println!("Full-Unicode sweep: {} tuples, {} with any oracle disagreement", summary.sweep_tuples, summary.sweep_failures);
        println!(
            "CPU/Memory strict-dominance violations: {}/{} sampled tuples",
            summary.perf_violations, summary.perf_sampled,
        );
        disagreements += summary.correctness_failures + summary.sweep_failures;
    }
    if let Some(small) = &small {
        println!(
            "SmallCheck: {} patterns ({} Go-valid) x {} haystacks, {} templates; {} cases, {} evaluations, {} with any \
             oracle disagreement",
            small.patterns, small.go_valid, small.haystacks, small.templates, small.cases, small.evaluations, small.failures,
        );
        disagreements += small.failures;
    }
    println!("Normalized AST/HIR round-trip diffs: {round_trip_diffs}");
    // Correctness disagreements and round-trip diffs are hard failures; benchmark findings are report-only.
    if round_trip_diffs == 0 && disagreements == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Runs the adversarial performance and memory fuzzing harness on a deep-stack thread. Correctness diffs are hard failures; performance
/// regressions are reported with minimised counterexamples.
fn run_perf_fuzz(
    oracle: &mut Oracle,
    lean: Option<&mut Oracle>,
    config: &perf_fuzzer::Config,
    floor: &tuple_space::FloorSummary,
    feedback: &mut Feedback,
) -> ExitCode {
    let (summary, semantic_appended) = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn_scoped(scope, || {
                let mut diff = Differential::new(oracle, lean);
                diff.origin = Some(FeedbackOrigin::PerfFuzz);
                let summary = perf_fuzzer::run(&mut diff, config, feedback);
                (summary, feed_back(&mut diff, feedback))
            })
            .unwrap()
            .join()
            .unwrap()
    });
    println!("=== OVERALL SUMMARY (perf fuzz, seed {}) ===", config.seed);
    report_feedback(floor, feedback, summary.perf_appended + semantic_appended);
    println!(
        "  of which {} confirmed perf and {semantic_appended} minimized semantic counterexamples",
        summary.perf_appended,
    );
    println!("Correctness tuples with any oracle disagreement: {}", summary.correctness_failures);
    if summary.correctness_failures == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn run_tier_check(oracle: &mut Oracle, lean: &mut Oracle, feedback: &mut Feedback, floor: &tuple_space::FloorSummary) -> ExitCode {
    let summary = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn_scoped(scope, || {
                let mut diff = Differential::new(oracle, Some(lean));
                tier_check::run(&mut diff, feedback)
            })
            .unwrap()
            .join()
            .unwrap()
    });
    println!("=== OVERALL SUMMARY (--check-tiers) ===");
    report_feedback(floor, feedback, summary.feedback_appended);
    if summary.passed() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

fn main() -> ExitCode {
    let cli = match parse_cli(std::env::args_os().skip(1)) {
        Ok(cli) => cli,
        Err(err) => {
            eprintln!("{err}\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    let mut feedback = match Feedback::load(cli.feedback_file) {
        Ok(feedback) => feedback,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    let mut oracle = Oracle::spawn(&cli.go_oracle);
    if let Err(err) = install_unicode_tables(&mut oracle) {
        eprintln!("{err}");
        return ExitCode::FAILURE;
    }
    let mut lean = cli.lean_oracle.as_deref().map(Oracle::spawn);
    // The feedback corpus is a mandatory regression floor: every earlier counterexample must agree before new search.
    let floor = run_feedback_floor(&mut oracle, lean.as_mut(), &feedback);
    if floor.failures != 0 {
        println!("=== OVERALL SUMMARY ===");
        report_feedback(&floor, &feedback, 0);
        println!("Feedback floor regressed: fix the disagreements above before searching for new ones");
        return ExitCode::FAILURE;
    }
    if cli.check_tiers {
        return run_tier_check(
            &mut oracle,
            lean.as_mut().expect("--check-tiers requires a Lean oracle"),
            &mut feedback,
            &floor,
        );
    }
    if cli.tuple_space.is_some() || cli.smallcheck {
        return run_tuple_space(
            &mut oracle,
            lean.as_mut(),
            cli.tuple_space.as_ref(),
            cli.smallcheck,
            &floor,
            &mut feedback,
        );
    }
    if let Some(config) = &cli.perf_fuzz {
        return run_perf_fuzz(&mut oracle, lean.as_mut(), config, &floor, &mut feedback);
    }

    let d1 = run_char_class_check(&mut oracle);
    let (d2, round_trip_diffs) = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn_scoped(scope, || {
                let mut diff = Differential::new(&mut oracle, lean.as_mut());
                let mut round_trip = RoundTrip::default();
                let d2 = run_exhaustive_check(&mut diff, &mut round_trip);
                (d2, round_trip.finish())
            })
            .unwrap()
            .join()
            .unwrap()
    });
    let d3 = run_perf_memory_assertion(&mut oracle);

    println!("=== OVERALL SUMMARY ===");
    report_feedback(&floor, &feedback, 0);
    println!("Char-class non-U17 diffs: {d1}");
    println!("Exhaustive AST/Replace/Limit diffs: {d2}");
    println!("Normalized AST/HIR round-trip diffs: {round_trip_diffs}");
    println!("CPU/Memory strict-dominance violations: {d3}");
    // Differential and benchmark findings are report-only. Check 2C enforces the round-trip invariant.
    if round_trip_diffs == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
