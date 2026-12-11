use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use arbitrary::{Arbitrary, Unstructured};
use go_regex::{verify_tiers::Tier, GoReplacement, Regex};
use go_regex_fuzz::{oracle::{assert_baseline, eval_go, GoEval}, FuzzCase};

const TIERS: [Tier; 6] = [Tier::PrefilterLazyDfa, Tier::LazyDfaOnly, Tier::TinyCacheLazyDfa,
    Tier::BitState, Tier::OnePass, Tier::PikeOnly];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn pick<T: Copy>(&mut self, options: &[T]) -> T {
        options[self.next() as usize % options.len()]
    }

    fn case(&mut self, index: u64) -> FuzzCase {
        if index.is_multiple_of(2) {
            loop {
                let mut bytes = [0; 2048];
                for word in bytes.chunks_exact_mut(8) {
                    word.copy_from_slice(&self.next().to_le_bytes());
                }
                if let Ok(case) = FuzzCase::arbitrary(&mut Unstructured::new(&bytes)) {
                    return case;
                }
            }
        }
        if index % 32 == 3 {
            return FuzzCase {
                pattern: "(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)".into(),
                input: "abcdefghij".into(),
                replacement: "<$10|${10}>".into(),
            };
        }
        let (pattern, hit, miss) = self.pick(&[
            (r"ab[xy]+", "abxy", "abz"),
            (r"\A([ab]+)([cd]+)\z", "aaaccc", "ababab"),
            (r"(?P<x>a+?)(b|bb)", "aabb", "axa"),
            (r"(a|aa)*b", "aaab", "aaa"),
            (r"(?im:^K[ab]+$)", "\nKaa\n", "Kx"),
            (r"(界+)(é?)", "界界é", "é"),
            (r"\b([a-z]{1,4})\b", " a aaaaa bbbb ", "88"),
            (r"(0*)(x)?|_", "00x_0", "😀"),
            (r"foo([0-9]+)|bar([ab]+)", "_foo42barbb", "fooXbar77"),
            (r"\p{Greek}+(\d?)", "βα2", "\u{0301}"),
            (r"(?:ab|xy){2,5}?(c)?", "abxyabc", "axyy"),
        ]);
        let mut input = String::with_capacity(128);
        if index % 4 == 1 {
            for _ in 0..17 + (self.next() % 8) {
                input.push(self.pick(&['🦀', '𐌀', '😀']));
            }
        }
        for _ in 0..self.next() % 6 {
            input.push_str(self.pick(&[hit, miss, "\n", "☃", "ab", "ab\0", "99", " "]));
        }
        FuzzCase { pattern: pattern.into(), input, replacement: self.pick(&["$0", "[$1/${2}]", "<$x>", "$$", "", "X", "${missing}é$$"]).into() }
    }
}

