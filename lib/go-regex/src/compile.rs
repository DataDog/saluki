use std::{
    collections::HashMap,
    mem::size_of,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{
    Error, ErrorKind, Limits, error,
    prefilter::Prefilter,
    prog::{Dispatch, Inst, InstOp, LONG_FOLD, OnePassProg, Prefix, Prog, Transition},
    syntax::{EmptyOp, Flags, Literal, Node, NodeId, Op, ParsedRegexp, PoolSpan, Regexp, simplify},
    unicode_tables::simple_fold,
};

const MAX_RUNE: u32 = 0x10_FFFF;
const PREFILTER_BUDGET: usize = 64 << 20;
const ANY: &[u32] = &[0, MAX_RUNE];
const ANY_NOT_NL: &[u32] = &[0, b'\n' as u32 - 1, b'\n' as u32 + 1, MAX_RUNE];
const INST_BYTES: usize = 16;
const ONE_PASS_INST_LIMIT: usize = 1000;
const RUNE_ERROR: u32 = char::REPLACEMENT_CHARACTER as u32;
const _: () = assert!(size_of::<Inst>() == INST_BYTES);

pub(crate) fn compile(parsed: ParsedRegexp, limits: Limits) -> Result<(Prog, Box<[String]>), Error> {
    let ParsedRegexp {
        mut regexp,
        subexp_names,
        pattern_len,
    } = parsed;
    let slots = subexp_names.len().max(1) * 2;
    // One-pass admission observes the original Thompson graph. Do not let an
    // optimization (e.g. duplicate assertion removal) expose a surrogate that
    // Go's one-pass prefix would never reach, or shrink past its size cutoff.
    if regexp.has_surrogate_literal {
        let mut original = regexp.clone();
        simplify(&mut original, false);
        if let Ok(prog) = compile_program(original, slots, usize::MAX, true) {
            if prog.memory_usage() > limits.compiled_bytes {
                return Err(compiled_limit(pattern_len));
            }
            return Ok((prog, subexp_names));
        }
    }
    simplify(&mut regexp, true);
    let mut prog =
        compile_program(regexp, slots, limits.compiled_bytes, false).map_err(|Limit| compiled_limit(pattern_len))?;
    prog.prefilter_budget = Prefilter::reserve(
        &prog,
        limits
            .compiled_bytes
            .saturating_sub(prog.program_bytes() + size_of::<Prefilter>())
            .min(PREFILTER_BUDGET),
    );
    if prog.start != 0 && !prog.prefix.complete {
        prog.dfa_id = next_dfa_id();
    }
    Ok((prog, subexp_names))
}

fn next_dfa_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut id = NEXT.load(Ordering::Relaxed);
    while let Some(next) = id.checked_add(1) {
        match NEXT.compare_exchange_weak(id, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return id,
            Err(current) => id = current,
        }
    }
    // Exhausting cache keys doesn't affect regex admission.
    0
}

pub(crate) fn literal(literal: Literal<'_>, pattern_len: usize, limits: Limits) -> Result<Prog, Error> {
    let len = literal.verbatim.len() + usize::from(literal.escaped.is_some());
    // Keep the same budget check as the equivalent literal instruction sequence.
    if (literal.runes.max(1) + 2) * INST_BYTES + len > limits.compiled_bytes {
        return Err(compiled_limit(pattern_len));
    }
    let bytes = if let Some(byte) = literal.escaped {
        let mut bytes = String::with_capacity(len);
        bytes.push_str(literal.verbatim);
        bytes.push(char::from(byte));
        bytes.into_boxed_str()
    } else {
        literal.verbatim.into()
    };
    Ok(Prog {
        insts: Box::default(),
        runes: Box::default(),
        start: 0,
        slots: 2,
        prefix: Prefix {
            literal: bytes,
            complete: true,
        },
        one_pass: None,
        prefix_end: 0,
        min_input_len: len,
        max_input_len: usize::MAX,
        linear: true,
        cond: EmptyOp(0),
        has_surrogate_prefix: false,
        prefilter: Default::default(),
        prefilter_budget: 0,
        dfa_id: 0,
    })
}

#[cold]
fn compiled_limit(pattern_len: usize) -> Error {
    error(
        ErrorKind::ResourceLimit,
        "compiled regular expression exceeds the compiled_bytes limit",
        0,
        pattern_len,
    )
}

pub(crate) struct Limit;

#[inline]
fn charge(budget: usize, bytes: usize) -> Result<usize, Limit> {
    budget.checked_sub(bytes).ok_or(Limit)
}

