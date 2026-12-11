use std::{cell::RefCell, ops::Range};

use memchr::{
    memchr,
    memmem::{self, Finder},
};

use crate::{
    dfa,
    prog::{END_OF_INPUT, Inst, InstOp, Prog},
    syntax::EmptyOp,
    verify_tiers::{Tier, TierOutcome},
};

pub(crate) const UNMATCHED: usize = usize::MAX;

#[inline]
fn select_literal_match(latest: usize, whole: impl Fn() -> bool, substring: impl Fn() -> Option<usize>) -> bool {
    if latest == 0 { whole() } else { substring().is_some() }
}

#[inline]
pub(crate) fn is_match(prog: &Prog, haystack: &str) -> bool {
    is_match_with_tier(prog, haystack, Tier::Auto)
}

pub(crate) fn is_match_with_tier(prog: &Prog, haystack: &str, tier: Tier) -> bool {
    let Some(latest) = haystack.len().checked_sub(prog.min_input_len) else {
        return false;
    };
    if prog.prefix.complete {
        let literal = prog.prefix.literal.as_bytes();
        if literal.is_empty() {
            return true;
        }
        return select_literal_match(
            latest,
            || haystack.as_bytes() == literal,
            || next_prefix(literal, None, haystack, 0, latest),
        );
    }
    if legacy_anchor(prog, tier) {
        return anchored_linear_end(prog, haystack).is_some();
    }
    search(prog, None, haystack, 0, &mut [], tier)
}

pub(crate) fn find(prog: &Prog, haystack: &str, start: usize) -> Option<(usize, usize)> {
    find_with_tier(prog, haystack, start, Tier::Auto)
}

pub(crate) fn find_with_tier(prog: &Prog, haystack: &str, start: usize, tier: Tier) -> Option<(usize, usize)> {
    if legacy_anchor(prog, tier) {
        if start != 0 || haystack.len() < prog.min_input_len {
            return None;
        }
        return anchored_linear_end(prog, haystack).map(|end| (0, end));
    }
    let mut slots = [UNMATCHED; 2];
    search(prog, None, haystack, start, &mut slots, tier).then_some((slots[0], slots[1]))
}

// Preserve Go's anchored prefix executor, including the surrogate-to-U+FFFD
// encoding case. A rune DFA must not reinterpret that prefix as raw instructions.
fn legacy_anchor(prog: &Prog, tier: Tier) -> bool {
    prog.cond.0 & EmptyOp::BEGIN_TEXT != 0 && prog.linear && (tier == Tier::Auto || prog.has_surrogate_prefix)
}

#[inline]
fn anchored_linear_end(prog: &Prog, haystack: &str) -> Option<usize> {
    if haystack.len() > prog.max_input_len {
        return None;
    }
    let assertions = prog.cond.0 & !EmptyOp::BEGIN_TEXT;
    let literal = &prog.prefix.literal;
    if assertions != 0 && !context_matches(haystack, 0, assertions)
        || !literal.is_empty() && !haystack.starts_with(literal.as_ref())
    {
        return None;
    }
    run_linear_at::<false>(prog, haystack, prog.prefix_end, literal.len(), &mut [])
}

pub(crate) fn captures_read(prog: &Prog, haystack: &str, start: usize, slots: &mut [usize]) -> bool {
    captures_read_with_tier(prog, haystack, start, slots, Tier::Auto)
}

pub(crate) fn captures_read_with_tier(
    prog: &Prog, haystack: &str, start: usize, slots: &mut [usize], tier: Tier,
) -> bool {
    read_captures(prog, None, haystack, start, slots, tier, None)
}

pub(super) fn read_captures(
    prog: &Prog, finder: Option<&Finder<'_>>, haystack: &str, start: usize, slots: &mut [usize], tier: Tier,
    report: Option<&mut TierOutcome>,
) -> bool {
    debug_assert!(slots.len().is_multiple_of(2));
    slots.fill(UNMATCHED);
    let len = slots.len().min(prog.slots);
    search_with_report(prog, finder, haystack, start, &mut slots[..len], tier, report)
}

pub(crate) struct FindAllInput<'p, H> {
    prog: &'p Prog,
    finder: Option<Finder<'p>>,
    haystack: H,
    start: usize,
    previous_end: usize,
    tier: Tier,
}

pub(crate) fn find_all<'p, 'h>(prog: &'p Prog, haystack: &'h str) -> FindAll<'p, 'h> {
    find_all_input(prog, haystack, Tier::Auto)
}

fn find_all_input<H: AsRef<str>>(prog: &Prog, haystack: H, tier: Tier) -> FindAllInput<'_, H> {
    let literal = prog.prefix.literal.as_bytes();
    let finder = (haystack.as_ref().len() >= prog.min_input_len
        && haystack.as_ref().len() > SHORT_HAYSTACK
        && literal.len() > 1
        && prog.cond.0 & EmptyOp::BEGIN_TEXT == 0)
        .then(|| Finder::new(literal));
    FindAllInput {
        prog,
        finder,
        haystack,
        start: 0,
        previous_end: UNMATCHED,
        tier,
    }
}

impl<H: AsRef<str>> FindAllInput<'_, H> {
    pub(crate) fn next_match(&mut self) -> Option<(usize, usize)> {
        let mut slots = [UNMATCHED; 2];
        self.advance::<false>(&mut slots).then_some((slots[0], slots[1]))
    }

    pub(crate) fn has_next_match(&mut self) -> bool {
        let cursor = (self.start, self.previous_end);
        if self.next_match().is_none() {
            return false;
        }
        (self.start, self.previous_end) = cursor;
        true
    }

    pub(crate) fn next_captures(&mut self, slots: &mut [usize]) -> bool {
        if slots.is_empty() {
            return self.next_match().is_some();
        }
        self.advance::<true>(slots)
    }

    fn advance<const CAPTURES: bool>(&mut self, slots: &mut [usize]) -> bool {
        let haystack = self.haystack.as_ref();
        while self.start <= haystack.len() {
            let found = if CAPTURES {
                read_captures(
                    self.prog,
                    self.finder.as_ref(),
                    haystack,
                    self.start,
                    slots,
                    self.tier,
                    None,
                )
            } else {
                search(self.prog, self.finder.as_ref(), haystack, self.start, slots, self.tier)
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
        memchr(first, input)
    } else if let Some(finder) = finder {
        finder.find(input)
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
            let Some(hit) = memchr(literal[probe], &starts[offset..]) else {
                break None;
            };
            offset += hit;
            if input[offset..].starts_with(literal) {
                break Some(offset);
            }
            offset += 1;
        }
    } else {
        match memchr(first, &input[..=latest - start]) {
            Some(offset) => match memmem::find(&input[offset..], literal) {
                Some(hit) => Some(offset + hit),
                None => None,
            },
            None => None,
        }
    };
    match offset {
        Some(offset) => Some(start + offset),
        None => None,
    }
}

