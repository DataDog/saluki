//! Required-start literal prefilter for compiled Go regular expressions.
//!
//! [`extract_kernel`] walks raw compiled instructions in priority order. It returns literals such that every match
//! starts with one of them, listed in leftmost-first priority order. A path that cannot be written as literal bytes
//! is cut into an incomplete prefix, which stays a required start. [`Prefilter`] finds the leftmost candidate with
//! an Aho-Corasick automaton.
//!
//! An ASCII case fold such as `k` matches `K` through the automaton's ASCII case-insensitive mode, so it adds no
//! path branches. The Unicode partners of ASCII letters (U+212A KELVIN SIGN, U+017F LONG S) become separate
//! incomplete literals. Any set that uses an ASCII fold is not exact, because case-insensitive matching can accept
//! extra ASCII spellings.

use aho_corasick::{AhoCorasick, AhoCorasickKind, Input, MatchKind, packed};

use crate::{
    prog::{Inst, InstOp, Prog},
    unicode_tables::simple_fold,
};

/// Maximum number of instructions visited while extracting literals.
const MAX_STEPS: usize = 1 << 16;
/// Maximum byte length of one extracted literal. A longer path is cut into an incomplete prefix.
const MAX_LITERAL_BYTES: usize = 256;
/// Maximum number of live literals, counting emitted literals and pending paths.
const MAX_LITERALS: usize = 1024;
/// Largest character class that is expanded into literal variants. A larger class ends the prefix.
const CLASS_FANOUT: usize = 8;
/// Largest case-fold orbit that is expanded. Unicode orbits are at most four runes.
const FOLD_ORBIT_MAX: usize = 8;
/// Largest literal count for which the automatic Aho-Corasick kind is used, which can select Teddy.
const AUTOMATIC_LITERAL_LIMIT: usize = 64;
/// Sentinel for a task that appends no rune.
const NO_RUNE: u32 = u32::MAX;
/// Sentinel for a task that ends its literal after appending one rune.
const END_PC: u32 = u32::MAX;
const SURROGATE_START: u32 = 0xD800;
const SURROGATE_END: u32 = 0xDFFF;

/// Literal strings such that every match starts with one of them, in leftmost-first priority order.
#[derive(Debug)]
pub(super) struct LiteralSet {
    literals: Vec<Box<[u8]>>,
    complete: bool,
    ascii_case_insensitive: bool,
}

/// A pending path. The literal is `buf[..len]` at the time the path was pushed, plus `rune` when it is not
/// [`NO_RUNE`].
#[derive(Clone, Copy)]
struct Task {
    pc: u32,
    len: u32,
    rune: u32,
    zero_width: u32,
    incomplete: bool,
}

/// The outcome of walking one path.
enum Walk {
    /// The path emits nothing itself. Its continuations are on the stack.
    Pruned,
    /// The path ends with the current literal. `true` means the literal is exact.
    Emit(bool),
}

struct Search {
    stack: Vec<Task>,
    buf: Vec<u8>,
    steps: usize,
    folded: bool,
}

/// Extracts ordered required-start literals from a compiled program. Thin wrapper over [`extract_kernel`].
pub(super) fn extract_literals(prog: &Prog) -> Option<LiteralSet> {
    extract_kernel(&prog.insts, &prog.runes, prog.start)
}