fn compile_program(regexp: Regexp, slots: usize, mut budget: usize, go_shape: bool) -> Result<Prog, Limit> {
    // Reserve Match and Fail even if the root cannot match.
    budget = charge(budget, 2 * INST_BYTES)?;
    let root_id = regexp.root();
    let capacity = match regexp.node(root_id).op {
        Op::Literal(span) => regexp.runes(span).len().max(1) + 2,
        Op::NoMatch => 2,
        Op::EmptyMatch
        | Op::CharClass(_)
        | Op::AnyChar
        | Op::AnyCharNotNL
        | Op::BeginText
        | Op::EndText
        | Op::BeginLine
        | Op::EndLine
        | Op::WordBoundary
        | Op::NoWordBoundary => 3,
        _ => 8,
    }
    .min(2 + budget / INST_BYTES);
    let mut compiler = Compiler {
        regexp: &regexp,
        insts: Vec::with_capacity(capacity),
        class_ids: Vec::new(),
        class_starts: Vec::new(),
        linear: true,
        budget,
        go_shape,
    };
    compiler.insts.push(Inst::new(InstOp::Fail, 0, 0, 0));
    let root = compiler.lower(root_id)?;
    if go_shape && compiler.insts.len() + 1 >= ONE_PASS_INST_LIMIT {
        return Err(Limit);
    }
    let end = compiler.insts.len() as u32;
    compiler.insts.push(Inst::new(InstOp::Match, 0, 0, 0));
    patch(&mut compiler.insts, root.head, end);

    let Compiler {
        mut insts,
        class_ids,
        class_starts,
        mut budget,
        linear,
        ..
    } = compiler;
    let runes = compact_classes(&regexp, &mut insts, class_ids, class_starts, &mut budget)?;
    let mut start = root.pc;
    let one_pass = if go_shape {
        let stop = surrogate_prefix_end(&insts, start).ok_or(Limit)?;
        let one_pass = compile_one_pass(&mut insts, &runes, start, budget).ok_or(Limit)?;
        start = copy_encoded_prefix(&mut insts, start, stop, &mut budget)?;
        Some(one_pass)
    } else {
        None
    };
    let (cond, prefix, prefix_end) = prefix(&insts, start, budget)?;
    let one_pass = if go_shape {
        one_pass
    } else {
        compile_one_pass(&mut insts, &runes, start, budget - prefix.literal.len())
    };
    let min_input_len = if root.pc == 0 {
        usize::MAX
    } else {
        (root.min_bytes as usize).max(prefix.literal.len())
    };
    let max_input_len = if linear && cond.0 & EmptyOp::BEGIN_TEXT != 0 {
        anchored_linear_max(&insts, prefix_end, cond, prefix.literal.len())
    } else {
        usize::MAX
    };
    Ok(Prog {
        insts: insts.into_boxed_slice(),
        runes,
        start,
        slots,
        prefix,
        one_pass,
        linear,
        prefix_end,
        min_input_len,
        max_input_len,
        cond,
        // The Go-shaped path succeeds only after copying and rewriting a surrogate prefix.
        has_surrogate_prefix: go_shape,
        prefilter: Default::default(),
        prefilter_budget: 0,
        dfa_id: 0,
    })
}

// A straight-line program that asserts end of text must consume the whole input.
fn anchored_linear_max(insts: &[Inst], mut pc: u32, cond: EmptyOp, mut bytes: usize) -> usize {
    let mut end_text = cond.0 & EmptyOp::END_TEXT != 0;
    loop {
        let inst = insts[pc as usize];
        match inst.op() {
            InstOp::Fail | InstOp::Alt => return usize::MAX,
            InstOp::Match => return if end_text { bytes } else { usize::MAX },
            InstOp::EmptyWidth => end_text |= inst.arg() as u8 & EmptyOp::END_TEXT != 0,
            InstOp::Capture | InstOp::Nop => {}
            InstOp::Rune1 => bytes += char::from_u32(inst.arg()).map_or(4, char::len_utf8),
            _ => bytes += 4,
        }
        pc = inst.out();
    }
}

fn compact_classes(
    regexp: &Regexp, insts: &mut [Inst], ids: Vec<NodeId>, mut starts: Vec<u32>, budget: &mut usize,
) -> Result<Box<[u32]>, Limit> {
    if ids.is_empty() {
        return Ok(Box::default());
    }
    let ranges_for = |id| {
        let Op::CharClass(span) = regexp.node(id).op else {
            unreachable!("only character classes need relocation");
        };
        regexp.class(span)
    };
    let runes = if ids.len() < 8 {
        let mut unique = [(&[][..], 0); 7];
        let mut count = 0;
        let mut len = 0;
        for id in ids {
            let ranges = ranges_for(id);
            starts[id as usize] = if let Some(&(_, offset)) = unique[..count].iter().find(|&&(r, _)| r == ranges) {
                offset
            } else {
                let offset = len as u32;
                unique[count] = (ranges, offset);
                count += 1;
                len += ranges.len() * 2;
                offset
            };
        }
        *budget = charge(*budget, len * size_of::<u32>())?;
        let mut runes = Vec::with_capacity(len);
        for &(ranges, _) in &unique[..count] {
            runes.extend(ranges.iter().flat_map(|&(lo, hi)| [lo, hi]));
        }
        runes
    } else {
        let mut offsets = HashMap::new();
        let mut runes = Vec::new();
        for id in ids {
            let ranges = ranges_for(id);
            starts[id as usize] = if let Some(&offset) = offsets.get(ranges) {
                offset
            } else {
                *budget = charge(*budget, size_of_val(ranges))?;
                let offset = runes.len() as u32;
                runes.extend(ranges.iter().flat_map(|&(lo, hi)| [lo, hi]));
                offsets.insert(ranges, offset);
                offset
            };
        }
        runes
    };
    for inst in insts.iter_mut().filter(|inst| inst.op() == InstOp::Rune) {
        inst.set_rune_index(starts[inst.rune_index()]);
    }
    Ok(runes.into_boxed_slice())
}

#[derive(Clone, Copy)]
pub(crate) struct Frag {
    pc: u32,
    head: u32,
    tail: u32,
    min_bytes: u32,
}

impl Frag {
    const FAIL: Self = Self {
        pc: 0,
        head: 0,
        tail: 0,
        min_bytes: u32::MAX,
    };
}

