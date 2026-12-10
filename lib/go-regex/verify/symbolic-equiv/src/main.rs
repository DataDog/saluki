#![deny(warnings)]

mod alphabet;
mod corpus;
mod fuzz;
mod generate;
mod oracle;
mod program;
mod search;

// Import the private compiler without adding a bytecode API to go-regex.
#[allow(dead_code)]
#[path = "../../../src/compile.rs"]
mod compile;
#[allow(dead_code)]
#[path = "../../../src/prefilter.rs"]
mod prefilter;
#[allow(dead_code)]
mod prog {
    include!("../../../src/prog.rs");

    impl Inst {
        pub(super) fn fold_runes(self) -> impl Iterator<Item = u32> {
            let packed = self.inline();
            let tail = std::iter::successors(Some(packed & !LONG_FOLD), move |&rune| {
                (packed & LONG_FOLD != 0).then(|| simple_fold(rune))
            });
            [self.arg, self.rune_start]
                .into_iter()
                .chain(tail.take_while(move |&rune| rune != self.arg))
        }
    }
}
#[allow(dead_code)]
#[path = "../../../src/syntax.rs"]
mod syntax;
#[allow(dead_code)]
#[path = "../../../src/unicode_tables.rs"]
mod unicode_tables;

use std::collections::HashSet;
use std::error::Error as StdError;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use alphabet::{minterms, Symbol};
use go_regex::{ErrorKind, Limits, Regex};
#[cfg(feature = "verify-tiers")]
use go_regex::{verify_tiers::Tier, GoReplacement};
use oracle::{Eval, EvalMatch, Oracle, Spans, UnicodeInfo};
use program::{Program, WireProgram};
use search::{capture_equivalence, symmetric_difference, LanguageSearch, PikeCase, PikeSearch, PIKE_STATE_LIMIT};

type Result<T, E = Box<dyn StdError>> = std::result::Result<T, E>;
type Error = String;
// Engine order: Go, Rust, Lean.
type ByEngine<T> = [T; 3];
const DEFAULT_RANDOM: usize = 200;

#[cfg(feature = "verify-tiers")]
const FORCED_TIERS: [Tier; 3] = [Tier::LazyDfaOnly, Tier::TinyCacheLazyDfa, Tier::PikeOnly];

fn agree<T: PartialEq>([go, rust, lean]: &ByEngine<T>) -> bool {
    go == rust && go == lean
}

fn error(kind: ErrorKind, message: impl Into<String>, start: usize, end: usize) -> Error {
    format!("{kind:?}: {} (at {start}..{end})", message.into())
}

fn compile_bytecode(pattern: &str) -> Result<prog::Prog, Error> {
    // The production literal fast path stores only a prefix, not rune instructions.
    let limits = Limits::default();
    let parsed = syntax::parse_perl(pattern, limits)?;
    let (prog, _) = compile::compile(parsed, limits)?;
    Ok(prog)
}

struct Oracles {
    go_dump: Oracle,
    go_live: Oracle,
    lean: Oracle,
}

impl Oracles {
    fn start() -> Result<Self> {
        let mut go_dump = Oracle::go_dump()?;
        let mut go_live = Oracle::go_live()?;
        let compiled_unicode = env!("GO_REGEX_RUST_UNICODE");
        let requested_go = env!("GO_REGEX_VERIFIER_GO");
        for (name, oracle) in [("go-prog-dump", &mut go_dump), ("go-oracle", &mut go_live)] {
            let reported: UnicodeInfo = oracle.query("unicode")?;
            if reported.go != requested_go || reported.unicode != compiled_unicode {
                return Err(format!(
                    "Go/Unicode version skew: {name} reports {} (Unicode {}); selected {requested_go}, Rust compiled with Unicode {compiled_unicode}",
                    reported.go, reported.unicode,
                ).into());
            }
        }
        println!("{requested_go} (Unicode {compiled_unicode}); comparing Go, Rust and Lean bytecode and live execution");
        Ok(Self { go_dump, go_live, lean: Oracle::lean()? })
    }
}

