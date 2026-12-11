use std::cell::RefCell;

use crate::{
    exec::match_empty_width,
    prefilter::Prefilter,
    prog::{END_OF_INPUT, Inst, InstOp, Prog},
};

pub(super) const MAX_INSTS: usize = 16_384;
const MAX_SEEDS: usize = 128;
const SEED_POOL: usize = (39 * 1024) / size_of::<u16>();
const MAX_STATES: usize = 1200;
const HASH_SIZE: usize = 4096;
const UNICODE_EDGES: usize = 512;
const ACCEPTED: u16 = 1 << 15;
const DEAD: u16 = ACCEPTED - 1;

// Direct ASCII edges pack a relative state ID and an accept bit. Rare long
// jumps use the shared scalar-edge cache; the state stays the same size.
const SHORT_ACCEPTED: u8 = 1 << 7;
const SHORT_DEAD: u8 = SHORT_ACCEPTED - 1;
const DELTA_BIAS: i32 = 64;
#[derive(Clone, Copy)]
struct State {
    seed_start: u16,
    len: u8,
    previous: Option<u8>,
    // Starting new threads is disabled after accepting; only the surviving
    // higher-priority threads can replace the reported end.
    restart: bool,
    eof: Eof,
}

#[derive(Clone, Copy)]
enum Eof {
    Unknown,
    Rejected,
    Accepted,
    Bound,
}

impl State {
    fn seeds(self, pool: &[u16]) -> &[u16] {
        let start = usize::from(self.seed_start);
        &pool[start..start + usize::from(self.len)]
    }
}

struct Cache {
    program: u64,
    limit: usize,
    len: usize,
    cooldown: u8,
    evictions: usize,
    states: Vec<State>,
    seeds: Vec<u16>,
    ascii: Vec<[u8; 128]>,
    hash: [u16; HASH_SIZE],
    unicode: [u64; UNICODE_EDGES],
}

const _: () = assert!(SEED_POOL <= u16::MAX as usize);
const _: () = assert!(
    size_of::<Cache>()
        + MAX_STATES * size_of::<State>()
        + SEED_POOL * size_of::<u16>()
        + (MAX_STATES + 1) * 128
        + 10 * 1024
        <= 256 * 1024
);

const CACHE_SLOTS: usize = 4;

struct CacheRing {
    slots: [Option<Box<Cache>>; CACHE_SLOTS],
    current: usize,
    next: usize,
}

thread_local! {
    static CACHE: RefCell<CacheRing> = const { RefCell::new(CacheRing {
        slots: [const { None }; CACHE_SLOTS], current: 0, next: 0,
    }) };
}

impl CacheRing {
    fn select(&mut self, program: u64, limit: usize) -> &mut Cache {
        let matches = |slot: &Option<Box<Cache>>| slot.as_ref().is_some_and(|cache| cache.program == program);
        if !matches(&self.slots[self.current]) {
            self.current = self.slots.iter().position(matches).unwrap_or_else(|| {
                let index = self.next;
                self.next = (index + 1) % CACHE_SLOTS;
                index
            });
        }
        let cache = self.slots[self.current].get_or_insert_with(|| {
            Box::new(Cache {
                program,
                limit,
                len: 0,
                cooldown: 0,
                evictions: 0,
                states: Vec::new(),
                seeds: Vec::new(),
                ascii: vec![[0; 128]],
                hash: [0; HASH_SIZE],
                unicode: [0; UNICODE_EDGES],
            })
        });
        if cache.program != program || cache.limit != limit {
            cache.program = program;
            cache.limit = limit;
            cache.cooldown = 0;
            cache.clear();
        }
        cache.evictions = 0;
        cache
    }
}

// Warm caches grow with states actually reached, instead of reserving the full
// DFA budget in every slot as soon as a program is searched.
fn push_bounded<T>(items: &mut Vec<T>, item: T, limit: usize) {
    reserve_bounded(items, 1, limit);
    items.push(item);
}

fn reserve_bounded<T>(items: &mut Vec<T>, additional: usize, limit: usize) {
    let required = items.len() + additional;
    if required > items.capacity() {
        let capacity = (items.capacity() * 2).max(8).max(required).min(limit);
        items.reserve_exact(capacity - items.len());
    }
}

impl Cache {
    fn clear(&mut self) {
        self.hash.fill(0);
        self.unicode.fill(0);
        self.len = 0;
        self.seeds.clear();
    }