fn emit(
    insts: &mut Vec<Inst>, budget: &mut usize, op: InstOp, arg: u32, rune_start: u32, rune_len: u32, min_bytes: u32,
) -> Result<Frag, Limit> {
    *budget = charge(*budget, INST_BYTES)?;
    let pc = insts.len() as u32;
    insts.push(Inst::new(op, arg, rune_start, rune_len));
    Ok(Frag {
        pc,
        head: pc << 1,
        tail: pc << 1,
        min_bytes,
    })
}

#[inline]
fn fold_literal_inst(rune: u32) -> Option<(InstOp, u32, u32, u32)> {
    let second = simple_fold(rune);
    if second == rune {
        return None;
    }
    let third = simple_fold(second);
    let long = third != rune && simple_fold(third) != rune;
    Some((InstOp::RuneFold, rune, second, third | (u32::from(long) * LONG_FOLD)))
}

fn link(insts: &mut [Inst], link: u32) -> &mut u32 {
    insts[(link >> 1) as usize].link(link & 1 != 0)
}

fn patch(insts: &mut [Inst], mut head: u32, pc: u32) {
    // Unpatched Out/Arg fields form an intrusive list of links to fill.
    while head != 0 {
        head = std::mem::replace(link(insts, head), pc);
    }
}

fn append(insts: &mut [Inst], mut first: Frag, second: Frag) -> Frag {
    if first.head == 0 {
        first.head = second.head;
        first.tail = second.tail;
    } else if second.head != 0 {
        *link(insts, first.tail) = second.head;
        first.tail = second.tail;
    }
    first
}

fn cat(insts: &mut [Inst], first: Frag, second: Frag) -> Frag {
    if first.pc == 0 || second.pc == 0 {
        return Frag::FAIL;
    }
    patch(insts, first.head, second.pc);
    Frag {
        pc: first.pc,
        head: second.head,
        tail: second.tail,
        min_bytes: first.min_bytes.saturating_add(second.min_bytes),
    }
}

fn alt(insts: &mut Vec<Inst>, budget: &mut usize, linear: &mut bool, first: Frag, second: Frag) -> Result<Frag, Limit> {
    if first.pc == 0 {
        return Ok(second);
    }
    if second.pc == 0 {
        return Ok(first);
    }
    *linear = false;
    let mut alt = emit(
        insts,
        budget,
        InstOp::Alt,
        0,
        0,
        0,
        first.min_bytes.min(second.min_bytes),
    )?;
    insts[alt.pc as usize].set_branches(first.pc, second.pc);
    let links = append(insts, first, second);
    alt.head = links.head;
    alt.tail = links.tail;
    Ok(alt)
}

#[inline]
fn dot_opcode(dot_matches_newline: bool) -> InstOp {
    if dot_matches_newline {
        InstOp::RuneAny
    } else {
        InstOp::RuneAnyNotNL
    }
}

#[inline]
fn repeat_branch_order(flags: u16) -> (bool, bool) {
    let body_in_arg = flags & Flags::NON_GREEDY != 0;
    (body_in_arg, !body_in_arg)
}

#[inline]
fn capture_slot_index(index: u32, closing: bool) -> u32 {
    2 * index + u32::from(closing)
}

/// Only a repeated assertion at the same cursor can be skipped. `None` is a
/// barrier (including a consuming operation, an alternative, or a capture).
#[inline]
pub(super) fn coalesce_empty_width(previous: Option<u8>, current: Option<u8>) -> bool {
    match (previous, current) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

struct Compiler<'a> {
    regexp: &'a Regexp,
    insts: Vec<Inst>,
    class_ids: Vec<NodeId>,
    class_starts: Vec<u32>,
    budget: usize,
    linear: bool,
    go_shape: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum ClassShape {
    Empty,
    Single(u32),
    Any,
    AnyNotNL,
    Surrogates,
    Ranges,
}

// Class storage can be borrowed static Unicode data or owned parser output. Only
// the shape used for lowering crosses the kernel boundary, not the ranges.
fn class_shape(ranges: &[(u32, u32)]) -> ClassShape {
    match ranges {
        [] => ClassShape::Empty,
        [(lo, hi)] if lo == hi => ClassShape::Single(*lo),
        [(0, MAX_RUNE)] => ClassShape::Any,
        [(0, 9), (11, MAX_RUNE)] => ClassShape::AnyNotNL,
        _ if ranges[0].0 >= 0xD800 && ranges[ranges.len() - 1].1 <= 0xDFFF => ClassShape::Surrogates,
        _ => ClassShape::Ranges,
    }
}

impl Compiler<'_> {
    fn lower(&mut self, id: NodeId) -> Result<Frag, Limit> {
        let (nodes, children, runes, classes) = self.regexp.lowering_pools();
        let mut inline = [ClassShape::Empty; 8];
        let heap;
        let classes: &[ClassShape] = if let Some(shapes) = inline.get_mut(..classes.len()) {
            for (shape, ranges) in shapes.iter_mut().zip(classes) {
                *shape = class_shape(ranges);
            }
            shapes
        } else {
            heap = classes.iter().map(|ranges| class_shape(ranges)).collect::<Vec<_>>();
            &heap
        };
        lower_kernel(
            nodes,
            children,
            runes,
            classes,
            id,
            &mut self.insts,
            &mut self.class_ids,
            &mut self.class_starts,
            &mut self.budget,
            &mut self.linear,
            self.go_shape,
        )
    }
}

#[derive(Clone, Copy)]
enum LowerFrame {
    Capture(Frag, u32),
    Repeat(Repeat, Flags),
    Concat {
        prior: Frag,
        first: bool,
        current: Option<u8>,
        begins_text: bool,
        next: u32,
        end: u32,
    },
    Alternate {
        prior: Frag,
        next: u32,
        end: u32,
    },
}

