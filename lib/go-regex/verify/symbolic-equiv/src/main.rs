#![deny(warnings)]

mod alphabet;
mod corpus;
mod generate;
mod oracle;
mod program;
mod search;

// Import the private compiler without adding a bytecode API to go-regex.
#[allow(dead_code)]
#[path = "../../../src/compile.rs"]
mod compile;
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

use alphabet::{minterms, Symbol};
use go_regex::{ErrorKind, Limits, Regex};
use oracle::{NativeMatch, Oracle, Spans, UnicodeInfo};
use program::{Program, WireProgram};
use search::{bounded_pike, symmetric_difference, LanguageSearch, PikeCase, PikeSearch};

type Result<T, E = Box<dyn StdError>> = std::result::Result<T, E>;
type Error = String;
// Engine order: Go, Rust, Lean.
type ByEngine<T> = [T; 3];
const CURATED_K: usize = 5;
const GENERATED_K: usize = 3;
const FEEDBACK_K: usize = CURATED_K;
const DEFAULT_RANDOM: usize = 200;

fn agree<T: PartialEq>([go, rust, lean]: &ByEngine<T>) -> bool {
    go == rust && go == lean
}

fn error(kind: ErrorKind, message: impl Into<String>, start: usize, end: usize) -> Error {
    format!("{kind:?}: {} (at {start}..{end})", message.into())
}

fn compile_bytecode(pattern: &str) -> Result<prog::Prog, Error> {
    // The production literal fast path stores only a prefix, not rune instructions.
    let limits = Limits::default();
    let mut parsed = syntax::parse_perl(pattern, limits)?;
    syntax::simplify(&mut parsed.regexp);
    let (prog, _) = compile::compile(parsed, limits)?;
    Ok(prog)
}

struct Oracles {
    go: Oracle,
    lean: Option<Oracle>,
}

struct Compiled<'a> {
    alphabet: Vec<Symbol>,
    programs: ByEngine<Program>,
    regex: Regex,
    lean_pattern: &'a str,
}