    fn intern(&mut self, seeds: &[u16], previous: Option<u8>, restart: bool) -> Option<u16> {
        let mut hash = u32::from(previous.unwrap_or(0)) | (u32::from(restart) << 8);
        for &seed in seeds {
            hash = (hash ^ u32::from(seed)).wrapping_mul(0x0100_0193);
        }
        hash ^= hash >> 16;
        let mut slot = hash as usize & (HASH_SIZE - 1);
        loop {
            let id = self.hash[slot];
            if id == 0 {
                if self.len == self.limit || self.seeds.len() + seeds.len() > SEED_POOL {
                    return None;
                }
                let state = State {
                    seed_start: self.seeds.len() as u16,
                    len: seeds.len() as u8,
                    previous,
                    restart,
                    eof: Eof::Unknown,
                };
                reserve_bounded(&mut self.seeds, seeds.len(), SEED_POOL);
                self.seeds.extend_from_slice(seeds);
                if self.len == self.states.len() {
                    push_bounded(&mut self.states, state, MAX_STATES);
                    push_bounded(&mut self.ascii, [0; 128], MAX_STATES + 1);
                } else {
                    self.states[self.len] = state;
                    self.ascii[self.len + 1].fill(0);
                }
                self.len += 1;
                self.hash[slot] = self.len as u16;
                return Some(self.len as u16);
            }
            let state = &self.states[usize::from(id - 1)];
            if state.previous == previous && state.restart == restart && state.seeds(&self.seeds) == seeds {
                return Some(id);
            }
            slot = (slot + 1) & (HASH_SIZE - 1);
        }
    }

    fn intern_after_eviction(&mut self, seeds: &[u16], previous: Option<u8>, restart: bool) -> Option<u16> {
        if let Some(id) = self.intern(seeds, previous, restart) {
            return Some(id);
        }
        if self.evictions != 0 {
            return None;
        }
        self.clear();
        self.evictions = 1;
        self.intern(seeds, previous, restart)
    }

    #[cold]
    fn transition(&mut self, prog: &Prog, id: u16, rune: u32) -> Option<(u16, bool)> {
        let index = usize::from(id - 1);
        let state = &self.states[index];
        let mut next = [0; MAX_SEEDS];
        let previous = context(rune);
        let (len, accept) = determinize_step(
            &prog.insts,
            &prog.runes,
            prog.start as u16,
            state.seeds(&self.seeds),
            state.restart,
            state.previous,
            previous,
            rune,
            &mut next,
        )?;
        let restart = state.restart && !accept;
        let evictions = self.evictions;
        let target = if !restart && len == 0 {
            DEAD
        } else {
            self.intern_after_eviction(&next[..len], previous, restart)?
        };
        // The source ID may now name a different subset after an eviction.
        Some((target | if accept { ACCEPTED } else { 0 }, evictions == self.evictions))
    }

    // An EOF transition may itself exceed the closure bound. Cache that
    // outcome too, but only after this state is actually reached at EOF.
    #[cold]
    fn compute_eof(&mut self, prog: &Prog, index: usize) -> Option<bool> {
        let state = self.states[index];
        let accepted = is_match_state(
            &prog.insts,
            prog.start as u16,
            state.seeds(&self.seeds),
            state.restart,
            state.previous,
        );
        self.states[index].eof = match accepted {
            Some(true) => Eof::Accepted,
            Some(false) => Eof::Rejected,
            None => Eof::Bound,
        };
        accepted
    }

