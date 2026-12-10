use std::{mem::size_of_val, sync::OnceLock};

use crate::{prefilter::Prefilter, syntax::EmptyOp, unicode_tables::simple_fold};

pub(super) const END_OF_INPUT: u32 = u32::MAX;
pub(super) const LONG_FOLD: u32 = 1 << 21;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum InstOp {
    Fail,
    Match,
    Nop,
    Alt,
    Capture,
    EmptyWidth,
    Rune,
    Rune1,
    RuneFold,
    RuneAny,
    RuneAnyNotNL,
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(crate) struct Inst {
    out: u32,
    arg: u32,
    rune_start: u32,
    op: InstOp,
    inline: [u8; 3],
}

const _: () = assert!(size_of::<Inst>() == 16);

impl Inst {
    pub(super) fn new(op: InstOp, arg: u32, rune_start: u32, rune_len: u32) -> Self {
        debug_assert!(rune_len < 1 << 24);
        // Explicit Index calls preserve array indexing in the Aeneas MIR.
        let bytes = rune_len.to_le_bytes();
        let a = *core::ops::Index::index(&bytes, 0);
        let b = *core::ops::Index::index(&bytes, 1);
        let c = *core::ops::Index::index(&bytes, 2);
        Self {
            out: 0,
            arg,
            rune_start,
            op,
            inline: [a, b, c],
        }
    }

    #[inline]
    pub(super) fn op(self) -> InstOp {
        self.op
    }

    #[inline]
    pub(super) fn out(self) -> u32 {
        self.out
    }

    #[inline]
    pub(super) fn arg(self) -> u32 {
        self.arg
    }

    pub(super) fn link(&mut self, arg: bool) -> &mut u32 {
        if arg { &mut self.arg } else { &mut self.out }
    }

    pub(super) fn set_branches(&mut self, out: u32, arg: u32) {
        self.out = out;
        self.arg = arg;
    }

    pub(super) fn set_rune_index(&mut self, index: u32) {
        self.rune_start = index;
    }

    pub(super) fn rune_index(self) -> usize {
        self.rune_start as usize
    }

    pub(super) fn runes(self, pool: &[u32]) -> &[u32] {
        let start = self.rune_start as usize;
        let len = self.inline() as usize;
        &pool[start..start + len]
    }

    #[inline]
    fn inline(self) -> u32 {
        let a = *core::ops::Index::index(&self.inline, 0);
        let b = *core::ops::Index::index(&self.inline, 1);
        let c = *core::ops::Index::index(&self.inline, 2);
        u32::from_le_bytes([a, b, c, 0])
    }

    #[inline]
    pub(super) fn matches(self, op: InstOp, rune: u32, pool: &[u32]) -> bool {
        match op {
            InstOp::Rune1 | InstOp::RuneAny | InstOp::RuneAnyNotNL => matches_basic(op, self.arg, rune),
            InstOp::RuneFold => matches_fold(self.arg, self.rune_start, self.inline(), rune, simple_fold),
            InstOp::Rune => matches_class(rune, self.runes(pool)),
            _ => unreachable!("not a rune instruction"),
        }
    }
}

#[inline]
fn matches_fold(first: u32, second: u32, encoded_third: u32, rune: u32, fold: impl Fn(u32) -> u32) -> bool {
    let third = encoded_third & !LONG_FOLD;
    rune == first
        || rune == second
        || rune == third
        || (encoded_third & LONG_FOLD != 0 && rune != END_OF_INPUT && fold(third) == rune)
}

#[inline]
fn matches_basic(op: InstOp, arg: u32, rune: u32) -> bool {
    match op {
        InstOp::Rune1 => rune == arg,
        InstOp::RuneAny => rune != END_OF_INPUT,
        InstOp::RuneAnyNotNL => rune != b'\n' as u32 && rune != END_OF_INPUT,
        _ => false,
    }
}

#[inline]
fn matches_class(rune: u32, ranges: &[u32]) -> bool {
    let mut matched = false;
    if ranges.len() <= 8 {
        let mut at = 0;
        while at + 1 < ranges.len() {
            if rune < ranges[at] {
                break;
            }
            if rune <= ranges[at + 1] {
                matched = true;
                break;
            }
            at += 2;
        }
    } else if rune <= ranges[3] {
        // Large Unicode classes often start with the ASCII ranges.
        matched = if rune <= ranges[1] {
            rune >= ranges[0]
        } else {
            rune >= ranges[2]
        };
    } else {
        let mut low = 2;
        let mut high = ranges.len() / 2;
        while low < high {
            let mid = low + (high - low) / 2;
            let at = mid * 2;
            if rune < ranges[at] {
                high = mid;
            } else if rune > ranges[at + 1] {
                low = mid + 1;
            } else {
                matched = true;
                break;
            }
        }
    }
    matched
}

#[derive(Debug)]
pub(crate) struct Prog {
    pub(crate) insts: Box<[Inst]>,
    pub(crate) runes: Box<[u32]>,
    pub(crate) start: u32,
    pub(crate) slots: usize,
    pub(crate) prefix: Prefix,
    pub(crate) one_pass: Option<OnePassProg>,
    pub(super) prefix_end: u32,
    pub(super) min_input_len: usize,
    pub(super) max_input_len: usize,
    pub(super) linear: bool,
    pub(super) cond: EmptyOp,
    pub(crate) has_surrogate_prefix: bool,
    pub(super) prefilter: OnceLock<Option<Box<Prefilter>>>,
    pub(super) prefilter_budget: usize,
    // Unlike an allocation address, this cannot be reused after a program is dropped.
    pub(super) dfa_id: u64,
}

impl Prog {
    pub(crate) fn is_unconditionally_empty(&self) -> bool {
        self.prefix.complete && self.prefix.literal.is_empty()
    }

    pub(super) fn prefilter(&self) -> Option<&Prefilter> {
        self.prefilter
            .get_or_init(|| {
                if self.prefilter_budget == 0 {
                    None
                } else {
                    Prefilter::new(self, self.prefilter_budget).map(Box::new)
                }
            })
            .as_deref()
    }

    pub(crate) fn memory_usage(&self) -> usize {
        self.program_bytes()
            + if self.prefilter_budget == 0 {
                0
            } else {
                size_of::<Prefilter>() + self.prefilter_budget
            }
    }

    pub(super) fn program_bytes(&self) -> usize {
        size_of_val(&*self.insts)
            + size_of_val(&*self.runes)
            + self.prefix.literal.len()
            + self.one_pass.as_ref().map_or(0, OnePassProg::memory_usage)
    }
}

#[derive(Debug)]
pub(crate) struct Prefix {
    pub(crate) literal: Box<str>,
    pub(crate) complete: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Dispatch {
    pub start: u32,
    pub len: u32,
    pub fallback: u32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Transition {
    pub lo: u32,
    pub hi: u32,
    pub pc: u32,
}

#[derive(Debug)]
pub(crate) struct OnePassProg {
    pub(super) dispatch: Box<[Dispatch]>,
    pub(super) ranges: Box<[Transition]>,
}

impl OnePassProg {
    fn memory_usage(&self) -> usize {
        size_of_val(&*self.dispatch) + size_of_val(&*self.ranges)
    }

    pub(super) fn next(&self, inst: Inst, rune: u32) -> u32 {
        let dispatch = self.dispatch[inst.rune_index()];
        let start = dispatch.start as usize;
        let ranges = &self.ranges[start..start + dispatch.len as usize];
        if ranges.len() <= 4 {
            for range in ranges {
                if rune < range.lo {
                    break;
                }
                if rune <= range.hi {
                    return range.pc;
                }
            }
        } else {
            let at = ranges.partition_point(|range| range.hi < rune);
            if let Some(range) = ranges.get(at).filter(|range| range.lo <= rune) {
                return range.pc;
            }
        }
        dispatch.fallback
    }
}