struct Compiled<'a> {
    alphabet: Vec<Symbol>,
    programs: ByEngine<Program>,
    regex: Regex,
    patterns: ByEngine<&'a str>,
    go_surrogate_prefix: Option<String>,
    #[cfg(feature = "verify-tiers")]
    anchored: bool,
}

impl<'a> Compiled<'a> {
    fn build(oracles: &mut Oracles, patterns: ByEngine<&'a str>) -> Result<(ByEngine<bool>, Option<Self>)> {
        let [go_pattern, rust_pattern, lean_pattern] = patterns;
        let go = oracles.go_dump.program::<WireProgram>(go_pattern)?;
        let rust = Regex::new(rust_pattern);
        let lean = oracles.lean.program::<WireProgram>(lean_pattern)?;
        let admitted = [go.is_ok(), rust.is_ok(), lean.is_ok()];
        let (Ok(go), Ok(regex), Ok(lean)) = (go, rust, lean) else {
            return Ok((admitted, None));
        };
        let rust = compile_bytecode(rust_pattern)
            .map_err(|err| format!("go-regex admitted {rust_pattern:?} but its bytecode compiler rejected it: {err}"))?;
        let go_surrogate_prefix = go.surrogate_prefix.clone();
        #[cfg(feature = "verify-tiers")]
        let anchored = rust.cond.0 & syntax::EmptyOp::BEGIN_TEXT != 0;
        let programs = [Program::from(go), Program::from(rust), Program::from(lean)];
        let alphabet = minterms(programs.iter().flat_map(Program::rune_sets).cloned().collect());
        let programs = programs.map(|p| p.lower(&alphabet));
        Ok((admitted, Some(Self {
            alphabet, programs, regex, patterns, go_surrogate_prefix,
            #[cfg(feature = "verify-tiers")]
            anchored,
        })))
    }

    fn language(&self) -> LanguageSearch {
        symmetric_difference(&self.programs, &self.alphabet)
    }

    fn capture_spans(&self, text: &str) -> Spans {
        self.regex
            .captures_iter(text)
            .map(|capture| {
                (0..=self.regex.num_subexp())
                    .flat_map(|i| capture.get(i).map_or([-1, -1], |m| [m.start() as i32, m.end() as i32]))
                    .collect()
            })
            .collect()
    }

    fn live(&self, oracles: &mut Oracles, inputs: &[String], replacement: &str) -> Result<ByEngine<Eval>> {
        let go = oracles.go_live.eval(self.patterns[0], inputs, replacement)?;
        let lean = oracles.lean.eval(self.patterns[2], inputs, replacement)?;
        let rust = Eval {
            ok: true,
            num_subexp: self.regex.num_subexp(),
            subexp_names: self.regex.subexp_names().to_vec(),
            results: inputs.iter().map(|input| EvalMatch {
                is_match: Some(self.regex.is_match(input)),
                find_all: Some(self.regex.find_iter(input).map(|m| [m.start() as i32, m.end() as i32]).collect()),
                matches: self.capture_spans(input),
                replaced: self.regex.replace_all(input, replacement).into_owned(),
            }).collect(),
        };
        Ok([go, rust, lean])
    }

