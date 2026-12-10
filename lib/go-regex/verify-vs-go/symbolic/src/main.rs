mod alphabet;

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use alphabet::{contains, minterms, Context, Ranges, Symbol};
use go_regex::{ErrorKind, Limits, Regex};
use serde::{Deserialize, Serialize};

// Import the direct-rune compiler without adding a bytecode API to go-regex.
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

type Pc = usize;
type Error = String;

const BEGIN_LINE: u32 = 1 << 0;
const END_LINE: u32 = 1 << 1;
const BEGIN_TEXT: u32 = 1 << 2;
const END_TEXT: u32 = 1 << 3;
const WORD_BOUNDARY: u32 = 1 << 4;
const NON_WORD_BOUNDARY: u32 = 1 << 5;

// Called by the direct-rune compiler sources included above.
fn error(kind: ErrorKind, message: impl Into<String>, start: usize, end: usize) -> Error {
    format!("{kind:?}: {} (at {start}..{end})", message.into())
}

fn assertions(prev: Context, next: Context) -> u32 {
    let mut mask = match prev {
        Context::Edge => BEGIN_TEXT | BEGIN_LINE,
        Context::Newline => BEGIN_LINE,
        _ => 0,
    };
    mask |= match next {
        Context::Edge => END_TEXT | END_LINE,
        Context::Newline => END_LINE,
        _ => 0,
    };
    mask | if (prev == Context::Word) != (next == Context::Word) {
        WORD_BOUNDARY
    } else {
        NON_WORD_BOUNDARY
    }
}

enum Inst<S> {
    Split([Pc; 2]),
    Jump(Pc),
    Capture { next: Pc },
    Assert { mask: u32, next: Pc },
    Match,
    Fail,
    Rune { set: S, next: Pc },
}

struct Program<S = Vec<bool>> {
    inst: Vec<Inst<S>>,
    start: Pc,
}

impl Program<Ranges> {
    fn predicates(&self) -> Vec<Ranges> {
        let mut out = Vec::new();
        for i in &self.inst {
            if let Inst::Rune { set, .. } = i {
                out.push(set.clone());
            }
        }
        out
    }

    fn lower(&self, symbols: &[Symbol]) -> Program<Vec<bool>> {
        let inst = self
            .inst
            .iter()
            .map(|i| match i {
                Inst::Split(b) => Inst::Split(*b),
                Inst::Jump(n) => Inst::Jump(*n),
                Inst::Capture { next } => Inst::Capture { next: *next },
                Inst::Assert { mask, next } => Inst::Assert { mask: *mask, next: *next },
                Inst::Match => Inst::Match,
                Inst::Fail => Inst::Fail,
                Inst::Rune { set, next } => Inst::Rune {
                    set: symbols.iter().map(|s| contains(set, s.ch)).collect(),
                    next: *next,
                },
            })
            .collect();
        Program { inst, start: self.start }
    }
}

// Project the direct-rune bytecode onto the harness's own instruction set (Thompson-style, one rune set per step).
impl From<prog::Prog> for Program<Ranges> {
    fn from(native: prog::Prog) -> Self {
        let inst = native
            .insts
            .iter()
            .map(|&i| {
                let next = i.out() as Pc;
                let rune = |set| Inst::Rune { set, next };
                match i.op() {
                    prog::InstOp::Alt => Inst::Split([next, i.arg() as Pc]),
                    prog::InstOp::Capture => Inst::Capture { next },
                    prog::InstOp::EmptyWidth => Inst::Assert { mask: i.arg(), next },
                    prog::InstOp::Match => Inst::Match,
                    prog::InstOp::Fail => Inst::Fail,
                    prog::InstOp::Nop => Inst::Jump(next),
                    prog::InstOp::Rune => rune(range_pairs(i.runes(&native.runes))),
                    prog::InstOp::Rune1 => rune(vec![(i.arg(), i.arg())]),
                    prog::InstOp::RuneFold => rune(singletons(i.fold_runes())),
                    prog::InstOp::RuneAny => rune(vec![(0, char::MAX as u32)]),
                    prog::InstOp::RuneAnyNotNL => rune(vec![(0, 9), (11, char::MAX as u32)]),
                }
            })
            .collect();
        Self { inst, start: native.start as Pc }
    }
}

