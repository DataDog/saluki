use std::cell::RefCell;

use memchr::{
    memchr,
    memmem::{self, Finder},
};

use crate::{
    prog::{InstOp, Prog, END_OF_INPUT},
    syntax::EmptyOp,
};

pub(crate) const UNMATCHED: usize = usize::MAX;

#[inline]
pub(crate) fn is_match(prog: &Prog, haystack: &str) -> bool {
    let Some(latest) = haystack.len().checked_sub(prog.min_input_len) else {
        return false;
    };
    if prog.prefix.complete {
        let literal = prog.prefix.literal.as_bytes();
        if literal.is_empty() {
            return true;
        }
        return if latest == 0 {
            haystack.as_bytes() == literal
        } else {
            next_prefix(literal, None, haystack, 0, latest).is_some()
        };
    }
    if prog.cond.0 & EmptyOp::BEGIN_TEXT != 0 && prog.linear {
        return anchored_linear_end(prog, haystack).is_some();
    }
    search(prog, None, haystack, 0, &mut [])
}

pub(crate) fn find(prog: &Prog, haystack: &str, start: usize) -> Option<(usize, usize)> {
    if prog.cond.0 & EmptyOp::BEGIN_TEXT != 0 && prog.linear {
        if start != 0 || haystack.len() < prog.min_input_len {
            return None;
        }
        return anchored_linear_end(prog, haystack).map(|end| (0, end));
    }
    let mut slots = [UNMATCHED; 2];
    search(prog, None, haystack, start, &mut slots).then_some((slots[0], slots[1]))
}

#[inline]
fn anchored_linear_end(prog: &Prog, haystack: &str) -> Option<usize> {
    let assertions = prog.cond.0 & !EmptyOp::BEGIN_TEXT;
    let literal = &prog.prefix.literal;
    if assertions != 0 && !context_matches(haystack, 0, assertions)
        || !literal.is_empty() && !haystack.starts_with(literal.as_ref())
    {
        return None;
    }
    run_linear_at(prog, haystack, prog.prefix_end, literal.len(), &mut [])
}

pub(crate) fn captures_read(prog: &Prog, haystack: &str, start: usize, slots: &mut [usize]) -> bool {
    read_captures(prog, None, haystack, start, slots)
}

fn read_captures(prog: &Prog, finder: Option<&Finder<'_>>, haystack: &str, start: usize, slots: &mut [usize]) -> bool {
    debug_assert!(slots.len().is_multiple_of(2));
    slots.fill(UNMATCHED);
    let len = slots.len().min(prog.slots);
    search(prog, finder, haystack, start, &mut slots[..len])
}

pub(crate) struct FindAll<'p, 'h> {
    prog: &'p Prog,
    finder: Option<Finder<'p>>,
    haystack: &'h str,
    start: usize,
    previous_end: usize,
}

pub(crate) fn find_all<'p, 'h>(prog: &'p Prog, haystack: &'h str) -> FindAll<'p, 'h> {
    let literal = prog.prefix.literal.as_bytes();
    let finder = (haystack.len() >= prog.min_input_len
        && haystack.len() > SHORT_HAYSTACK
        && literal.len() > 1
        && prog.cond.0 & EmptyOp::BEGIN_TEXT == 0)
        .then(|| Finder::new(literal));
    FindAll {
        prog,
        finder,
        haystack,
        start: 0,
        previous_end: UNMATCHED,
    }
}

impl FindAll<'_, '_> {
    pub(crate) fn next_match(&mut self) -> Option<(usize, usize)> {
        let mut slots = [UNMATCHED; 2];
        self.advance::<false>(&mut slots).then_some((slots[0], slots[1]))
    }

    pub(crate) fn next_captures(&mut self, slots: &mut [usize]) -> bool {
        if slots.is_empty() {
            return self.next_match().is_some();
        }
        self.advance::<true>(slots)
    }

    fn advance<const CAPTURES: bool>(&mut self, slots: &mut [usize]) -> bool {
        let haystack = self.haystack;
        while self.start <= haystack.len() {
            let found = if CAPTURES {
                read_captures(self.prog, self.finder.as_ref(), haystack, self.start, slots)
            } else {
                search(self.prog, self.finder.as_ref(), haystack, self.start, slots)
            };
            if !found {
                break;
            }
            let (start, end) = (slots[0], slots[1]);
            let (next, accept) = next_match_cursor(haystack.as_bytes(), start, end, self.previous_end);
            self.previous_end = end;
            self.start = next;
            if accept {
                return true;
            }
        }
        self.start = haystack.len() + 1;
        false
    }
}