/// Pure kernel: extracts ordered required-start literals from raw instructions and their rune pool.
///
/// `start` is the entry instruction. Returns `None` for an empty program, an empty literal, or a set that exceeds
/// the caps. The kernel reads only its arguments and does not depend on the program's prefix or AhoCorasick.
pub(super) fn extract_kernel(insts: &[Inst], runes: &[u32], start: u32) -> Option<LiteralSet> {
    if insts.is_empty() {
        return None;
    }
    let mut search = Search {
        stack: vec![Task {
            pc: start,
            len: 0,
            rune: NO_RUNE,
            zero_width: 0,
            incomplete: false,
        }],
        buf: Vec::new(),
        steps: 0,
        folded: false,
    };
    let mut literals: Vec<Box<[u8]>> = Vec::new();
    let mut exact = true;
    while let Some(task) = search.stack.pop() {
        search.buf.truncate(task.len as usize);
        let is_exact = match walk(insts, runes, &mut search, task, literals.len()) {
            Walk::Pruned => continue,
            Walk::Emit(is_exact) => is_exact,
        };
        if search.buf.is_empty() {
            return None;
        }
        debug_assert!(literals.len() < MAX_LITERALS);
        literals.push(Box::from(search.buf.as_slice()));
        exact &= is_exact;
    }
    if literals.is_empty() {
        return None;
    }
    Some(LiteralSet {
        literals,
        complete: exact && !search.folded,
        ascii_case_insensitive: search.folded,
    })
}

/// Walks one path until it emits, is pruned, or hands its continuations to the stack.
///
/// `literals` is the number of emitted literals. The walk keeps `literals + stack + pending paths` within
/// [`MAX_LITERALS`], so every pending path can still produce a literal.
fn walk(insts: &[Inst], runes: &[u32], search: &mut Search, task: Task, literals: usize) -> Walk {
    let Search {
        stack,
        buf,
        steps,
        folded,
    } = search;
    let mut pc = task.pc;
    let mut incomplete = task.incomplete;
    let mut zero_width = task.zero_width;
    if task.rune != NO_RUNE {
        if !append_rune(buf, task.rune) {
            return Walk::Emit(false);
        }
        if task.pc == END_PC {
            return Walk::Emit(false);
        }
        zero_width = 0;
    }
    let zero_width_limit = insts.len() as u32;
    loop {
        *steps += 1;
        if *steps > MAX_STEPS {
            return Walk::Emit(false);
        }
        let inst = insts[pc as usize];
        match inst.op() {
            InstOp::Fail => return Walk::Pruned,
            InstOp::Match => return Walk::Emit(!incomplete),
            InstOp::Nop => pc = inst.out(),
            InstOp::Capture | InstOp::EmptyWidth => {
                // Captures and assertions do not change the literal bytes, but they make the set inexact.
                incomplete = true;
                pc = inst.out();
            }
            InstOp::Alt => {
                if repeats_rune(insts, pc, inst.out(), inst.arg()) || repeats_rune(insts, pc, inst.arg(), inst.out()) {
                    return Walk::Emit(false);
                }
                // A cycle that consumes no input cannot add a new literal, so cut it.
                if zero_width >= zero_width_limit || literals + stack.len() + 2 > MAX_LITERALS {
                    return Walk::Emit(false);
                }
                zero_width += 1;
                stack.push(Task {
                    pc: inst.arg(),
                    len: buf.len() as u32,
                    rune: NO_RUNE,
                    zero_width,
                    incomplete,
                });
                pc = inst.out();
            }
            InstOp::Rune1 => {
                if !append_rune(buf, inst.arg()) {
                    return Walk::Emit(false);
                }
                zero_width = 0;
                pc = inst.out();
            }
            InstOp::RuneFold => {
                let arg = inst.arg();
                let Some((orbit, count)) = fold_orbit(arg) else {
                    return Walk::Emit(false);
                };
                let orbit = &orbit[..count];
                let mut ascii = None;
                for &member in orbit {
                    if member < 0x80 && ascii.is_none() {
                        ascii = Some(member);
                    }
                }
                match ascii {
                    Some(ascii) => {
                        // ASCII members are covered by the case-insensitive automaton, so the path continues
                        // inline. Each Unicode partner ends a separate incomplete literal.
                        let mut partners = 0;
                        for &member in orbit {
                            if member >= 0x80 {
                                partners += 1;
                            }
                        }
                        if literals + stack.len() + partners + 1 > MAX_LITERALS {
                            return Walk::Emit(false);
                        }
                        let len = buf.len() as u32;
                        for &member in orbit {
                            if member >= 0x80 {
                                stack.push(Task {
                                    pc: END_PC,
                                    len,
                                    rune: member,
                                    zero_width: 0,
                                    incomplete,
                                });
                            }
                        }
                        *folded = true;
                        if !append_rune(buf, ascii) {
                            return Walk::Emit(false);
                        }
                        zero_width = 0;
                        pc = inst.out();
                    }
                    None => {
                        // No ASCII member can be case-insensitive, so enumerate every member exactly.
                        if literals + stack.len() + count > MAX_LITERALS {
                            return Walk::Emit(false);
                        }
                        let len = buf.len() as u32;
                        for &member in orbit {
                            stack.push(Task {
                                pc: inst.out(),
                                len,
                                rune: member,
                                zero_width: 0,
                                incomplete,
                            });
                        }
                        return Walk::Pruned;
                    }
                }
            }
            InstOp::Rune => {
                let ranges = inst.runes(runes);
                let Some(count) = class_count(ranges) else {
                    return Walk::Emit(false);
                };
                if literals + stack.len() + count > MAX_LITERALS {
                    return Walk::Emit(false);
                }
                let len = buf.len() as u32;
                for pair in ranges.chunks_exact(2) {
                    let mut rune = pair[0];
                    while rune <= pair[1] {
                        if rune >= SURROGATE_START && rune <= SURROGATE_END {
                            rune = SURROGATE_END + 1;
                            continue;
                        }
                        stack.push(Task {
                            pc: inst.out(),
                            len,
                            rune,
                            zero_width: 0,
                            incomplete,
                        });
                        rune += 1;
                    }
                }
                return Walk::Pruned;
            }
            InstOp::RuneAny | InstOp::RuneAnyNotNL => return Walk::Emit(false),
        }
    }
}