const _: () = assert!(size_of::<LowerFrame>() == 28);

#[derive(Clone, Copy)]
enum Repeat {
    Star,
    Plus,
    Quest,
}

enum LowerStep {
    Enter(NodeId),
    Resume(Frag),
}

/// Lower a simplified arena in Thompson instruction order. A frame suspends
/// one parent, so scratch grows with nesting rather than the width of a node.
pub(crate) fn lower_kernel(
    nodes: &[Node], children: &[NodeId], runes: &[u32], classes: &[ClassShape], root: NodeId, insts: &mut Vec<Inst>,
    class_ids: &mut Vec<NodeId>, class_starts: &mut Vec<u32>, budget: &mut usize, linear: &mut bool, go_shape: bool,
) -> Result<Frag, Limit> {
    let mut frames = Vec::new();
    let mut step = lower_enter(
        nodes,
        children,
        runes,
        classes,
        root,
        insts,
        class_ids,
        class_starts,
        budget,
        &mut frames,
        go_shape,
    );
    while !frames.is_empty() && matches!(step, Ok(_)) {
        step = match step {
            Ok(LowerStep::Enter(id)) => lower_enter(
                nodes,
                children,
                runes,
                classes,
                id,
                insts,
                class_ids,
                class_starts,
                budget,
                &mut frames,
                go_shape,
            ),
            Ok(LowerStep::Resume(body)) => {
                let top = frames.len() - 1;
                let frame = frames[top];
                frames.resize(top, frame);
                lower_resume(
                    nodes,
                    children,
                    insts,
                    budget,
                    linear,
                    &mut frames,
                    frame,
                    body,
                    go_shape,
                )
            }
            Err(Limit) => Err(Limit),
        };
    }
    finish_lower(step)
}

fn finish_lower(step: Result<LowerStep, Limit>) -> Result<Frag, Limit> {
    match step? {
        LowerStep::Resume(frag) => Ok(frag),
        LowerStep::Enter(_) => unreachable!(),
    }
}

fn lower_enter(
    nodes: &[Node], children: &[NodeId], runes: &[u32], classes: &[ClassShape], id: NodeId, insts: &mut Vec<Inst>,
    class_ids: &mut Vec<NodeId>, class_starts: &mut Vec<u32>, budget: &mut usize, frames: &mut Vec<LowerFrame>,
    go_shape: bool,
) -> Result<LowerStep, Limit> {
    let node = nodes[id as usize];
    let frag = match node.op {
        Op::NoMatch => Frag::FAIL,
        Op::EmptyMatch => emit_lower(insts, budget, go_shape, InstOp::Nop, 0, 0, 0, 0)?,
        Op::Literal(span) => lower_literal_run(runes, span, node.flags, insts, budget, go_shape)?,
        Op::CharClass(span) => lower_class(
            classes[span.start as usize],
            id,
            span,
            insts,
            class_ids,
            class_starts,
            budget,
            go_shape,
        )?,
        Op::AnyCharNotNL | Op::AnyChar => {
            let op = dot_opcode(matches!(node.op, Op::AnyChar));
            emit_lower(insts, budget, go_shape, op, 0, 0, 0, 1)?
        }
        Op::Capture { index, child } => {
            let open = emit_capture(insts, budget, go_shape, index, false)?;
            frames.push(LowerFrame::Capture(open, index));
            return Ok(LowerStep::Enter(child));
        }
        Op::Star(child) | Op::Plus(child) | Op::Quest(child) => {
            let kind = match node.op {
                Op::Star(_) => Repeat::Star,
                Op::Plus(_) => Repeat::Plus,
                _ => Repeat::Quest,
            };
            frames.push(LowerFrame::Repeat(kind, node.flags));
            return Ok(LowerStep::Enter(child));
        }
        Op::Concat(span) => {
            if span.len != 0 {
                let child = children[span.start as usize];
                let current = nodes[child as usize].op.empty_width();
                frames.push(LowerFrame::Concat {
                    prior: Frag::FAIL,
                    first: true,
                    current,
                    begins_text: false,
                    next: span.start + 1,
                    end: span.start + span.len,
                });
                return Ok(LowerStep::Enter(child));
            }
            emit_lower(insts, budget, go_shape, InstOp::Nop, 0, 0, 0, 0)?
        }
        Op::Alternate(span) => {
            return lower_alternate_next(children, span.start, span.start + span.len, Frag::FAIL, frames);
        }
        _ => match node.op.empty_width() {
            Some(mask) => emit_lower(insts, budget, go_shape, InstOp::EmptyWidth, u32::from(mask), 0, 0, 0)?,
            None => unreachable!(), // Counted repetitions must be simplified first.
        },
    };
    Ok(LowerStep::Resume(frag))
}

fn lower_resume(
    nodes: &[Node], children: &[NodeId], insts: &mut Vec<Inst>, budget: &mut usize, linear: &mut bool,
    frames: &mut Vec<LowerFrame>, frame: LowerFrame, body: Frag, go_shape: bool,
) -> Result<LowerStep, Limit> {
    let frag = match frame {
        LowerFrame::Capture(open, index) => {
            let close = emit_capture(insts, budget, go_shape, index, true)?;
            let open = cat(insts, open, body);
            cat(insts, open, close)
        }
        LowerFrame::Repeat(kind, flags) => lower_repeat(insts, budget, linear, go_shape, body, kind, flags)?,
        LowerFrame::Concat {
            prior,
            first,
            current,
            begins_text,
            next,
            end,
        } => {
            let frag = if first {
                body
            } else if !go_shape && prior.min_bytes != 0 && begins_text {
                Frag::FAIL
            } else {
                cat(insts, prior, body)
            };
            return lower_concat_next(nodes, children, next, end, current, frag, frames, go_shape);
        }
        LowerFrame::Alternate { prior, next, end } => {
            let frag = alt(insts, budget, linear, prior, body)?;
            return lower_alternate_next(children, next, end, frag, frames);
        }
    };
    Ok(LowerStep::Resume(frag))
}