    fn run<const BOOLEAN: bool, const LINE: bool>(
        &mut self, prog: &Prog, haystack: &str, mut pos: usize, anchored: bool, mut guard: Option<&Prefilter>,
    ) -> Option<(Option<Span>, usize)> {
        let all_bytes = haystack.as_bytes();
        let mut bytes = match guard {
            Some(_) => &all_bytes[..haystack.floor_char_boundary(64)],
            None => all_bytes,
        };
        let previous = context(
            all_bytes
                .get(pos.wrapping_sub(1))
                .copied()
                .map_or(END_OF_INPUT, u32::from),
        );
        let root = [prog.start as u16];
        let mut id = self.intern_after_eviction(if anchored { &root } else { &[] }, previous, !anchored)?;
        let mut earliest = pos;
        let mut matched = None;
        loop {
            if (!BOOLEAN || LINE) && !anchored {
                let state = &self.states[usize::from(id - 1)];
                if state.restart && state.len == 0 {
                    // A leading line anchor can only start after LF or at text start.
                    if LINE && state.previous.is_some_and(|p| p != b'\n') {
                        let Some(next) = memchr::memchr(b'\n', &bytes[pos..]) else {
                            return Some((matched, bytes.len()));
                        };
                        pos += next + 1;
                        id = self.intern_after_eviction(&[], Some(b'\n'), true)?;
                        continue;
                    }
                    earliest = pos;
                }
            }
            let Some(&byte) = bytes.get(pos) else {
                // A text anchor often rejects in a few bytes. Only scan the
                // whole haystack for a required ending if the DFA is still live.
                if let Some(prefilter) = guard.take() {
                    if !prefilter.can_match(haystack) {
                        return Some((None, pos));
                    }
                    bytes = all_bytes;
                    continue;
                }
                let index = usize::from(id - 1);
                let accepts = match self.states[index].eof {
                    Eof::Rejected => false,
                    Eof::Accepted => true,
                    Eof::Bound => return None,
                    Eof::Unknown => self.compute_eof(prog, index)?,
                };
                if accepts {
                    matched = Some(Span { earliest, end: pos });
                }
                return Some((matched, pos));
            };
            let (edge, width) = if byte.is_ascii() {
                let entry = self.ascii[usize::from(id)][usize::from(byte)];
                if entry != 0 {
                    if entry & SHORT_ACCEPTED != 0 {
                        matched = Some(Span { earliest, end: pos });
                        if BOOLEAN {
                            return Some((matched, pos));
                        }
                    }
                    let delta = entry & !SHORT_ACCEPTED;
                    if delta == SHORT_DEAD {
                        return Some((matched, pos));
                    }
                    id = id.wrapping_add(u16::from(delta)).wrapping_sub(DELTA_BIAS as u16);
                    pos += 1;
                    continue;
                }
                (self.ascii_edge(prog, id, byte)?, 1)
            } else {
                let rune = haystack[pos..].chars().next().expect("a UTF-8 rune boundary");
                (self.unicode_edge(prog, id, rune as u32)?, rune.len_utf8())
            };
            if edge & ACCEPTED != 0 {
                matched = Some(Span { earliest, end: pos });
                if BOOLEAN {
                    return Some((matched, pos));
                }
            }
            id = edge & !ACCEPTED;
            if id == DEAD {
                return Some((matched, pos));
            }
            pos += width;
        }
    }

    #[cold]
    fn ascii_edge(&mut self, prog: &Prog, id: u16, byte: u8) -> Option<u16> {
        let evictions = self.evictions;
        let edge = self.unicode_edge(prog, id, u32::from(byte))?;
        if evictions == self.evictions {
            let target = edge & !ACCEPTED;
            let delta = if target == DEAD { i32::from(SHORT_DEAD) } else { i32::from(target) - i32::from(id) + DELTA_BIAS };
            if target == DEAD || (1..i32::from(SHORT_DEAD)).contains(&delta) {
                let accepted = if edge & ACCEPTED != 0 { SHORT_ACCEPTED } else { 0 };
                self.ascii[usize::from(id)][usize::from(byte)] = delta as u8 | accepted;
            }
        }
        Some(edge)
    }