// Do not expand the many spellings of an optional class or a consuming
// loop when the bytes collected before it are already a required prefix.
fn repeats_rune(insts: &[Inst], pc: u32, branch: u32, other: u32) -> bool {
    let first = insts[branch as usize];
    match first.op() {
        InstOp::Rune => first.out() == pc || first.out() == other,
        InstOp::Rune1 | InstOp::RuneFold | InstOp::RuneAny | InstOp::RuneAnyNotNL => first.out() == pc,
        _ => false,
    }
}

/// Append one valid scalar without relying on a library UTF-8 encoder in the pure kernel.
fn append_rune(buf: &mut Vec<u8>, rune: u32) -> bool {
    let len = match rune {
        0..=0x7f => 1,
        0x80..=0x7ff => 2,
        0x800..=0xd7ff | 0xe000..=0xffff => 3,
        0x10000..=0x10ffff => 4,
        _ => return false,
    };
    if buf.len() + len > MAX_LITERAL_BYTES {
        return false;
    }
    if len == 1 {
        buf.push(rune as u8);
    } else {
        let first = if len == 2 {
            0xc0
        } else if len == 3 {
            0xe0
        } else {
            0xf0
        };
        let mut remain = len - 1;
        buf.push(first | (rune >> (remain * 6)) as u8);
        while remain > 0 {
            remain -= 1;
            buf.push(0x80 | ((rune >> (remain * 6)) & 0x3f) as u8);
        }
    }
    true
}

/// Returns the simple-fold orbit of `rune` and its size, or `None` when the orbit exceeds [`FOLD_ORBIT_MAX`].
fn fold_orbit(rune: u32) -> Option<([u32; FOLD_ORBIT_MAX], usize)> {
    let mut orbit = [0u32; FOLD_ORBIT_MAX];
    orbit[0] = rune;
    let mut count = 1;
    let mut variant = simple_fold(rune);
    while variant != rune {
        if count == FOLD_ORBIT_MAX {
            return None;
        }
        orbit[count] = variant;
        count += 1;
        variant = simple_fold(variant);
    }
    Some((orbit, count))
}