#[inline]
fn next_match_cursor(bytes: &[u8], start: usize, end: usize, previous_end: usize) -> (usize, bool) {
    if start != end {
        return (end, true);
    }

    // A match ends at a UTF-8 boundary. At EOF, advance past the input.
    let width = if end < bytes.len() {
        let b = bytes[end];
        if b < 0x80 {
            1
        } else if b < 0xe0 {
            2
        } else if b < 0xf0 {
            3
        } else {
            4
        }
    } else {
        1
    };
    (end + width, end != previous_end)
}

const SHORT_HAYSTACK: usize = 64;

fn next_prefix(
    literal: &[u8], finder: Option<&Finder<'_>>, haystack: &str, start: usize, latest: usize,
) -> Option<usize> {
    if start > latest {
        return None;
    }
    let Some(&first) = literal.first() else {
        return Some(start);
    };
    let input = &haystack.as_bytes()[start..latest + literal.len()];
    if start == latest {
        return input.starts_with(literal).then_some(start);
    }
    let offset = if literal.len() == 1 {
        memchr(first, input)?
    } else if let Some(finder) = finder {
        finder.find(input)?
    } else if input.len() <= SHORT_HAYSTACK {
        let last = literal.len() - 1;
        let probe = if !first.is_ascii() && literal[last].is_ascii() {
            last
        } else {
            0
        };
        let starts = &input[probe..=probe + latest - start];
        let mut offset = 0;
        loop {
            offset += memchr(literal[probe], &starts[offset..])?;
            if input[offset..].starts_with(literal) {
                break offset;
            }
            offset += 1;
        }
    } else {
        let offset = memchr(first, &input[..=latest - start])?;
        offset + memmem::find(&input[offset..], literal)?
    };
    Some(start + offset)
}

const MAX_BITSTATE_INSTS: usize = 500;
const MAX_BITSTATE_BITS: usize = 256 * 1024;

fn search(prog: &Prog, finder: Option<&Finder<'_>>, haystack: &str, start: usize, slots: &mut [usize]) -> bool {
    let Some(latest) = haystack.len().checked_sub(prog.min_input_len) else {
        return false;
    };
    if start > latest {
        return false;
    }
    debug_assert!(haystack.is_char_boundary(start));
    let anchored = prog.cond.0 & EmptyOp::BEGIN_TEXT != 0;
    let literal = prog.prefix.literal.as_bytes();
    let first = if anchored {
        if start != 0 || !context_matches(haystack, 0, prog.cond.0) || !haystack.as_bytes().starts_with(literal) {
            return false;
        }
        0
    } else if let Some(first) = next_prefix(literal, finder, haystack, start, latest) {
        first
    } else {
        return false;
    };
    if prog.prefix.complete {
        record_match(slots, first, first + literal.len());
        return true;
    }
    let next_inst = prog.insts[prog.prefix_end as usize];
    if slots.len() <= 2 && next_inst.op() == InstOp::Match && (anchored || prog.cond.0 == 0) {
        record_match(slots, first, first + literal.len());
        return true;
    }
    let latest = if anchored { 0 } else { latest };
    if prog.linear || prog.one_pass.is_some() {
        let mut candidate = first;
        loop {
            if run_linear(prog, haystack, candidate, slots) {
                return true;
            }
            if candidate >= latest {
                break;
            }
            let next = candidate + step(haystack, candidate).1;
            let Some(at) = next_prefix(literal, finder, haystack, next, latest) else {
                break;
            };
            candidate = at;
        }
        slots.fill(UNMATCHED);
        return false;
    }
    if anchored {
        let op = next_inst.op();
        if matches!(
            op,
            InstOp::Rune | InstOp::Rune1 | InstOp::RuneFold | InstOp::RuneAny | InstOp::RuneAnyNotNL
        ) && !next_inst.matches(op, step(haystack, literal.len()).0, &prog.runes)
        {
            return false;
        }
    }
    let stride = haystack.len() + 1;
    let inst_count = prog.insts.len();
    SCRATCH.with(|scratch| {
        let mut scratch = scratch.borrow_mut();
        if inst_count <= MAX_BITSTATE_INSTS && stride <= MAX_BITSTATE_BITS / inst_count {
            scratch.bitstate(prog, finder, haystack, first, latest, slots)
        } else {
            scratch.pike(prog, finder, haystack, first, latest, slots)
        }
    })
}

