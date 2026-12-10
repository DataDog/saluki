use serde::Deserialize;

use crate::alphabet::{contains, Context, Ranges, Symbol};
use crate::prog::{InstOp, Prog};

pub type Pc = usize;

const BEGIN_LINE: u32 = 1 << 0;
const END_LINE: u32 = 1 << 1;
const BEGIN_TEXT: u32 = 1 << 2;
const END_TEXT: u32 = 1 << 3;
const WORD_BOUNDARY: u32 = 1 << 4;
const NON_WORD_BOUNDARY: u32 = 1 << 5;

pub fn assertions(prev: Context, next: Context) -> u32 {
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

pub enum Inst<S> {
    Split([Pc; 2]),
    Jump(Pc),
    Capture { slot: usize, next: Pc },
    Assert { mask: u32, next: Pc },
    Match,
    Fail,
    Rune { set: S, next: Pc },
}

pub struct Program<S = Vec<bool>> {
    pub inst: Vec<Inst<S>>,
    pub start: Pc,
    pub slots: usize,
}

#[allow(clippy::enum_variant_names)]
#[derive(Deserialize)]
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
    // Go puts the second branch target in arg.
    out1: Option<Pc>,
    arg: u32,
    #[serde(alias = "runes")]
    rune: Option<Vec<u32>>,
    #[serde(default)]
    fold: Vec<u32>,
}

#[derive(Deserialize)]
pub struct WireProgram {
    start: Pc,
    num_cap: usize,
    num_subexp: usize,
    inst: Vec<WireInst>,
    pub surrogate_prefix: Option<String>,
}

impl From<WireProgram> for Program<Ranges> {
    fn from(program: WireProgram) -> Self {
        let slots = 2 * (program.num_subexp + 1);
        assert!(program.num_cap <= slots);
        let inst = program
            .inst
            .into_iter()
            .map(|i| {
                let next = i.out;
                match i.op {
                    WireOp::InstAlt | WireOp::InstAltMatch => Inst::Split([next, i.out1.unwrap_or(i.arg as Pc)]),
                    WireOp::InstCapture => Inst::Capture {
                        slot: i.arg as usize,
                        next,
                    },
                    WireOp::InstEmptyWidth => Inst::Assert { mask: i.arg, next },
                    WireOp::InstMatch => Inst::Match,
                    WireOp::InstFail => Inst::Fail,
                    WireOp::InstNop => Inst::Jump(next),
                    WireOp::InstRune | WireOp::InstRune1 | WireOp::InstRuneAny | WireOp::InstRuneAnyNotNL => {
                        let set = match i.rune.as_deref().unwrap_or_default() {
                            [rune] => singletons(std::iter::once(*rune).chain(i.fold)),
                            pairs => range_pairs(pairs),
                        };
                        Inst::Rune { set, next }
                    }
                }
            })
            .collect();
        Self {
            inst,
            start: program.start,
            slots,
        }
    }
}

impl From<Prog> for Program<Ranges> {
    fn from(native: Prog) -> Self {
        let inst = native
            .insts
            .iter()
            .map(|i| {
                let next = i.out() as Pc;
                let rune = |set| Inst::Rune { set, next };
                match i.op() {
                    InstOp::Alt => Inst::Split([next, i.arg() as Pc]),
                    InstOp::Capture => Inst::Capture {
                        slot: i.arg() as usize,
                        next,
                    },
                    InstOp::EmptyWidth => Inst::Assert { mask: i.arg(), next },
                    InstOp::Match => Inst::Match,
                    InstOp::Fail => Inst::Fail,
                    InstOp::Nop => Inst::Jump(next),
                    InstOp::Rune => rune(range_pairs(i.runes(&native.runes))),
                    InstOp::Rune1 => rune(vec![(i.arg(), i.arg())]),
                    InstOp::RuneFold => rune(singletons(i.fold_runes())),
                    InstOp::RuneAny => rune(vec![(0, char::MAX as u32)]),
                    InstOp::RuneAnyNotNL => rune(vec![(0, 9), (11, char::MAX as u32)]),
                }
            })
            .collect();
        Self {
            inst,
            start: native.start as Pc,
            slots: native.slots,
        }
    }
}

fn range_pairs(runes: &[u32]) -> Ranges {
    let (pairs, remainder) = runes.as_chunks::<2>();
    assert!(remainder.is_empty());
    pairs.iter().map(|&[lo, hi]| (lo, hi)).collect()
}

fn singletons(runes: impl IntoIterator<Item = u32>) -> Ranges {
    let mut ranges: Ranges = runes.into_iter().map(|rune| (rune, rune)).collect();
    ranges.sort_unstable();
    ranges.dedup();
    ranges
}

impl Program<Ranges> {
    pub fn rune_sets(&self) -> impl Iterator<Item = &Ranges> {
        self.inst.iter().filter_map(|inst| match inst {
            Inst::Rune { set, .. } => Some(set),
            _ => None,
        })
    }

    pub fn lower(self, alphabet: &[Symbol]) -> Program {
        let inst = self
            .inst
            .into_iter()
            .map(|i| match i {
                Inst::Split(targets) => Inst::Split(targets),
                Inst::Jump(next) => Inst::Jump(next),
                Inst::Capture { slot, next } => Inst::Capture { slot, next },
                Inst::Assert { mask, next } => Inst::Assert { mask, next },
                Inst::Match => Inst::Match,
                Inst::Fail => Inst::Fail,
                Inst::Rune { set, next } => Inst::Rune {
                    set: alphabet.iter().map(|s| contains(&set, s.ch)).collect(),
                    next,
                },
            })
            .collect();
        Program {
            inst,
            start: self.start,
            slots: self.slots,
        }
    }
}