/// Returns the number of valid scalar values in inclusive `[lo, hi]` ranges, or `None` above [`CLASS_FANOUT`].
fn class_count(ranges: &[u32]) -> Option<usize> {
    let mut count = 0;
    for pair in ranges.chunks_exact(2) {
        let (lo, hi) = (pair[0], pair[1]);
        let mut span = (hi - lo) as usize + 1;
        let surrogate_lo = lo.max(SURROGATE_START);
        let surrogate_hi = hi.min(SURROGATE_END);
        if surrogate_lo <= surrogate_hi {
            span -= (surrogate_hi - surrogate_lo) as usize + 1;
        }
        count += span;
        if count > CLASS_FANOUT {
            return None;
        }
    }
    Some(count)
}

// An exact byte substring in every required start is itself required, at any
// offset. This allows one SIMD rejection before a large literal automaton.
fn shared_infix(literals: &[Box<[u8]>]) -> Option<[u8; 4]> {
    let first = literals[0].as_ref();
    let last = first.len().checked_sub(4)?;
    for i in 0..8 {
        let at = last * i / 7;
        let needle = &first[at..at + 4];
        let finder = memchr::memmem::Finder::new(needle);
        if literals[1..].iter().all(|lit| finder.find(lit).is_some()) {
            return Some([needle[0], needle[1], needle[2], needle[3]]);
        }
    }
    None
}

// Aho-Corasick cannot use Teddy with ASCII folding enabled. Expand only
// short prefixes to feed a bounded exact-byte SIMD guard, leaving the full
// folded literals (including Unicode partners) to the existing automaton.
fn folded_skip(literals: &[Box<[u8]>]) -> Option<packed::Searcher> {
    let mut prefixes = Vec::<([u8; 6], usize)>::new();
    for literal in literals {
        let mut len = literal.len().min(3);
        while len < literal.len() && literal[len] & 0xc0 == 0x80 {
            len += 1;
        }
        let mut prefix = [0; 6];
        prefix[..len].copy_from_slice(&literal[..len]);
        let mut letters = 0;
        for (i, &byte) in prefix[..len].iter().enumerate() {
            if byte.is_ascii_alphabetic() {
                letters |= 1 << i;
            }
        }
        let mut toggle = letters;
        loop {
            let mut spelling = prefix;
            for (i, byte) in spelling[..len].iter_mut().enumerate() {
                if toggle & (1 << i) != 0 {
                    *byte ^= 0x20;
                }
            }
            if !prefixes.contains(&(spelling, len)) {
                if prefixes.len() == AUTOMATIC_LITERAL_LIMIT {
                    return None;
                }
                prefixes.push((spelling, len));
            }
            if toggle == 0 {
                break;
            }
            toggle = (toggle - 1) & letters;
        }
    }
    let mut builder = packed::Searcher::builder();
    for (prefix, len) in prefixes {
        builder.add(&prefix[..len]);
    }
    builder.build()
}

/// Leftmost-first literal prefilter backed by an Aho-Corasick automaton.
#[derive(Debug)]
pub(super) struct Prefilter {
    ac: AhoCorasick,
    folded_skip: Option<packed::Searcher>,
    required_infix: Option<[u8; 4]>,
    complete: bool,
    #[cfg(debug_assertions)]
    folded: bool,
    #[cfg(debug_assertions)]
    literals: Box<[Box<[u8]>]>,
}