// Go's program export, decoded into the same instruction set.
#[derive(Deserialize)]
#[allow(clippy::enum_variant_names)]
enum WireOp {
    InstAlt,
    InstAltMatch,
    InstCapture,
    InstEmptyWidth,
    InstMatch,
    InstFail,
    InstNop,
    InstRune,
    InstRune1,
    InstRuneAny,
    InstRuneAnyNotNL,
}

#[derive(Deserialize)]
struct WireInst {
    op: WireOp,
    out: Pc,
    out1: Option<Pc>,
    arg: u32,
    rune: Option<Vec<u32>>,
    #[serde(default)]
    fold: Vec<u32>,
}

#[derive(Deserialize)]
struct WireProgram {
    start: Pc,
    inst: Vec<WireInst>,
}

fn singletons(iter: impl IntoIterator<Item = u32>) -> Ranges {
    let mut v: Vec<u32> = iter.into_iter().collect();
    v.sort_unstable();
    v.dedup();
    v.into_iter().map(|r| (r, r)).collect()
}

fn range_pairs(pairs: &[u32]) -> Ranges {
    pairs.chunks_exact(2).map(|c| (c[0], c[1])).collect()
}

impl From<WireProgram> for Program<Ranges> {
    fn from(program: WireProgram) -> Self {
        let inst = program
            .inst
            .into_iter()
            .map(|i| {
                let next = i.out;
                match i.op {
                    WireOp::InstAlt | WireOp::InstAltMatch => Inst::Split([next, i.out1.unwrap_or(i.arg as Pc)]),
                    WireOp::InstCapture => Inst::Capture { next },
                    WireOp::InstEmptyWidth => Inst::Assert { mask: i.arg, next },
                    WireOp::InstMatch => Inst::Match,
                    WireOp::InstFail => Inst::Fail,
                    WireOp::InstNop => Inst::Jump(next),
                    WireOp::InstRuneAny => Inst::Rune { set: vec![(0, 0x10FFFF)], next },
                    WireOp::InstRuneAnyNotNL => Inst::Rune { set: vec![(0, 9), (11, 0x10FFFF)], next },
                    WireOp::InstRune | WireOp::InstRune1 => {
                        let set = match i.rune.as_deref().unwrap_or_default() {
                            [rune] => singletons(std::iter::once(*rune).chain(i.fold)),
                            pairs => range_pairs(pairs),
                        };
                        Inst::Rune { set, next }
                    }
                }
            })
            .collect();
        Self { inst, start: program.start }
    }
}

// Wrap program for unanchored search: (?s:.*?)<prog>
fn unanchored(mut p: Program<Vec<bool>>, n_syms: usize) -> Program<Vec<bool>> {
    let any_pc = p.inst.len();
    let split_pc = any_pc + 1;
    p.inst.push(Inst::Rune { set: vec![true; n_syms], next: split_pc });
    p.inst.push(Inst::Split([p.start, any_pc]));
    p.start = split_pc;
    p
}

fn eps_closure(p: &Program<Vec<bool>>, roots: &[Pc], mask: u32) -> (Vec<Pc>, bool) {
    let mut seen = vec![false; p.inst.len()];
    let mut stack: Vec<Pc> = roots.to_vec();
    let mut out = Vec::new();
    let mut matched = false;
    while let Some(pc) = stack.pop() {
        if seen[pc] {
            continue;
        }
        seen[pc] = true;
        match &p.inst[pc] {
            Inst::Split([a, b]) => {
                stack.push(*b);
                stack.push(*a);
            }
            Inst::Jump(n) | Inst::Capture { next: n } => stack.push(*n),
            Inst::Assert { mask: m, next } => {
                if (mask & m) == *m {
                    stack.push(*next);
                }
            }
            Inst::Match => matched = true,
            Inst::Fail => {}
            Inst::Rune { .. } => out.push(pc),
        }
    }
    out.sort_unstable();
    (out, matched)
}