    #[cfg(feature = "verify-tiers")]
    fn live_tier(&self, input: &str, replacement: &str, tier: Tier) -> (EvalMatch, bool) {
        let (is_match, matched) = self.regex.is_match_with_tier_report(input, tier);
        let mut slots = vec![usize::MAX; (self.regex.num_subexp() + 1) * 2];
        let (_, captured) = self.regex.captures_read_with_tier_report(input, &mut slots, tier);
        let executed = matched.executed_tier == tier && captured.executed_tier == tier;
        let mut template = GoReplacement::new(replacement);
        let mut replaced = String::new();
        let mut last = 0;
        let matches = self.regex.captures_iter_with_tier(input, tier).map(|capture| {
            let whole = capture.get(0).expect("group zero participates");
            replaced.push_str(&input[last..whole.start()]);
            template.replace_append(&capture, &mut replaced);
            last = whole.end();
            (0..=self.regex.num_subexp())
                .flat_map(|i| capture.get(i).map_or([-1, -1], |m| [m.start() as i32, m.end() as i32]))
                .collect()
        }).collect();
        replaced.push_str(&input[last..]);
        let find_all = self.regex.find_iter_with_tier(input, tier)
            .map(|m| [m.start() as i32, m.end() as i32]).collect();
        (EvalMatch { is_match: Some(is_match), find_all: Some(find_all), matches, replaced }, executed)
    }

    fn captures(&self, oracles: &mut Oracles) -> Result<(PikeSearch, CaptureEvidence)> {
        let mut evidence = CaptureEvidence::default();
        let search = capture_equivalence(&self.programs, &self.alphabet, PIKE_STATE_LIMIT, |case| {
            self.verify_captures(oracles, case, &mut evidence)
        })?;
        Ok((search, evidence))
    }

    fn verify_captures(&self, oracles: &mut Oracles, case: PikeCase, evidence: &mut CaptureEvidence) -> Result<()> {
        let PikeCase { input, modeled } = case;
        let inputs = std::slice::from_ref(&input);
        let go = oracles.go_live.eval(self.patterns[0], inputs, "")?;
        let lean = oracles.lean.eval(self.patterns[2], inputs, "")?;
        if !go.ok || !lean.ok {
            return Err(format!("live oracle rejected bytecode-admitted patterns {:?}: Go {}, Lean {}", self.patterns, go.ok, lean.ok).into());
        }
        let go = go.results.into_iter().next().ok_or("missing Go replay result")?;
        let lean = lean.results.into_iter().next().ok_or("missing Lean replay result")?;
        #[cfg(feature = "verify-tiers")]
        if !go.matches.is_empty() {
            evidence.first_match = Some(input.clone());
        }
        let actual = [go.matches, self.capture_spans(&input), lean.matches].map(|mut matches| {
            matches.truncate(1);
            matches
        });
        if actual == modeled && agree(&actual) && !actual[0].is_empty()
            && self.go_surrogate_prefix.as_ref().is_some_and(|prefix| input.starts_with(prefix))
        {
            evidence.d1_agreements += 1;
        } else if actual != modeled {
            evidence.model_drift += 1;
            evidence.first_drift = Some((input.clone(), modeled.clone(), actual));
        }
        if !agree(&modeled) {
            evidence.diffs += 1;
            evidence.first_diff = Some((input, modeled));
        }
        Ok(())
    }
}

fn witness_order(input: &str) -> (usize, usize, &str) {
    (input.chars().count(), input.len(), input)
}

#[derive(Default)]
struct CaptureEvidence {
    diffs: usize,
    #[cfg(feature = "verify-tiers")]
    first_match: Option<String>,
    first_diff: Option<(String, ByEngine<Spans>)>,
    model_drift: usize,
    d1_agreements: usize,
    first_drift: Option<(String, ByEngine<Spans>, ByEngine<Spans>)>,
}