#[inline]
fn record_match(slots: &mut [usize], start: usize, end: usize) {
    if slots.len() >= 2 {
        slots[0] = start;
        slots[1] = end;
    }
}

#[inline]
#[expect(
    clippy::question_mark,
    reason = "Aeneas does not model the Option Try implementation"
)]
fn write_capture(slots: &mut [usize], index: usize, pos: usize) -> Option<usize> {
    let Some(slot) = slots.get_mut(index) else {
        return None;
    };
    let previous = *slot;
    *slot = pos;
    Some(previous)
}

#[inline]
fn step(haystack: &str, pos: usize) -> (u32, usize) {
    match haystack.as_bytes().get(pos) {
        None => (END_OF_INPUT, 0),
        Some(&b) if b.is_ascii() => (u32::from(b), 1),
        Some(_) => {
            let rune = haystack[pos..].chars().next().expect("position is on a rune boundary");
            (rune as u32, rune.len_utf8())
        }
    }
}

#[inline]
fn is_word(b: u8) -> bool {
    matches!(b, b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' | b'_')
}

#[inline]
fn context_matches(haystack: &str, pos: usize, mask: u8) -> bool {
    let prev = haystack.as_bytes().get(pos.wrapping_sub(1)).copied();
    let next = haystack.as_bytes().get(pos).copied();
    match_empty_width(prev, next, mask)
}

#[inline]
fn match_empty_width(prev: Option<u8>, next: Option<u8>, mask: u8) -> bool {
    if mask & EmptyOp::BEGIN_TEXT != 0 && prev.is_some()
        || mask & EmptyOp::END_TEXT != 0 && next.is_some()
        || mask & EmptyOp::BEGIN_LINE != 0 && prev.is_some_and(|b| b != b'\n')
        || mask & EmptyOp::END_LINE != 0 && next.is_some_and(|b| b != b'\n')
    {
        return false;
    }
    let boundary = mask & (EmptyOp::WORD_BOUNDARY | EmptyOp::NO_WORD_BOUNDARY);
    boundary == 0 || {
        let word_changes = prev.is_some_and(is_word) != next.is_some_and(is_word);
        if word_changes {
            boundary == EmptyOp::WORD_BOUNDARY
        } else {
            boundary == EmptyOp::NO_WORD_BOUNDARY
        }
    }
}

// Candidate start already passed the exact prefix test. Group zero does not depend on skipped captures.
fn entry(prog: &Prog, haystack: &str, start: usize, nslots: usize) -> (u32, usize) {
    if nslots <= 2 {
        if prog.cond.0 == 0 || prog.cond.0 & EmptyOp::BEGIN_TEXT != 0 || context_matches(haystack, start, prog.cond.0) {
            (prog.prefix_end, start + prog.prefix.literal.len())
        } else {
            (0, start)
        }
    } else {
        (prog.start, start)
    }
}

fn run_linear(prog: &Prog, haystack: &str, start: usize, slots: &mut [usize]) -> bool {
    let (pc, pos) = entry(prog, haystack, start, slots.len());
    if let Some(end) = run_linear_at(prog, haystack, pc, pos, slots) {
        record_match(slots, start, end);
        return true;
    }
    false
}

#[inline]
fn run_linear_at(prog: &Prog, haystack: &str, mut pc: u32, mut pos: usize, slots: &mut [usize]) -> Option<usize> {
    let mut next = step(haystack, pos);
    loop {
        let inst = prog.insts[pc as usize];
        let op = inst.op();
        match op {
            InstOp::Fail => return None,
            InstOp::Match => return Some(pos),
            InstOp::Nop => {}
            InstOp::Capture => {
                write_capture(slots, inst.arg() as usize, pos);
            }
            InstOp::EmptyWidth => {
                if !context_matches(haystack, pos, inst.arg() as u8) {
                    return None;
                }
            }
            InstOp::Alt => {
                pc = prog
                    .one_pass
                    .as_ref()
                    .expect("only one-pass programs can branch")
                    .next(inst, next.0);
                continue;
            }
            _ => {
                if !inst.matches(op, next.0, &prog.runes) {
                    return None;
                }
                pos += next.1;
                next = step(haystack, pos);
            }
        }
        pc = inst.out();
    }
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = const { RefCell::new(Scratch::new()) };
}

#[derive(Clone, Copy)]
struct Job {
    pc: u32,
    pos: usize,
}

impl Job {
    const ZERO: Self = Self { pc: 0, pos: 0 };
}

const RESTORE: u32 = 1 << 31;

struct Scratch {
    visited: [u64; MAX_BITSTATE_BITS / 64],
    jobs: Buffer<Job, 128>,
    seen: Buffer<usize, 512>,
    next_stamp: usize,
    queues: [Queue; 2],
    initial: Buffer<usize, 16>,
}

impl Scratch {
    const fn new() -> Self {
        Self {
            visited: [0; MAX_BITSTATE_BITS / 64],
            jobs: Buffer::new(Job::ZERO),
            seen: Buffer::new(0),
            next_stamp: 1,
            queues: [Queue::new(), Queue::new()],
            initial: Buffer::new(UNMATCHED),
        }
    }

    fn bitstate(
        &mut self, prog: &Prog, finder: Option<&Finder<'_>>, haystack: &str, mut start: usize, latest: usize,
        slots: &mut [usize],
    ) -> bool {
        let stride = haystack.len() + 1;
        let visited = &mut self.visited[..(stride * prog.insts.len()).div_ceil(64)];
        visited.fill(0);
        self.jobs.clear();
        let jobs = &mut self.jobs;
        loop {
            let (mut pc, mut pos) = entry(prog, haystack, start, slots.len());
            loop {
                while pc != 0 {
                    let at = pc as usize * stride + pos;
                    let flag = 1 << (at % 64);
                    let word = &mut visited[at / 64];
                    if *word & flag != 0 {
                        break;
                    }
                    *word |= flag;
                    let inst = prog.insts[pc as usize];
                    let op = inst.op();
                    match op {
                        InstOp::Fail => break,
                        InstOp::Match => {
                            record_match(slots, start, pos);
                            return true;
                        }
                        InstOp::Nop => {}
                        InstOp::Alt => {
                            let arg = inst.arg();
                            if arg != 0 {
                                if slots.is_empty() && prog.insts[arg as usize].op() == InstOp::Match {
                                    return true;
                                }
                                // Visit the lower-priority branch only after the first branch fails.
                                jobs.push(Job { pc: arg, pos });
                            }
                        }
                        InstOp::Capture => {
                            if let Some(previous) = write_capture(slots, inst.arg() as usize, pos) {
                                jobs.push(Job {
                                    pc: RESTORE | inst.arg(),
                                    pos: previous,
                                });
                            }
                        }
                        InstOp::EmptyWidth => {
                            if !context_matches(haystack, pos, inst.arg() as u8) {
                                break;
                            }
                        }
                        _ => {
                            let (rune, width) = step(haystack, pos);
                            if !inst.matches(op, rune, &prog.runes) {
                                break;
                            }
                            pos += width;
                        }
                    }
                    pc = inst.out();
                }
                loop {
                    let Some(job) = jobs.pop() else {
                        pc = 0;
                        break;
                    };
                    if job.pc & RESTORE == 0 {
                        pc = job.pc;
                        pos = job.pos;
                        break;
                    }
                    slots[(job.pc & !RESTORE) as usize] = job.pos;
                }
                if pc == 0 {
                    break;
                }
            }
            if start >= latest {
                return false;
            }
            let next = start + step(haystack, start).1;
            let Some(candidate) = next_prefix(prog.prefix.literal.as_bytes(), finder, haystack, next, latest) else {
                return false;
            };
            start = candidate;
        }
    }

    fn pike(
        &mut self, prog: &Prog, finder: Option<&Finder<'_>>, haystack: &str, mut pos: usize, latest: usize,
        slots: &mut [usize],
    ) -> bool {
        let [a, b] = &mut self.queues;
        let (mut current, mut next) = (a, b);
        current.clear();
        next.clear();
        // Reserve a distinct stamp for each byte offset, including end of input.
        let stamps = self.seen.grow(prog.insts.len(), 0);
        let mut base = self.next_stamp;
        let span = haystack.len() + 1;
        self.next_stamp = if let Some(next) = base.checked_add(span) {
            next
        } else {
            stamps.fill(0);
            base = 1;
            base + span
        };
        // The queues use disjoint offsets, so they share one stamp array.
        let mut seen = Seen { stamps, base };
        let jobs = &mut self.jobs;
        jobs.clear();
        // The VM supplies the end of group zero at InstOp::Match.
        let width = if slots.len() == 2 { 1 } else { slots.len() };
        let mut start_slot = [0];
        let initial = match width {
            0 => &mut [][..],
            1 => &mut start_slot[..],
            _ => self.initial.reset(width, UNMATCHED),
        };
        let first_byte = prog.prefix.literal.as_bytes().first().copied();
        let mut matched = false;
        // `pos` is already the first possible start. Only consult the prefix finder again
        // when both queues are empty and no match has ended.
        let mut skip = false;
        loop {
            if current.ready.len() == 0 {
                if matched {
                    break;
                }
                if skip {
                    let Some(candidate) = next_prefix(prog.prefix.literal.as_bytes(), finder, haystack, pos, latest)
                    else {
                        break;
                    };
                    pos = candidate;
                }
            }
            if !matched && pos <= latest && first_byte.is_none_or(|b| haystack.as_bytes().get(pos) == Some(&b)) {
                if let Some(start) = initial.first_mut() {
                    *start = pos;
                }
                add(prog, current, &mut seen, jobs, prog.start, haystack, pos, initial);
            }
            let (rune, bytes) = step(haystack, pos);
            for (i, &pc) in current.ready.as_slice().iter().enumerate() {
                let inst = prog.insts[pc as usize];
                let op = inst.op();
                if op == InstOp::Match {
                    if width == 0 {
                        return true;
                    }
                    let caps = current.caps.as_slice();
                    if width == 1 {
                        slots[0] = caps[i];
                    } else {
                        slots.copy_from_slice(&caps[i * width..(i + 1) * width]);
                    }
                    slots[1] = pos;
                    if next.ready.len() == 0 {
                        return true;
                    }
                    matched = true;
                    // Keep only already enqueued, higher-priority threads.
                    break;
                }
                if bytes != 0 && inst.matches(op, rune, &prog.runes) {
                    let cap = if width == 0 {
                        &mut []
                    } else {
                        &mut current.caps.as_mut_slice()[i * width..(i + 1) * width]
                    };
                    add(prog, next, &mut seen, jobs, inst.out(), haystack, pos + bytes, cap);
                }
            }
            if bytes == 0 {
                break;
            }
            pos += bytes;
            skip = true;
            current.clear();
            std::mem::swap(&mut current, &mut next);
        }
        matched
    }
}

struct Queue {
    ready: Buffer<u32, 512>,
    caps: Buffer<usize, 128>,
}

impl Queue {
    const fn new() -> Self {
        Self {
            ready: Buffer::new(0),
            caps: Buffer::new(UNMATCHED),
        }
    }

    fn clear(&mut self) {
        self.ready.clear();
        self.caps.clear();
    }
}

struct Seen<'a> {
    stamps: &'a mut [usize],
    base: usize,
}