fn step_sym(p: &Program<Vec<bool>>, states: &[Pc], sym_idx: usize) -> Vec<Pc> {
    let mut next = Vec::new();
    for &pc in states {
        if let Inst::Rune { set, next: n } = &p.inst[pc] {
            if set[sym_idx] {
                next.push(*n);
            }
        }
    }
    next
}

// Dijkstra product-DFA symmetric_difference over all infinite UTF-8 strings!
// Returns Ok(None) if languages are PROVEN EQUAL for all UTF-8 strings,
// or Ok(Some((witness, go_model_match, rust_model_match))) for the shortest-byte witness.
fn symmetric_difference(
    go_p: &Program<Vec<bool>>,
    rust_p: &Program<Vec<bool>>,
    symbols: &[Symbol],
    state_budget: usize,
) -> Result<Option<(String, bool, bool)>, String> {
    type State = (Context, Vec<Pc>, Vec<Pc>);
    let init: State = (Context::Edge, vec![go_p.start], vec![rust_p.start]);

    // Check empty string (prev=Edge, next=Edge)
    let end_mask = assertions(Context::Edge, Context::Edge);
    let (_, gm0) = eps_closure(go_p, &init.1, end_mask);
    let (_, rm0) = eps_closure(rust_p, &init.2, end_mask);
    if gm0 != rm0 {
        return Ok(Some((String::new(), gm0, rm0)));
    }

    let mut visited: HashSet<State> = HashSet::new();
    let mut parent: HashMap<State, (Option<State>, Option<char>)> = HashMap::new();
    let mut states_arena: Vec<State> = vec![init.clone()];
    let mut heap: BinaryHeap<Reverse<(usize, usize)>> = BinaryHeap::new();

    parent.insert(init, (None, None));
    heap.push(Reverse((0, 0)));

    while let Some(Reverse((cost, sid))) = heap.pop() {
        let st = states_arena[sid].clone();
        if !visited.insert(st.clone()) {
            continue;
        }
        if visited.len() > state_budget {
            return Err("state budget exceeded".into());
        }
        let (prev_ctx, ref go_roots, ref rust_roots) = st;

        // Check end-of-text match at this state
        let eot_mask = assertions(prev_ctx, Context::Edge);
        let (_, gm) = eps_closure(go_p, go_roots, eot_mask);
        let (_, rm) = eps_closure(rust_p, rust_roots, eot_mask);
        if gm != rm {
            let mut chars = Vec::new();
            let mut cur = st;
            while let Some((Some(p), Some(ch))) = parent.get(&cur).cloned() {
                chars.push(ch);
                cur = p;
            }
            chars.reverse();
            return Ok(Some((chars.into_iter().collect(), gm, rm)));
        }

        // Transition on each minterm symbol
        for (idx, sym) in symbols.iter().enumerate() {
            let mask = assertions(prev_ctx, sym.context);
            let (g_cl, _) = eps_closure(go_p, go_roots, mask);
            let (r_cl, _) = eps_closure(rust_p, rust_roots, mask);
            let g_next = step_sym(go_p, &g_cl, idx);
            let r_next = step_sym(rust_p, &r_cl, idx);
            let next_st: State = (sym.context, g_next, r_next);
            if !visited.contains(&next_st) {
                let next_cost = cost + sym.ch.len_utf8();
                parent.entry(next_st.clone()).or_insert((Some(st.clone()), Some(sym.ch)));
                let next_id = states_arena.len();
                states_arena.push(next_st);
                heap.push(Reverse((next_cost, next_id)));
            }
        }
    }
    Ok(None)
}

// Native model: the direct-rune compiler's own bytecode for the pattern, with no HIR translation.
fn compile_native(pattern: &str) -> Result<prog::Prog, Error> {
    // The production literal fast path stores only a prefix, not rune instructions.
    let limits = Limits::default();
    let parsed = syntax::parse_perl(pattern, limits)?;
    let (prog, _) = compile::compile(parsed, limits)?;
    Ok(prog)
}

#[derive(Serialize)]
struct GoReq<'a> {
    op: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pattern: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inputs: Option<&'a [&'a str]>,
}