fn self_tests(oracles: &mut Oracles) -> Result<()> {
    let correct = r"\A(?:[ab]|界|aa)\z";
    let (_, planted) = Compiled::build(oracles, [correct, correct, r"\A[ab]\z"])?;
    let planted = planted.expect("planted DFA patterns must compile");
    let (input, modeled) = planted.language().witness.expect("planted DFA difference");
    assert_eq!((&*input, modeled), ("aa", [true, true, false]));
    let actual = planted.live(oracles, std::slice::from_ref(&input), "")?;
    assert_eq!(actual.map(|eval| eval.results[0].is_match.unwrap()), modeled);
    println!("DFA planted bug: {input:?} -> {modeled:?} (Go, Rust, Lean; shortest UTF-8 bytes)");

    let (_, planted) = Compiled::build(oracles, [r"(a+)", r"(a+)", r"(a+?)"])?;
    let planted = planted.expect("planted PikeVM patterns must compile");
    assert!(planted.language().witness.is_none());
    let (_, evidence) = planted.captures(oracles)?;
    assert_eq!(evidence.model_drift, 0, "{:?}", evidence.first_drift);
    let (input, modeled) = evidence.first_diff.expect("planted PikeVM greediness difference");
    assert_eq!(input, "aa");
    let greedy = vec![vec![0, 2, 0, 2]];
    let lazy = vec![vec![0, 1, 0, 1]];
    assert_eq!(modeled, [greedy.clone(), greedy, lazy]);
    let actual = planted.live(oracles, std::slice::from_ref(&input), "<$1>")?;
    assert_eq!(actual.map(|eval| eval.results.into_iter().next().unwrap().replaced), ["<aa>", "<aa>", "<a><a>"]);
    println!("PikeVM planted greediness inversion: {input:?} -> {modeled:?} (Go, Rust, Lean; shortest scalar depth)");

    let (_, planted) = Compiled::build(oracles, [r"(界)(é)", r"(界)(é)", r"(界é)()"])?;
    let planted = planted.expect("planted capture patterns must compile");
    assert!(planted.language().witness.is_none());
    let (_, evidence) = planted.captures(oracles)?;
    assert_eq!(evidence.model_drift, 0, "{:?}", evidence.first_drift);
    let (input, modeled) = evidence.first_diff.expect("planted capture-boundary difference");
    assert_eq!(input, "界é");
    assert_eq!(modeled, [vec![vec![0, 5, 0, 3, 3, 5]], vec![vec![0, 5, 0, 3, 3, 5]], vec![vec![0, 5, 0, 5, 5, 5]]]);
    println!("PikeVM planted capture-boundary difference: {input:?} -> {modeled:?} (UTF-8 byte offsets)");
    Ok(())
}

struct Options {
    patterns: Vec<String>,
    random: usize,
    feedback: PathBuf,
    fuzz_patterns: Option<usize>,
    fuzz_seconds: Option<Duration>,
}

fn options() -> Result<Options> {
    let env = std::env::var("GO_REGEX_SYMBOLIC_ARGS").unwrap_or_default();
    let mut args = env.split_whitespace().map(str::to_owned).chain(std::env::args().skip(1));
    let (mut patterns, mut random, mut feedback, mut fuzz_patterns, mut fuzz_seconds) = (Vec::new(), None, None, None, None);
    while let Some(arg) = args.next() {
        if arg == "--" {
            patterns.extend(args);
            break;
        }
        let (flag, inline) = arg.split_once('=').map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
        let mut value = || inline.map(str::to_owned).or_else(|| args.next()).ok_or_else(|| format!("{flag} requires a value"));
        match flag {
            "--feedback-file" => feedback = Some(PathBuf::from(value()?)),
            "--random" => random = Some(value()?.parse()?),
            "--fuzz-patterns" => fuzz_patterns = Some(value()?.parse()?),
            "--fuzz-seconds" => fuzz_seconds = Some(Duration::from_secs(value()?.parse()?)),
            _ if arg.starts_with("--") => return Err(format!("unknown option {arg:?}; use -- before literal patterns starting with --").into()),
            _ => patterns.push(arg),
        }
    }
    let random = random.unwrap_or(if patterns.is_empty() && fuzz_patterns.is_none() && fuzz_seconds.is_none() { DEFAULT_RANDOM } else { 0 });
    Ok(Options { patterns, random, feedback: feedback.unwrap_or_else(|| corpus::DEFAULT_FEEDBACK_FILE.into()), fuzz_patterns, fuzz_seconds })
}

