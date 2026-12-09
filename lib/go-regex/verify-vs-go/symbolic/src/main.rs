mod alphabet;

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use alphabet::{contains, minterms, Context, Ranges, Symbol};
use regex_syntax::hir::{Hir, HirKind, Look};
use serde::{Deserialize, Serialize};

type Pc = usize;

const BEGIN_LINE: u32 = 1 << 0;
const END_LINE: u32 = 1 << 1;
const BEGIN_TEXT: u32 = 1 << 2;
const END_TEXT: u32 = 1 << 3;
const WORD_BOUNDARY: u32 = 1 << 4;
const NON_WORD_BOUNDARY: u32 = 1 << 5;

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

// Lower regex-syntax 0.8.12 Hir -> Program<Ranges> (Thompson construction)
struct HirCompiler {
    inst: Vec<Inst<Ranges>>,
}

impl HirCompiler {
    fn compile(hir: &Hir) -> Result<Program<Ranges>, String> {
        let mut c = Self { inst: Vec::new() };
        let (start, exits) = c.emit(hir)?;
        let match_pc = c.push(Inst::Match);
        c.patch(&exits, match_pc);
        Ok(Program { inst: c.inst, start })
    }

    fn push(&mut self, i: Inst<Ranges>) -> Pc {
        let pc = self.inst.len();
        self.inst.push(i);
        pc
    }

    fn patch(&mut self, exits: &[(Pc, usize)], target: Pc) {
        for &(pc, slot) in exits {
            match &mut self.inst[pc] {
                Inst::Split(b) => b[slot] = target,
                Inst::Jump(n) | Inst::Capture { next: n } | Inst::Assert { next: n, .. } | Inst::Rune { next: n, .. } => {
                    *n = target;
                }
                Inst::Match | Inst::Fail => {}
            }
        }
    }