const MAX_BITSTATE_INSTS: usize = 500;
const MAX_BITSTATE_BITS: usize = 256 * 1024;

#[inline]
fn search(
    prog: &Prog, finder: Option<&Finder<'_>>, haystack: &str, start: usize, slots: &mut [usize], tier: Tier,
) -> bool {
    search_with_report(prog, finder, haystack, start, slots, tier, None)
}

#[inline]
pub(super) fn search_with_report(
    prog: &Prog, finder: Option<&Finder<'_>>, haystack: &str, start: usize, slots: &mut [usize], tier: Tier,
    report: Option<&mut TierOutcome>,
) -> bool {
    let Some(latest) = haystack.len().checked_sub(prog.min_input_len) else {
        return false;
    };
    if start > latest {
        return false;
    }
    debug_assert!(haystack.is_char_boundary(start));
    let tier = if prog.has_surrogate_prefix { Tier::Auto } else { tier };
    let anchored = prog.cond.0 & EmptyOp::BEGIN_TEXT != 0;
    if tier == Tier::Auto && anchored
        && (start != 0 || haystack.len() > prog.max_input_len || !anchored_prefix_matches(prog, haystack))
    {
        return false;
    }
    search_admitted(prog, finder, haystack, start, latest, slots, tier, report)
}

fn search_admitted(
    prog: &Prog, finder: Option<&Finder<'_>>, haystack: &str, start: usize, latest: usize, slots: &mut [usize],
    tier: Tier, mut report: Option<&mut TierOutcome>,
) -> bool {
    // An admitted OnePass program can collect captures without a second
    // replay pass. Span-only calls can still use the DFA's cached transitions.
    if tier == Tier::Auto && slots.len() > 2 && prog.one_pass.is_some() {
        return legacy_search(prog, finder, haystack, start, latest, slots, tier, report);
    }
    let anchored = prog.cond.0 & EmptyOp::BEGIN_TEXT != 0;
    let prefilter = match tier {
        Tier::Auto if haystack.len() - start > SHORT_HAYSTACK => prog.prefilter(),
        Tier::PrefilterLazyDfa => prog.prefilter(),
        _ => None,
    };
    if let Some(prefilter) = prefilter {
        if tier == Tier::Auto && !anchored && start == 0 && !prefilter.can_match(haystack) {
            mark_tier(report, Tier::PrefilterLazyDfa);
            return false;
        }
        if prefilter.is_complete() {
            mark_tier(report, Tier::PrefilterLazyDfa);
            if let Some((first, end)) = prefilter.find(haystack, start) {
                record_match(slots, first, end);
                return true;
            }
            return false;
        }
    }
    let use_dfa = match tier {
        Tier::Auto => {
            haystack.len() - start > SHORT_HAYSTACK
                && (!prog.linear || prog.prefix.literal.is_empty() || prefilter.is_some_and(|p| p.has_starts()))
                && !prog.has_surrogate_prefix
        }
        Tier::PrefilterLazyDfa | Tier::LazyDfaOnly | Tier::TinyCacheLazyDfa => true,
        _ => false,
    };
    if use_dfa && !prog.prefix.complete {
        if let Some(matched) = search_dfa(
            prog,
            finder,
            haystack,
            start,
            latest,
            slots,
            tier,
            prefilter,
            report.as_deref_mut(),
        ) {
            return matched;
        }
    }
    legacy_search(prog, finder, haystack, start, latest, slots, tier, report)
}

#[inline]
fn anchored_prefix_matches(prog: &Prog, haystack: &str) -> bool {
    let literal = prog.prefix.literal.as_bytes();
    let assertions = prog.cond.0 & !(EmptyOp::BEGIN_TEXT | EmptyOp::BEGIN_LINE);
    if (!literal.is_empty() && !haystack.as_bytes().starts_with(literal))
        || (assertions != 0 && !match_empty_width(None, haystack.as_bytes().first().copied(), assertions))
    {
        return false;
    }
    let inst = prog.insts[prog.prefix_end as usize];
    match inst.op() {
        op @ (InstOp::Rune | InstOp::Rune1 | InstOp::RuneFold | InstOp::RuneAny | InstOp::RuneAnyNotNL) => {
            inst.matches(op, step(haystack, literal.len()).0, &prog.runes)
        }
        _ => true,
    }
}

fn mark_tier(report: Option<&mut TierOutcome>, tier: Tier) {
    if let Some(report) = report {
        report.executed_tier = tier;
    }
}

fn report_dfa(report: Option<&mut TierOutcome>, tier: Tier) {
    if let Some(report) = report {
        report.executed_tier = tier;
        report.cache_evictions += dfa::cache_evictions();
    }
}

