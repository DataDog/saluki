//! Required-start literal prefilter for compiled Go regular expressions.
//!
//! [`extract_kernel`] walks leading alternatives in priority order, without
//! expanding a character class or branching after a literal has started. A
//! partial literal is only a candidate start, not an exact match.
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
const MAX_STEPS: usize = 512;
/// Maximum byte length of one extracted literal. A longer path is cut into an incomplete prefix.
const MAX_LITERAL_BYTES: usize = 256;
/// Maximum number of live literals, counting emitted literals and pending paths.
const MAX_LITERALS: usize = MAX_STEPS / 2;
/// Largest case-fold orbit that is expanded. Unicode orbits are at most four runes.
const FOLD_ORBIT_MAX: usize = 8;
/// Largest literal count for which the automatic Aho-Corasick kind is used, which can select Teddy.
const AUTOMATIC_LITERAL_LIMIT: usize = 64;
/// Sentinel for a task that appends no rune.
const NO_RUNE: u32 = u32::MAX;
/// Sentinel for a task that ends its literal after appending one rune.
const END_PC: u32 = u32::MAX;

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
    if !prog.prefix.literal.is_empty() {
        return None;
    }
    extract_kernel(&prog.insts, prog.start)
}

/// A single, mandatory ASCII fold needs a byte probe, not an automaton.
pub(super) fn folded_head(prog: &Prog) -> Option<(u8, u8)> {
    if !prog.prefix.literal.is_empty() {
        return None;
    }
    let inst = prog.insts.get(prog.prefix_end as usize)?;
    if inst.op() != InstOp::RuneFold || inst.arg() >= 128 {
        return None;
    }
    let first = inst.arg();
    let second = simple_fold(first);
    // K and S also have non-ASCII fold partners. A two-byte probe cannot
    // replace the rune check for those orbits.
    (second != first && second < 128 && simple_fold(second) == first).then_some((first as u8, second as u8))
}

/// Pure kernel: extracts ordered required-start literals from raw instructions.
///
/// `start` is the entry instruction. Returns `None` for an empty program, an empty literal, or a set that exceeds
/// the caps. The kernel reads only its arguments and does not depend on the program's prefix or AhoCorasick.
pub(super) fn extract_kernel(insts: &[Inst], start: u32) -> Option<LiteralSet> {
    let Some((pc, steps, incomplete)) = entry_alt(insts, start) else {
        return None;
    };
    let mut stack = Vec::with_capacity(1);
    stack.push(Task {
        pc,
        len: 0,
        rune: NO_RUNE,
        incomplete,
    });
    let mut search = Search {
        stack,
        buf: Vec::new(),
        steps: steps - 1,
        folded: false,
    };
    let mut literals: Vec<Box<[u8]>> = Vec::new();
    let mut exact = true;
    while !search.stack.is_empty() {
        let last = search.stack.len() - 1;
        let task = search.stack[last];
        search.stack.resize(last, task);
        let len = task.len as usize;
        if len < search.buf.len() {
            search.buf.resize(len, 0);
        }
        let is_exact = match walk(insts, &mut search, task, literals.len()) {
            Walk::Pruned => continue,
            Walk::Emit(is_exact) => is_exact,
        };
        if search.buf.is_empty() || search.steps > MAX_STEPS {
            return None;
        }
        debug_assert!(literals.len() < MAX_LITERALS);
        let mut literal = Vec::with_capacity(search.buf.len());
        literal.extend_from_slice(&search.buf);
        literals.push(Box::from(literal));
        exact &= is_exact;
    }
    if literals.len() < 2 {
        return None;
    }
    Some(LiteralSet {
        literals,
        complete: exact && !search.folded,
        ascii_case_insensitive: search.folded,
    })
}

