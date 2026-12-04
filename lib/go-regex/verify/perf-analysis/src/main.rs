use std::{
    ops::Range,
    process::{Command, Stdio},
};

use go_regex::{ErrorKind, Limits, Regex};

mod fixtures;
mod measure;
mod rss;

// Include the private compiler stages without exposing them in the library API.
#[rustfmt::skip]
#[path = "../../../src/compile.rs"]
mod compile;
#[allow(dead_code)] // The benchmark links the matcher separately through go-regex.
#[rustfmt::skip]
#[path = "../../../src/prog.rs"]
mod prog;
#[rustfmt::skip]
#[path = "../../../src/syntax.rs"]
mod syntax;
#[allow(dead_code)] // The benchmark links replacement separately through go-regex.
#[rustfmt::skip]
#[path = "../../../src/unicode_tables.rs"]
mod unicode_tables;

use self::fixtures::{Case, Haystacks};
use self::measure::{Alloc, hot, row, stage};

const GO_DRIVER: &str = "./go-bench";

#[global_allocator]
static ALLOCATOR: measure::Allocator = measure::Allocator;

// The private error constructor is unavailable here. Use the same error payload.
type Error = (ErrorKind, String, Option<Range<usize>>);

fn error(kind: ErrorKind, message: impl Into<String>, start: usize, end: usize) -> Error {
    (kind, message.into(), Some(start..end))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct GoRow {
    phase: String,
    #[serde(rename = "CPU")]
    cpu: u64,
    ops: usize,
    allocs: Alloc,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct GoResult {
    rows: Vec<GoRow>,
    #[serde(rename = "Match")]
    matched: Vec<bool>,
    replacements: Vec<String>,
}

fn go_json<T: serde::de::DeserializeOwned>(exe: &str, args: &[&str], input: &impl serde::Serialize) -> T {
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("start Go benchmark {exe}: {err}"));
    serde_json::to_writer(child.stdin.take().unwrap(), input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "Go benchmark exited with {}", output.status);
    serde_json::from_slice(&output.stdout).unwrap()
}

fn run_stages(c: &Case<'_>, limits: Limits) {
    let stage_ops = c.compile_ops;
    let parse = || syntax::parse_perl(c.pattern, limits).unwrap();
    let simplify = |mut parsed: syntax::ParsedRegexp| {
        syntax::simplify(&mut parsed.regexp);
        parsed
    };
    let prog = if syntax::simple_literal(c.pattern, limits).is_some() {
        let (prog, _) = stage(
            c.name,
            "literal_compile",
            stage_ops,
            || (),
            |()| {
                let literal = syntax::simple_literal(c.pattern, limits).unwrap().unwrap();
                compile::literal(literal, c.pattern.len(), limits).unwrap()
            },
        );
        prog
    } else {
        stage(c.name, "parse_perl", stage_ops, || (), |()| parse());
        stage(c.name, "simplify", stage_ops, parse, simplify);
        let ((prog, _), _) = stage(
            c.name,
            "compile_bytecode",
            stage_ops,
            || simplify(parse()),
            |parsed| compile::compile(parsed, limits).unwrap(),
        );
        prog
    };
    println!(
        "# program\t{}\t{}\t{}\t{}",
        c.name,
        prog.insts.len(),
        prog.prefix.literal.len(),
        prog.one_pass.is_some(),
    );
}

fn run_case(c: &Case<'_>, go: GoResult, limits: Limits) {
    for r in &go.rows {
        row(c.name, "go", &r.phase, r.cpu, r.ops, r.allocs, r.ops);
    }
    let (re, cold) = stage(
        c.name,
        "compile",
        c.compile_ops,
        || (),
        |()| Regex::new(c.pattern).unwrap(),
    );
    let go_compile = go.rows.iter().find(|r| r.phase == "compile").unwrap();
    println!(
        "# cold_heap\t{}\t{}\t{}\t{:.2}",
        c.name,
        re.memory_usage(),
        cold.live_bytes,
        go_compile.allocs.live_bytes as f64 / go_compile.ops as f64,
    );
    run_stages(c, limits);

    assert_eq!(c.inputs.len(), go.matched.len());
    assert_eq!(c.inputs.len(), go.replacements.len());
    for (i, input) in c.inputs.iter().enumerate() {
        assert_eq!(re.is_match(input), go.matched[i], "{} match at input {i}", c.name);
        assert_eq!(
            re.replace_all(input, c.repl),
            go.replacements[i],
            "{} replacement at input {i}",
            c.name
        );
    }
    hot(c.name, "match", c.loops, &c.inputs, |h| re.is_match(h));
    hot(c.name, "replace", c.loops, &c.inputs, |h| re.replace_all(h, c.repl));
    if c.name == "adv_deep_nesting_200" {
        for (i, phase, literal_phase) in [
            (0, "replace_hit", "replace_literal_hit"),
            (1, "replace_miss", "replace_literal_miss"),
        ] {
            let inputs = &c.inputs[i..=i];
            assert_eq!(re.replace_all(inputs[0], "abc"), go.replacements[i]);
            hot(c.name, phase, c.loops, inputs, |h| re.replace_all(h, c.repl));
            hot(c.name, literal_phase, c.loops, inputs, |h| re.replace_all(h, "abc"));
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    if first.as_deref() == Some("rss") {
        rss::run(args);
        return;
    }
    let exe = first.as_deref().unwrap_or(GO_DRIVER);
    let haystacks = Haystacks::new();
    let mut cases = haystacks.cases();
    if let Some(name) = args.next() {
        cases.retain(|c| c.name == name);
        assert!(!cases.is_empty(), "unknown benchmark case: {name}");
    }
    let go: Vec<GoResult> = go_json(exe, &[], &cases);
    assert_eq!(go.len(), cases.len());
    let limits = Limits::default();
    println!(
        "# Rust positive-growth and gross request bytes differ for realloc; Go reports size-class TotalAlloc for both."
    );
    println!(
        "# Go hot CPU excludes GC; hot live heap is not measured. Rust destroys hot outputs within the timed loop."
    );
    println!("# compile_bytecode includes Prefix and OnePass analysis. Stage timings exclude setup.");
    println!("# program rows: case, instruction count, prefix bytes, OnePass present");
    println!(
        "# cold_heap rows: case, Rust memory_usage(), Rust live allocator bytes, Go post-GC heap bytes per regexp"
    );
    println!("# Rust memory_usage() excludes the Arc header; measured cold heap includes it.");
    println!("case\tvariant\tphase\tcpu_ns/op\talloc_growth_B/op\talloc_request_B/op\talloc_calls/op\tlive_delta_B/op");
    for (c, go) in cases.iter().zip(go) {
        run_case(c, go, limits);
    }
}