fn search_dfa(
    prog: &Prog, finder: Option<&Finder<'_>>, haystack: &str, search_start: usize, latest: usize, slots: &mut [usize],
    tier: Tier, prefilter: Option<&crate::prefilter::Prefilter>, mut report: Option<&mut TierOutcome>,
) -> Option<bool> {
    let mut start = search_start;
    let anchored = prog.cond.0 & EmptyOp::BEGIN_TEXT != 0;
    if anchored && start != 0 {
        return Some(false);
    }
    let boolean = slots.is_empty();
    let guard = prefilter.filter(|p| anchored && tier == Tier::Auto && p.has_terminal());
    let prefilter = prefilter.filter(|p| !anchored && p.has_starts());
    let executed_tier = if prefilter.is_some() {
        Tier::PrefilterLazyDfa
    } else if tier == Tier::TinyCacheLazyDfa {
        tier
    } else {
        Tier::LazyDfaOnly
    };
    let literal = prog.prefix.literal.as_bytes();
    let scan_prefix = matches!(tier, Tier::Auto | Tier::PrefilterLazyDfa) && !anchored;
    let folded = if scan_prefix && prefilter.is_none() {
        crate::prefilter::folded_head(prog)
    } else {
        None
    };
    let line = prog.cond.0 & EmptyOp::BEGIN_LINE != 0;
    // Cheap false positives (for example, a common log key with an unrelated
    // value) should not disable skipping. Charge each failed probe for the
    // bytes inspected. The final probe can overshoot by at most one scan.
    let mut retry_bytes = haystack.len() - start + 1;
    while retry_bytes != 0 {
        let candidate = if let Some(prefilter) = prefilter {
            prefilter
                .find(haystack, start)
                .map(|(first, _)| first)
                .filter(|&first| first <= latest)
        } else if scan_prefix && !literal.is_empty() {
            next_prefix(literal, finder, haystack, start, latest)
        } else if let Some((a, b)) = folded {
            let bytes = haystack.as_bytes();
            memchr::memchr2_iter(a, b, &bytes[start..])
                .map(|offset| start + offset)
                .take_while(|&at| at <= latest)
                .find(|&at| !line || at == 0 || bytes[at - 1] == b'\n')
        } else {
            break;
        };
        let Some(first) = candidate else {
            if prefilter.is_some() {
                mark_tier(report, executed_tier);
            }
            return Some(false);
        };
        let result = dfa::probe(prog, haystack, first, boolean);
        report_dfa(
            report.as_deref_mut(),
            if result.is_some() {
                executed_tier
            } else {
                Tier::PikeOnly
            },
        );
        match result {
            Some((Some(span), _)) => {
                return Some(replay_span(prog, haystack, search_start, first..span.end, true, slots, report));
            }
            Some((None, last)) => retry_bytes = retry_bytes.saturating_sub(last - first + 1),
            None => {
                start = first;
                break;
            }
        }
        start = first + step(haystack, first).1;
        if start > latest {
            return Some(false);
        }
    }

    let tiny = tier == Tier::TinyCacheLazyDfa;
    let result = dfa::search(prog, haystack, start, anchored, boolean, tiny, guard);
    report_dfa(
        report.as_deref_mut(),
        if result.is_some() {
            executed_tier
        } else {
            Tier::PikeOnly
        },
    );
    let span = result?;
    let Some(span) = span else {
        return Some(false);
    };
    if boolean {
        return Some(true);
    }
    let first = if anchored {
        Some(start)
    } else if line && single_line_start(haystack.as_bytes(), span.earliest, span.end) {
        Some(span.earliest)
    } else {
        dfa::reverse_search(prog, haystack, span.earliest, span.end, tiny)
    };
    Some(replay_span(
        prog,
        haystack,
        search_start,
        first.unwrap_or(span.earliest)..span.end,
        first.is_some(),
        slots,
        report,
    ))
}

#[inline]
fn single_line_start(bytes: &[u8], first: usize, end: usize) -> bool {
    // An accepted span with just one possible line start needs no reverse DFA search.
    end - first <= SHORT_HAYSTACK
        && (first == 0 || bytes[first - 1] == b'\n')
        && memchr(b'\n', &bytes[first..end]).is_none()
}

fn replay_span(
    prog: &Prog, haystack: &str, start: usize, span: Range<usize>, exact_start: bool, slots: &mut [usize],
    report: Option<&mut TierOutcome>,
) -> bool {
    let Range { start: first, end } = span;
    if slots.is_empty() {
        return true;
    }
    if exact_start && slots.len() == 2 {
        record_match(slots, first, end);
        return true;
    }
    // Keep right context at `end` from the original input. Slicing there would
    // turn a word/line boundary into an end-of-text assertion.
    let latest = if exact_start {
        first
    } else {
        end.saturating_sub(prog.min_input_len)
    };
    SCRATCH.with_borrow_mut(|scratch| {
        let matched = if exact_start {
            if scratch.bitstate::<true>(prog, None, haystack, first, first, end, slots) {
                true
            } else {
                // The bounded DFS can stop with pending capture rollback jobs.
                slots.fill(UNMATCHED);
                scratch.pike(prog, None, haystack, first, latest, end, slots)
            }
        } else {
            scratch.pike(prog, None, haystack, first, latest, end, slots)
        };
        if matched && slots[1] == end {
            return true;
        }
        debug_assert!(matched && slots[1] == end, "DFA span disagrees with Pike replay");
        mark_tier(report, Tier::PikeOnly);
        let latest = haystack.len() - prog.min_input_len;
        scratch.pike(prog, None, haystack, start, latest, haystack.len(), slots)
    })
}