fn lower_alternate_next(
    children: &[NodeId], next: u32, end: u32, prior: Frag, frames: &mut Vec<LowerFrame>,
) -> Result<LowerStep, Limit> {
    if next == end {
        Ok(LowerStep::Resume(prior))
    } else {
        frames.push(LowerFrame::Alternate {
            prior,
            next: next + 1,
            end,
        });
        Ok(LowerStep::Enter(children[next as usize]))
    }
}

fn lower_concat_next(
    nodes: &[Node], children: &[NodeId], mut next: u32, end: u32, previous: Option<u8>, prior: Frag,
    frames: &mut Vec<LowerFrame>, go_shape: bool,
) -> Result<LowerStep, Limit> {
    let mut step = LowerStep::Resume(prior);
    let mut found = false;
    while next < end && !found {
        let child = children[next as usize];
        let op = nodes[child as usize].op;
        let current = op.empty_width();
        next += 1;
        if go_shape || !coalesce_empty_width(previous, current) {
            frames.push(LowerFrame::Concat {
                prior,
                first: false,
                current,
                begins_text: matches!(op, Op::BeginText),
                next,
                end,
            });
            step = LowerStep::Enter(child);
            found = true;
        }
    }
    Ok(step)
}

fn emit_lower(
    insts: &mut Vec<Inst>, budget: &mut usize, go_shape: bool, op: InstOp, arg: u32, start: u32, len: u32,
    min_bytes: u32,
) -> Result<Frag, Limit> {
    if go_shape && insts.len() + 2 >= ONE_PASS_INST_LIMIT {
        return Err(Limit);
    }
    emit(insts, budget, op, arg, start, len, min_bytes)
}

fn emit_capture(
    insts: &mut Vec<Inst>, budget: &mut usize, go_shape: bool, index: u32, closing: bool,
) -> Result<Frag, Limit> {
    emit_lower(
        insts,
        budget,
        go_shape,
        InstOp::Capture,
        capture_slot_index(index, closing),
        0,
        0,
        0,
    )
}

fn lower_literal_run(
    runes: &[u32], span: PoolSpan, flags: Flags, insts: &mut Vec<Inst>, budget: &mut usize, go_shape: bool,
) -> Result<Frag, Limit> {
    if span.len == 0 {
        return emit_lower(insts, budget, go_shape, InstOp::Nop, 0, 0, 0, 0);
    }
    let fold = flags.0 & Flags::FOLD_CASE != 0;
    let start = span.start as usize;
    let end = (span.start + span.len) as usize;
    let mut frag = lower_literal(runes[start], fold, insts, budget, go_shape);
    let mut i = start + 1;
    while i < end && matches!(frag, Ok(_)) {
        frag = match frag {
            Ok(prior) => lower_literal_cat(insts, budget, go_shape, prior, runes[i], fold),
            Err(Limit) => Err(Limit),
        };
        i += 1;
    }
    frag
}

fn lower_literal_cat(
    insts: &mut Vec<Inst>, budget: &mut usize, go_shape: bool, prior: Frag, rune: u32, fold: bool,
) -> Result<Frag, Limit> {
    let next = lower_literal(rune, fold, insts, budget, go_shape)?;
    Ok(cat(insts, prior, next))
}

fn lower_literal(
    rune: u32, fold: bool, insts: &mut Vec<Inst>, budget: &mut usize, go_shape: bool,
) -> Result<Frag, Limit> {
    if rune > MAX_RUNE || (rune >= 0xD800 && rune <= 0xDFFF) {
        return if go_shape {
            emit_lower(insts, budget, go_shape, InstOp::Rune1, rune, 0, 0, 3)
        } else {
            Ok(Frag::FAIL)
        };
    }
    if fold {
        if let Some((op, arg, start, packed)) = fold_literal_inst(rune) {
            return emit_lower(insts, budget, go_shape, op, arg, start, packed, 1);
        }
    }
    let width = if rune < 0x80 {
        1
    } else if rune < 0x800 {
        2
    } else if rune < 0x10000 {
        3
    } else {
        4
    };
    emit_lower(insts, budget, go_shape, InstOp::Rune1, rune, 0, 0, width)
}

fn lower_class(
    shape: ClassShape, id: NodeId, span: PoolSpan, insts: &mut Vec<Inst>, class_ids: &mut Vec<NodeId>,
    class_starts: &mut Vec<u32>, budget: &mut usize, go_shape: bool,
) -> Result<Frag, Limit> {
    match shape {
        ClassShape::Empty => Ok(Frag::FAIL),
        ClassShape::Single(rune) => lower_literal(rune, false, insts, budget, go_shape),
        ClassShape::Any => emit_lower(insts, budget, go_shape, InstOp::RuneAny, 0, 0, 0, 1),
        ClassShape::AnyNotNL => emit_lower(insts, budget, go_shape, InstOp::RuneAnyNotNL, 0, 0, 0, 1),
        ClassShape::Surrogates if !go_shape => Ok(Frag::FAIL),
        ClassShape::Ranges | ClassShape::Surrogates => {
            let i = id as usize;
            if i >= class_starts.len() {
                class_starts.resize(i + 1, u32::MAX);
            }
            if class_starts[i] == u32::MAX {
                class_starts[i] = 0;
                class_ids.push(id);
            }
            emit_lower(insts, budget, go_shape, InstOp::Rune, 0, id, span.len, 1)
        }
    }
}