fn run(budget: Duration, seed: u64) -> bool {
    assert_baseline();
    let mut rng = Rng(seed);
    let mut tuples = 0;
    let mut admitted = 0;
    let mut both_rejected = 0;
    let mut executed = [0; TIERS.len()];
    let mut long_executed = [0; TIERS.len()];
    let mut completed = [0; TIERS.len()];
    let mut panics = 0;
    let mut disagreements = 0;
    let start = Instant::now();
    while start.elapsed() < budget {
        let case = rng.case(tuples);
        tuples += 1;
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
            let FuzzCase { pattern, input, replacement } = &case;
            let go = eval_go(pattern, input, replacement);
            let re = Regex::new(pattern);
            let (re, is_match, first, spans, replaced) = match (re, go) {
                (Ok(re), GoEval::Ok { is_match, first, matches, replaced, num_subexp, subexp_names }) => {
                    admitted += 1;
                    if re.num_subexp() != num_subexp || re.subexp_names() != subexp_names {
                        disagreements += 1;
                        if disagreements <= 8 { eprintln!("capture metadata mismatch: {case:?}"); }
                    }
                    (re, is_match, first, matches, replaced)
                }
                (Err(_), GoEval::Err(_)) => { both_rejected += 1; return; }
                (Ok(_), GoEval::Err(err)) => {
                    disagreements += 1;
                    if disagreements <= 8 { eprintln!("only Go rejected: {case:?}: {err}"); }
                    return;
                }
                (Err(err), GoEval::Ok { .. }) => {
                    disagreements += 1;
                    if disagreements <= 8 { eprintln!("only Rust rejected: {case:?}: {err}"); }
                    return;
                }
            };
            if re.replace_all(input, replacement) != replaced {
                disagreements += 1;
                if disagreements <= 8 { eprintln!("public ReplaceAllString mismatch: {case:?}"); }
            }
            for (i, tier) in TIERS.into_iter().enumerate() {
                let (matched, match_report) = re.is_match_with_tier_report(input, tier);
                let (found, find_report) = re.find_with_tier_report(input, tier);
                let found = found.map(|m| (m.start() as i32, m.end() as i32));
                if match_report.executed_tier == tier && find_report.executed_tier == tier {
                    executed[i] += 1;
                    long_executed[i] += u64::from(input.len() > 64);
                }
                let mut template = GoReplacement::new(replacement);
                let mut output = String::with_capacity(input.len());
                let mut last = 0;
                let mut matches = re.captures_iter_with_tier(input, tier);
                let equal_spans = spans.iter().all(|expected| {
                    let Some(captures) = matches.next() else { return false; };
                    let whole = captures.get_match();
                    output.push_str(&input[last..whole.start()]);
                    template.replace_append(&captures, &mut output);
                    last = whole.end();
                    let actual = captures.iter().flat_map(|cap| cap.map_or([-1, -1], |m| [m.start() as i32, m.end() as i32]));
                    actual.eq(expected.iter().copied())
                }) && matches.next().is_none();
                output.push_str(&input[last..]);
                completed[i] += 1;
            if matched != is_match || found != first || !equal_spans || output != replaced {
                    disagreements += 1;
                    if disagreements <= 8 {
                        eprintln!("{tier:?} mismatch: {case:?}; match: Rust {matched}, Go {is_match}; first: Rust {found:?}, Go {first:?}; captures equal: {equal_spans}; replacement: Rust {output:?}, Go {replaced:?}");
                    }
                }
            }
        })) {
            disagreements += 1;
            panics += 1;
            if panics <= 8 {
                let message = payload.downcast_ref::<String>().map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied()).unwrap_or("non-string panic");
                eprintln!("Rust panic at tuple {tuples} (seed {seed}): {case:?}: {message}");
            }
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    let checks = completed.iter().sum::<u64>();
    println!("Go go1.26.11 (Unicode 15.0.0), seed={seed}: tuples={tuples} admitted={admitted} both_rejected={both_rejected} elapsed={elapsed:.6}s tuples/sec={:.3} tier_evals={checks} tier_evals/sec={:.3} disagreements={disagreements} panics={panics}", tuples as f64 / elapsed, checks as f64 / elapsed);
    for (i, tier) in TIERS.into_iter().enumerate() {
        println!("{tier:?}: attempted={admitted} completed={} executed={} executed_gt_64_bytes={} fallback={}", completed[i], executed[i], long_executed[i], completed[i].saturating_sub(executed[i]));
    }
    let covered = !executed.contains(&0) && long_executed[1] != 0 && long_executed[2] != 0;
    if !covered { eprintln!("missing required actual tier execution"); }
    disagreements == 0 && covered
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: go_diff_soak --fuzz-seconds SECONDS [--seed SEED]";
    if args.next().as_deref() != Some("--fuzz-seconds") { return Err(usage.into()); }
    let seconds = args.next().ok_or(usage)?.parse()?;
    let seed = match args.next().as_deref() {
        None => 1,
        Some("--seed") => args.next().ok_or(usage)?.parse()?,
        _ => return Err(usage.into()),
    };
    if seconds == 0 || seed == 0 || args.next().is_some() { return Err(usage.into()); }
    if !run(Duration::from_secs(seconds), seed) { std::process::exit(1); }
    Ok(())
}