// Reply to a prog request: either the exported program or Go's rejection of the pattern.
#[derive(Deserialize)]
#[serde(untagged)]
enum GoDumpReply {
    Rejected { error: String },
    Program(WireProgram),
}

#[derive(Deserialize)]
struct GoMatchItem {
    is_match: bool,
    #[serde(default)]
    captures: Option<Vec<Vec<i32>>>,
}

struct GoOracle {
    bin: String,
    stdin: std::process::ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
}

impl GoOracle {
    fn spawn(bin: &str) -> Self {
        let mut child = Command::new(bin)
            .arg("--serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn go-prog-dump-bin");
        Self {
            bin: bin.to_string(),
            stdin: child.stdin.take().unwrap(),
            stdout: BufReader::new(child.stdout.take().unwrap()),
        }
    }

    fn respawn(&mut self) {
        *self = Self::spawn(&self.bin);
    }

    fn send(&mut self, req: &str) {
        let sent = writeln!(self.stdin, "{req}").and_then(|()| self.stdin.flush());
        if sent.is_err() {
            self.respawn();
            writeln!(self.stdin, "{req}").unwrap();
            self.stdin.flush().unwrap();
        }
    }

    // Err means Go rejected the pattern; a dead or garbled pipe is a harness failure, not a verdict.
    fn dump(&mut self, pat: &str) -> Result<Program<Ranges>, String> {
        let req = serde_json::to_string(&GoReq { op: "prog", pattern: Some(pat), inputs: None }).unwrap();
        self.send(&req);
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read go-prog-dump reply");
        assert!(n > 0, "go-prog-dump exited without replying to {pat:?}");
        let reply = serde_json::from_str::<GoDumpReply>(&line)
            .unwrap_or_else(|e| panic!("undecodable go-prog-dump reply for {pat:?} ({e}): {line:?}"));
        match reply {
            GoDumpReply::Rejected { error } => Err(error),
            GoDumpReply::Program(wp) => Ok(Program::from(wp)),
        }
    }

    fn read_matches(&mut self) -> Vec<GoMatchItem> {
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("read go matches reply");
        serde_json::from_str(&line).expect("decode go matches reply")
    }

    fn is_match(&mut self, input: &str) -> bool {
        let inputs = [input];
        let req = serde_json::to_string(&GoReq { op: "matches", pattern: None, inputs: Some(&inputs) }).unwrap();
        self.send(&req);
        self.read_matches()[0].is_match
    }

    fn matches_batch(&mut self, inputs: &[String]) -> Vec<GoMatchItem> {
        let refs: Vec<&str> = inputs.iter().map(|s| s.as_str()).collect();
        let req = serde_json::to_string(&GoReq { op: "matches", pattern: None, inputs: Some(&refs) }).unwrap();
        self.send(&req);
        self.read_matches()
    }
}

fn gen_minterm_strings(syms: &[Symbol], max_k: usize, max_count: usize) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut layer = vec![String::new()];
    for _ in 0..max_k {
        let mut next_layer = Vec::new();
        for prefix in &layer {
            for sym in syms {
                if out.len() >= max_count {
                    return out;
                }
                let mut s = prefix.clone();
                s.push(sym.ch);
                out.push(s.clone());
                next_layer.push(s);
            }
        }
        layer = next_layer;
    }
    out
}

fn rust_captures_all(re: &Regex, input: &str) -> Vec<Vec<i32>> {
    let slots = re.num_subexp() + 1;
    re.captures_iter(input)
        .map(|caps| {
            let mut row = Vec::with_capacity(slots * 2);
            for i in 0..slots {
                match caps.get(i) {
                    Some(m) => {
                        row.push(m.start() as i32);
                        row.push(m.end() as i32);
                    }
                    None => {
                        row.push(-1);
                        row.push(-1);
                    }
                }
            }
            row
        })
        .collect()
}

// The runner sends json.dumps(pattern) per line; output fields are JSON-escaped the same way.
fn json_string(s: &str) -> String {
    serde_json::to_string(s).expect("serialize string")
}