impl<'a> Compiled<'a> {
    fn new(oracles: &mut Oracles, [go_pattern, rust_pattern, lean_pattern]: ByEngine<&'a str>) -> Result<Self> {
        let go = Program::from(oracles.go.request::<WireProgram>("prog", Some(go_pattern), &[])?);
        let regex = Regex::new(rust_pattern).map_err(|e| format!("go-regex {rust_pattern:?}: {e}"))?;
        let rust = Program::from(
            compile_bytecode(rust_pattern).map_err(|e| format!("go-regex bytecode {rust_pattern:?}: {e}"))?,
        );
        let lean = match oracles.lean.as_mut() {
            Some(oracle) => Program::from(oracle.lean_request::<WireProgram>("prog", lean_pattern, &[])?),
            None => Program::from(
                compile_bytecode(rust_pattern).map_err(|e| format!("go-regex bytecode {rust_pattern:?}: {e}"))?,
            ),
        };
        let programs = [go, rust, lean];
        let alphabet = minterms(programs.iter().flat_map(Program::rune_sets).cloned().collect());
        let programs = programs.map(|p| p.lower(&alphabet));
        Ok(Self {
            alphabet,
            programs,
            regex,
            lean_pattern,
        })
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

    fn verify_language(&self, oracles: &mut Oracles, witness: &(String, ByEngine<bool>)) -> Result<()> {
        let (input, modeled) = witness;
        let inputs = std::slice::from_ref(input);
        let go: Vec<NativeMatch> = oracles.go.request("matches", None, inputs)?;
        let rust_match = self.regex.is_match(input);
        let lean_match = match oracles.lean.as_mut() {
            Some(oracle) => !oracle.lean_matches(self.lean_pattern, inputs)?[0].matches.is_empty(),
            None => rust_match,
        };
        let actual = [go[0].is_match, rust_match, lean_match];
        if actual != *modeled {
            return Err(format!(
                "DFA model disagrees with native is_match on {input:?}: modeled {modeled:?}, actual {actual:?}"
            )
            .into());
        }
        Ok(())
    }

    fn captures(&self, oracles: &mut Oracles, k: usize) -> Result<(PikeSearch, CaptureEvidence)> {
        let mut evidence = CaptureEvidence::default();
        let search = bounded_pike(&self.programs, &self.alphabet, k, |cases| {
            self.verify_captures(oracles, cases, &mut evidence)
        })?;
        Ok((search, evidence))
    }

    fn verify_captures(
        &self, oracles: &mut Oracles, cases: Vec<PikeCase>, evidence: &mut CaptureEvidence,
    ) -> Result<()> {
        let (inputs, modeled): (Vec<_>, Vec<_>) = cases.into_iter().map(|c| (c.input, c.modeled)).unzip();
        let go: Vec<NativeMatch> = oracles.go.request("matches", None, &inputs)?;
        let lean = match oracles.lean.as_mut() {
            Some(oracle) => Some(oracle.lean_matches(self.lean_pattern, &inputs)?),
            None => None,
        };
        assert_eq!(inputs.len(), go.len());
        if let Some(lean) = &lean {
            assert_eq!(inputs.len(), lean.len());
        }
        for (idx, ((input, modeled), go)) in inputs.into_iter().zip(modeled).zip(go).enumerate() {
            let rust_spans = self.capture_spans(&input);
            let lean_spans = match &lean {
                Some(rows) => rows[idx].matches.clone(),
                None => rust_spans.clone(),
            };
            let actual = [go.captures.unwrap_or_default(), rust_spans, lean_spans];
            if actual != modeled {
                evidence.model_drift += 1;
                if evidence.first_drift.is_none() {
                    evidence.first_drift = Some((input.clone(), modeled.clone(), actual));
                }
            }
            if !agree(&modeled) {
                evidence.diffs += 1;
                let first = &mut evidence.first_diff;
                if first
                    .as_ref()
                    .is_none_or(|(old, _)| witness_order(&input) < witness_order(old))
                {
                    *first = Some((input, modeled));
                }
            }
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
    first_diff: Option<(String, ByEngine<Spans>)>,
    model_drift: usize,
    first_drift: Option<(String, ByEngine<Spans>, ByEngine<Spans>)>,
}

fn self_tests(oracles: &mut Oracles) -> Result<()> {
    let correct = r"\A(?:[ab]|界|aa)\z";
    let has_lean = oracles.lean.is_some();
    let dfa_patterns = if has_lean {
        [correct, correct, r"\A[ab]\z"]
    } else {
        [correct, r"\A[ab]\z", r"\A[ab]\z"]
    };
    let planted = Compiled::new(oracles, dfa_patterns)?;
    let wit = planted.language().witness.expect("planted DFA difference");
    let expected_dfa = if has_lean { [true, true, false] } else { [true, false, false] };
    assert_eq!(wit, ("aa".into(), expected_dfa));
    planted.verify_language(oracles, &wit)?;
    let (input, [go, rust, lean]) = wit;
    if has_lean {
        println!("DFA planted bug: {input:?} -> Go {go}, Rust {rust}, Lean {lean} (shortest UTF-8 bytes)");
    } else {
        println!("DFA planted bug: {input:?} -> Go {go}, Rust {rust} (shortest UTF-8 bytes)");
    }

    let pike_patterns = if has_lean {
        [r"(a+)", r"(a+)", r"(a+?)"]
    } else {
        [r"(a+)", r"(a+?)", r"(a+?)"]
    };
    let planted = Compiled::new(oracles, pike_patterns)?;
    assert!(planted.language().witness.is_none());
    let (_, evidence) = planted.captures(oracles, CURATED_K)?;
    assert_eq!(evidence.model_drift, 0, "{:?}", evidence.first_drift);
    let (input, [go, rust, lean]) = evidence.first_diff.expect("planted PikeVM difference");
    assert_eq!(input, "aa");
    let greedy = vec![vec![0, 2, 0, 2]];
    let lazy = vec![vec![0, 1, 0, 1], vec![1, 2, 1, 2]];
    assert_eq!(go, greedy);
    if has_lean {
        assert_eq!(rust, greedy);
        assert_eq!(lean, lazy);
        println!("PikeVM planted bug: {input:?} -> Go {go:?}, Rust {rust:?}, Lean {lean:?} (shortest scalar depth)");
    } else {
        assert_eq!(rust, lazy);
        println!("PikeVM planted bug: {input:?} -> Go {go:?}, Rust {rust:?} (shortest scalar depth)");
    }
    Ok(())
}

fn options() -> Result<(Vec<String>, usize, std::path::PathBuf)> {
    let env = std::env::var_os("GO_REGEX_SYMBOLIC_ARGS").unwrap_or_default();
    let env = env.to_str().ok_or("GO_REGEX_SYMBOLIC_ARGS must be UTF-8")?;
    let mut args = env
        .split_whitespace()
        .map(str::to_owned)
        .chain(std::env::args().skip(1));
    let mut patterns = Vec::new();
    let mut random = None;
    let mut feedback = None;
    while let Some(arg) = args.next() {
        if arg == "--feedback-file" {
            feedback = Some(args.next().ok_or("--feedback-file requires a path")?.into());
        } else if let Some(path) = arg.strip_prefix("--feedback-file=") {
            feedback = Some(path.into());
        } else if arg == "--random" {
            random = Some(args.next().ok_or("--random requires a count")?.parse()?);
        } else if let Some(n) = arg.strip_prefix("--random=") {
            random = Some(n.parse()?);
        } else if arg == "--" {
            patterns.extend(args);
            break;
        } else {
            patterns.push(arg);
        }
    }
    let random = random.unwrap_or(if patterns.is_empty() { DEFAULT_RANDOM } else { 0 });
    Ok((patterns, random, feedback.unwrap_or_else(|| corpus::DEFAULT_FEEDBACK_FILE.into())))
}

/// Whether Go accepts `pattern`, probed on a disposable go-prog-dump server (it exits on a rejected pattern).
fn go_accepts(probe: &mut Option<Oracle>, pattern: &str) -> Result<bool> {
    let oracle = match probe {
        Some(oracle) => oracle,
        None => probe.insert(Oracle::go()?),
    };
    if oracle.request::<WireProgram>("prog", Some(pattern), &[]).is_ok() {
        return Ok(true);
    }
    *probe = None;
    Ok(false)
}

fn witness(pattern: &str, input: &str, note: String) -> corpus::FeedbackEntry {
    corpus::FeedbackEntry {
        pattern: pattern.to_owned(),
        input: input.to_owned(),
        replacement: String::new(),
        kind: "semantic".into(),
        origin: "symbolic-equiv".into(),
        note,
    }
}

#[derive(Default)]
struct Stats {
    patterns: usize,
    minterms: usize,
    product_states: usize,
    language_diffs: usize,
    pike_cases: usize,
    pike_pruned: usize,
    capture_diff_patterns: usize,
    capture_diff_cases: usize,
    model_drift: usize,
    /// Synthesized disagreement witnesses, appended to the feedback corpus.
    witnesses: Vec<corpus::FeedbackEntry>,
}

impl Stats {
    fn check_pattern(&mut self, oracles: &mut Oracles, pattern: &str, k: usize) -> Result<()> {
        let compiled = Compiled::new(oracles, [pattern; 3])?;
        self.check_compiled(oracles, pattern, &compiled, k)
    }

    fn check_compiled(&mut self, oracles: &mut Oracles, pattern: &str, compiled: &Compiled<'_>, k: usize) -> Result<()> {
        self.patterns += 1;
        self.minterms += compiled.alphabet.len();
        let run = compiled.language();
        self.product_states += run.states;
        if let Some(wit) = run.witness {
            compiled.verify_language(oracles, &wit)?;
            self.language_diffs += 1;
            let (input, [go, rust, lean]) = wit;
            println!("DFA witness: {pattern:?}, {input:?} -> Go {go}, Rust {rust}, Lean {lean}");
            let note = format!("product-DFA witness: is_match Go {go}, Rust {rust}, Lean {lean}");
            self.witnesses.push(witness(pattern, &input, note));
        }
        let (search, evidence) = compiled.captures(oracles, k)?;
        self.pike_cases += search.checked;
        self.pike_pruned += search.pruned;
        self.capture_diff_cases += evidence.diffs;
        if let Some((input, [go, rust, lean])) = evidence.first_diff {
            self.capture_diff_patterns += 1;
            println!(
                "PikeVM witness ({} probes): {pattern:?}, {input:?} -> Go {go:?}, Rust {rust:?}, Lean {lean:?}",
                evidence.diffs
            );
            let note = format!("bounded PikeVM k={k} witness: captures Go {go:?}, Rust {rust:?}, Lean {lean:?}");
            self.witnesses.push(witness(pattern, &input, note));
        }
        self.model_drift += evidence.model_drift;
        if let Some((input, modeled, actual)) = evidence.first_drift {
            println!(
                "PikeVM model drift ({} probes): {pattern:?}, {input:?} -> modeled {modeled:?}, native {actual:?}",
                evidence.model_drift
            );
        }
        Ok(())
    }

    fn report(&self, corpus: &str, k: usize) {
        println!("{corpus} patterns checked: {}", self.patterns);
        println!(
            "{corpus} minterms: {} total, {:.4} average",
            self.minterms,
            self.minterms as f64 / self.patterns as f64
        );
        println!(
            "{corpus} DFA: {} product states; {} equivalent; {} patterns with a witness",
            self.product_states,
            self.patterns - self.language_diffs,
            self.language_diffs
        );
        println!(
            "{corpus} PikeVM k={k}: {} representative inputs checked natively; {} equivalent successor configurations pruned",
            self.pike_cases, self.pike_pruned
        );
        println!(
            "{corpus} PikeVM: {} patterns / {} probes with differences; {} model disagreements",
            self.capture_diff_patterns, self.capture_diff_cases, self.model_drift
        );
    }

    fn has_diffs(&self) -> bool {
        self.language_diffs != 0 || self.capture_diff_patterns != 0 || self.model_drift != 0
    }
}

fn main() -> Result<()> {
    let (explicit, random, feedback_path) = options()?;
    let mut feedback = corpus::Feedback::load(feedback_path)?;
    let patterns: Vec<_> = if explicit.is_empty() {
        corpus::PATTERNS.to_vec()
    } else {
        explicit.iter().map(String::as_str).collect()
    };
    let mut oracles = Oracles {
        go: Oracle::go()?,
        lean: Oracle::lean().ok(),
    };
    let unicode: UnicodeInfo = oracles.go.request("unicode", None, &[])?;
    if oracles.lean.is_some() {
        println!(
            "Go {} (Unicode {}); comparing Go, Rust and Lean bytecode",
            unicode.go, unicode.unicode
        );
    } else {
        println!(
            "Go {} (Unicode {}); comparing Go and Rust bytecode (Lean oracle not built)",
            unicode.go, unicode.unicode
        );
    }
    self_tests(&mut oracles)?;

    let unicode_version_matches = unicode.unicode == "17.0.0";
    let unicode_sensitive = |pat: &str| !pat.is_ascii() || pat.contains("\\p") || pat.contains("\\P") || pat.contains("\\x{");
    let mut curated = Stats::default();
    let mut curated_unicode_skipped = 0usize;
    for pattern in &patterns {
        if !unicode_version_matches && unicode_sensitive(pattern) {
            curated_unicode_skipped += 1;
            continue;
        }
        curated.check_pattern(&mut oracles, pattern, CURATED_K)?;
    }
    if curated_unicode_skipped != 0 {
        println!(
            "Note: Go reports Unicode {} (lib/go-regex targets 17.0.0); skipped {curated_unicode_skipped} Unicode-sensitive curated patterns",
            unicode.unicode
        );
    }
    curated.report(if explicit.is_empty() { "Curated" } else { "Explicit" }, CURATED_K);

    // Every pattern any verifier fed back that Go, Rust and Lean all accept joins the product-DFA and PikeVM check.
    let mut ingested = Stats::default();
    let feedback_patterns = feedback.patterns();
    let mut already_checked = 0;
    let mut skipped = Vec::new();
    let mut probe = None;
    for pattern in &feedback_patterns {
        if patterns.contains(&pattern.as_str()) {
            already_checked += 1;
        } else if !unicode_version_matches && unicode_sensitive(pattern) {
            skipped.push((pattern, format!("Unicode {} != 17.0.0", unicode.unicode)));
        } else if Regex::new(pattern).is_err() || compile_bytecode(pattern).is_err() || !go_accepts(&mut probe, pattern)? {
            skipped.push((pattern, "rejected by Go or go-regex".to_owned()));
        } else {
            match Compiled::new(&mut oracles, [pattern.as_str(); 3]) {
                Ok(compiled) => ingested.check_compiled(&mut oracles, pattern, &compiled, FEEDBACK_K)?,
                Err(err) => skipped.push((pattern, err.to_string())),
            }
        }
    }
    println!(
        "Feedback corpus {}: {} entries, {} distinct patterns; {} ingested, {already_checked} already checked above, {} \
         skipped (not valid in Go, Rust and Lean)",
        feedback.path.display(),
        feedback.entries.len(),
        feedback_patterns.len(),
        ingested.patterns,
        skipped.len(),
    );
    for (pattern, reason) in &skipped {
        println!("  skipped {pattern:?}: {reason}");
    }
    if ingested.patterns != 0 {
        ingested.report("Feedback", FEEDBACK_K);
    }

    let mut generated = Stats::default();
    if random != 0 {
        println!("Generated pattern seed: {:#018x}", generate::SEED);
        let mut generator = generate::Generator::new();
        let mut seen: HashSet<_> = patterns.into_iter().map(str::to_owned).collect();
        while generated.patterns < random {
            let pattern = generator.pattern();
            if !seen.contains(&pattern) && (unicode_version_matches || !unicode_sensitive(&pattern)) {
                generated.check_pattern(&mut oracles, &pattern, GENERATED_K)?;
                seen.insert(pattern);
            }
        }
        generated.report("Generated", GENERATED_K);
    }
    println!("Patterns checked: {}", curated.patterns + ingested.patterns + generated.patterns);
    let mut appended = 0;
    for entry in [&mut curated, &mut ingested, &mut generated].into_iter().flat_map(|stats| std::mem::take(&mut stats.witnesses)) {
        appended += usize::from(feedback.record(entry)?);
    }
    println!(
        "Feedback corpus: {appended} new symbolic witnesses appended ({} entries in {})",
        feedback.entries.len(),
        feedback.path.display(),
    );
    if curated.has_diffs() || ingested.has_diffs() || generated.has_diffs() {
        return Err("Go, Rust and Lean symbolic equivalence failed".into());
    }
    Ok(())
}