// Do not allocate just to discover that the entry has no alternatives.
fn entry_alt(insts: &[Inst], start: u32) -> Option<(u32, usize, bool)> {
    let mut steps = 0;
    let mut pc = start;
    let mut incomplete = false;
    while steps < MAX_STEPS {
        steps += 1;
        let Some(&inst) = insts.get(pc as usize) else {
            break;
        };
        match inst.op() {
            InstOp::Alt => return Some((pc, steps, incomplete)),
            InstOp::Nop => pc = inst.out(),
            InstOp::Capture | InstOp::EmptyWidth => {
                incomplete = true;
                pc = inst.out();
            }
            _ => break,
        }
    }
    None
}

/// Walks one path until it emits, is pruned, or hands its continuations to the stack.
///
/// `literals` is the number of emitted literals. The walk keeps `literals + stack + pending paths` within
/// [`MAX_LITERALS`], so every pending path can still produce a literal.
fn walk(insts: &[Inst], search: &mut Search, task: Task, literals: usize) -> Walk {
    let Search {
        stack,
        buf,
        steps,
        folded,
    } = search;
    let mut pc = task.pc;
    let mut incomplete = task.incomplete;
    let mut partner_positions = 0;
    if task.rune != NO_RUNE {
        if !append_rune(buf, task.rune) {
            return Walk::Emit(false);
        }
        if task.pc == END_PC {
            return Walk::Emit(false);
        }
    }
    loop {
        *steps += 1;
        if *steps > MAX_STEPS {
            break Walk::Emit(false);
        }
        let inst = insts[pc as usize];
        match inst.op() {
            InstOp::Fail => break Walk::Pruned,
            InstOp::Match => break Walk::Emit(!incomplete),
            InstOp::Nop => pc = inst.out(),
            InstOp::Capture | InstOp::EmptyWidth => {
                // Captures and assertions do not change the literal bytes, but they make the set inexact.
                incomplete = true;
                pc = inst.out();
            }
            InstOp::Alt => {
                // Alternatives encountered after consuming input include
                // counted repetitions and loops. Never enumerate their paths.
                if !buf.is_empty() || literals + stack.len() + 2 > MAX_LITERALS {
                    break Walk::Emit(false);
                }
                stack.push(Task {
                    pc: inst.arg(),
                    len: buf.len() as u32,
                    rune: NO_RUNE,
                    incomplete,
                });
                pc = inst.out();
            }
            InstOp::Rune1 => {
                if !append_rune(buf, inst.arg()) {
                    break Walk::Emit(false);
                }
                pc = inst.out();
            }
            InstOp::RuneFold => {
                let mut members = [0; FOLD_ORBIT_MAX];
                let orbit: &mut [u32] = &mut members;
                let Some(count) = fold_orbit(inst.arg(), orbit) else {
                    break Walk::Emit(false);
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
                        // Copying every growing prefix on a long folded branch
                        // would be quadratic, even without expanding classes.
                        if partners != 0 {
                            if partner_positions == 2 || literals + stack.len() + partners + 1 > MAX_LITERALS {
                                break Walk::Emit(false);
                            }
                            partner_positions += 1;
                        }
                        let len = buf.len() as u32;
                        for &member in orbit {
                            if member >= 0x80 {
                                stack.push(Task {
                                    pc: END_PC,
                                    len,
                                    rune: member,
                                    incomplete,
                                });
                            }
                        }
                        *folded = true;
                        if !append_rune(buf, ascii) {
                            break Walk::Emit(false);
                        }
                        pc = inst.out();
                    }
                    None => break Walk::Emit(false),
                }
            }
            InstOp::Rune | InstOp::RuneAny | InstOp::RuneAnyNotNL => break Walk::Emit(false),
        }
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

/// Fills `orbit` in simple-fold order, or returns `None` if it would not fit.
fn fold_orbit(rune: u32, orbit: &mut [u32]) -> Option<usize> {
    orbit[0] = rune;
    let mut count = 1;
    let mut variant = simple_fold(rune);
    while variant != rune {
        if count == orbit.len() {
            return None;
        }
        orbit[count] = variant;
        count += 1;
        variant = simple_fold(variant);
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

const SUFFIX_BYTES: usize = 4;

#[derive(Debug)]
enum Terminal {
    Literal { bytes: [u8; SUFFIX_BYTES], len: usize, folded: bool },
    Packed {
        guard: packed::Searcher,
        common: [u8; SUFFIX_BYTES],
        common_len: usize,
    },
}

impl Terminal {
    fn can_match(&self, haystack: &[u8]) -> bool {
        match self {
            Self::Packed { guard, common, common_len } => {
                (*common_len == 0 || memchr::memmem::find(haystack, &common[SUFFIX_BYTES - common_len..]).is_some())
                    && guard.find(haystack).is_some()
            }
            Self::Literal { bytes, len, folded } => {
                let needle = &bytes[SUFFIX_BYTES - len..];
                if !folded {
                    return memchr::memmem::find(haystack, needle).is_some();
                }
                let (&first, rest) = needle.split_first().expect("nonempty terminal literal");
                memchr::memchr2_iter(first.to_ascii_lowercase(), first.to_ascii_uppercase(), haystack)
                    .any(|at| haystack.get(at + 1..at + needle.len()).is_some_and(|tail| tail.eq_ignore_ascii_case(rest)))
            }
        }
    }

    fn heap_bytes(&self) -> usize {
        match self {
            Self::Packed { guard, .. } => guard.memory_usage(),
            Self::Literal { .. } => 0,
        }
    }
}

// Every accepting path crosses one of these terminal byte strings. Walk
// backwards over epsilon edges and literal runes; any path for which we
// cannot prove a nonempty suffix disables the guard.
fn terminal_guard(prog: &Prog) -> Option<Terminal> {
    let n = prog.insts.len();
    if prog.linear || !(4..=32_768).contains(&n) {
        return None;
    }
    let mut heads = vec![0_u32; n];
    let mut edges = Vec::with_capacity(n);
    let mut accept = None;
    for (pc, &inst) in prog.insts.iter().enumerate() {
        let mut link = |target: u32| {
            // Unreachable fragments can still contain the compiler's intrusive patch links, not PCs.
            let Some(head) = heads.get_mut(target as usize).filter(|_| target != 0) else {
                return;
            };
            edges.push((pc as u32, *head));
            *head = edges.len() as u32;
        };
        match inst.op() {
            InstOp::Fail => {}
            InstOp::Match => accept = Some(pc),
            InstOp::Alt => {
                link(inst.out());
                link(inst.arg());
            }
            _ => link(inst.out()),
        }
    }
    let mut work = vec![(accept?, [0_u8; SUFFIX_BYTES], 0)];
    let mut suffixes = Vec::new();
    let mut folded = false;
    let mut remaining = 8192_usize;
    while let Some((pc, bytes, len)) = work.pop() {
        remaining = remaining.checked_sub(1)?;
        if pc == prog.start as usize || len == SUFFIX_BYTES {
            record_suffix(&mut suffixes, bytes, len)?;
            if len == SUFFIX_BYTES {
                continue;
            }
        }
        let mut edge = heads[pc];
        while edge != 0 {
            remaining = remaining.checked_sub(1)?;
            let (prev, next) = edges[edge as usize - 1];
            let prev = prev as usize;
            edge = next;
            let inst = prog.insts[prev];
            let rune = match inst.op() {
                InstOp::Nop | InstOp::Alt | InstOp::Capture | InstOp::EmptyWidth => {
                    work.push((prev, bytes, len));
                    continue;
                }
                InstOp::Rune1 => char::from_u32(inst.arg()),
                InstOp::RuneFold => {
                    let mut orbit = [0; FOLD_ORBIT_MAX];
                    let count = fold_orbit(inst.arg(), &mut orbit)?;
                    if orbit[..count].iter().all(|&r| r < 128) {
                        folded = true;
                        Some(char::from(inst.arg() as u8).to_ascii_lowercase())
                    } else {
                        None
                    }
                }
                _ => None,
            };
            let Some(rune) = rune else {
                record_suffix(&mut suffixes, bytes, len)?;
                continue;
            };
            let mut buffer = [0; 4];
            let encoded = rune.encode_utf8(&mut buffer).as_bytes();
            let mut bytes = bytes;
            let end = SUFFIX_BYTES - len;
            let take = encoded.len().min(end);
            bytes[end - take..end].copy_from_slice(&encoded[encoded.len() - take..]);
            work.push((prev, bytes, len + take));
        }
    }
    if let [(bytes, len)] = suffixes.as_slice() {
        return Some(Terminal::Literal { bytes: *bytes, len: *len, folded });
    }
    if folded {
        return None;
    }
    let &(common, len) = suffixes.first()?;
    let common_len = suffixes.iter().fold(len, |len, (bytes, width)| {
        (0..len.min(*width))
            .take_while(|&i| common[SUFFIX_BYTES - i - 1] == bytes[SUFFIX_BYTES - i - 1])
            .count()
    });
    let mut builder = packed::Searcher::builder();
    for (bytes, len) in suffixes {
        builder.add(&bytes[SUFFIX_BYTES - len..]);
    }
    builder.build().map(|guard| Terminal::Packed {
        guard,
        common,
        common_len: if common_len >= 3 { common_len } else { 0 },
    })
}

fn record_suffix(suffixes: &mut Vec<([u8; SUFFIX_BYTES], usize)>, bytes: [u8; SUFFIX_BYTES], len: usize) -> Option<()> {
    if len == 0 {
        return None;
    }
    if !suffixes.contains(&(bytes, len)) {
        if suffixes.len() == AUTOMATIC_LITERAL_LIMIT {
            return None;
        }
        suffixes.push((bytes, len));
    }
    Some(())
}

/// Leftmost-first literal prefilter backed by an Aho-Corasick automaton.
#[derive(Debug)]
pub(super) struct Prefilter {
    ac: Option<AhoCorasick>,
    terminal: Option<Terminal>,
    folded_skip: Option<packed::Searcher>,
    required_infix: Option<[u8; 4]>,
    complete: bool,
    #[cfg(any(debug_assertions, feature = "verify-tiers"))]
    folded: bool,
    #[cfg(any(debug_assertions, feature = "verify-tiers"))]
    literals: Box<[Box<[u8]>]>,
}

impl Prefilter {
    pub(super) fn reserve(prog: &Prog, budget: usize) -> usize {
        if prog.prefix.complete || prog.start == 0 || prog.linear {
            return 0;
        }
        if prog.prefix.literal.is_empty() {
            let mut pc = prog.start;
            for _ in 0..MAX_STEPS {
                let inst = prog.insts[pc as usize];
                match inst.op() {
                    InstOp::Alt => return budget,
                    InstOp::Nop | InstOp::Capture | InstOp::EmptyWidth => pc = inst.out(),
                    _ => break,
                }
            }
        }
        if !(4..=32_768).contains(&prog.insts.len()) {
            return 0;
        }
        // A terminal guard stores at most AUTOMATIC_LITERAL_LIMIT fixed-length suffixes. The builder
        // enforces this reserve on the packed searcher's reported footprint before retaining it.
        const TERMINAL_RESERVE: usize = AUTOMATIC_LITERAL_LIMIT * (64 + SUFFIX_BYTES);
        budget.min(TERMINAL_RESERVE)
    }

    /// Builds a prefilter for `prog` when its literal set is useful and fits in `budget` bytes.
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
        let mut prefilter = Self::starts(prog, budget).unwrap_or_else(|| Self {
            ac: None,
            terminal: None,
            folded_skip: None,
            required_infix: None,
            complete: false,
            #[cfg(any(debug_assertions, feature = "verify-tiers"))]
            folded: false,
            #[cfg(any(debug_assertions, feature = "verify-tiers"))]
            literals: Box::default(),
        });
        if !prefilter.complete {
            let spare = budget.saturating_sub(prefilter.memory_usage());
            if spare != 0 {
                prefilter.terminal = terminal_guard(prog).filter(|guard| guard.heap_bytes() <= spare);
            }
        }
        (prefilter.ac.is_some() || prefilter.terminal.is_some()).then_some(prefilter)
    }

    fn starts(prog: &Prog, budget: usize) -> Option<Self> {
        let LiteralSet { literals, complete, ascii_case_insensitive } = extract_literals(prog)?;
        let literal_bytes: usize = literals.iter().map(|literal| literal.len()).sum();
        if literal_bytes > budget {
            return None;
        }
        let kind = (literals.len() > AUTOMATIC_LITERAL_LIMIT).then_some(AhoCorasickKind::ContiguousNFA);
        let required_infix = if kind.is_some() && !ascii_case_insensitive { shared_infix(&literals) } else { None };
        let ac = AhoCorasick::builder()
            .match_kind(MatchKind::LeftmostFirst)
            .ascii_case_insensitive(ascii_case_insensitive)
            .kind(kind)
            .build(&literals)
            .ok()?;
        let skip = ascii_case_insensitive.then(|| folded_skip(&literals)).flatten();
        let mut prefilter = Self {
            ac: Some(ac),
            terminal: None,
            folded_skip: None,
            required_infix,
            complete,
            #[cfg(any(debug_assertions, feature = "verify-tiers"))]
            folded: ascii_case_insensitive,
            #[cfg(any(debug_assertions, feature = "verify-tiers"))]
            literals: literals.into_boxed_slice(),
        };
        let spare = budget.saturating_sub(prefilter.memory_usage());
        prefilter.folded_skip = skip.filter(|skip| skip.memory_usage() <= spare);
        (prefilter.memory_usage() <= budget).then_some(prefilter)
    }

    pub(super) fn has_starts(&self) -> bool {
        self.ac.is_some()
    }

    pub(super) fn has_terminal(&self) -> bool {
        self.terminal.is_some()
    }

    pub(super) fn can_match(&self, haystack: &str) -> bool {
        self.terminal.as_ref().is_none_or(|guard| guard.can_match(haystack.as_bytes()))
    }

    /// Returns the leftmost candidate `(start, end)` at or after `start`.
    ///
    /// No match begins before `start` of the candidate. When [`Self::is_complete`] is true, the candidate is the
    /// match itself.
    pub(super) fn find(&self, haystack: &str, start: usize) -> Option<(usize, usize)> {
        let ac = self.ac.as_ref()?;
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
                .and_then(|at| ac.find(Input::new(haystack).span(at..haystack.len())))
                .map(|found| (found.start(), found.end()))
        };
        self.cross_check(haystack, start, found);
        found
    }

    /// Returns whether the candidate from [`Self::find`] is an exact match.
    pub(super) fn is_complete(&self) -> bool {
        self.complete
    }

    /// Returns the bytes held by the automaton and by literals retained for verification.
    pub(super) fn memory_usage(&self) -> usize {
        self.ac.as_ref().map_or(0, AhoCorasick::memory_usage)
            + self.terminal.as_ref().map_or(0, Terminal::heap_bytes)
            + self.folded_skip.as_ref().map_or(0, packed::Searcher::memory_usage)
            + self.retained_bytes()
    }

    #[cfg(any(debug_assertions, feature = "verify-tiers"))]
    fn retained_bytes(&self) -> usize {
        std::mem::size_of_val(&*self.literals) + self.literals.iter().map(|literal| literal.len()).sum::<usize>()
    }

    #[cfg(not(any(debug_assertions, feature = "verify-tiers")))]
    fn retained_bytes(&self) -> usize {
        0
    }

    #[cfg(any(debug_assertions, feature = "verify-tiers"))]
    fn cross_check(&self, haystack: &str, start: usize, found: Option<(usize, usize)>) {
        assert_eq!(
            found,
            naive_find(&self.literals, self.folded, haystack.as_bytes(), start),
            "prefilter disagrees with the ordered literal scan"
        );
    }

    #[cfg(not(any(debug_assertions, feature = "verify-tiers")))]
    fn cross_check(&self, _haystack: &str, _start: usize, _found: Option<(usize, usize)>) {}
}

/// Reference: the earliest offset, then the first literal in priority order that matches there.
#[cfg(any(debug_assertions, feature = "verify-tiers"))]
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Regex;

    #[test]
    fn only_long_automatic_search_builds_a_bounded_prefilter() {
        let regex = Regex::new(r"(?m)^(?P<name>a[ab]{12}X終)").unwrap();
        let prog = &regex.inner.prog;
        assert!(extract_literals(prog).is_none());
        assert!(!regex.is_match("aaaaaaaaaaaaaX初"));
        assert!(prog.prefilter.get().is_none());
        let hit = format!("{}\naaaaaaaaaaaaaX終", "ignored".repeat(10));
        assert!(regex.is_match(&hit));
        assert!(prog.prefilter.get().is_some_and(|result| result.as_ref().is_none_or(|guard| !guard.has_starts())));

        let regex = Regex::new(r"(?i)(?:(?:a(?:b)?)+end)").unwrap();
        assert!(extract_literals(&regex.inner.prog).is_none());
        assert!(regex.is_match(&format!("{}ABAbAbEND", "ignored".repeat(10))));
    }

    #[test]
    fn memory_usage_covers_lazy_prefilter_at_compile_time() {
        let regex = Regex::new(r"(?:first|second)X").unwrap();
        let prog = &regex.inner.prog;
        let before = regex.memory_usage();
        assert!(prog.prefilter.get().is_none());
        let prefilter = prog.prefilter().unwrap();
        assert!(prefilter.has_starts());
        assert_eq!(before, regex.memory_usage());
        assert!(prog.memory_usage() >= prog.program_bytes() + std::mem::size_of_val(prefilter) + prefilter.memory_usage());
    }

    #[test]
    fn folded_head_probe_is_exact_without_an_automaton() {
        let regex = Regex::new(r"(?i)(?:a(?:b|[a-c]){0,48}X終)").unwrap();
        let input = format!("A{}x終{}", "b".repeat(48), "skip".repeat(50));
        assert!(folded_head(&regex.inner.prog).is_some());
        assert_eq!(regex.find(&input).unwrap().range(), 0..53);
        assert!(extract_literals(&regex.inner.prog).is_none());

        let regex = Regex::new(r"(?i)k[0-9]+").unwrap();
        assert!(folded_head(&regex.inner.prog).is_none());
        assert_eq!(regex.find(&format!("K42{}", "skip".repeat(50))).unwrap().as_str(), "K42");
    }

    #[test]
    fn terminal_guard_ignores_unpatched_links_from_an_impossible_branch() {
        let regex = Regex::new(r"(?:foo.*bar|x(?:yz)?\A)").unwrap();
        let haystack = format!("{}foo42bar", "ignored ".repeat(12));
        assert_eq!(regex.find(&haystack).unwrap().as_str(), "foo42bar");
    }

    #[test]
    fn required_endings_respect_utf8_and_ascii_folding() {
        let regex = Regex::new(r"^.*foo.*bar.*last").unwrap();
        let guard = regex.inner.prog.prefilter().unwrap();
        assert!(!guard.can_match("foo bar lasx repeated st"));
        assert!(guard.can_match("foo bar last"));

        let regex = Regex::new(r"(?i).*(?:foo|bar)X終").unwrap();
        let guard = regex.inner.prog.prefilter().unwrap();
        assert!(!guard.can_match("fooY終"));
        assert!(guard.can_match("BARx終"));

        let regex = Regex::new(r"(?i).*(?:foo|bar)K").unwrap();
        assert!(regex.is_match(&format!("{}fooK", "ignored".repeat(10))));
    }
}