fn lower_repeat(
    insts: &mut Vec<Inst>, budget: &mut usize, linear: &mut bool, go_shape: bool, body: Frag, kind: Repeat,
    flags: Flags,
) -> Result<Frag, Limit> {
    let stationary = !go_shape
        && (body.pc == 0
            || body.head == body.pc << 1 && matches!(insts[body.pc as usize].op(), InstOp::EmptyWidth | InstOp::Nop));
    if stationary {
        return match kind {
            Repeat::Plus => Ok(body),
            Repeat::Star | Repeat::Quest => emit_lower(insts, budget, go_shape, InstOp::Nop, 0, 0, 0, 0),
        };
    }
    match kind {
        Repeat::Star if body.min_bytes == 0 => {
            // A nullable x* needs (x+)? to retain the first empty iteration's captures.
            let plus = emit_plus(insts, budget, linear, go_shape, body, flags)?;
            let branch = emit_branch(insts, budget, linear, go_shape, plus, flags)?;
            Ok(append(insts, branch, plus))
        }
        Repeat::Star => {
            let branch = emit_branch(insts, budget, linear, go_shape, body, flags)?;
            patch(insts, body.head, branch.pc);
            Ok(branch)
        }
        Repeat::Plus => emit_plus(insts, budget, linear, go_shape, body, flags),
        Repeat::Quest => {
            let branch = emit_branch(insts, budget, linear, go_shape, body, flags)?;
            Ok(append(insts, branch, body))
        }
    }
}

fn emit_branch(
    insts: &mut Vec<Inst>, budget: &mut usize, linear: &mut bool, go_shape: bool, body: Frag, flags: Flags,
) -> Result<Frag, Limit> {
    *linear = false;
    let mut branch = emit_lower(insts, budget, go_shape, InstOp::Alt, 0, 0, 0, 0)?;
    let (body_in_arg, exit_in_arg) = repeat_branch_order(flags.0);
    *insts[branch.pc as usize].link(body_in_arg) = body.pc;
    branch.head |= u32::from(exit_in_arg);
    branch.tail = branch.head;
    Ok(branch)
}

fn emit_plus(
    insts: &mut Vec<Inst>, budget: &mut usize, linear: &mut bool, go_shape: bool, body: Frag, flags: Flags,
) -> Result<Frag, Limit> {
    let branch = emit_branch(insts, budget, linear, go_shape, body, flags)?;
    patch(insts, body.head, branch.pc);
    Ok(Frag {
        pc: body.pc,
        min_bytes: body.min_bytes,
        ..branch
    })
}

/// Go's onePassPrefix skips Nops after the initial BeginText, but never
/// traverses a capture, another assertion, a fold, a class, or RuneError.
fn surrogate_prefix_end(insts: &[Inst], start: u32) -> Option<u32> {
    let first = insts[start as usize];
    if first.op() != InstOp::EmptyWidth || first.arg() as u8 & EmptyOp::BEGIN_TEXT == 0 {
        return None;
    }
    let mut pc = first.out();
    while insts[pc as usize].op() == InstOp::Nop {
        pc = insts[pc as usize].out();
    }
    let mut surrogate = false;
    loop {
        let inst = insts[pc as usize];
        if inst.op() != InstOp::Rune1 || inst.arg() == RUNE_ERROR {
            return surrogate.then_some(pc);
        }
        surrogate |= (0xD800..=0xDFFF).contains(&inst.arg());
        pc = inst.out();
    }
}

/// Go skips its UTF-8-encoded prefix only at entry. Duplicate the entry path
/// so a later repetition of the same instructions still sees the raw rune.
/// The new path has no dispatches and works in every execution tier.
fn copy_encoded_prefix(insts: &mut Vec<Inst>, mut pc: u32, stop: u32, budget: &mut usize) -> Result<u32, Limit> {
    let start = insts.len() as u32;
    while pc != stop {
        *budget = charge(*budget, INST_BYTES)?;
        let mut inst = insts[pc as usize];
        pc = inst.out();
        *inst.link(false) = if pc == stop { stop } else { insts.len() as u32 + 1 };
        if inst.op() == InstOp::Rune1 && (0xD800..=0xDFFF).contains(&inst.arg()) {
            *inst.link(true) = RUNE_ERROR;
        }
        insts.push(inst);
    }
    Ok(start)
}

fn prefix(insts: &[Inst], mut pc: u32, budget: usize) -> Result<(EmptyOp, Prefix, u32), Limit> {
    let mut bytes = String::new();
    let mut assertions = 0;
    let mut captures = false;
    loop {
        let inst = insts[pc as usize];
        match inst.op() {
            InstOp::Nop => {}
            InstOp::Capture => captures = true,
            InstOp::EmptyWidth if bytes.is_empty() => assertions |= inst.arg() as u8,
            InstOp::Rune1 => {
                let Some(ch) = char::from_u32(inst.arg()) else {
                    break;
                };
                if bytes.len() + ch.len_utf8() > budget {
                    return Err(Limit);
                }
                bytes.push(ch);
            }
            _ => break,
        }
        pc = inst.out();
    }
    let complete = assertions == 0 && !captures && insts[pc as usize].op() == InstOp::Match;
    Ok((
        EmptyOp(assertions),
        Prefix {
            literal: bytes.into_boxed_str(),
            complete,
        },
        pc,
    ))
}