fn witness(pattern: &str, input: &str, replacement: &str, note: String) -> corpus::FeedbackEntry {
    corpus::FeedbackEntry {
        pattern: pattern.to_owned(),
        input: input.to_owned(),
        replacement: replacement.to_owned(),
        kind: "semantic".into(),
        origin: "symbolic-equiv".into(),
        note,
    }
}

#[derive(Default)]
struct Stats {
    patterns: usize,
    rejected: usize,
    admission_diffs: usize,
    minterms: usize,
    product_states: usize,
    language_diffs: usize,
    pike_cases: usize,
    pike_pruned: usize,
    capture_proven: usize,
    capture_budget: usize,
    capture_diff_patterns: usize,
    capture_diff_cases: usize,
    model_drift: usize,
    d1_agreements: usize,
    live_cases: usize,
    live_diffs: usize,
    #[cfg(feature = "verify-tiers")]
    tier_executions: [usize; FORCED_TIERS.len()],
    d1_probes: usize,
    /// Synthesized disagreement witnesses, appended to the feedback corpus.
    witnesses: Vec<corpus::FeedbackEntry>,
}

impl Stats {
    fn check_pattern(
        &mut self, oracles: &mut Oracles, pattern: &str, mut inputs: Vec<String>, replacement: &str,
    ) -> Result<()> {
        let (admitted, compiled) = Compiled::build(oracles, [pattern; 3])?;
        let Some(compiled) = compiled else {
            self.rejected += 1;
            let actual = [oracles.go_live.eval(pattern, &[], replacement)?.ok, admitted[1], oracles.lean.eval(pattern, &[], replacement)?.ok];
            if !agree(&admitted) || admitted != actual {
                self.admission_diffs += 1;
                self.record(pattern, "", replacement, format!("admission: bytecode {admitted:?}, live {actual:?}"));
            }
            return Ok(());
        };
        self.patterns += 1;
        self.minterms += compiled.alphabet.len();
        if let Some(prefix) = &compiled.go_surrogate_prefix {
            // The raw product has no valid UTF-8 transition for the surrogate.
            // Replay the runtime's encoded prefix independently nevertheless.
            inputs.push(prefix.clone());
            self.d1_probes += 1;
        }
        let run = compiled.language();
        self.product_states += run.states;
        if let Some((input, modeled)) = &run.witness {
            self.language_diffs += 1;
            self.record(pattern, input, replacement, format!("product-DFA shortest witness: is_match {modeled:?}"));
            inputs.push(input.clone());
        }
        let (search, evidence) = compiled.captures(oracles)?;
        if search.budget_exhausted {
            self.capture_budget += 1;
            println!("BUDGET {pattern:?}: PikeVM relative-tag transducer reached {PIKE_STATE_LIMIT} states");
        } else if evidence.diffs == 0 && evidence.model_drift == 0 {
            self.capture_proven += 1;
        }
        self.pike_cases += search.checked;
        self.pike_pruned += search.pruned;
        self.capture_diff_cases += evidence.diffs;
        if let Some((input, modeled)) = evidence.first_diff {
            self.capture_diff_patterns += 1;
            self.record(pattern, &input, replacement, format!("PikeVM relative-tag shortest witness: first-match captures {modeled:?}"));
            inputs.push(input);
        }
        self.model_drift += evidence.model_drift;
        self.d1_agreements += evidence.d1_agreements;
        if let Some((input, modeled, actual)) = evidence.first_drift {
            self.record(pattern, &input, replacement, format!("PikeVM model drift ({} probes): modeled {modeled:?}, live {actual:?}", evidence.model_drift));
            inputs.push(input);
        }

        #[cfg(feature = "verify-tiers")]
        if inputs.is_empty() {
            // Equivalence normally has no counterexample to replay. Keep a matching
            // representative from the transducer so these patterns still run live.
            inputs.push(evidence.first_match.unwrap_or_default());
        }

        inputs.sort_unstable_by(|a, b| witness_order(a).cmp(&witness_order(b)));
        inputs.dedup();
        #[cfg(feature = "verify-tiers")]
        if !compiled.anchored {
            let padding = "🙂".repeat(17); // 68 bytes, beyond the Auto DFA threshold.
            let padded: Vec<_> = inputs.iter().map(|input| format!("{padding}{input}")).collect();
            inputs.extend(padded);
        }
        let eval = compiled.live(oracles, &inputs, replacement)?;
        let metadata = eval.each_ref().map(|e| (e.ok, e.num_subexp, e.subexp_names.as_slice()));
        if !agree(&metadata) {
            self.live_diffs += 1;
            self.record(pattern, "", replacement, format!("live admission/capture metadata: {metadata:?}"));
        }
        if !metadata.iter().all(|m| m.0) {
            return Ok(());
        }
        let mut first = true;
        for (i, input) in inputs.iter().enumerate() {
            self.live_cases += 1;
            let actual = eval.each_ref().map(|e| &e.results[i]);
            #[cfg(feature = "verify-tiers")]
            for (tier, count) in FORCED_TIERS.into_iter().zip(&mut self.tier_executions) {
                let (forced, executed) = compiled.live_tier(input, replacement, tier);
                *count += usize::from(executed);
                if &forced != actual[0] {
                    return Err(format!("{tier:?} differential on {pattern:?}, {input:?}, replacement {replacement:?}: Go {:?}, Rust {forced:?}", actual[0]).into());
                }
            }
            let mut drift = false;
            if let Some((_, modeled)) = run.witness.as_ref().filter(|(s, _)| s == input) {
                let matched = actual.map(|e| e.is_match.unwrap());
                if matched != *modeled {
                    self.model_drift += 1;
                    drift = true;
                }
            }
            if !agree(&actual) || drift {
                self.live_diffs += 1;
                if first {
                    self.record(pattern, input, replacement, format!("live observable mismatch: {actual:?}"));
                    first = false;
                }
            }
        }
        Ok(())
    }