// JSON-escaped contents without the quotes, for free-text messages that may embed the pattern.
fn json_inner(s: &str) -> String {
    let quoted = json_string(s);
    quoted[1..quoted.len() - 1].to_owned()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let go_bin = args.get(1).expect("usage: symbolic-diff <go-prog-dump-bin> [--check-captures <k>]");
    let cap_k: usize = if args.get(2).map(|s| s.as_str()) == Some("--check-captures") {
        args.get(3).and_then(|s| s.parse().ok()).unwrap_or(3)
    } else {
        0
    };
    let mut go = GoOracle::spawn(go_bin);
    for line in std::io::stdin().lock().lines() {
        let line = line.expect("read pattern line");
        let pat: String = serde_json::from_str(&line)
            .unwrap_or_else(|e| panic!("stdin line is not a JSON string ({e}): {line:?}"));
        let field = json_string(&pat);
        let go_prog = go.dump(&pat);
        let rust_re = Regex::new(&pat);
        match (go_prog, rust_re) {
            (Ok(_), Err(e)) => {
                println!("COMPILE_DIFF\t{field}\tgo=OK\tlib/go-regex=ERR({})", json_inner(&e.to_string()));
            }
            (Err(e), Ok(_)) => {
                println!("COMPILE_DIFF\t{field}\tgo=ERR({})\tlib/go-regex=OK", json_inner(&e));
            }
            (Err(_), Err(_)) => {
                println!("BOTH_ERR\t{field}");
            }
            (Ok(gp), Ok(re)) => {
                let native = match compile_native(&pat) {
                    Ok(p) => p,
                    Err(e) => {
                        println!("MODEL_ERR\t{field}\tnative_compile={}", json_inner(&e));
                        continue;
                    }
                };
                let rp = Program::<Ranges>::from(native);
                let mut preds = gp.predicates();
                preds.extend(rp.predicates());
                let syms = minterms(preds);
                let go_u = unanchored(gp.lower(&syms), syms.len());
                let rust_u = unanchored(rp.lower(&syms), syms.len());
                match symmetric_difference(&go_u, &rust_u, &syms, 50_000) {
                    Ok(None) => {
                        if cap_k > 0 {
                            let probes = gen_minterm_strings(&syms, cap_k, 300);
                            let go_items = go.matches_batch(&probes);
                            let mut cap_diff = None;
                            for (inp, gi) in probes.iter().zip(go_items.iter()) {
                                let rc = rust_captures_all(&re, inp);
                                let gc = gi.captures.as_deref().unwrap_or(&[]);
                                if gc != rc.as_slice() {
                                    cap_diff = Some((inp.clone(), gc.to_vec(), rc));
                                }
                            }
                            if let Some((w, gc, rc)) = cap_diff {
                                let cps: Vec<String> = w.chars().map(|c| format!("U+{:04X}", c as u32)).collect();
                                println!("CAPTURE_DIFF\t{field}\twitness={}\tgo={gc:?}\tlib/go-regex={rc:?}", cps.join(","));
                            } else {
                                println!("BOUNDED_EQ\t{field}\tcaptures_checked={}", probes.len());
                            }
                        } else {
                            println!("PROVEN_EQ\t{field}");
                        }
                    }
                    Ok(Some((witness, gm, rm))) => {
                        let nat_go = go.is_match(&witness);
                        let nat_rust = re.is_match(&witness);
                        let cps: Vec<String> = witness.chars().map(|c| format!("U+{:04X}", c as u32)).collect();
                        if nat_go != nat_rust {
                            println!(
                                "WITNESS_CONFIRMED\t{field}\twitness={}\tgo={nat_go}\tlib/go-regex={nat_rust}",
                                cps.join(",")
                            );
                        } else {
                            println!(
                                "MODEL_DRIFT\t{field}\twitness={}\tmodel=({gm},{rm})\tnative=({nat_go},{nat_rust})",
                                cps.join(",")
                            );
                        }
                    }
                    Err(e) => {
                        println!("BUDGET\t{field}\t{}", json_inner(&e));
                    }
                }
            }
        }
    }
}