#[inline]
fn visit_pc(stamps: &mut [usize], pc: usize, stamp: usize) -> bool {
    let previous = &mut stamps[pc];
    if *previous == stamp {
        return false;
    }
    *previous = stamp;
    true
}

fn add(
    prog: &Prog, queue: &mut Queue, seen: &mut Seen<'_>, jobs: &mut Buffer<Job, 128>, mut pc: u32, haystack: &str,
    pos: usize, slots: &mut [usize],
) {
    let stamp = seen.base + pos;
    loop {
        while pc != 0 {
            if !visit_pc(seen.stamps, pc as usize, stamp) {
                break;
            }
            let inst = prog.insts[pc as usize];
            match inst.op() {
                InstOp::Fail => break,
                InstOp::Alt => {
                    if inst.arg() != 0 {
                        jobs.push(Job { pc: inst.arg(), pos: 0 });
                    }
                }
                InstOp::Nop => {}
                InstOp::Capture => {
                    if let Some(previous) = write_capture(slots, inst.arg() as usize, pos) {
                        jobs.push(Job {
                            pc: RESTORE | inst.arg(),
                            pos: previous,
                        });
                    }
                }
                InstOp::EmptyWidth => {
                    if !context_matches(haystack, pos, inst.arg() as u8) {
                        break;
                    }
                }
                _ => {
                    queue.ready.push(pc);
                    if !slots.is_empty() {
                        queue.caps.extend(slots);
                    }
                    break;
                }
            }
            pc = inst.out();
        }
        loop {
            let Some(job) = jobs.pop() else {
                return;
            };
            if job.pc & RESTORE == 0 {
                pc = job.pc;
                break;
            }
            slots[(job.pc & !RESTORE) as usize] = job.pos;
        }
    }
}