    fn unicode_edge(&mut self, prog: &Prog, id: u16, rune: u32) -> Option<u16> {
        let key = ((u64::from(id) << 21) | u64::from(rune)) << 16;
        let mut slot = (rune as usize ^ (rune as usize >> 7) ^ usize::from(id)) & (UNICODE_EDGES - 1);
        let entry = self.unicode[slot];
        if entry & !u64::from(u16::MAX) == key {
            return Some(entry as u16);
        }
        // Two ways keep a pair of hot Unicode transitions from evicting one
        // another on every scan, without touching the second way on a hit.
        if entry != 0 {
            let other = slot ^ (UNICODE_EDGES / 2);
            let alternate = self.unicode[other];
            if alternate & !u64::from(u16::MAX) == key {
                return Some(alternate as u16);
            }
            if alternate == 0 {
                slot = other;
            }
        }
        let (edge, store) = self.transition(prog, id, rune)?;
        if store {
            self.unicode[slot] = key | u64::from(edge);
        }
        Some(edge)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Span {
    pub(super) earliest: usize,
    pub(super) end: usize,
}

pub(super) fn cache_evictions() -> usize {
    CACHE.with_borrow(|ring| ring.slots[ring.current].as_ref().map_or(0, |cache| cache.evictions))
}

/// `None` means the DFA cannot decide within its resource bounds. A thread
/// keeps a small ring of caches keyed by non-reused program IDs.
pub(super) fn search(
    prog: &Prog, haystack: &str, start: usize, anchored: bool, boolean: bool, tiny: bool, guard: Option<&Prefilter>,
) -> Option<Option<Span>> {
    search_inner(prog, haystack, start, anchored, boolean, tiny, guard).map(|(span, _)| span)
}

/// Probe one candidate and return the last byte offset inspected so the
/// caller can bound the cumulative cost of retrying false positives.
pub(super) fn probe(prog: &Prog, haystack: &str, start: usize, boolean: bool) -> Option<(Option<Span>, usize)> {
    search_inner(prog, haystack, start, true, boolean, false, None)
}

fn search_inner(
    prog: &Prog, haystack: &str, start: usize, anchored: bool, boolean: bool, tiny: bool, guard: Option<&Prefilter>,
) -> Option<(Option<Span>, usize)> {
    if prog.dfa_id == 0 || prog.insts.len() > MAX_INSTS {
        CACHE.with_borrow_mut(|ring| {
            if let Some(cache) = &mut ring.slots[ring.current] {
                cache.evictions = 0;
            }
        });
        return None;
    }
    CACHE.with_borrow_mut(|ring| {
        let limit = if tiny { 4 } else { MAX_STATES };
        let cache = ring.select(prog.dfa_id, limit);
        if cache.cooldown != 0 {
            cache.cooldown -= 1;
            return None;
        }
        let line = !anchored && prog.cond.0 & crate::syntax::EmptyOp::BEGIN_LINE != 0;
        let result = match (boolean, line) {
            (true, false) => cache.run::<true, false>(prog, haystack, start, anchored, guard),
            (false, false) => cache.run::<false, false>(prog, haystack, start, anchored, guard),
            (true, true) => cache.run::<true, true>(prog, haystack, start, anchored, guard),
            (false, true) => cache.run::<false, true>(prog, haystack, start, anchored, guard),
        };
        if result.is_none() && cache.evictions != 0 {
            cache.clear();
            cache.evictions += 1;
            if !tiny {
                // Don't repeatedly pay to reconstruct an input's whole DFA
                // when its working set is larger than the cache.
                cache.cooldown = 8;
            }
        }
        result
    })
}

// These representatives retain only what Go's empty-width predicates read.
fn context(rune: u32) -> Option<u8> {
    match rune {
        END_OF_INPUT => None,
        10 => Some(b'\n'),
        48..=57 | 65..=90 | 95 | 97..=122 => Some(b'a'),
        _ => Some(b' '),
    }
}

#[inline]
fn pending_pc(
    pc: u16, seeds: &[u16], root: u16, restart: bool, stack: &[u16], stack_len: &mut usize, index: &mut usize,
) -> Option<u16> {
    if pc != 0 {
        Some(pc)
    } else if *stack_len != 0 {
        *stack_len -= 1;
        Some(stack[*stack_len])
    } else if *index < seeds.len() {
        let seed = seeds[*index];
        *index += 1;
        Some(seed)
    } else if restart && *index == seeds.len() {
        *index += 1;
        Some(root)
    } else {
        None
    }
}

/// Traverse an ordered epsilon closure and emit only the rune transitions
/// before the first accept. Out is higher priority than Arg; deduplicate PCs
/// at first visit, exactly as for capture-free Pike threads. Only a distinct
/// bound failure (`None`) can leave an incomplete subset.
pub(super) fn determinize_step(
    insts: &[Inst], runes: &[u32], root: u16, seeds: &[u16], restart: bool, previous: Option<u8>, next: Option<u8>,
    rune: u32, output: &mut [u16],
) -> Option<(usize, bool)> {
    let mut seen_bits = [0_u64; MAX_INSTS / 64];
    let mut emitted_bits = [0_u64; MAX_INSTS / 64];
    let mut pending = [0_u16; 256];
    let seen: &mut [u64] = &mut seen_bits;
    let emitted: &mut [u64] = &mut emitted_bits;
    let stack: &mut [u16] = &mut pending;
    let mut stack_len = 0;
    let mut len = 0;
    let mut index = 0;
    let mut pc = 0;
    loop {
        let Some(current) = pending_pc(pc, seeds, root, restart, stack, &mut stack_len, &mut index) else {
            break;
        };
        pc = current;
        if pc == 0 {
            continue;
        }
        let at = usize::from(pc);
        let bit = 1_u64 << (at % 64);
        let word = &mut seen[at / 64];
        if *word & bit != 0 {
            pc = 0;
            continue;
        }
        *word |= bit;
        let inst = insts[at];
        let op = inst.op();
        pc = inst.out() as u16;
        match op {
            InstOp::Fail => pc = 0,
            InstOp::Match => return Some((len, true)),
            InstOp::Nop | InstOp::Capture => {}
            InstOp::Alt => {
                if stack_len == stack.len() {
                    return None;
                }
                stack[stack_len] = inst.arg() as u16;
                stack_len += 1;
            }
            InstOp::EmptyWidth => {
                if !match_empty_width(previous, next, inst.arg() as u8) {
                    pc = 0;
                }
            }
            _ => {
                if rune != END_OF_INPUT && inst.matches(op, rune, runes) {
                    let target = inst.out() as usize;
                    let bit = 1_u64 << (target % 64);
                    let word = &mut emitted[target / 64];
                    if target != 0 && *word & bit == 0 {
                        if len == output.len() {
                            return None;
                        }
                        *word |= bit;
                        output[len] = target as u16;
                        len += 1;
                    }
                }
                pc = 0;
            }
        }
    }
    Some((len, false))
}

pub(super) fn is_match_state(
    insts: &[Inst], root: u16, seeds: &[u16], restart: bool, previous: Option<u8>,
) -> Option<bool> {
    let mut output = [];
    let Some((_, matched)) = determinize_step(insts, &[], root, seeds, restart, previous, None, END_OF_INPUT, &mut output)
    else {
        return None;
    };
    Some(matched)
}

/// Recover the earliest start that accepts at the *already selected* forward
/// end. Reversing the language ignores priority, deliberately: if any earlier
/// start could accept at this end, the forward search could not have selected
/// a later start. The subsequent anchored Pike replay determines captures.
pub(super) fn reverse_search(prog: &Prog, haystack: &str, lower: usize, end: usize, tiny: bool) -> Option<usize> {
    if prog.insts.len() > reverse::MAX_INSTS || prog.dfa_id == 0 {
        return None;
    }
    reverse::CACHE.with_borrow_mut(|cache| cache.search(prog, haystack, lower, end, tiny))
}

mod reverse {
    use std::cell::RefCell;

    use crate::{
        exec::match_empty_width,
        prog::{END_OF_INPUT, Inst, InstOp, Prog},
    };

    pub(super) const MAX_INSTS: usize = 128;
    const MAX_STATES: usize = 48;
    const UNKNOWN: u8 = u8::MAX;
    const ACCEPTED: u8 = 1 << 7;

    #[derive(Clone, Copy)]
    struct State {
        seeds: u128,
        next: Option<u8>,
        ascii: [u8; 128],
    }

    impl State {
        const EMPTY: Self = Self {
            seeds: 0,
            next: None,
            ascii: [UNKNOWN; 128],
        };
    }

    pub(super) struct Cache {
        id: u64,
        limit: usize,
        len: usize,
        incoming: [u128; MAX_INSTS],
        matches: u128,
        states: [State; MAX_STATES],
    }

    const _: () = assert!(size_of::<Cache>() <= 10 * 1024);

    thread_local! {
        pub(super) static CACHE: RefCell<Cache> = const { RefCell::new(Cache {
            id: 0, limit: 0, len: 0, incoming: [0; MAX_INSTS], matches: 0, states: [State::EMPTY; MAX_STATES],
        }) };
    }

    impl Cache {
        fn reset(&mut self, prog: &Prog, limit: usize) -> Option<()> {
            self.id = 0;
            self.limit = limit;
            self.len = 0;
            self.incoming.fill(0);
            self.matches = 0;
            // Compiling an impossible concatenation can leave abandoned
            // fragments with intrusive patch-list links instead of edges.
            let incoming = &mut self.incoming[..prog.insts.len()];
            let mut pending = 1_u128 << prog.start;
            let mut seen = pending;
            while pending != 0 {
                let pc = pending.trailing_zeros() as usize;
                let bit = 1_u128 << pc;
                pending &= pending - 1;
                let inst = prog.insts[pc];
                let mut link = |target: u32| -> Option<()> {
                    if target != 0 {
                        let target = target as usize;
                        *incoming.get_mut(target)? |= bit;
                        let next = 1_u128 << target;
                        pending |= next & !seen;
                        seen |= next;
                    }
                    Some(())
                };
                match inst.op() {
                    InstOp::Fail => {}
                    InstOp::Match => self.matches |= bit,
                    op => {
                        link(inst.out())?;
                        if op == InstOp::Alt {
                            link(inst.arg())?;
                        }
                    }
                }
            }
            self.id = prog.dfa_id;
            Some(())
        }

        fn intern(&mut self, seeds: u128, next: Option<u8>) -> Option<usize> {
            for i in 0..self.len {
                let state = &self.states[i];
                if state.seeds == seeds && state.next == next {
                    return Some(i);
                }
            }
            if self.len == self.limit {
                // A different input can repopulate the cache. This search
                // finishes using the caller's already-bounded Pike replay.
                self.len = 0;
                return None;
            }
            let i = self.len;
            self.states[i] = State {
                seeds,
                next,
                ..State::EMPTY
            };
            self.len += 1;
            Some(i)
        }

        pub(super) fn search(
            &mut self, prog: &Prog, haystack: &str, lower: usize, end: usize, tiny: bool,
        ) -> Option<usize> {
            if lower == end {
                return Some(end);
            }
            let limit = if tiny { 4 } else { MAX_STATES };
            if self.id != prog.dfa_id || self.limit != limit {
                self.reset(prog, limit)?;
            }
            let bytes = haystack.as_bytes();
            let mut at = end;
            let mut id = self.intern(self.matches, context(bytes.get(at).copied()))?;
            let mut first = None;
            loop {
                let previous = bytes.get(at.wrapping_sub(1)).copied();
                let (rune, width) = match previous {
                    None => (END_OF_INPUT, 0),
                    Some(b) if b < 128 => (u32::from(b), 1),
                    Some(_) => {
                        let rune = haystack[..at].chars().next_back().expect("a preceding UTF-8 rune");
                        (rune as u32, rune.len_utf8())
                    }
                };
                let known = if rune < 128 {
                    self.states[id].ascii[rune as usize]
                } else {
                    UNKNOWN
                };
                let transition = if known == UNKNOWN {
                    let (seeds, accept) = step(
                        &prog.insts,
                        &prog.runes,
                        &self.incoming,
                        prog.start,
                        self.states[id].seeds,
                        rune,
                        context(previous),
                        self.states[id].next,
                    );
                    // Encode the empty subset as a sentinel distinct from all interned states.
                    let next = if seeds == 0 {
                        MAX_STATES
                    } else {
                        self.intern(seeds, context(previous))?
                    };
                    let transition = next as u8 | if accept { ACCEPTED } else { 0 };
                    if rune < 128 {
                        self.states[id].ascii[rune as usize] = transition;
                    }
                    transition
                } else {
                    known
                };
                if transition & ACCEPTED != 0 {
                    first = Some(at);
                }
                id = usize::from(transition & !ACCEPTED);
                if at == lower || id == MAX_STATES {
                    return first;
                }
                at -= width;
            }
        }
    }

    fn context(byte: Option<u8>) -> Option<u8> {
        match byte {
            None => None,
            Some(b'\n') => Some(b'\n'),
            Some(b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' | b'_') => Some(b'a'),
            Some(_) => Some(b' '),
        }
    }

    // State is a set of PCs just after the input prefix ending at this boundary.
    // Close reversed epsilon arcs at this same boundary, then consume one rune
    // backward on reversed rune arcs. Captures impose no language constraint.
    fn step(
        insts: &[Inst], runes: &[u32], incoming: &[u128], start: u32, seeds: u128, rune: u32, left: Option<u8>,
        right: Option<u8>,
    ) -> (u128, bool) {
        let mut seen = seeds;
        let mut work = seeds;
        let mut out = 0;
        while work != 0 {
            let target = work.trailing_zeros() as usize;
            work &= work - 1;
            let mut predecessors = incoming[target];
            while predecessors != 0 {
                let pc = predecessors.trailing_zeros() as usize;
                let bit = 1 << pc;
                predecessors &= predecessors - 1;
                let inst = insts[pc];
                let op = inst.op();
                let epsilon = match op {
                    InstOp::Alt | InstOp::Nop | InstOp::Capture => true,
                    InstOp::EmptyWidth => match_empty_width(left, right, inst.arg() as u8),
                    InstOp::Match | InstOp::Fail => false,
                    _ => {
                        if rune != END_OF_INPUT && inst.matches(op, rune, runes) {
                            out |= bit;
                        }
                        false
                    }
                };
                if epsilon && seen & bit == 0 {
                    seen |= bit;
                    work |= bit;
                }
            }
        }
        (out, seen & (1 << start) != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Regex;

    #[test]
    fn forward_cache_handles_large_programs_and_wide_subsets() {
        let regex = Regex::new(r"(?i)(?:zz|a{1000}b{1000}c{1000}d{1000}e{200})").unwrap();
        let prog = &regex.inner.prog;
        assert!(prog.insts.len() > 4096);
        let result = search(prog, "xxZZ", 0, false, true, false, None);
        assert!(matches!(result, Some(Some(span)) if span.end == 4));

        let regex = Regex::new(r"(?:([a-c]){0,48}X終)").unwrap();
        let haystack = format!("{}X終", "a".repeat(80));
        let result = search(&regex.inner.prog, &haystack, 0, false, false, false, None);
        assert!(matches!(result, Some(Some(span)) if span.end == haystack.len()));
    }

    #[test]
    fn four_programs_keep_their_eof_states_when_interleaved() {
        let patterns = ["a+$", "b+$", "c+$", "d+$"];
        let regexes = patterns.map(|pattern| Regex::new(pattern).unwrap());
        let inputs = ["aa", "bb", "cc", "dd"];
        for _ in 0..2 {
            for (regex, input) in regexes.iter().zip(inputs) {
                let result = search(&regex.inner.prog, input, 0, true, true, false, None);
                assert!(matches!(result, Some(Some(span)) if span.end == input.len()));
            }
            CACHE.with_borrow(|ring| {
                for regex in &regexes {
                    let cache = ring
                        .slots
                        .iter()
                        .flatten()
                        .find(|cache| cache.program == regex.inner.prog.dfa_id)
                        .unwrap();
                    assert!(
                        cache.states[..cache.len]
                            .iter()
                            .any(|state| matches!(state.eof, Eof::Accepted))
                    );
                }
            });
        }
    }

    #[test]
    fn multiline_skip_preserves_utf8_context_and_live_threads() {
        let regex = Regex::new(r"(?m)^\b(?:foo\nbar|tail)$").unwrap();
        let haystack = "éfoo\nfoo\nbar\nignored\n tail\ntail";
        let result = search(&regex.inner.prog, haystack, 0, false, false, false, None);
        assert!(matches!(result, Some(Some(span)) if &haystack[span.earliest..span.end] == "foo\nbar"));
        let result = search(&regex.inner.prog, haystack, 1 + "éfoo\nfoo\nbar".len(), false, false, false, None);
        assert!(matches!(result, Some(Some(span)) if &haystack[span.earliest..span.end] == "tail"));
    }

    #[test]
    fn reverse_ignores_unpatched_links_from_dead_branches() {
        use crate::{exec::find_with_tier, verify_tiers::Tier};

        let regex = Regex::new(r"[a-z]{60}(?:foo|x(?:yz)?\Aq)").unwrap();
        let prog = &regex.inner.prog;
        let haystack = format!("!!!!!{}foo", "a".repeat(60));
        assert!(prog.insts.len() <= reverse::MAX_INSTS);
        // Reverse construction must be safe even when the long path later
        // exhausts its state budget and falls back to Pike replay.
        let _ = reverse_search(prog, &haystack, 0, haystack.len(), false);
        for tier in [
            Tier::Auto,
            Tier::PrefilterLazyDfa,
            Tier::LazyDfaOnly,
            Tier::TinyCacheLazyDfa,
            Tier::OnePass,
            Tier::BitState,
            Tier::PikeOnly,
        ] {
            assert_eq!(find_with_tier(prog, &haystack, 0, tier), Some((5, 68)), "{tier:?}");
        }
    }
}