    fn record(&mut self, pattern: &str, input: &str, replacement: &str, note: String) {
        println!("{pattern:?}, {input:?}, replacement {replacement:?} -> {note} (Go, Rust, Lean)");
        self.witnesses.push(witness(pattern, input, replacement, note));
    }

    fn flush(&mut self, feedback: &mut corpus::Feedback) -> Result<usize> {
        self.witnesses.drain(..).try_fold(0, |n, entry| Ok(n + usize::from(feedback.record(entry)?)))
    }

    fn report(&self, corpus: &str) {
        println!("{corpus} patterns checked: {} bytecode; {} rejected ({} admission differences)", self.patterns, self.rejected, self.admission_diffs);
        println!("{corpus} minterms: {} total", self.minterms);
        println!(
            "{corpus} DFA: {} product states; {} equivalent; {} patterns with a witness",
            self.product_states,
            self.patterns - self.language_diffs,
            self.language_diffs
        );
        println!(
            "{corpus} PikeVM relative-tag transducer: {} finite product states checked; {} duplicate successors pruned; PROVEN_EQ={} BUDGET={} (first-match model spans)",
            self.pike_cases, self.pike_pruned, self.capture_proven, self.capture_budget
        );
        println!(
            "{corpus} PikeVM: {} patterns / {} probes with differences; {} model disagreements",
            self.capture_diff_patterns, self.capture_diff_cases, self.model_drift
        );
        if self.d1_probes != 0 || self.d1_agreements != 0 {
            println!("{corpus} D1: {} explicit prefix probes; {} PikeVM probes with live agreement on the runtime adaptation", self.d1_probes, self.d1_agreements);
        }
        println!("{corpus} live differential: {} witness/mutated inputs; {} disagreements", self.live_cases, self.live_diffs);
        #[cfg(feature = "verify-tiers")]
        for (tier, count) in FORCED_TIERS.into_iter().zip(self.tier_executions) {
            println!("{corpus} {tier:?}: {count} live executions (fallbacks excluded)");
        }
    }