// Keep common searches off the heap on the first call. Retain any spill capacity per thread.
struct Buffer<T, const N: usize> {
    inline: [T; N],
    len: usize,
    heap: Option<Vec<T>>,
}

impl<T, const N: usize> Buffer<T, N>
where
    T: Copy,
{
    const fn new(value: T) -> Self {
        Self {
            inline: [value; N],
            len: 0,
            heap: None,
        }
    }

    fn len(&self) -> usize {
        self.heap.as_ref().map_or(self.len, Vec::len)
    }

    fn as_slice(&self) -> &[T] {
        self.heap.as_deref().unwrap_or(&self.inline[..self.len])
    }

    fn as_mut_slice(&mut self) -> &mut [T] {
        self.heap.as_deref_mut().unwrap_or(&mut self.inline[..self.len])
    }

    fn clear(&mut self) {
        if let Some(heap) = &mut self.heap {
            heap.clear();
        } else {
            self.len = 0;
        }
    }

    fn spill(&mut self, required: usize) -> &mut Vec<T> {
        self.heap.get_or_insert_with(|| {
            let mut heap = Vec::with_capacity(required.max(N * 2));
            heap.extend_from_slice(&self.inline[..self.len]);
            heap
        })
    }

    fn grow(&mut self, len: usize, value: T) -> &mut [T] {
        if self.heap.is_none() && len <= N {
            self.len = self.len.max(len);
            &mut self.inline[..self.len]
        } else {
            let heap = self.spill(len);
            heap.resize(heap.len().max(len), value);
            heap
        }
    }

    fn reset(&mut self, len: usize, value: T) -> &mut [T] {
        self.clear();
        if self.heap.is_none() && len <= N {
            self.len = len;
            let items = &mut self.inline[..len];
            items.fill(value);
            items
        } else {
            let heap = self.spill(len);
            heap.resize(len, value);
            heap
        }
    }

    #[inline]
    fn push(&mut self, value: T) {
        if self.heap.is_none() && self.len < N {
            self.inline[self.len] = value;
            self.len += 1;
        } else {
            self.spill(self.len + 1).push(value);
        }
    }

    fn extend(&mut self, items: &[T]) {
        let end = self.len + items.len();
        if self.heap.is_none() && end <= N {
            self.inline[self.len..end].copy_from_slice(items);
            self.len = end;
        } else {
            self.spill(end).extend_from_slice(items);
        }
    }

    #[inline]
    fn pop(&mut self) -> Option<T> {
        if let Some(heap) = &mut self.heap {
            heap.pop()
        } else if self.len == 0 {
            None
        } else {
            self.len -= 1;
            Some(self.inline[self.len])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compile::compile, syntax, Limits};

    fn program(pattern: &str, limits: Limits) -> Prog {
        let mut parsed = syntax::parse_perl(pattern, limits).unwrap();
        syntax::simplify(&mut parsed.regexp);
        compile(parsed, limits).unwrap().0
    }

    #[test]
    fn impossible_runes_compile_to_fail() {
        for pattern in [r"b\x{DFFF}b0", r"[\x{D800}\x{DFFF}]", r"\p{^Any}"] {
            let prog = program(pattern, Limits::default());
            assert_eq!(prog.insts[prog.start as usize].op(), InstOp::Fail, "{pattern}");
            assert_eq!(find(&prog, "bb0\u{fffd}", 0), None, "{pattern}");
        }
        let prog = program(r"(?:a\x{DFFF})*b|c", Limits::default());
        assert_eq!(find(&prog, "abc", 0), Some((1, 2)));
    }

    #[test]
    fn case_fold_matches_the_entire_four_rune_orbit() {
        let prog = program("(?i:\u{345})", Limits::default());
        for input in ["\u{345}", "Ι", "ι", "\u{1fbe}"] {
            assert_eq!(find(&prog, input, 0), Some((0, input.len())));
        }
        assert_eq!(find(&prog, "i", 0), None);
    }

    #[test]
    fn property_union_preserves_gaps_and_becomes_empty_when_negated() {
        let prog = program(r"[\p{^ASCII}\P{ASCII}\p{Lu}b]", Limits::default());
        for input in ["B", "b", "é"] {
            assert!(is_match(&prog, input), "{input}");
        }
        for input in ["a", "7", "\x7f"] {
            assert!(!is_match(&prog, input), "{input}");
        }

        let prog = program(r"[^\p{^Cs}a-z[:^space:]\p{^Lu}]", Limits::default());
        assert_eq!(prog.insts[prog.start as usize].op(), InstOp::Fail);
    }

    #[test]
    fn capture_participation_agrees_across_vm_tiers() {
        let pattern = r"\A(?:(a)|(β))+\z";
        let one_pass = program(pattern, Limits::default());
        assert!(one_pass.one_pass.is_some());
        let base_bytes = size_of_val(&*one_pass.insts) + size_of_val(&*one_pass.runes);
        let general = program(
            pattern,
            Limits {
                compiled_bytes: base_bytes,
                ..Limits::default()
            },
        );
        assert_eq!(general.memory_usage(), base_bytes);
        assert!(general.one_pass.is_none());

        let mut slots = [UNMATCHED; 6];
        for prog in [&one_pass, &general] {
            assert!(captures_read(prog, "aβa", 0, &mut slots));
            assert_eq!(slots, [0, 4, 3, 4, 1, 3]);
        }

        let mut input = "aβ".repeat(MAX_BITSTATE_BITS / general.insts.len() / "aβ".len() + 1);
        input.push('a');
        let end = input.len();
        assert!(general.insts.len() * (end + 1) > MAX_BITSTATE_BITS);
        assert!(captures_read(&general, &input, 0, &mut slots));
        assert_eq!(slots, [0, end, end - 1, end, end - 3, end - 1]);
    }

    #[test]
    fn nullable_repetition_advances_by_rune_and_retains_empty_capture() {
        let prog = program(r"(a?)*", Limits::default());
        let mut matches = find_all(&prog, "aβ");
        let mut slots = [UNMATCHED; 4];
        assert!(matches.next_captures(&mut slots));
        assert_eq!(slots, [0, 1, 0, 1]);
        assert!(matches.next_captures(&mut slots));
        assert_eq!(slots, [3, 3, 3, 3]);
        assert!(!matches.next_captures(&mut slots));
    }

    #[test]
    fn counted_classes_share_runes_and_charge_exact_retained_bytes() {
        let pattern = "[a-b]{100}";
        let prog = program(pattern, Limits::default());
        assert_eq!(prog.insts.len(), 102);
        assert_eq!(&*prog.runes, &[u32::from(b'a'), u32::from(b'b')]);

        let compiled_bytes = prog.memory_usage() - 1;
        let mut parsed = syntax::parse_perl(pattern, Limits::default()).unwrap();
        syntax::simplify(&mut parsed.regexp);
        let err = compile(
            parsed,
            Limits {
                compiled_bytes,
                ..Limits::default()
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), crate::ErrorKind::ResourceLimit);
        assert_eq!(err.span(), Some(0..pattern.len()));
    }

    #[test]
    fn compacted_classes_keep_their_runes_after_dead_classes_and_literals() {
        let prog = program("[a-c](?:[g-h]){0}z[β-γ]([m-p])", Limits::default());
        assert_eq!(&*prog.runes, &['a', 'c', 'β', 'γ', 'm', 'p'].map(u32::from));
        let mut slots = [UNMATCHED; 4];
        assert!(captures_read(&prog, "háazγp", 0, &mut slots));
        assert_eq!(slots, [3, 8, 7, 8]);
        assert!(!is_match(&prog, "gzβm"));
    }
}