impl Prefilter {
    /// Builds a prefilter for `prog` when its literal set is useful and fits in `budget` bytes.
    ///
    /// Returns `None` when the literal prefix already covers the program, or when the literals or the automaton do
    /// not fit the budget.
    pub(super) fn new(prog: &Prog, budget: usize) -> Option<Self> {
        if budget == 0
            || prog.prefix.complete
            || prog.start == 0
            || (prog.linear
                && matches!(
                    prog.insts[prog.start as usize].op(),
                    InstOp::Rune | InstOp::RuneAny | InstOp::RuneAnyNotNL
                ))
        {
            return None;
        }
        let LiteralSet {
            literals,
            complete,
            ascii_case_insensitive,
        } = extract_literals(prog)?;
        if literals.len() == 1 && &literals[0][..] == prog.prefix.literal.as_bytes() {
            return None;
        }
        let literal_bytes: usize = literals.iter().map(|literal| literal.len()).sum();
        if literal_bytes > budget {
            return None;
        }
        let kind = (literals.len() > AUTOMATIC_LITERAL_LIMIT).then_some(AhoCorasickKind::ContiguousNFA);
        let required_infix = if kind.is_some() && !ascii_case_insensitive {
            shared_infix(&literals)
        } else {
            None
        };
        let ac = AhoCorasick::builder()
            .match_kind(MatchKind::LeftmostFirst)
            .ascii_case_insensitive(ascii_case_insensitive)
            .kind(kind)
            .build(&literals)
            .ok()?;
        let skip = if ascii_case_insensitive {
            folded_skip(&literals)
        } else {
            None
        };
        let mut prefilter = Self {
            ac,
            folded_skip: None,
            required_infix,
            complete,
            #[cfg(debug_assertions)]
            folded: ascii_case_insensitive,
            #[cfg(debug_assertions)]
            literals: literals.into_boxed_slice(),
        };
        let spare = budget.saturating_sub(prefilter.memory_usage());
        prefilter.folded_skip = skip.filter(|skip| skip.memory_usage() <= spare);
        (prefilter.memory_usage() <= budget).then_some(prefilter)
    }

    /// Returns the leftmost candidate `(start, end)` at or after `start`.
    ///
    /// No match begins before `start` of the candidate. When [`Self::is_complete`] is true, the candidate is the
    /// match itself.
    pub(super) fn find(&self, haystack: &str, start: usize) -> Option<(usize, usize)> {
        if start > haystack.len() {
            return None;
        }
        let found = if self
            .required_infix
            .is_some_and(|needle| memchr::memmem::find(&haystack.as_bytes()[start..], &needle).is_none())
        {
            None
        } else {
            let candidate = match &self.folded_skip {
                None => Some(start),
                Some(skip) => skip
                    .find_in(haystack.as_bytes(), (start..haystack.len()).into())
                    .map(|m| m.start()),
            };
            candidate
                .and_then(|at| self.ac.find(Input::new(haystack).span(at..haystack.len())))
                .map(|found| (found.start(), found.end()))
        };
        self.cross_check(haystack, start, found);
        found
    }

    /// Returns whether the candidate from [`Self::find`] is an exact match.
    pub(super) fn is_complete(&self) -> bool {
        self.complete
    }

    /// Returns the bytes held by the automaton and, in debug builds, the retained literals.
    pub(super) fn memory_usage(&self) -> usize {
        self.ac.memory_usage()
            + self.folded_skip.as_ref().map_or(0, packed::Searcher::memory_usage)
            + self.retained_bytes()
    }

    #[cfg(debug_assertions)]
    fn retained_bytes(&self) -> usize {
        std::mem::size_of_val(&*self.literals) + self.literals.iter().map(|literal| literal.len()).sum::<usize>()
    }

    #[cfg(not(debug_assertions))]
    fn retained_bytes(&self) -> usize {
        0
    }

    #[cfg(debug_assertions)]
    fn cross_check(&self, haystack: &str, start: usize, found: Option<(usize, usize)>) {
        assert_eq!(
            found,
            naive_find(&self.literals, self.folded, haystack.as_bytes(), start),
            "prefilter disagrees with the ordered literal scan"
        );
    }

    #[cfg(not(debug_assertions))]
    fn cross_check(&self, _haystack: &str, _start: usize, _found: Option<(usize, usize)>) {}
}

/// Debug-only reference: the earliest offset, then the first literal in priority order that matches there.
#[cfg(debug_assertions)]
fn naive_find(literals: &[Box<[u8]>], folded: bool, haystack: &[u8], start: usize) -> Option<(usize, usize)> {
    for at in start..haystack.len() {
        for literal in literals {
            let end = at + literal.len();
            if end > haystack.len() {
                continue;
            }
            let window = &haystack[at..end];
            let matched = if folded {
                window.eq_ignore_ascii_case(literal)
            } else {
                window == &literal[..]
            };
            if matched {
                return Some((at, end));
            }
        }
    }
    None
}