fn legacy_search(
    prog: &Prog, finder: Option<&Finder<'_>>, haystack: &str, start: usize, latest: usize, slots: &mut [usize],
    tier: Tier, report: Option<&mut TierOutcome>,
) -> bool {
    let anchored = prog.cond.0 & EmptyOp::BEGIN_TEXT != 0;
    let literal = prog.prefix.literal.as_bytes();
    let first = if anchored {
        if tier != Tier::Auto
            && (start != 0 || !context_matches(haystack, 0, prog.cond.0) || !haystack.as_bytes().starts_with(literal))
        {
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
    if matches!(tier, Tier::Auto | Tier::OnePass)
        && slots.len() <= 2
        && next_inst.op() == InstOp::Match
        && (anchored || prog.cond.0 == 0)
    {
        record_match(slots, first, first + literal.len());
        return true;
    }
    let latest = if anchored { 0 } else { latest };
    if matches!(tier, Tier::Auto | Tier::OnePass) && (prog.linear || prog.one_pass.is_some()) {
        mark_tier(report, Tier::OnePass);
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
    // The first path of a large anchored program can often decide immediately.
    // A successful all-Out path is already the highest-priority match; a
    // failed or cyclic path leaves the full Pike search to decide.
    if tier == Tier::Auto && anchored && slots.len() <= 2 && prog.insts.len() > dfa::MAX_INSTS {
        if let Some(end) = run_linear_at::<true>(prog, haystack, prog.prefix_end, literal.len(), slots) {
            mark_tier(report, Tier::PikeOnly);
            record_match(slots, 0, end);
            return true;
        }
    }
    let stride = haystack.len() + 1;
    let inst_count = prog.insts.len();
    SCRATCH.with(|scratch| {
        let mut scratch = scratch.borrow_mut();
        if matches!(tier, Tier::Auto | Tier::BitState)
            && inst_count <= MAX_BITSTATE_INSTS
            && stride <= MAX_BITSTATE_BITS / inst_count
        {
            mark_tier(report, Tier::BitState);
            scratch.bitstate::<false>(prog, finder, haystack, first, latest, haystack.len(), slots)
        } else {
            mark_tier(report, Tier::PikeOnly);
            scratch.pike(prog, finder, haystack, first, latest, haystack.len(), slots)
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
fn pike_context(bytes: &[u8], pos: usize) -> (Option<u8>, Option<u8>) {
    let prev = if pos == 0 { None } else { Some(bytes[pos - 1]) };
    let next = if pos < bytes.len() { Some(bytes[pos]) } else { None };
    (prev, next)
}

#[inline]
pub(super) fn match_empty_width(prev: Option<u8>, next: Option<u8>, mask: u8) -> bool {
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
    if let Some(end) = run_linear_at::<false>(prog, haystack, pc, pos, slots) {
        record_match(slots, start, end);
        return true;
    }
    false
}

#[inline]
fn run_linear_at<const PRIMARY: bool>(
    prog: &Prog, haystack: &str, mut pc: u32, mut pos: usize, slots: &mut [usize],
) -> Option<usize> {
    let mut branches = prog.insts.len();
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
                if PRIMARY {
                    branches = branches.checked_sub(1)?;
                    pc = inst.out();
                    continue;
                }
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
pub(crate) struct Job {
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

    fn bitstate<const EXACT_SPAN: bool>(
        &mut self, prog: &Prog, finder: Option<&Finder<'_>>, haystack: &str, mut start: usize, latest: usize,
        end: usize, slots: &mut [usize],
    ) -> bool {
        let stride = if EXACT_SPAN { 0 } else { haystack.len() + 1 };
        // The DFA has already chosen both endpoints. Limit speculative work
        // linearly in the span (including nullable cycles); if it runs out,
        // the caller replays with Pike rather than allocating a visited grid.
        let mut steps = end.saturating_sub(start).saturating_mul(4).saturating_add(64);
        let visited = &mut self.visited[..(stride * prog.insts.len()).div_ceil(64)];
        visited.fill(0);
        self.jobs.clear();
        let jobs = &mut self.jobs;
        loop {
            let (mut pc, mut pos) = entry(prog, haystack, start, slots.len());
            loop {
                while pc != 0 {
                    if EXACT_SPAN {
                        if steps == 0 {
                            return false;
                        }
                        steps -= 1;
                    } else {
                        let at = pc as usize * stride + pos;
                        let flag = 1 << (at % 64);
                        let word = &mut visited[at / 64];
                        if *word & flag != 0 {
                            break;
                        }
                        *word |= flag;
                    }
                    let inst = prog.insts[pc as usize];
                    let op = inst.op();
                    match op {
                        InstOp::Fail => break,
                        InstOp::Match => {
                            if EXACT_SPAN && pos != end {
                                return false;
                            }
                            record_match(slots, start, pos);
                            return true;
                        }
                        InstOp::Nop => {}
                        InstOp::Alt => {
                            let arg = inst.arg();
                            if EXACT_SPAN {
                                // A lazy wildcard self-loop need only try the preferred
                                // literal at its first byte, never in a UTF-8 continuation.
                                let preferred = prog.insts[inst.out() as usize];
                                let retry = prog.insts[arg as usize];
                                if preferred.op() == InstOp::Rune1
                                    && preferred.arg() < 128
                                    && retry.out() == pc
                                    && matches!(retry.op(), InstOp::RuneAny | InstOp::RuneAnyNotNL)
                                {
                                    let needle = preferred.arg() as u8;
                                    let bytes = &haystack.as_bytes()[pos..end];
                                    if bytes.first() != Some(&needle) {
                                        let candidate = if retry.op() == InstOp::RuneAny {
                                            memchr(needle, bytes)
                                        } else {
                                            memchr::memchr2(needle, b'\n', bytes)
                                        };
                                        let inspected = candidate.unwrap_or(bytes.len());
                                        if inspected > steps {
                                            return false;
                                        }
                                        steps -= inspected;
                                        if bytes.get(inspected) != Some(&needle) {
                                            break;
                                        }
                                        pos += inspected;
                                    }
                                }
                            }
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
                            if EXACT_SPAN && pos == end {
                                break;
                            }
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
        &mut self, prog: &Prog, finder: Option<&Finder<'_>>, haystack: &str, mut pos: usize, latest: usize, end: usize,
        slots: &mut [usize],
    ) -> bool {
        let [a, b] = &mut self.queues;
        // The two queues use disjoint offsets and therefore share one stamp array.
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
        let jobs = self.jobs.grow(prog.insts.len(), Job::ZERO);
        let width = if slots.len() == 2 { 1 } else { slots.len() };
        let mut start_slot = [0];
        let initial = match width {
            0 => &mut [][..],
            1 => &mut start_slot[..],
            _ => self.initial.reset(width, UNMATCHED),
        };
        let literal = prog.prefix.literal.as_bytes();
        let first_byte = literal.first().copied();
        loop {
            match pike_kernel(
                &prog.insts,
                &prog.runes,
                prog.start,
                haystack.as_bytes(),
                first_byte,
                pos,
                latest,
                end,
                base,
                stamps,
                jobs,
                initial,
                &mut a.data,
                &mut a.spill,
                &mut b.data,
                &mut b.spill,
                slots,
            ) {
                PikeRun::Done(matched) => return matched,
                PikeRun::Idle(next) => {
                    let Some(candidate) = next_prefix(literal, finder, haystack, next, latest) else {
                        return false;
                    };
                    if candidate > end {
                        return false;
                    }
                    pos = candidate;
                }
            }
        }
    }
}

// A row holds a PC followed by its capture slots. Overflow storage grows only
// for threads actually reached, not for the product of program size and width.
struct Queue {
    data: [usize; 512],
    spill: Vec<usize>,
}

impl Queue {
    const fn new() -> Self {
        Self {
            data: [0; 512],
            spill: Vec::new(),
        }
    }
}

pub(crate) enum PikeRun {
    Done(bool),
    Idle(usize),
}

#[expect(clippy::too_many_arguments, reason = "flat borrows for Aeneas extraction")]
pub(crate) fn pike_kernel(
    insts: &[Inst], runes: &[u32], root: u32, bytes: &[u8], first_byte: Option<u8>, start: usize, latest: usize,
    end: usize, base: usize, stamps: &mut [usize], jobs: &mut [Job], initial: &mut [usize], a: &mut [usize],
    spill_a: &mut Vec<usize>, b: &mut [usize], spill_b: &mut Vec<usize>, slots: &mut [usize],
) -> PikeRun {
    let mut pos = start;
    let mut matched = false;
    let mut len = 0;
    let mut from_a = true;
    let mut done = false;
    let mut seek = false;
    while !done {
        if len == 0 && (matched || pos > latest || pos != start && first_byte.is_some()) {
            seek = !matched && pos <= latest;
            done = true;
        } else {
            let (next_len, found, stop, bytes_read) = if from_a {
                pike_step(
                    insts, runes, root, bytes, first_byte, pos, latest, end, base, stamps, jobs, initial, a, spill_a,
                    b, spill_b, len, matched, slots,
                )
            } else {
                pike_step(
                    insts, runes, root, bytes, first_byte, pos, latest, end, base, stamps, jobs, initial, b, spill_b,
                    a, spill_a, len, matched, slots,
                )
            };
            matched = found;
            done = stop;
            pos += bytes_read;
            len = next_len;
            from_a = !from_a;
        }
    }
    if seek {
        PikeRun::Idle(pos)
    } else {
        PikeRun::Done(matched)
    }
}

#[inline]
fn pike_load(inline: &[usize], spill: &Vec<usize>, index: usize) -> usize {
    if index < inline.len() {
        inline[index]
    } else {
        spill[index - inline.len()]
    }
}

#[inline]
fn pike_store(inline: &mut [usize], spill: &mut Vec<usize>, index: usize, value: usize) {
    if index < inline.len() {
        inline[index] = value;
    } else {
        let at = index - inline.len();
        if at == spill.len() {
            spill.push(value);
        } else {
            spill[at] = value;
        }
    }
}

// The caller supplies a rune boundary in a valid UTF-8 haystack.
#[inline]
fn pike_rune(bytes: &[u8], pos: usize) -> (u32, usize) {
    let b = u32::from(bytes[pos]);
    if b < 0x80 {
        return (b, 1);
    }
    let c = u32::from(bytes[pos + 1]) & 0x3f;
    if b < 0xe0 {
        return ((b & 0x1f) << 6 | c, 2);
    }
    let d = u32::from(bytes[pos + 2]) & 0x3f;
    if b < 0xf0 {
        return ((b & 0x0f) << 12 | c << 6 | d, 3);
    }
    let e = u32::from(bytes[pos + 3]) & 0x3f;
    ((b & 0x07) << 18 | c << 12 | d << 6 | e, 4)
}

#[inline]
fn pike_input(bytes: &[u8], pos: usize, end: usize) -> (u32, usize) {
    if pos == end {
        (END_OF_INPUT, 0)
    } else {
        pike_rune(bytes, pos)
    }
}

#[inline]
fn pike_prefix_allows_start(first: Option<u8>, next: Option<u8>) -> bool {
    match (first, next) {
        (None, _) => true,
        (Some(first), Some(next)) => first == next,
        (Some(_), None) => false,
    }
}

#[expect(clippy::too_many_arguments, reason = "flat borrows for Aeneas extraction")]
fn pike_step(
    insts: &[Inst], runes: &[u32], root: u32, bytes: &[u8], first_byte: Option<u8>, pos: usize, latest: usize,
    end: usize, base: usize, stamps: &mut [usize], jobs: &mut [Job], initial: &mut [usize], current: &mut [usize],
    current_spill: &mut Vec<usize>, next: &mut [usize], next_spill: &mut Vec<usize>, mut len: usize, mut matched: bool,
    slots: &mut [usize],
) -> (usize, bool, bool, usize) {
    let width = initial.len();
    let stride = width + 1;
    let (prev_byte, next_byte) = pike_context(bytes, pos);
    let stamp = base + pos;
    if !matched && pos <= latest && pike_prefix_allows_start(first_byte, next_byte) {
        if width != 0 {
            initial[0] = pos;
        }
        let mut no_spill = Vec::new();
        len = pike_add_thread(
            insts,
            current,
            current_spill,
            len,
            stamps,
            stamp,
            jobs,
            root,
            prev_byte,
            next_byte,
            pos,
            initial,
            &mut no_spill,
            0,
            width,
        );
    }
    let (rune, bytes_read) = pike_input(bytes, pos, end);
    let mut next_len = 0;
    let mut final_match = false;
    let mut row = 0;
    while row < len && !final_match {
        let pc = pike_load(current, current_spill, row);
        let inst = insts[pc];
        let op = inst.op();
        if op == InstOp::Match {
            pike_record(current, current_spill, row, width, pos, slots);
            matched = true;
            final_match = true;
        } else if bytes_read != 0 && inst.matches(op, rune, runes) {
            let target = pos + bytes_read;
            // Empty-width instructions inspect the original input, even at a replay endpoint.
            let (prev, next_byte) = pike_context(bytes, target);
            next_len = pike_add_thread(
                insts,
                next,
                next_spill,
                next_len,
                stamps,
                base + target,
                jobs,
                inst.out(),
                prev,
                next_byte,
                target,
                current,
                current_spill,
                row + 1,
                width,
            );
        }
        row += stride;
    }
    // Preserve only previously enqueued, higher-priority paths after an accept.
    let done = bytes_read == 0 || final_match && (width == 0 || next_len == 0);
    (next_len, matched, done, bytes_read)
}

#[inline]
fn pike_record(current: &[usize], spill: &Vec<usize>, row: usize, width: usize, pos: usize, slots: &mut [usize]) {
    if width != 0 {
        let start = pike_load(current, spill, row + 1);
        record_match(slots, start, pos);
        let mut i = 2;
        while i < width {
            slots[i] = pike_load(current, spill, row + 1 + i);
            i += 1;
        }
    }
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

#[inline]
#[expect(clippy::too_many_arguments, reason = "flat borrows for Aeneas extraction")]
fn pike_enqueue(
    ready: &mut [usize], spill: &mut Vec<usize>, mut len: usize, pc: u32, caps: &[usize], cap_spill: &Vec<usize>,
    cap_start: usize, width: usize,
) -> usize {
    pike_store(ready, spill, len, pc as usize);
    len += 1;
    let mut i = 0;
    while i < width {
        let cap = pike_load(caps, cap_spill, cap_start + i);
        pike_store(ready, spill, len, cap);
        len += 1;
        i += 1;
    }
    len
}

#[expect(clippy::too_many_arguments, reason = "flat borrows for Aeneas extraction")]
fn pike_add_thread(
    insts: &[Inst], ready: &mut [usize], spill: &mut Vec<usize>, mut len: usize, stamps: &mut [usize], stamp: usize,
    jobs: &mut [Job], mut pc: u32, prev_byte: Option<u8>, next_byte: Option<u8>, pos: usize, caps: &mut [usize],
    cap_spill: &mut Vec<usize>, cap_start: usize, width: usize,
) -> usize {
    let mut pending = 0;
    while pc != 0 || pending != 0 {
        if pc == 0 {
            pending -= 1;
            let job = jobs[pending];
            if job.pc & RESTORE == 0 {
                pc = job.pc;
            } else {
                pike_store(caps, cap_spill, cap_start + (job.pc & !RESTORE) as usize, job.pos);
            }
        } else if visit_pc(stamps, pc as usize, stamp) {
            let inst = insts[pc as usize];
            let at = pc;
            pc = inst.out();
            match inst.op() {
                InstOp::Fail => pc = 0,
                InstOp::Alt => {
                    if inst.arg() != 0 {
                        jobs[pending] = Job { pc: inst.arg(), pos: 0 };
                        pending += 1;
                    }
                }
                InstOp::Nop => {}
                InstOp::Capture => {
                    let slot = inst.arg() as usize;
                    if slot < width {
                        let previous = pike_load(caps, cap_spill, cap_start + slot);
                        pike_store(caps, cap_spill, cap_start + slot, pos);
                        jobs[pending] = Job {
                            pc: RESTORE | inst.arg(),
                            pos: previous,
                        };
                        pending += 1;
                    }
                }
                InstOp::EmptyWidth => {
                    if !match_empty_width(prev_byte, next_byte, inst.arg() as u8) {
                        pc = 0;
                    }
                }
                _ => {
                    len = pike_enqueue(ready, spill, len, at, caps, cap_spill, cap_start, width);
                    pc = 0;
                }
            }
        } else {
            pc = 0;
        }
    }
    len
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

    fn clear(&mut self) {
        if let Some(heap) = &mut self.heap {
            heap.clear();
        } else {
            self.len = 0;
        }
    }

    fn spill(&mut self, required: usize) -> &mut Vec<T> {
        match &mut self.heap {
            Some(heap) => heap,
            slot @ None => {
                let mut heap = Vec::with_capacity(required.max(N * 2));
                heap.extend_from_slice(&self.inline[..self.len]);
                slot.insert(heap)
            }
        }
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

pub(crate) type FindAll<'p, 'h> = FindAllInput<'p, &'h str>;

pub(crate) fn find_all_with_tier<'p, 'h>(prog: &'p Prog, haystack: &'h str, tier: Tier) -> FindAll<'p, 'h> {
    find_all_input(prog, haystack, tier)
}

pub(crate) struct FindAllBytes<'p, 'h> {
    inner: Option<FindAllInput<'p, ByteHaystack<'h>>>,
}

pub(crate) fn find_all_bytes<'p, 'h>(prog: &'p Prog, haystack: &'h [u8], tier: Tier) -> FindAllBytes<'p, 'h> {
    let inner = ByteHaystack::new(prog, haystack, true).map(|input| find_all_input(prog, input, tier));
    FindAllBytes { inner }
}

impl FindAllBytes<'_, '_> {
    pub(crate) fn next_match(&mut self) -> Option<(usize, usize)> {
        let inner = self.inner.as_mut()?;
        let (start, end) = inner.next_match()?;
        Some((inner.haystack.offset(start), inner.haystack.offset(end)))
    }

    pub(crate) fn has_next_match(&mut self) -> bool {
        self.inner.as_mut().is_some_and(FindAllInput::has_next_match)
    }

    pub(crate) fn next_captures(&mut self, slots: &mut [usize]) -> bool {
        let Some(inner) = &mut self.inner else {
            return false;
        };
        if !inner.next_captures(slots) {
            return false;
        }
        inner.haystack.translate(slots);
        true
    }
}

impl AsRef<str> for ByteHaystack<'_> {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

/// The existing tiers all consume valid UTF-8. Lift malformed input to that
/// same rune stream, remembering where Go consumed one byte rather than three.
/// Unlike `from_utf8_lossy`, each malformed byte gets its own replacement rune.
struct ByteHaystack<'h> {
    text: std::borrow::Cow<'h, str>,
    replacements: Vec<usize>,
}

impl<'h> ByteHaystack<'h> {
    fn new(prog: &Prog, bytes: &'h [u8], index: bool) -> Option<Self> {
        let mut chunks = bytes.utf8_chunks();
        let first = chunks.next();
        let valid = first.as_ref().map_or("", |chunk| chunk.valid());
        let Some(first) = first.filter(|chunk| !chunk.invalid().is_empty()) else {
            return Some(Self {
                text: valid.into(),
                replacements: Vec::new(),
            });
        };

        if prog.has_surrogate_prefix {
            // Go's one-pass executor checks its encoded surrogate prefix as
            // raw bytes. The compiler appends a copy of exactly this entry
            // path (ending before any original RuneError) at `prog.start`.
            let prefix_len: usize = prog.insts[prog.start as usize..]
                .iter()
                .filter(|inst| inst.op() == InstOp::Rune1)
                .map(|inst| char::from_u32(inst.arg()).expect("encoded prefix rune").len_utf8())
                .sum();
            if valid.len() < prefix_len {
                return None;
            }
        }

        let mut text = String::with_capacity(bytes.len() + 2 * first.invalid().len());
        let mut replacements = Vec::new();
        for chunk in std::iter::once(first).chain(chunks) {
            text.push_str(chunk.valid());
            for _ in chunk.invalid() {
                if index {
                    replacements.push(text.len());
                }
                text.push(char::REPLACEMENT_CHARACTER);
            }
        }
        Some(Self {
            text: text.into(),
            replacements,
        })
    }

    fn offset(&self, pos: usize) -> usize {
        pos - 2 * self.replacements.partition_point(|&at| at < pos)
    }

    fn translate(&self, slots: &mut [usize]) {
        if !self.replacements.is_empty() {
            for slot in slots.iter_mut().filter(|slot| **slot != UNMATCHED) {
                *slot = self.offset(*slot);
            }
        }
    }
}

pub(crate) fn is_match_bytes(prog: &Prog, haystack: &[u8]) -> bool {
    ByteHaystack::new(prog, haystack, false).is_some_and(|input| is_match(prog, &input.text))
}

pub(crate) fn find_bytes(prog: &Prog, haystack: &[u8]) -> Option<(usize, usize)> {
    let input = ByteHaystack::new(prog, haystack, true)?;
    let (start, end) = find(prog, &input.text, 0)?;
    Some((input.offset(start), input.offset(end)))
}

pub(crate) fn search_bytes(
    prog: &Prog, haystack: &[u8], slots: &mut [usize], tier: Tier, report: Option<&mut TierOutcome>,
) -> bool {
    let Some(input) = ByteHaystack::new(prog, haystack, !slots.is_empty()) else {
        slots.fill(UNMATCHED);
        return false;
    };
    let matched = read_captures(prog, None, &input.text, 0, slots, tier, report);
    if matched {
        input.translate(slots);
    }
    matched
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Limits, compile::compile, syntax};

    fn program(pattern: &str, limits: Limits) -> Prog {
        compile(syntax::parse_perl(pattern, limits).unwrap(), limits).unwrap().0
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
    fn pike_capture_rows_survive_queue_overflow_and_reuse() {
        let pattern = (0..24).map(|i| format!("(a){i:02}")).collect::<Vec<_>>().join("|");
        let prog = program(&pattern, Limits::default());
        let mut scratch = Scratch::new();
        for (input, participating) in [("🙂a23", 24), ("🙂a08", 9)] {
            let mut slots = [UNMATCHED; 50];
            assert!(scratch.pike(&prog, None, input, 0, input.len() - 3, input.len(), &mut slots));
            let mut expected = [UNMATCHED; 50];
            expected[..2].copy_from_slice(&[4, 7]);
            expected[2 * participating..2 * participating + 2].copy_from_slice(&[4, 5]);
            assert_eq!(slots, expected);
            assert!(scratch.queues.iter().any(|queue| !queue.spill.is_empty()));
        }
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
        let parsed = syntax::parse_perl(pattern, Limits::default()).unwrap();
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

    #[test]
    fn forced_tiers_agree_on_ordered_matches_and_capture_offsets() {
        use crate::Regex;

        let tiers = [
            Tier::Auto,
            Tier::PrefilterLazyDfa,
            Tier::LazyDfaOnly,
            Tier::TinyCacheLazyDfa,
            Tier::BitState,
            Tier::OnePass,
            Tier::PikeOnly,
        ];
        let cases = [
            (r"(a|ab)(b??)", "éababa\nab"),
            (r"(ab|a)(b?)", "éababa\nab"),
            (r"(a*?)(a+)", "é aaaa a\n"),
            (r"(.*?foo)(.*?bar)", "discard foo\n🙂foo foo bar"),
            (r"(?s)(.*?foo)(.*?bar)", "🙂\nfoo foo bar"),
            (r"a.*z|b", "---aa---b---za"),
            (r"a.*z|b", "---aa---b---éa"),
            (r"(a?)*", "aΒa"),
            (r"(?m)^(a?|β)+$", "!\naaa\nβ\né\n"),
            (r"\b(é|[A-Z])\B", "!aé🙂XYzéβ"),
            (r"(\p{Greek}+?)\B|(\p{Lu}+)", "xyΖΩβ🙂ČéP"),
            (
                r"(?i)(api[_-]?key|session[_-]?secret)[ =]+([^ ]+)",
                "🙂 API_KEY = first ſession-secret=second aK",
            ),
            (r"\A(?:(a)|(β))+\z", "aβa"),
            (r"\A(?:(a)|(β))+\z", "aβa\n"),
            (r"(x)??\z|(?:aa|)", "aaéaa"),
        ];
        for (pattern, text) in cases {
            let re = Regex::new(pattern).unwrap();
            for text in [text.to_string(), format!("{}{}", "🙂 ".repeat(50), text)] {
                let rows = |tier| {
                    re.captures_iter_with_tier(&text, tier)
                        .map(|caps| {
                            (0..caps.len())
                                .map(|i| caps.get(i).map(|m| m.range()))
                                .collect::<Vec<_>>()
                        })
                        .collect::<Vec<_>>()
                };
                let want = rows(Tier::PikeOnly);
                for tier in tiers {
                    assert_eq!(rows(tier), want, "{pattern:?} {text:?} {tier:?}");
                    assert_eq!(
                        re.is_match_with_tier(&text, tier),
                        !want.is_empty(),
                        "{pattern:?} {text:?} {tier:?}"
                    );
                    assert_eq!(
                        re.find_iter_with_tier(&text, tier)
                            .map(|m| m.range())
                            .collect::<Vec<_>>(),
                        want.iter().map(|row| row[0].clone().unwrap()).collect::<Vec<_>>(),
                        "{pattern:?} {text:?} {tier:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn large_anchored_search_accepts_the_first_branch_or_replays_lower_priority() {
        let prog = program(&format!("^(?:quick|{})", "a{1000}".repeat(17)), Limits::default());
        assert!(prog.insts.len() > dfa::MAX_INSTS);
        assert_eq!(find(&prog, "quick and more", 0), Some((0, 5)));
        let input = "a".repeat(17_000);
        assert_eq!(find(&prog, &input, 0), Some((0, input.len())));
    }

    #[test]
    fn auto_uses_one_pass_for_anchored_repeated_captures() {
        let prog = program(r"\A(?:(a)|(b)|(c)|(d))*\z", Limits::default());
        assert!(prog.one_pass.is_some());
        let haystack = "aabbccdd".repeat(64);
        let mut slots = [UNMATCHED; 10];
        let mut report = TierOutcome::INITIAL;
        assert!(read_captures(&prog, None, &haystack, 0, &mut slots, Tier::Auto, Some(&mut report)));
        assert_eq!(report.executed_tier, Tier::OnePass);
        assert_eq!(slots, [0, 512, 505, 506, 507, 508, 509, 510, 511, 512]);
    }

    #[test]
    fn large_dfa_replays_captures_before_the_end_of_input() {
        let prog = program(r"(![ab]{130}c)\B", Limits::default());
        assert!((129..=200).contains(&prog.insts.len()));
        let text = format!("---!{}cX", "a".repeat(130));
        let end = text.len() - 1;
        assert_eq!(dfa::reverse_search(&prog, &text, 0, end, false), None);
        let mut slots = [UNMATCHED; 4];
        let mut report = TierOutcome::INITIAL;
        assert!(read_captures(&prog, None, &text, 0, &mut slots, Tier::LazyDfaOnly, Some(&mut report)));
        assert_eq!(report.executed_tier, Tier::LazyDfaOnly);
        assert_eq!(slots, [3, end, 3, end]);
    }

    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "DFA span disagrees with Pike replay"))]
    fn inconsistent_dfa_end_restarts_pike_at_original_start() {
        let prog = program(r"(a|ab)", Limits::default());
        let mut slots = [UNMATCHED; 4];
        let mut report = TierOutcome::INITIAL;
        assert!(replay_span(&prog, "axab", 0, 2..4, true, &mut slots, Some(&mut report)));
        assert_eq!(report.executed_tier, Tier::PikeOnly);
        assert_eq!(slots, [0, 1, 0, 1]);
    }

    #[test]
    fn genuine_replacement_character_does_not_mask_forced_dfa() {
        let regex = crate::Regex::new("^\u{fffd}(?:a|b)").unwrap();
        for tier in [Tier::LazyDfaOnly, Tier::TinyCacheLazyDfa] {
            let (found, report) = regex.find_with_tier_report("\u{fffd}a!", tier);
            assert_eq!(found.map(|m| m.range()), Some(0..4));
            assert_eq!(report.executed_tier, tier);
        }
    }

    #[test]
    fn prefilter_rejects_dense_false_starts_and_preserves_folded_unicode() {
        use crate::Regex;

        let re = Regex::new(r"\b(?:status|level)\s*[:=]\s*(?:ALERT|ERROR)\b").unwrap();
        let mut text = "status=ok; ".repeat(70);
        let first = text.len();
        text.push_str("level=ERROR!");
        assert_eq!(re.find(&text).unwrap().range(), first..text.len() - 1);
        assert_eq!(re.find(&text), re.find_with_tier(&text, Tier::PikeOnly));

        let re = Regex::new(r"aa.*z|bee").unwrap();
        let text = format!("{}bee", "aa".repeat(100));
        assert_eq!(re.find(&text).unwrap().range(), 200..203);

        let re = Regex::new(r"(?i)\b(?:session[_-]?secret|api[_-]?key)=[a-z]+").unwrap();
        let text = format!("{}aſession-secret=xyz API_KEY=end", "ignored ".repeat(50));
        let actual = re
            .find_iter_with_tier(&text, Tier::PrefilterLazyDfa)
            .map(|m| m.as_str())
            .collect::<Vec<_>>();
        assert_eq!(actual, ["ſession-secret=xyz", "API_KEY=end"]);
    }

    #[test]
    fn reports_live_backends_and_tiny_cache_eviction() {
        use crate::Regex;

        let cases = [
            (Tier::PrefilterLazyDfa, r"(quartz|ruby)[0-9]+", "xxquartz42!", 2..10),
            (Tier::LazyDfaOnly, r"([A-Z]+)(?:fn|fg)", "xxABfg!", 2..6),
            (Tier::TinyCacheLazyDfa, r"a+?", "aa", 0..1),
            (Tier::BitState, r"(?:foo|bar)+", "!barfoo", 1..7),
            (Tier::OnePass, r"\A(?:(a)|(β))+\z", "aβa", 0..4),
            (Tier::PikeOnly, r"(ab)*?b", "ababb", 0..5),
        ];
        for (tier, pattern, text, want) in cases {
            let re = Regex::new(pattern).unwrap();
            let (found, report) = re.find_with_tier_report(text, tier);
            assert_eq!(found.map(|m| m.range()), Some(want), "{pattern}: {report:?}");
            assert_eq!(report.executed_tier, tier, "{pattern}: {report:?}");
        }

        let re = Regex::new(r"(abcde)").unwrap();
        let (found, report) = re.find_with_tier_report("abcde", Tier::TinyCacheLazyDfa);
        assert_eq!(found.map(|m| m.range()), Some(0..5));
        assert_eq!(report.executed_tier, Tier::TinyCacheLazyDfa);
        assert_eq!(report.cache_evictions, 1);

        let re = Regex::new(r"(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)(k)(l)(m)").unwrap();
        let text = "abcdefghijklm";
        let (found, report) = re.find_with_tier_report(text, Tier::TinyCacheLazyDfa);
        assert_eq!(found.map(|m| m.range()), Some(0..text.len()));
        assert!(report.cache_evictions > 0, "{report:?}");
        assert_eq!(report.executed_tier, Tier::PikeOnly);
    }
}