    fn has_diffs(&self) -> bool {
        self.language_diffs != 0 || self.capture_diff_patterns != 0 || self.model_drift != 0 || self.admission_diffs != 0 || self.live_diffs != 0
            || self.capture_budget != 0
    }
}

fn main() -> Result<()> {
    let options = options()?;
    let mut oracles = Oracles::start()?;
    self_tests(&mut oracles)?;
    let mut feedback = corpus::Feedback::load(options.feedback)?;
    let patterns: Vec<_> = if options.patterns.is_empty() {
        corpus::PATTERNS.to_vec()
    } else {
        options.patterns.iter().map(String::as_str).collect()
    };
    let feedback_patterns = feedback.patterns();
    let feedback_seeds = feedback.entries.clone();
    let mut appended = 0;
    let mut curated = Stats::default();
    for pattern in &patterns {
        curated.check_pattern(&mut oracles, pattern, Vec::new(), "")?;
        appended += curated.flush(&mut feedback)?;
    }
    println!("curated_unicode_skipped=0");
    curated.report(if options.patterns.is_empty() { "Curated" } else { "Explicit" });

    let mut ingested = Stats::default();
    let mut seen: HashSet<_> = patterns.into_iter().map(str::to_owned).collect();
    for pattern in feedback_patterns {
        if !seen.contains(&pattern) {
            ingested.check_pattern(&mut oracles, &pattern, Vec::new(), "")?;
            seen.insert(pattern);
            appended += ingested.flush(&mut feedback)?;
        }
    }
    ingested.report("Feedback");

    let mut generated = Stats::default();
    if options.random != 0 {
        println!("Generated pattern seed: {:#018x}", generate::SEED);
        let mut generator = generate::Generator::new();
        while generated.patterns + generated.rejected < options.random {
            let pattern = generator.pattern();
            if !seen.contains(&pattern) {
                generated.check_pattern(&mut oracles, &pattern, Vec::new(), "")?;
                seen.insert(pattern);
                appended += generated.flush(&mut feedback)?;
            }
        }
        generated.report("Generated");
    }

    let mut fuzzed = Stats::default();
    if options.fuzz_patterns.is_some() || options.fuzz_seconds.is_some() {
        let unicode = oracles.go_live.query::<fuzz::UnicodeTables>("unicode_tables")?;
        let mut fuzzer = fuzz::Fuzzer::new(&feedback_seeds, unicode);
        let start = Instant::now();
        println!("Fuzz pattern seed: {:#018x}", fuzz::SEED);
        while options.fuzz_patterns.is_none_or(|n| fuzzed.patterns + fuzzed.rejected < n)
            && options.fuzz_seconds.is_none_or(|seconds| start.elapsed() < seconds)
        {
            let fuzz::Case { pattern, inputs, replacement } = fuzzer.next();
            fuzzed.check_pattern(&mut oracles, &pattern, inputs, &replacement)?;
            appended += fuzzed.flush(&mut feedback)?;
        }
        fuzzed.report("Fuzz");
        println!("Fuzz elapsed: {:.3}s", start.elapsed().as_secs_f64());
    }
    println!(
        "Feedback corpus: {appended} new symbolic witnesses appended ({} entries in {})",
        feedback.entries.len(), feedback.path.display(),
    );
    if [&curated, &ingested, &generated, &fuzzed].into_iter().any(Stats::has_diffs) {
        return Err("Go, Rust and Lean symbolic equivalence found disagreements or exhausted a budget".into());
    }
    #[cfg(feature = "verify-tiers")]
    if options.patterns.is_empty() {
        for (i, tier) in FORCED_TIERS.into_iter().enumerate() {
            if [&curated, &ingested, &generated, &fuzzed].iter().all(|stats| stats.tier_executions[i] == 0) {
                return Err(format!("no live {tier:?} executions were observed").into());
            }
        }
    }
    Ok(())
}