fn compile_one_pass(insts: &mut [Inst], pool: &[u32], start: u32, budget: usize) -> Option<OnePassProg> {
    let first = insts[start as usize];
    if insts.len() >= ONE_PASS_INST_LIMIT
        || first.op() != InstOp::EmptyWidth
        || first.arg() as u8 & EmptyOp::BEGIN_TEXT == 0
    {
        return None;
    }
    let alts = insts.iter().filter(|inst| inst.op() == InstOp::Alt).count();
    for inst in insts.iter() {
        let ends = insts.get(inst.out() as usize)?.op() == InstOp::Match;
        match inst.op() {
            InstOp::Alt => {
                if ends || insts.get(inst.arg() as usize)?.op() == InstOp::Match {
                    return None;
                }
            }
            InstOp::EmptyWidth => {
                if ends && inst.arg() as u8 & EmptyOp::END_TEXT == 0 {
                    return None;
                }
            }
            _ if ends && alts != 0 => return None,
            _ => {}
        }
    }
    if alts == 0 {
        return Some(OnePassProg {
            dispatch: Box::default(),
            ranges: Box::default(),
        });
    }
    let range_budget =
        (budget.checked_sub(alts * size_of::<Dispatch>())? / size_of::<Transition>()).min(u32::MAX as usize);
    let mut analyzer = OnePassAnalysis {
        original: insts,
        pool,
        states: vec![State::default(); insts.len()],
        ranges: Vec::new(),
        max_ranges: range_budget,
        queue: Vec::new(),
        generation: 0,
    };
    for (pc, inst) in insts.iter().copied().enumerate() {
        analyzer.states[pc].branches = [inst.out(), inst.arg()];
    }
    analyzer.rewrite();
    analyzer.enqueue(start);
    while let Some(&pc) = analyzer.queue.get(analyzer.generation as usize) {
        analyzer.generation += 1;
        analyzer.check(pc)?;
    }
    let OnePassAnalysis {
        states,
        mut ranges,
        mut queue,
        ..
    } = analyzer;
    let mut dispatch = Vec::with_capacity(alts);
    queue.clear();
    for (pc, state) in states.into_iter().enumerate() {
        let inst = &mut insts[pc];
        if inst.op() != InstOp::Alt {
            continue;
        }
        let (start, len) = match state.runes {
            Runes::Merged { start, len } if len != 0 => {
                queue.push(dispatch.len() as u32);
                (start as u32, len as u32)
            }
            _ => (0, 0),
        };
        inst.set_rune_index(dispatch.len() as u32);
        dispatch.push(Dispatch {
            start,
            len,
            fallback: state.fallback,
        });
    }
    // Discard ephemeral fold sets and any superseded dispatch ranges without copying to another pool.
    queue.sort_unstable_by_key(|&index| dispatch[index as usize].start);
    let mut end = 0;
    for index in queue {
        let dispatch = &mut dispatch[index as usize];
        let start = dispatch.start as usize;
        let len = dispatch.len as usize;
        if start != end {
            ranges.copy_within(start..start + len, end);
            dispatch.start = end as u32;
        }
        end += len;
    }
    ranges.truncate(end);
    Some(OnePassProg {
        dispatch: dispatch.into_boxed_slice(),
        ranges: ranges.into_boxed_slice(),
    })
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Runes {
    #[default]
    None,
    Single(u32),
    Class(u32),
    Merged {
        start: usize,
        len: usize,
    },
}

#[derive(Clone, Copy)]
enum RangeInput<'a> {
    Single(u32),
    Flat(&'a [u32]),
    Buffered { start: usize, len: usize },
}

impl RangeInput<'_> {
    fn len(self) -> usize {
        match self {
            Self::Single(_) => 1,
            Self::Flat(runes) => runes.len() / 2,
            Self::Buffered { len, .. } => len,
        }
    }

    #[inline]
    fn get(self, buf: &[Transition], i: usize) -> (u32, u32) {
        match self {
            Self::Single(rune) => (rune, rune),
            Self::Flat(runes) => (runes[i * 2], runes[i * 2 + 1]),
            Self::Buffered { start, .. } => {
                let range = buf[start + i];
                (range.lo, range.hi)
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct State {
    visited: u16,
    queued: bool,
    matches_empty: bool,
    branches: [u32; 2],
    fallback: u32,
    runes: Runes,
    merged_from: Option<[Runes; 2]>,
}

struct OnePassAnalysis<'a> {
    original: &'a [Inst],
    pool: &'a [u32],
    states: Vec<State>,
    ranges: Vec<Transition>,
    max_ranges: usize,
    queue: Vec<u32>,
    generation: u16,
}

impl<'a> OnePassAnalysis<'a> {
    fn rewrite(&mut self) {
        // Go's onePassCopy removes two simple epsilon-cycle/repeated-branch forms.
        for (pc, inst) in self.original.iter().enumerate() {
            if inst.op() != InstOp::Alt {
                continue;
            }
            let [out, arg] = self.states[pc].branches;
            let out_alt = self.original[out as usize].op() == InstOp::Alt;
            let arg_alt = self.original[arg as usize].op() == InstOp::Alt;
            let (selected, nested, other) = match (out_alt, arg_alt) {
                (true, false) => (0, out as usize, arg),
                (false, true) => (1, arg as usize, out),
                _ => continue,
            };
            let nested_branches = &mut self.states[nested].branches;
            let back = usize::from(nested_branches[0] != pc as u32 && nested_branches[1] == pc as u32);
            if nested_branches[back] == pc as u32 {
                nested_branches[back] = other;
            }
            if nested_branches[back] == other {
                self.states[pc].branches[selected] = nested_branches[1 - back];
            }
        }
    }

    fn enqueue(&mut self, pc: u32) {
        let state = &mut self.states[pc as usize];
        if !state.queued {
            state.queued = true;
            self.queue.push(pc);
        }
    }

    fn check(&mut self, pc: u32) -> Option<()> {
        let at = pc as usize;
        if self.states[at].visited == self.generation {
            return Some(());
        }
        let seen = self.states[at].visited != 0;
        self.states[at].visited = self.generation;
        let inst = self.original[at];
        match inst.op() {
            InstOp::Alt => {
                let [mut out, mut arg] = self.states[at].branches;
                self.check(out)?;
                self.check(arg)?;
                if self.states[arg as usize].matches_empty {
                    if self.states[out as usize].matches_empty {
                        return None;
                    }
                    std::mem::swap(&mut out, &mut arg);
                }
                let out_state = self.states[out as usize];
                let arg_state = self.states[arg as usize];
                let from = [out_state.runes, arg_state.runes];
                if self.states[at].merged_from != Some(from) || self.states[at].branches != [out, arg] {
                    self.states[at].runes = self.merge(from, [out, arg])?;
                    self.states[at].merged_from = Some(from);
                }
                self.states[at].branches = [out, arg];
                if out_state.matches_empty {
                    self.states[at].matches_empty = true;
                    self.states[at].fallback = out;
                }
            }
            InstOp::Capture | InstOp::Nop | InstOp::EmptyWidth => {
                self.check(inst.out())?;
                let child = self.states[inst.out() as usize];
                self.states[at].matches_empty = child.matches_empty;
                self.states[at].runes = child.runes;
            }
            InstOp::Match => self.states[at].matches_empty = true,
            InstOp::Fail => {}
            _ if seen => {}
            InstOp::Rune1 => {
                self.states[at].runes = Runes::Single(inst.arg());
                self.enqueue(inst.out());
            }
            InstOp::RuneFold => {
                let start = self.ranges.len();
                let first = inst.arg();
                let mut rune = first;
                loop {
                    // These ephemeral singleton sets are bounded by the Unicode fold orbit.
                    self.ranges.push(Transition {
                        lo: rune,
                        hi: rune,
                        pc: 0,
                    });
                    rune = simple_fold(rune);
                    if rune == first {
                        break;
                    }
                }
                self.ranges[start..].sort_unstable_by_key(|range| range.lo);
                self.states[at].runes = Runes::Merged {
                    start,
                    len: self.ranges.len() - start,
                };
                self.enqueue(inst.out());
            }
            InstOp::Rune | InstOp::RuneAny | InstOp::RuneAnyNotNL => {
                self.states[at].runes = Runes::Class(pc);
                self.enqueue(inst.out());
            }
        }
        Some(())
    }

    fn range_input(&self, runes: Runes) -> RangeInput<'a> {
        match runes {
            Runes::None => RangeInput::Flat(&[]),
            Runes::Single(rune) => RangeInput::Single(rune),
            Runes::Class(pc) => {
                let inst = self.original[pc as usize];
                RangeInput::Flat(match inst.op() {
                    InstOp::RuneAny => ANY,
                    InstOp::RuneAnyNotNL => ANY_NOT_NL,
                    _ => inst.runes(self.pool),
                })
            }
            Runes::Merged { start, len } => RangeInput::Buffered { start, len },
        }
    }

    fn merge(&mut self, runes: [Runes; 2], branches: [u32; 2]) -> Option<Runes> {
        let input = runes.map(|set| self.range_input(set));
        let lengths = input.map(RangeInput::len);
        let len = lengths[0] + lengths[1];
        self.max_ranges = self.max_ranges.checked_sub(len)?;
        let start = self.ranges.len();
        let mut next = [0; 2];
        // No real rune reaches this sentinel. Each source is already sorted and disjoint.
        const END: (u32, u32) = (u32::MAX, u32::MAX);
        let mut pairs = std::array::from_fn::<_, 2, _>(|i| {
            if lengths[i] == 0 { END } else { input[i].get(&self.ranges, 0) }
        });
        if lengths[0] != 0 && lengths[1] != 0 && pairs[0].0 == pairs[1].0 {
            return None;
        }
        self.ranges.reserve(len);
        // A directly nested Alt dispatches on this same rune. Copy its
        // selected destination, but keep captures and assertions on the path.
        let nested = std::array::from_fn::<_, 2, _>(|i| match runes[i] {
            Runes::Merged { start, .. } if self.original[branches[i] as usize].op() == InstOp::Alt => Some(start),
            _ => None,
        });
        let mut min_lo = 0;
        for _ in 0..len {
            let side = usize::from(pairs[1].0 < pairs[0].0);
            let (lo, hi) = pairs[side];
            if lo < min_lo {
                return None;
            }
            let pc = nested[side].map_or(branches[side], |base| self.ranges[base + next[side]].pc);
            self.ranges.push(Transition { lo, hi, pc });
            min_lo = hi + 1;
            next[side] += 1;
            pairs[side] = if next[side] == lengths[side] { END } else { input[side].get(&self.ranges, next[side]) };
        }
        Some(Runes::Merged { start, len })
    }
}