    fn emit(&mut self, hir: &Hir) -> Result<(Pc, Vec<(Pc, usize)>), String> {
        match hir.kind() {
            HirKind::Empty => {
                let pc = self.push(Inst::Jump(0));
                Ok((pc, vec![(pc, 0)]))
            }
            HirKind::Literal(lit) => {
                let s = std::str::from_utf8(&lit.0).map_err(|_| "non-utf8 literal in Hir")?;
                let mut chars = s.chars();
                let Some(first) = chars.next() else {
                    let pc = self.push(Inst::Jump(0));
                    return Ok((pc, vec![(pc, 0)]));
                };
                let start = self.push(Inst::Rune { set: vec![(first as u32, first as u32)], next: 0 });
                let mut prev = vec![(start, 0)];
                for ch in chars {
                    let pc = self.push(Inst::Rune { set: vec![(ch as u32, ch as u32)], next: 0 });
                    self.patch(&prev, pc);
                    prev = vec![(pc, 0)];
                }
                Ok((start, prev))
            }
            HirKind::Class(cls) => match cls {
                regex_syntax::hir::Class::Unicode(u) => {
                    let set: Ranges = u.iter().map(|r| (r.start() as u32, r.end() as u32)).collect();
                    if set.is_empty() {
                        let pc = self.push(Inst::Fail);
                        Ok((pc, vec![]))
                    } else {
                        let pc = self.push(Inst::Rune { set, next: 0 });
                        Ok((pc, vec![(pc, 0)]))
                    }
                }
                regex_syntax::hir::Class::Bytes(b) => {
                    let set: Ranges = b.iter().map(|r| (r.start() as u32, r.end() as u32)).collect();
                    if set.is_empty() {
                        let pc = self.push(Inst::Fail);
                        Ok((pc, vec![]))
                    } else if set.iter().all(|&(_, hi)| hi <= 0x7F) {
                        let pc = self.push(Inst::Rune { set, next: 0 });
                        Ok((pc, vec![(pc, 0)]))
                    } else {
                        Err("non-ascii byte class".into())
                    }
                }
            },
            HirKind::Look(look) => {
                let mask = match look {
                    Look::Start => BEGIN_TEXT,
                    Look::End => END_TEXT,
                    Look::StartLF => BEGIN_LINE,
                    Look::EndLF => END_LINE,
                    Look::WordAscii => WORD_BOUNDARY,
                    Look::WordAsciiNegate => NON_WORD_BOUNDARY,
                    other => return Err(format!("unsupported look: {other:?}")),
                };
                let pc = self.push(Inst::Assert { mask, next: 0 });
                Ok((pc, vec![(pc, 0)]))
            }
            HirKind::Capture(cap) => {
                let open = self.push(Inst::Capture { next: 0 });
                let (sub_s, sub_e) = self.emit(&cap.sub)?;
                self.patch(&[(open, 0)], sub_s);
                let close = self.push(Inst::Capture { next: 0 });
                self.patch(&sub_e, close);
                Ok((open, vec![(close, 0)]))
            }
            HirKind::Concat(subs) => {
                let mut iter = subs.iter();
                let Some(first) = iter.next() else {
                    let pc = self.push(Inst::Jump(0));
                    return Ok((pc, vec![(pc, 0)]));
                };
                let (start, mut exits) = self.emit(first)?;
                for sub in iter {
                    let (s, e) = self.emit(sub)?;
                    self.patch(&exits, s);
                    exits = e;
                }
                Ok((start, exits))
            }
            HirKind::Alternation(subs) => {
                if subs.is_empty() {
                    let pc = self.push(Inst::Fail);
                    return Ok((pc, vec![]));
                }
                let mut iter = subs.iter();
                let first = iter.next().unwrap();
                let (mut cur_s, mut cur_e) = self.emit(first)?;
                for sub in iter {
                    let (s2, e2) = self.emit(sub)?;
                    let split = self.push(Inst::Split([cur_s, s2]));
                    cur_s = split;
                    cur_e.extend(e2);
                }
                Ok((cur_s, cur_e))
            }
            HirKind::Repetition(rep) => {
                let min = rep.min;
                let max = rep.max;
                let greedy = rep.greedy;
                let mut start: Option<Pc> = None;
                let mut exits: Vec<(Pc, usize)> = Vec::new();
                for _ in 0..min {
                    let (s, e) = self.emit(&rep.sub)?;
                    if start.is_none() {
                        start = Some(s);
                    } else {
                        self.patch(&exits, s);
                    }
                    exits = e;
                }
                match max {
                    None => {
                        let (s, e) = self.emit(&rep.sub)?;
                        let split = if greedy {
                            self.push(Inst::Split([s, 0]))
                        } else {
                            self.push(Inst::Split([0, s]))
                        };
                        let exit_slot = if greedy { 1 } else { 0 };
                        self.patch(&e, split);
                        if start.is_none() {
                            start = Some(split);
                        } else {
                            self.patch(&exits, split);
                        }
                        exits = vec![(split, exit_slot)];
                    }
                    Some(max_n) => {
                        for _ in min..max_n {
                            let (s, e) = self.emit(&rep.sub)?;
                            let split = if greedy {
                                self.push(Inst::Split([s, 0]))
                            } else {
                                self.push(Inst::Split([0, s]))
                            };
                            let exit_slot = if greedy { 1 } else { 0 };
                            if start.is_none() {
                                start = Some(split);
                            } else {
                                self.patch(&exits, split);
                            }
                            let mut next_exits = e;
                            next_exits.push((split, exit_slot));
                            exits = next_exits;
                        }
                    }
                }
                if let Some(s) = start {
                    Ok((s, exits))
                } else {
                    let pc = self.push(Inst::Jump(0));
                    Ok((pc, vec![(pc, 0)]))
                }
            }
        }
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
        if seen[pc] { continue; }
        seen[pc] = true;
        match &p.inst[pc] {
            Inst::Split([a, b]) => { stack.push(*b); stack.push(*a); }
            Inst::Jump(n) | Inst::Capture { next: n } => stack.push(*n),
            Inst::Assert { mask: m, next } => {
                if (mask & m) == *m { stack.push(*next); }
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

#[derive(Serialize)]
struct GoReq<'a> {
    op: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pattern: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inputs: Option<&'a [&'a str]>,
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

    fn dump(&mut self, pat: &str) -> Result<Program<Ranges>, String> {
        let req = serde_json::to_string(&GoReq { op: "prog", pattern: Some(pat), inputs: None }).unwrap();
        if writeln!(self.stdin, "{req}").is_err() || self.stdin.flush().is_err() {
            self.respawn();
            writeln!(self.stdin, "{req}").unwrap();
            self.stdin.flush().unwrap();
        }
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).unwrap_or(0);
        if n == 0 {
            self.respawn();
            return Err("go syntax error".into());
        }
        match serde_json::from_str::<WireProgram>(&line) {
            Ok(wp) => Ok(Program::from(wp)),
            Err(e) => {
                self.respawn();
                Err(format!("{e}: {line}"))
            }
        }
    }

    fn is_match(&mut self, _pat: &str, input: &str) -> bool {
        let inputs = [input];
        let req = serde_json::to_string(&GoReq { op: "matches", pattern: None, inputs: Some(&inputs) }).unwrap();
        writeln!(self.stdin, "{req}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let resp: Vec<GoMatchItem> = serde_json::from_str(&line).unwrap();
        resp[0].is_match
    }

    fn matches_batch(&mut self, inputs: &[String]) -> Vec<GoMatchItem> {
        let refs: Vec<&str> = inputs.iter().map(|s| s.as_str()).collect();
        let req = serde_json::to_string(&GoReq { op: "matches", pattern: None, inputs: Some(&refs) }).unwrap();
        writeln!(self.stdin, "{req}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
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

fn rust_captures_all(re: &go_regex::Regex, input: &str) -> Vec<Vec<i32>> {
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

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let go_bin = args.get(1).expect("usage: symbolic-diff <go-prog-dump-bin> [--check-captures <k>]");
    let cap_k: usize = if args.get(2).map(|s| s.as_str()) == Some("--check-captures") {
        args.get(3).and_then(|s| s.parse().ok()).unwrap_or(3)
    } else {
        0
    };
    let mut go = GoOracle::spawn(go_bin);
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let pat = line.unwrap();
        if pat.is_empty() {
            continue;
        }
        let go_prog = go.dump(&pat);
        let rust_re = go_regex::Regex::new(&pat);
        match (go_prog, rust_re) {
            (Ok(_), Err(e)) => {
                println!("COMPILE_DIFF\t{pat}\tgo=OK\tlib/go-regex=ERR({e})");
            }
            (Err(e), Ok(_)) => {
                println!("COMPILE_DIFF\t{pat}\tgo=ERR({e})\tlib/go-regex=OK");
            }
            (Err(_), Err(_)) => {
                println!("BOTH_ERR\t{pat}");
            }
            (Ok(gp), Ok(re)) => {
                let translated = re.as_regex().as_str();
                let hir = match regex_syntax::ParserBuilder::new().build().parse(translated) {
                    Ok(h) => h,
                    Err(e) => {
                        println!("MODEL_ERR\t{pat}\thir_parse={e}");
                        continue;
                    }
                };
                let rp = match HirCompiler::compile(&hir) {
                    Ok(p) => p,
                    Err(e) => {
                        println!("MODEL_ERR\t{pat}\thir_compile={e}");
                        continue;
                    }
                };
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
                                println!("CAPTURE_DIFF\t{pat}\twitness={}\tgo={gc:?}\tlib/go-regex={rc:?}", cps.join(","));
                            } else {
                                println!("PROVEN_EQ\t{pat}\tcaptures_checked={}", probes.len());
                            }
                        } else {
                            println!("PROVEN_EQ\t{pat}");
                        }
                    }
                    Ok(Some((witness, gm, rm))) => {
                        let nat_go = go.is_match(&pat, &witness);
                        let nat_rust = re.is_match(&witness);
                        let cps: Vec<String> = witness.chars().map(|c| format!("U+{:04X}", c as u32)).collect();
                        if nat_go != nat_rust {
                            println!(
                                "WITNESS_CONFIRMED\t{pat}\twitness={}\tgo={nat_go}\tlib/go-regex={nat_rust}",
                                cps.join(",")
                            );
                        } else {
                            println!(
                                "MODEL_DRIFT\t{pat}\twitness={}\tmodel=({gm},{rm})\tnative=({nat_go},{nat_rust})",
                                cps.join(",")
                            );
                        }
                    }
                    Err(e) => {
                        println!("BUDGET\t{pat}\t{e}");
                    }
                }
            }
        }
    }
}
