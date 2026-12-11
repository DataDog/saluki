//! Iterative Go Perl-mode parsing and counted-repeat lowering.

use std::{borrow::Cow, collections::HashMap};

use crate::unicode_tables::{
    fold_range, lookup_unicode_property, lookup_unicode_property_tables, min_fold_rune, simple_fold,
};
use crate::{Error, ErrorKind, Limits, error};

pub(crate) type NodeId = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PoolSpan {
    pub start: u32,
    pub len: u32,
}

impl PoolSpan {
    fn new(start: usize, len: usize) -> Self {
        // The parser's node/rune caps and the compiler-size bound on expansion keep both arenas in u32.
        let end = u32::try_from(start + len).expect("regexp pool exceeds u32");
        let start = u32::try_from(start).expect("regexp pool exceeds u32");
        Self {
            start,
            len: end - start,
        }
    }

    pub(super) fn range(self) -> std::ops::Range<usize> {
        self.start as usize..(self.start + self.len) as usize
    }

    fn skip(self, n: u32) -> Self {
        Self {
            start: self.start + n,
            len: self.len - n,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Flags(pub u16);

impl Flags {
    pub(crate) const FOLD_CASE: u16 = 1 << 0;
    #[allow(dead_code)] // Go's Literal parse mode is not part of this API.
    pub(crate) const LITERAL: u16 = 1 << 1;
    pub(crate) const CLASS_NL: u16 = 1 << 2;
    pub(crate) const DOT_NL: u16 = 1 << 3;
    pub(crate) const ONE_LINE: u16 = 1 << 4;
    pub(crate) const NON_GREEDY: u16 = 1 << 5;
    pub(crate) const PERL_X: u16 = 1 << 6;
    pub(crate) const UNICODE_GROUPS: u16 = 1 << 7;
    pub(crate) const WAS_DOLLAR: u16 = 1 << 8;
    #[allow(dead_code)] // This arena does not require Go's Simple cache bit.
    pub(crate) const SIMPLE: u16 = 1 << 9;
    pub(crate) const PERL: u16 = Self::CLASS_NL | Self::ONE_LINE | Self::PERL_X | Self::UNICODE_GROUPS;

    #[inline]
    fn has(self, flag: u16) -> bool {
        self.0 & flag != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EmptyOp(pub u8);

impl EmptyOp {
    pub(crate) const BEGIN_LINE: u8 = 1 << 0;
    pub(crate) const END_LINE: u8 = 1 << 1;
    pub(crate) const BEGIN_TEXT: u8 = 1 << 2;
    pub(crate) const END_TEXT: u8 = 1 << 3;
    pub(crate) const WORD_BOUNDARY: u8 = 1 << 4;
    pub(crate) const NO_WORD_BOUNDARY: u8 = 1 << 5;
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Node {
    pub op: Op,
    pub flags: Flags,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Op {
    NoMatch,
    EmptyMatch,
    Literal(PoolSpan),
    CharClass(PoolSpan),
    AnyCharNotNL,
    AnyChar,
    BeginLine,
    EndLine,
    BeginText,
    EndText,
    WordBoundary,
    NoWordBoundary,
    Capture { index: u32, child: NodeId },
    Star(NodeId),
    Plus(NodeId),
    Quest(NodeId),
    Repeat { child: NodeId, min: u16, max: Option<u16> },
    Concat(PoolSpan),
    Alternate(PoolSpan),
}

impl Op {
    pub(super) fn empty_width(self) -> Option<u8> {
        Some(match self {
            Self::BeginLine => EmptyOp::BEGIN_LINE,
            Self::EndLine => EmptyOp::END_LINE,
            Self::BeginText => EmptyOp::BEGIN_TEXT,
            Self::EndText => EmptyOp::END_TEXT,
            Self::WordBoundary => EmptyOp::WORD_BOUNDARY,
            Self::NoWordBoundary => EmptyOp::NO_WORD_BOUNDARY,
            _ => return None,
        })
    }
}

#[inline]
fn escape_simple(c: u32) -> Option<u32> {
    Some(match c {
        97 => 7,   // a
        102 => 12, // f
        110 => 10, // n
        114 => 13, // r
        116 => 9,  // t
        118 => 11, // v
        _ => return None,
    })
}

#[derive(Clone, Debug)]
pub(crate) struct Regexp {
    nodes: Vec<Node>,
    child_pool: Vec<NodeId>,
    rune_pool: Vec<u32>,
    class_pool: Vec<Cow<'static, [RuneRange]>>,
    root: NodeId,
    needs_simplify: bool,
    pub(super) has_surrogate_literal: bool,
}

impl Regexp {
    pub(crate) fn root(&self) -> NodeId {
        self.root
    }

    pub(crate) fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id as usize]
    }

    pub(crate) fn children(&self, span: PoolSpan) -> &[NodeId] {
        &self.child_pool[span.range()]
    }

    pub(crate) fn runes(&self, span: PoolSpan) -> &[u32] {
        &self.rune_pool[span.range()]
    }

    pub(super) fn class(&self, span: PoolSpan) -> &[RuneRange] {
        &self.class_pool[span.start as usize]
    }

    pub(super) fn lowering_pools(&self) -> (&[Node], &[NodeId], &[u32], &[Cow<'static, [RuneRange]>]) {
        (&self.nodes, &self.child_pool, &self.rune_pool, &self.class_pool)
    }

    fn add_node(&mut self, op: Op, flags: Flags) -> NodeId {
        let id = NodeId::try_from(self.nodes.len()).expect("regexp arena exceeds u32");
        self.nodes.push(Node { op, flags });
        id
    }

    fn add_children(&mut self, children: &[NodeId]) -> PoolSpan {
        let span = PoolSpan::new(self.child_pool.len(), children.len());
        self.child_pool.extend_from_slice(children);
        span
    }
}

pub(crate) struct ParsedRegexp {
    pub regexp: Regexp,
    pub subexp_names: Box<[String]>,
    pub pattern_len: usize,
}

const MAX_RUNE: u32 = 0x10_FFFF;
const MAX_RUNES: usize = (128 << 20) / 4;
const MAX_SIZE: u32 = (128 << 20) / 40;
pub(super) const MAX_HEIGHT: u16 = 1000;
const MAX_REPEAT: u16 = 1000;
type RuneRange = (u32, u32);

#[derive(Clone, Copy)]
struct Cost {
    size: u32,
    height: u16,
    product: u16,
}

impl Cost {
    const LEAF: Self = Self {
        size: 1,
        height: 1,
        product: 1,
    };
}

// The wrapper measures original expression height, before Go merges runs/factors branches.
#[derive(Clone, Copy)]
struct Atom {
    id: NodeId,
    height: u32,
}

#[derive(Clone, Copy)]
struct PendingLiteral {
    id: NodeId,
    base: usize,
    len: u32,
}

#[derive(Clone, Copy, Default)]
struct Frame {
    atom_base: usize,
    alt_base: usize,
    capture: u32,
    open_pos: usize,
    restore: Flags,
    concat_count: u8,
    flag_count: u8,
    alt_height: u32,
    go_alts: usize,
    emitted_ungreedy: bool,
    repeat_depth: u16,
    atom_normalized: usize,
    atom_captures: usize,
    pending_literal: Option<PendingLiteral>,
}

#[derive(Clone, Copy)]
struct FlagDirective {
    start: usize,
    end: usize,
    len: usize,
}

struct Parser<'a> {
    pattern: &'a str,
    pos: usize,
    limits: Limits,
    flags: Flags,
    regexp: Regexp,
    costs: Vec<Cost>,
    names: Vec<String>,
    seen_names: Option<std::collections::HashSet<&'a str>>,
    repeat_spans: Vec<(NodeId, usize, usize)>,
    parents: Vec<Frame>,
    frame: Frame,
    atoms: Vec<Atom>,
    literal_parts: Vec<PoolSpan>,
    alts: Vec<NodeId>,
    factor_work: Vec<NodeId>,
    factor_stack: Vec<FactorFrame>,
    class: Vec<RuneRange>,
    class_base: &'static [RuneRange],
    class_tmp: Vec<RuneRange>,
    pending_flags: Vec<FlagDirective>,
    prepared: usize,
    empty: Option<NodeId>,
    normalized: usize,
    capture_bytes: usize,
    ast_nodes: usize,
    num_runes: usize,
    go_allocated: usize,
    go_free: usize,
    go_sizes: Option<GoSizes>,
    go_repeats: u32,
    go_size_gate: usize,
    repeat_start: Option<usize>,
}

#[derive(Default)]
struct GoSizes {
    free: Vec<u32>,
    reused: HashMap<NodeId, u32>,
}

enum SizeRejection {
    Size,
    Height,
}

fn check_size(size: u32, height: u16) -> Option<SizeRejection> {
    if size > MAX_SIZE {
        Some(SizeRejection::Size)
    } else if height > MAX_HEIGHT {
        Some(SizeRejection::Height)
    } else {
        None
    }
}

fn parse_input_admitted(len: usize, limit: usize) -> bool {
    len <= limit
}

fn repeat_count_admitted(min: u16, max: Option<u16>) -> bool {
    min <= MAX_REPEAT
        && match max {
            Some(max) => min <= max && max <= MAX_REPEAT,
            None => true,
        }
}

pub(crate) use parse_core as parse_perl;

pub(crate) fn parse_core(pattern: &str, limits: Limits) -> Result<ParsedRegexp, Error> {
    if !parse_input_admitted(pattern.len(), limits.input_bytes) {
        return Err(error(
            ErrorKind::ResourceLimit,
            "input pattern exceeds byte limit",
            0,
            pattern.len(),
        ));
    }
    Parser {
        pattern,
        pos: 0,
        limits,
        flags: Flags(Flags::PERL),
        regexp: Regexp {
            nodes: Vec::new(),
            child_pool: Vec::new(),
            rune_pool: Vec::new(),
            class_pool: Vec::new(),
            root: 0,
            needs_simplify: false,
            has_surrogate_literal: false,
        },
        costs: Vec::new(),
        names: Vec::new(),
        repeat_spans: Vec::new(),
        seen_names: None,
        parents: Vec::new(),
        frame: Frame::default(),
        atoms: Vec::new(),
        literal_parts: Vec::new(),
        alts: Vec::new(),
        factor_work: Vec::new(),
        factor_stack: Vec::new(),
        class: Vec::new(),
        class_base: &[],
        class_tmp: Vec::new(),
        pending_flags: Vec::new(),
        empty: None,
        prepared: 0,
        normalized: 0,
        capture_bytes: 0,
        ast_nodes: 0,
        num_runes: 0,
        go_allocated: 0,
        go_free: 0,
        go_sizes: None,
        go_repeats: 1,
        go_size_gate: MAX_SIZE as usize,
        repeat_start: None,
    }
    .parse()
}

pub(crate) struct Literal<'a> {
    pub verbatim: &'a str,
    pub escaped: Option<u8>,
    pub runes: usize,
}

pub(crate) fn simple_literal(pattern: &str, limits: Limits) -> Option<Result<Literal<'_>, Error>> {
    if pattern.len() > limits.input_bytes {
        return None;
    }
    let (verbatim, escaped) = match pattern.as_bytes().last_chunk::<2>() {
        Some([b'\\', byte]) if byte.is_ascii() && !byte.is_ascii_alphanumeric() => {
            (&pattern[..pattern.len() - 2], Some(*byte))
        }
        _ => (pattern, None),
    };
    let runes = verbatim.bytes().try_fold(0, |n, b| {
        if matches!(
            b,
            b'(' | b')' | b'|' | b'^' | b'$' | b'.' | b'[' | b'\\' | b'*' | b'+' | b'?' | b'{'
        ) {
            None
        } else {
            Some(n + usize::from(b & 0xC0 != 0x80))
        }
    })?;
    let literal = Literal {
        verbatim,
        escaped,
        runes: runes + usize::from(escaped.is_some()),
    };
    if escaped.is_none() && runes == pattern.len() {
        return Some(check_ascii_literal(runes, limits).map(|()| literal));
    }
    let emitted = verbatim.len() + escaped.map_or(0, |b| literal_bytes(u32::from(b)));
    // On a possible error, use the full parser to report its original token span.
    (emitted <= limits.emitted_bytes
        && literal_fits_ast_limit(literal.runes, limits)
        && limits.nesting >= if literal.runes > 1 { 2 } else { 1 }
        && literal.runes <= MAX_RUNES / 3)
        .then_some(Ok(literal))
}

fn check_ascii_literal(n: usize, limits: Limits) -> Result<(), Error> {
    let limit_error = |message| error(ErrorKind::ResourceLimit, message, 0, n);
    if n > limits.emitted_bytes {
        return Err(error(
            ErrorKind::ResourceLimit,
            "emitted pattern exceeds byte limit",
            limits.emitted_bytes,
            limits.emitted_bytes + 1,
        ));
    }
    if !literal_fits_ast_limit(n, limits) {
        return Err(limit_error("AST node count exceeds limit"));
    }
    if limits.nesting < if n > 1 { 2 } else { 1 } {
        return Err(limit_error("expression nesting depth exceeds limit"));
    }
    // Go pushes the merged literal again at concat and again at alternate.
    if n > MAX_RUNES / 3 {
        return Err(limit_error("expression too large"));
    }
    Ok(())
}

fn literal_fits_ast_limit(n: usize, limits: Limits) -> bool {
    n.saturating_add(usize::from(n != 1)) <= limits.ast_nodes
}

impl Parser<'_> {
    fn invalid(&self, message: &'static str, start: usize, end: usize) -> Error {
        error(ErrorKind::InvalidSyntax, message, start, end)
    }

    fn resource(&self, message: &'static str) -> Error {
        error(ErrorKind::ResourceLimit, message, 0, self.pattern.len())
    }

    // Keep the pre-merge accounting for callers that explicitly tighten this cap.
    fn charge_ast(&mut self, n: usize) -> Result<(), Error> {
        if self.limits.ast_nodes == usize::MAX {
            return Ok(());
        }
        self.ast_nodes = self.ast_nodes.saturating_add(n);
        if self.ast_nodes > self.limits.ast_nodes {
            return Err(self.resource("AST node count exceeds limit"));
        }
        Ok(())
    }

    fn charge_runes(&mut self, n: usize) -> Result<(), Error> {
        self.num_runes += n;
        if self.num_runes > MAX_RUNES {
            return Err(self.resource("expression too large"));
        }
        Ok(())
    }

    fn check_wrapper_height(&self, height: u32) -> Result<(), Error> {
        if self.limits.nesting < u32::from(MAX_HEIGHT) && height > self.limits.nesting {
            return Err(self.resource("expression nesting depth exceeds limit"));
        }
        Ok(())
    }

    fn emit(&mut self, n: usize, start: usize, end: usize) -> Result<(), Error> {
        self.prepared = self.prepared.saturating_add(n);
        self.normalized = self.normalized.saturating_add(n);
        if self.prepared > self.limits.emitted_bytes {
            return Err(error(
                ErrorKind::ResourceLimit,
                "emitted pattern exceeds byte limit",
                start,
                end,
            ));
        }
        Ok(())
    }

    fn begin_atom(&mut self) {
        self.frame.atom_normalized = self.normalized;
        self.frame.atom_captures = self.capture_bytes;
    }

    fn flush_flags(&mut self) -> Result<(), Error> {
        if self.pending_flags.is_empty() {
            return Ok(());
        }
        self.frame.flag_count = (self.frame.flag_count + self.pending_flags.len().min(2) as u8).min(2);
        for i in 0..self.pending_flags.len() {
            let f = self.pending_flags[i];
            self.emit(f.len, f.start, f.end)?;
        }
        self.pending_flags.clear();
        self.frame.emitted_ungreedy = self.flags.has(Flags::NON_GREEDY);
        Ok(())
    }

    fn cost(&self, id: NodeId) -> Cost {
        let mut cost = self.costs[id as usize];
        if let Some(sizes) = &self.go_sizes {
            if let Some(&size) = sizes.reused.get(&id) {
                cost.size = size;
            }
        }
        cost
    }

    // Go's numRegexp counts only allocations that miss the free list.
    fn go_alloc(&mut self) -> u32 {
        if self.go_free != 0 {
            self.go_free -= 1;
            self.go_sizes.as_mut().and_then(|sizes| sizes.free.pop()).unwrap_or(0)
        } else {
            self.go_allocated += 1;
            0
        }
    }

    fn go_reuse(&mut self, size: u32) {
        self.go_free += 1;
        if let Some(sizes) = &mut self.go_sizes {
            sizes.free.push(size);
        }
    }

    // Go clears the recycled node, but not its entry in the size map. Until
    // checkSize forces a recomputation, parent estimates can read the old size.
    fn remember_reused_size(&mut self, id: NodeId, size: u32) -> NodeId {
        if size != 0 {
            if let Some(sizes) = &mut self.go_sizes {
                sizes.reused.insert(id, size);
            }
        }
        id
    }

    #[inline]
    fn check_go(&mut self, cost: Cost, repeat: u16, alt_end: usize) -> Result<(), Error> {
        if self.go_sizes.is_none() {
            if repeat > 1 {
                self.go_repeats = self.go_repeats.saturating_mul(u32::from(repeat)).min(MAX_SIZE);
                self.go_size_gate = (MAX_SIZE / self.go_repeats) as usize;
            }
            if self.go_allocated >= self.go_size_gate {
                self.start_go_sizes(alt_end)?;
            } else if self.go_allocated < usize::from(MAX_HEIGHT) {
                return Ok(());
            }
        }
        self.check_cost(cost)
    }

    #[cold]
    fn start_go_sizes(&mut self, alt_end: usize) -> Result<(), Error> {
        self.go_sizes = Some(GoSizes::default());
        // Go initializes its size cache with the live parse stack.
        for id in self.atoms.iter().map(|a| a.id).chain(self.alts[..alt_end].iter().copied()) {
            self.check_cost(self.cost(id))?;
        }
        Ok(())
    }

    #[inline]
    fn check_node(&mut self, id: NodeId, alt_end: usize) -> Result<(), Error> {
        // No size or height check can fire here before the first counted repeat
        // greater than one (checked at its creation) or the height gate.
        if self.go_repeats == 1 && self.go_allocated < usize::from(MAX_HEIGHT) {
            return Ok(());
        }
        self.check_existing_node(id, alt_end)
    }

    fn check_existing_node(&mut self, id: NodeId, alt_end: usize) -> Result<(), Error> {
        if let Some(sizes) = &mut self.go_sizes {
            sizes.reused.remove(&id);
        }
        let mut cost = self.costs[id as usize];
        let repeat = match self.regexp.node(id).op {
            Op::Repeat { min, max, .. } => max.unwrap_or(min),
            Op::Literal(span) => {
                cost.size = span.len;
                self.costs[id as usize].size = span.len;
                1
            }
            _ => 1,
        };
        self.check_go(cost, repeat, alt_end)
    }

    fn check_cost(&self, cost: Cost) -> Result<(), Error> {
        let size = if self.go_sizes.is_some() { cost.size } else { 0 };
        let height = if self.go_allocated >= usize::from(MAX_HEIGHT) {
            cost.height
        } else {
            0
        };
        match check_size(size, height) {
            Some(SizeRejection::Size) => Err(self.resource("expression too large")),
            Some(SizeRejection::Height) => Err(self.resource("expression nesting depth exceeds limit")),
            None => Ok(()),
        }
    }

    fn add(&mut self, op: Op, flags: Flags, cost: Cost) -> Result<NodeId, Error> {
        if self.costs.len() == u32::MAX as usize {
            return Err(self.resource("AST node count exceeds limit"));
        }
        self.costs.push(cost);
        Ok(self.regexp.add_node(op, flags))
    }

    fn leaf(&mut self, op: Op, flags: Flags) -> Result<NodeId, Error> {
        self.add(op, flags, Cost::LEAF)
    }

    fn list(&mut self, span: PoolSpan, alternate: bool) -> Result<NodeId, Error> {
        let mut cost = Cost::LEAF;
        cost.size = if alternate { span.len.saturating_sub(1) } else { 0 };
        for &child in self.regexp.children(span) {
            let c = self.cost(child);
            cost.size = cost.size.saturating_add(c.size);
            cost.height = cost.height.max(c.height + 1);
            cost.product = cost.product.max(c.product);
        }
        cost.size = cost.size.max(1);
        self.add(
            if alternate {
                Op::Alternate(span)
            } else {
                Op::Concat(span)
            },
            Flags(0),
            cost,
        )
    }

    fn charge_push(&mut self, id: NodeId) -> Result<(), Error> {
        match self.regexp.node(id).op {
            Op::Literal(s) | Op::CharClass(s) => self.charge_runes(s.len as usize),
            _ => Ok(()),
        }
    }

    fn push(&mut self, atom: Atom) -> Result<(), Error> {
        self.charge_push(atom.id)?;
        self.merge_tail(None);
        self.check_node(atom.id, self.alts.len())?;
        self.atoms.push(atom);
        self.frame.repeat_depth = 0;
        Ok(())
    }

    // As in Go, keep the last atom separate until the next push: `ab*` repeats only `b`.
    // The steady state for a long run is two nodes and a contiguous rune span.
    fn merge_tail(&mut self, next: Option<(u32, Flags, bool)>) -> bool {
        let n = self.atoms.len();
        if n - self.frame.atom_base < 2 {
            self.seal_literal();
            return false;
        }
        let a = self.atoms[n - 2];
        let b = self.atoms[n - 1];
        if self.frame.pending_literal.is_some_and(|p| p.id != a.id) {
            self.seal_literal();
        }
        let (left, right) = (*self.regexp.node(a.id), *self.regexp.node(b.id));
        let (Op::Literal(x), Op::Literal(y)) = (left.op, right.op) else {
            self.seal_literal();
            return false;
        };
        if (left.flags.0 ^ right.flags.0) & Flags::FOLD_CASE != 0 {
            self.seal_literal();
            return false;
        }
        let len = self.frame.pending_literal.map_or(x.len, |p| p.len) + y.len;
        if let Some(pending) = &mut self.frame.pending_literal {
            pending.len = len;
            let last = self.literal_parts.last_mut().expect("pending literal has a span");
            if last.start + last.len == y.start {
                last.len += y.len;
            } else {
                self.literal_parts.push(y);
            }
            debug_assert_eq!(pending.id, a.id);
        } else if x.start + x.len == y.start {
            self.regexp.nodes[a.id as usize].op = Op::Literal(PoolSpan { len, ..x });
        } else {
            self.frame.pending_literal = Some(PendingLiteral {
                id: a.id,
                base: self.literal_parts.len(),
                len,
            });
            self.literal_parts.extend_from_slice(&[x, y]);
        }
        // Go keeps a cached size until this literal itself is checked again.
        if self.go_sizes.is_none() {
            self.costs[a.id as usize].size = len;
        }
        self.atoms[n - 2].height = a.height.max(b.height);
        if let Some((rune, flags, from_class)) = next {
            if !from_class {
                self.go_reuse(self.cost(b.id).size);
            } else if self.go_sizes.is_some() {
                self.remember_reused_size(b.id, self.cost(b.id).size);
            }
            let s = PoolSpan::new(self.regexp.rune_pool.len(), 1);
            self.regexp.rune_pool.push(rune);
            self.regexp.nodes[b.id as usize] = Node {
                op: Op::Literal(s),
                flags,
            };
            self.costs[b.id as usize] = Cost::LEAF;
            self.atoms[n - 1].height = 1;
            true
        } else {
            self.atoms.pop();
            self.go_reuse(self.cost(b.id).size);
            false
        }
    }

    // Groups can leave holes in the rune arena. Copy a merged run once, after its
    // end is known, rather than copying the entire prefix at every group boundary.
    fn seal_literal(&mut self) {
        let Some(pending) = self.frame.pending_literal.take() else {
            return;
        };
        let start = self.regexp.rune_pool.len();
        for &part in &self.literal_parts[pending.base..] {
            self.regexp.rune_pool.extend_from_within(part.range());
        }
        self.literal_parts.truncate(pending.base);
        let span = PoolSpan::new(start, self.regexp.rune_pool.len() - start);
        self.regexp.nodes[pending.id as usize].op = Op::Literal(span);
    }

    fn note_atom(&mut self) -> Result<(), Error> {
        self.charge_ast(1)?;
        self.frame.concat_count = (self.frame.concat_count + 1).min(2);
        Ok(())
    }

    fn literal(&mut self, rune: u32, flags: Flags, charged_runes: usize) -> Result<(), Error> {
        self.check_wrapper_height(1)?;
        self.charge_runes(charged_runes)?;
        self.regexp.has_surrogate_literal |= (0xD800..=0xDFFF).contains(&rune);
        let rune = if flags.has(Flags::FOLD_CASE) {
            min_fold_rune(rune)
        } else {
            rune
        };
        self.go_alloc();
        let from_class = charged_runes != 1;
        if self.merge_tail(Some((rune, flags, from_class))) {
            if !from_class {
                self.check_go(Cost::LEAF, 1, self.alts.len())?;
            }
        } else {
            let span = PoolSpan::new(self.regexp.rune_pool.len(), 1);
            self.regexp.rune_pool.push(rune);
            let id = self.leaf(Op::Literal(span), flags)?;
            self.check_node(id, self.alts.len())?;
            self.atoms.push(Atom { id, height: 1 });
        }
        self.frame.repeat_depth = 0;
        Ok(())
    }

    fn plain_op(&mut self, op: Op, flags: Flags) -> Result<(), Error> {
        self.note_atom()?;
        self.check_wrapper_height(1)?;
        self.go_alloc();
        let id = self.leaf(op, flags)?;
        self.push(Atom { id, height: 1 })
    }

    fn finish_concat(&mut self) -> Result<Atom, Error> {
        self.merge_tail(None);
        self.seal_literal();
        let base = self.frame.atom_base;
        let mut height = 1;
        for i in base..self.atoms.len() {
            height = height.max(self.atoms[i].height);
        }
        let count = self.frame.concat_count;
        let total = count + self.frame.flag_count;
        if total != 1 {
            self.charge_ast(1)?; // Empty expression or concatenation.
        }
        if count == 2 {
            height = height.saturating_add(1);
        }
        self.check_wrapper_height(height)?;
        let id = match self.atoms.len() - base {
            0 => {
                self.go_alloc();
                match self.empty {
                    Some(id) => id,
                    None => {
                        let id = self.leaf(Op::EmptyMatch, Flags(0))?;
                        self.empty = Some(id);
                        id
                    }
                }
            }
            1 => self.atoms[base].id,
            _ => {
                self.go_alloc();
                let start = self.regexp.child_pool.len();
                for i in base..self.atoms.len() {
                    let atom = self.atoms[i];
                    if let Op::Concat(span) = self.regexp.node(atom.id).op {
                        self.regexp.child_pool.extend_from_within(span.range());
                        self.go_reuse(self.cost(atom.id).size);
                    } else {
                        self.regexp.child_pool.push(atom.id);
                    }
                }
                self.list(PoolSpan::new(start, self.regexp.child_pool.len() - start), false)?
            }
        };
        self.atoms.truncate(base);
        self.frame.concat_count = 0;
        self.frame.flag_count = 0;
        self.charge_push(id)?;
        self.check_node(id, self.alts.len())?;
        Ok(Atom { id, height })
    }

    fn push_alternative(&mut self, id: NodeId) {
        if self.frame.go_alts != 0
            && char_rank(self.regexp.node(id).op) != 0
            && self
                .alts
                .last()
                .is_some_and(|&id| char_rank(self.regexp.node(id).op) != 0)
        {
            // swapVerticalBar merges the adjacent class using one existing node.
            self.go_reuse(1);
        } else {
            self.frame.go_alts += 1;
        }
        // Go's factor pass keeps just one empty in each consecutive run. Do it
        // before storing the branches; empties separated by other ops stay ordered.
        if Some(id) != self.empty || self.alts.len() == self.frame.alt_base || self.alts.last() != Some(&id) {
            self.alts.push(id);
        }
    }

    fn finish_scope(&mut self) -> Result<Atom, Error> {
        let last = self.finish_concat()?;
        let base = self.frame.alt_base;
        let atom = if self.alts.len() == base {
            Atom {
                id: self.clean_alt(last.id)?,
                height: last.height,
            }
        } else {
            self.charge_ast(1)?;
            let height = self.frame.alt_height.max(last.height).saturating_add(1);
            self.check_wrapper_height(height)?;
            self.push_alternative(last.id);
            let id = self.factor_alternatives(base)?;
            Atom { id, height }
        };
        self.alts.truncate(base);
        self.charge_push(atom.id)?;
        if let Op::CharClass(s) = self.regexp.node(atom.id).op {
            if let Some((rune, folded)) = class_literal(self.regexp.class(s)) {
                let flags = Flags((self.flags.0 & !Flags::FOLD_CASE) | if folded { Flags::FOLD_CASE } else { 0 });
                let span = PoolSpan::new(self.regexp.rune_pool.len(), 1);
                self.regexp.rune_pool.push(rune);
                self.regexp.nodes[atom.id as usize] = Node {
                    op: Op::Literal(span),
                    flags,
                };
            }
        }
        self.check_node(atom.id, self.alts.len())?;
        Ok(atom)
    }
}

impl Parser<'_> {
    fn parse(mut self) -> Result<ParsedRegexp, Error> {
        while let Some(&b) = self.pattern.as_bytes().get(self.pos) {
            let at = self.pos;
            let previous_repeat = self.repeat_start.take();
            match b {
                b'(' => self.group()?,
                b')' => {
                    self.flush_flags()?;
                    self.pos += 1;
                    self.emit(1, at, self.pos)?;
                    let child = self.finish_scope()?;
                    let Some(parent) = self.parents.pop() else {
                        return Err(self.invalid("unexpected closing parenthesis", at, self.pos));
                    };
                    let capture = self.frame.capture;
                    self.flags = self.frame.restore;
                    self.frame = parent;
                    self.frame.concat_count = (self.frame.concat_count + 1).min(2);
                    if capture == 0 {
                        self.push(child)?;
                    } else {
                        let height = child.height + 1;
                        self.check_wrapper_height(height)?;
                        let cost = self.cost(child.id);
                        let id = self.add(
                            Op::Capture {
                                index: capture,
                                child: child.id,
                            },
                            self.flags,
                            Cost {
                                size: cost.size.saturating_add(2),
                                height: cost.height + 1,
                                product: cost.product,
                            },
                        )?;
                        self.push(Atom { id, height })?;
                    }
                }
                b'|' => {
                    self.flush_flags()?;
                    self.pos += 1;
                    self.emit(1, at, self.pos)?;
                    let branch = self.finish_concat()?;
                    self.frame.alt_height = self.frame.alt_height.max(branch.height);
                    let first = self.alts.len() == self.frame.alt_base;
                    self.push_alternative(branch.id);
                    if first {
                        self.go_alloc(); // Go pushes the first | marker only.
                        self.check_go(Cost::LEAF, 1, self.alts.len())?;
                    }
                    self.frame.repeat_depth = 0;
                }
                b'^' | b'$' | b'.' => {
                    self.flush_flags()?;
                    self.begin_atom();
                    self.pos += 1;
                    self.emit(1, at, self.pos)?;
                    let (op, flags) = match b {
                        b'^' if self.flags.has(Flags::ONE_LINE) => (Op::BeginText, self.flags),
                        b'^' => (Op::BeginLine, self.flags),
                        b'$' if self.flags.has(Flags::ONE_LINE) => {
                            (Op::EndText, Flags(self.flags.0 | Flags::WAS_DOLLAR))
                        }
                        b'$' => (Op::EndLine, self.flags),
                        _ if self.flags.has(Flags::DOT_NL) => (Op::AnyChar, self.flags),
                        _ => (Op::AnyCharNotNL, self.flags),
                    };
                    self.plain_op(op, flags)?;
                }
                b'[' => {
                    self.flush_flags()?;
                    self.begin_atom();
                    self.bracket()?;
                }
                b'\\' => self.backslash()?,
                b'*' | b'+' | b'?' => self.repeat(at + 1, b, None, previous_repeat)?,
                b'{' => {
                    if let Some((end, min, max)) = counted(self.pattern.as_bytes(), at) {
                        if !repeat_count_admitted(min, max) {
                            return Err(self.invalid("invalid repeat count", at, end));
                        }
                        self.repeat(end, b, Some((min, max)), previous_repeat)?;
                    } else {
                        self.flush_flags()?;
                        self.begin_atom();
                        self.pos += 1;
                        self.emit(2, at, self.pos)?;
                        self.note_atom()?;
                        self.literal(u32::from(b), self.flags, 1)?;
                    }
                }
                _ => {
                    self.flush_flags()?;
                    self.begin_atom();
                    let r = self.take_rune().expect("the token begins at a rune boundary");
                    self.emit(self.pos - at, at, self.pos)?;
                    self.note_atom()?;
                    self.literal(r, self.flags, 1)?;
                }
            }
        }
        self.flush_flags()?;
        let root = self.finish_scope()?;
        if !self.parents.is_empty() {
            return Err(self.invalid(
                "missing closing parenthesis",
                self.frame.open_pos,
                self.frame.open_pos + 1,
            ));
        }
        if self.normalized > self.limits.emitted_bytes {
            return Err(self.resource("normalized pattern exceeds byte limit"));
        }
        self.regexp.root = root.id;
        Ok(ParsedRegexp {
            regexp: self.regexp,
            subexp_names: self.names.into_boxed_slice(),
            pattern_len: self.pattern.len(),
        })
    }

    fn take_rune(&mut self) -> Option<u32> {
        let Some(&b) = self.pattern.as_bytes().get(self.pos) else {
            return None;
        };
        if b.is_ascii() {
            self.pos += 1;
            return Some(u32::from(b));
        }
        let Some(c) = self.pattern[self.pos..].chars().next() else {
            return None;
        };
        self.pos += c.len_utf8();
        Some(u32::from(c))
    }

    fn open(&mut self, capture: u32, flags: Flags, open_pos: usize) -> Result<(), Error> {
        self.go_alloc();
        self.merge_tail(None);
        self.check_go(Cost::LEAF, 1, self.alts.len())?;
        self.parents.push(self.frame);
        self.frame = Frame {
            atom_base: self.atoms.len(),
            alt_base: self.alts.len(),
            capture,
            open_pos,
            restore: self.flags,
            emitted_ungreedy: flags.has(Flags::NON_GREEDY),
            ..Frame::default()
        };
        self.flags = flags;
        Ok(())
    }

    fn open_capture(&mut self, name: String, at: usize) -> Result<(), Error> {
        if self.names.is_empty() {
            self.names.push(String::new());
        }
        let capture = NodeId::try_from(self.names.len()).expect("regexp capture count exceeds u32");
        self.names.push(name);
        self.open(capture, self.flags, at)
    }

    fn group(&mut self) -> Result<(), Error> {
        let at = self.pos;
        if !self.pattern[at..].starts_with("(?") {
            self.flush_flags()?;
            self.begin_atom();
            self.capture_bytes = self.capture_bytes.saturating_add(2);
            self.pos += 1;
            self.emit(1, at, self.pos)?;
            self.charge_ast(1)?;
            self.open_capture(String::new(), at)?;
            return Ok(());
        }
        let tail = &self.pattern[at + 2..];
        if let Some(name_and_tail) = tail.strip_prefix("P<").or_else(|| tail.strip_prefix('<')) {
            let name_start = self.pattern.len() - name_and_tail.len();
            let end = name_and_tail
                .find('>')
                .ok_or_else(|| self.invalid("unterminated capture name", at, self.pattern.len()))?;
            let name = &name_and_tail[..end];
            self.pos = name_start + end + 1;
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return Err(self.invalid("invalid capture name", at, self.pos));
            }
            self.flush_flags()?;
            self.begin_atom();
            let named = !name.as_bytes()[0].is_ascii_digit()
                && (self.limits.emitted_bytes >= self.pattern.len().saturating_mul(8)
                    || self.seen_names.get_or_insert_with(Default::default).insert(name));
            let open_bytes = if named { self.pos - at } else { 1 };
            self.capture_bytes = self.capture_bytes.saturating_add(open_bytes + 1);
            self.emit(open_bytes, at, self.pos)?;
            self.charge_ast(1)?;
            self.open_capture(name.to_owned(), at)?;
            return Ok(());
        }
        self.pos += 2;
        let mut flags = self.flags;
        let mut disabled = false;
        let mut enabled_flags = 0u16;
        let mut disabled_flags = 0u16;
        while let Some(c) = self.take_rune() {
            let flag = match c {
                105 => Flags::FOLD_CASE, // i
                109 => Flags::ONE_LINE,  // m (inverted bit)
                115 => Flags::DOT_NL,    // s
                85 => Flags::NON_GREEDY, // U
                45 if !disabled => {
                    disabled = true;
                    continue;
                }
                41 | 58 if !disabled || disabled_flags != 0 => {
                    enabled_flags &= !disabled_flags;
                    let len = 3
                        + enabled_flags.count_ones() as usize
                        + disabled_flags.count_ones() as usize
                        + usize::from(disabled_flags != 0);
                    if c == 58 {
                        self.flush_flags()?;
                        self.begin_atom();
                        self.emit(len, at, self.pos)?;
                        self.charge_ast(1)?;
                        self.open(0, flags, at)?;
                    } else {
                        self.flags = flags;
                        let emitted_flags = enabled_flags | disabled_flags;
                        if emitted_flags != 0 {
                            if self.limits.emitted_bytes == usize::MAX {
                                self.frame.flag_count = (self.frame.flag_count + 1).min(2);
                                self.frame.emitted_ungreedy = flags.has(Flags::NON_GREEDY);
                            } else {
                                self.pending_flags.push(FlagDirective {
                                    start: at,
                                    end: self.pos,
                                    len,
                                });
                            }
                            self.charge_ast(1)?;
                        }
                    }
                    return Ok(());
                }
                _ => break,
            };
            if disabled {
                disabled_flags |= flag;
            } else {
                enabled_flags |= flag;
            }
            if disabled == (flag == Flags::ONE_LINE) {
                flags.0 |= flag;
            } else {
                flags.0 &= !flag;
            }
        }
        Err(self.invalid("invalid Perl group or flag", at, self.pos))
    }

    fn repeat(
        &mut self, end: usize, token: u8, range: Option<(u16, Option<u16>)>, previous: Option<usize>,
    ) -> Result<(), Error> {
        let at = self.pos;
        let lazy = self.pattern.as_bytes().get(end) == Some(&b'?');
        self.pos = end + usize::from(lazy);
        if let Some(start) = previous {
            return Err(self.invalid("invalid nested repetition operator", start, self.pos));
        }
        if self.atoms.len() == self.frame.atom_base {
            return Err(self.invalid("missing argument to repetition operator", at, self.pos));
        }
        if self.frame.repeat_depth != 0 {
            if self.limits.nesting < u32::from(MAX_HEIGHT)
                && u32::from(self.frame.repeat_depth) + 2 > self.limits.nesting
            {
                return Err(error(
                    ErrorKind::ResourceLimit,
                    "pattern nesting depth exceeds limit",
                    at,
                    end,
                ));
            }
            self.emit(4, at, end)?;
            self.charge_ast(1)?;
        }
        self.emit(end - at, at, end)?;
        let mut flags = self.flags;
        if lazy {
            flags.0 ^= Flags::NON_GREEDY;
        }
        if flags.has(Flags::NON_GREEDY) != self.frame.emitted_ungreedy {
            self.emit(1, if lazy { end } else { at }, self.pos)?;
        }
        if matches!(range, Some((0, Some(0)))) && self.capture_bytes > self.frame.atom_captures {
            // Account for the former normalizer's impossible capture branch
            // `(?:|\P{Any}...)`; the native arena keeps names separately.
            self.normalized = self
                .frame
                .atom_normalized
                .saturating_add(12 + self.capture_bytes - self.frame.atom_captures);
        }
        self.charge_ast(1)?;
        let child = *self.atoms.last().expect("a repetition has an argument");
        let height = child.height + 1;
        self.check_wrapper_height(height)?;
        let sub = self.cost(child.id);
        self.go_alloc();
        let (op, size, product) = match range {
            Some((min, max)) => {
                let count = max.unwrap_or(min);
                let product = if max == Some(0) {
                    1u32
                } else {
                    u32::from(count.max(1)) * u32::from(sub.product)
                };
                let size = match max {
                    Some(max) => u32::from(max)
                        .saturating_mul(sub.size)
                        .saturating_add(u32::from(max - min)),
                    None if min == 0 => sub.size.saturating_add(2),
                    None => 1u32.saturating_add(u32::from(min).saturating_mul(sub.size)),
                }
                .max(1);
                self.regexp.needs_simplify = true;
                (
                    Op::Repeat {
                        child: child.id,
                        min,
                        max,
                    },
                    size,
                    product,
                )
            }
            None => {
                let (op, kind) = match token {
                    b'*' => (Op::Star(child.id), Unary::Star),
                    b'+' => (Op::Plus(child.id), Unary::Plus),
                    _ => (Op::Quest(child.id), Unary::Quest),
                };
                let old = self.regexp.node(child.id);
                self.regexp.needs_simplify |= kind.redundant(*old, flags);
                let size = sub.size.saturating_add(if token == b'*' { 2 } else { 1 });
                (op, size, u32::from(sub.product))
            }
        };
        let cost = Cost {
            size,
            height: sub.height + 1,
            product: product as u16,
        };
        let id = self.add(op, flags, cost)?;
        *self.atoms.last_mut().expect("a repetition has an argument") = Atom { id, height };
        let count = range.map_or(1, |(min, max)| max.unwrap_or(min));
        self.check_go(cost, count, self.alts.len())?;
        if range.is_some() {
            if product > u32::from(MAX_REPEAT) {
                let (start, end) = self.invalid_repeat_span(child.id, MAX_REPEAT / count);
                return Err(self.invalid("nested repeat product exceeds 1000", start, end));
            }
            self.repeat_spans.push((id, at, end));
        }
        self.frame.repeat_depth += 1;
        self.repeat_start = Some(at);
        Ok(())
    }

    // Keep the wrapper's historical inner-repeat span. Only descend into the rightmost
    // branch whose cached product exceeds the remaining budget.
    fn invalid_repeat_span(&self, mut id: NodeId, mut budget: u16) -> (usize, usize) {
        loop {
            id = match self.regexp.node(id).op {
                Op::Repeat { child, min, max } => {
                    let count = max.unwrap_or(min).max(1);
                    if count > budget {
                        let i = self
                            .repeat_spans
                            .binary_search_by_key(&id, |&(id, _, _)| id)
                            .expect("counted repetition has a source span");
                        let (_, start, end) = self.repeat_spans[i];
                        return (start, end);
                    }
                    budget /= count;
                    child
                }
                Op::Star(child) | Op::Plus(child) | Op::Quest(child) | Op::Capture { child, .. } => child,
                Op::Concat(s) | Op::Alternate(s) => {
                    let children = self.regexp.children(s);
                    let mut n = children.len();
                    loop {
                        n -= 1;
                        let child = children[n];
                        if self.cost(child).product > budget {
                            break child;
                        }
                    }
                }
                _ => unreachable!("leaf cannot exceed repeat budget"),
            };
        }
    }
}

fn repeat_digit(b: u8) -> bool {
    b'0' <= b && b <= b'9'
}

fn counted_number(bytes: &[u8], pos: usize) -> Option<(usize, u16)> {
    if pos >= bytes.len() {
        return None;
    }
    let first = bytes[pos];
    if !repeat_digit(first)
        || (first == b'0' && pos + 1 < bytes.len() && repeat_digit(bytes[pos + 1]))
    {
        return None;
    }
    Some(counted_digits(bytes, pos))
}

fn counted_digits(bytes: &[u8], mut pos: usize) -> (usize, u16) {
    let mut n = 0u16;
    while pos < bytes.len() && repeat_digit(bytes[pos]) {
        n = (n * 10 + u16::from(bytes[pos] - b'0')).min(MAX_REPEAT + 1);
        pos += 1;
    }
    (pos, n)
}

fn counted(bytes: &[u8], at: usize) -> Option<(usize, u16, Option<u16>)> {
    let Some((mut pos, min)) = counted_number(bytes, at + 1) else {
        return None;
    };
    let max = if pos < bytes.len() && bytes[pos] == b',' {
        pos += 1;
        if pos < bytes.len() && bytes[pos] == b'}' {
            None
        } else {
            let Some((end, max)) = counted_number(bytes, pos) else {
                return None;
            };
            pos = end;
            Some(max)
        }
    } else {
        Some(min)
    };
    if pos < bytes.len() && bytes[pos] == b'}' {
        Some((pos + 1, min, max))
    } else {
        None
    }
}

impl Parser<'_> {
    fn backslash(&mut self) -> Result<(), Error> {
        let at = self.pos;
        if self.pattern.as_bytes().get(at + 1) == Some(&b'Q') {
            self.pos += 2;
            while self.pos < self.pattern.len() {
                if self.pattern[self.pos..].starts_with("\\E") {
                    self.pos += 2;
                    break;
                }
                self.flush_flags()?;
                self.begin_atom();
                let start = self.pos;
                let r = self.take_rune().expect("quoted fragment begins at a rune boundary");
                self.emit(literal_bytes(r), start, self.pos)?;
                self.note_atom()?;
                self.literal(r, self.flags, 1)?;
            }
            return Ok(());
        }
        self.flush_flags()?;
        self.begin_atom();
        let op = match self.pattern.as_bytes().get(at + 1) {
            Some(b'A') => Some(Op::BeginText),
            Some(b'z') => Some(Op::EndText),
            Some(b'b') => Some(Op::WordBoundary),
            Some(b'B') => Some(Op::NoWordBoundary),
            _ => None,
        };
        if let Some(op) = op {
            self.pos += 2;
            self.emit(2, at, self.pos)?;
            if matches!(op, Op::WordBoundary | Op::NoWordBoundary) {
                self.normalized = self.normalized.saturating_add(6); // (?-u:\b)
            }
            return self.plain_op(op, self.flags);
        }
        self.class.clear();
        self.class_base = &[];
        if self.class_escape()? {
            self.note_atom()?;
            return self.push_class();
        }
        let r = self.escape_rune()?;
        self.emit(literal_bytes(r), at, self.pos)?;
        self.note_atom()?;
        self.literal(r, self.flags, 1)
    }

    fn escape_rune(&mut self) -> Result<u32, Error> {
        let at = self.pos;
        self.pos += 1;
        let c = self
            .take_rune()
            .ok_or_else(|| self.invalid("trailing backslash", at, self.pos))?;
        if let Some(rune) = escape_simple(c) {
            return Ok(rune);
        }
        let result = match c {
            48..=55 => {
                let mut n = c - 48;
                let mut digits = 1;
                while digits < 3 {
                    let Some(b @ b'0'..=b'7') = self.pattern.as_bytes().get(self.pos).copied() else {
                        break;
                    };
                    self.pos += 1;
                    n = n * 8 + u32::from(b - b'0');
                    digits += 1;
                }
                if digits == 1 && n != 0 {
                    return Err(self.invalid("invalid single-digit octal escape", at, self.pos));
                }
                n
            }
            120 => {
                let mut n = 0;
                if self.pattern.as_bytes().get(self.pos) == Some(&b'{') {
                    self.pos += 1;
                    let digits_start = self.pos;
                    let hex = loop {
                        let Some(r) = self.take_rune() else {
                            break Err(self.invalid("unclosed hex escape", at, self.pos));
                        };
                        if r == u32::from(b'}') && self.pos > digits_start + 1 {
                            break Ok(n);
                        }
                        let Some(digit) = unhex(r) else {
                            let end = self.pattern[self.pos..]
                                .find('}')
                                .map_or(self.pos, |off| self.pos + off + 1);
                            break Err(self.invalid("invalid hex escape", at, end));
                        };
                        n = n * 16 + digit;
                        if n > MAX_RUNE {
                            break Err(self.invalid("hex escape overflow", at, self.pos));
                        }
                    };
                    n = hex?;
                } else {
                    let high = self.take_rune().and_then(unhex);
                    let low = self.take_rune().and_then(unhex);
                    if let (Some(high), Some(low)) = (high, low) {
                        n = high * 16 + low;
                    } else {
                        return Err(self.invalid("invalid hex escape", at, self.pos));
                    }
                }
                n
            }
            _ if c < 128 && !(c as u8).is_ascii_alphanumeric() => c,
            _ => return Err(self.invalid("invalid escape sequence", at, self.pos)),
        };
        Ok(result)
    }

    fn bracket(&mut self) -> Result<(), Error> {
        let start = self.pos;
        self.pos += 1;
        let negated = self.pattern.as_bytes().get(self.pos) == Some(&b'^');
        self.pos += usize::from(negated);
        self.emit(1 + usize::from(negated), start, self.pos)?;
        self.note_atom()?;
        self.class.clear();
        self.class_base = &[];
        let mut members = 0usize;
        let mut emitted_members = 0usize;
        let mut posix_close = 0;
        let mut tidy_at = 4096;
        loop {
            tidy_class(&mut self.class, &mut tidy_at);
            let at = self.pos;
            let b = *self
                .pattern
                .as_bytes()
                .get(at)
                .ok_or_else(|| self.invalid("missing closing bracket", start, self.pos))?;
            if b == b']' && members != 0 {
                self.pos += 1;
                if emitted_members == 0 {
                    self.emit(7, start, at)?; // Former translator's \P{Any} placeholder.
                    emitted_members = 1;
                    self.charge_ast(1)?;
                }
                if emitted_members > 1 {
                    self.charge_ast(1)?; // Class union.
                }
                self.emit(1, at, self.pos)?;
                break;
            }
            members += 1;
            let named = if self.pattern[at..].starts_with("[:") {
                let name_start = at + 2;
                if posix_close < name_start {
                    posix_close = self.pattern[name_start..]
                        .find(":]")
                        .map_or(self.pattern.len(), |end| name_start + end);
                }
                (posix_close < self.pattern.len()).then(|| &self.pattern[name_start..posix_close])
            } else {
                None
            };
            if let Some(name) = named {
                self.pos += name.len() + 4;
                let (name, negated) = name.strip_prefix('^').map_or((name, false), |s| (s, true));
                let ranges = posix(name).ok_or_else(|| self.invalid("invalid POSIX character class", at, self.pos))?;
                self.add_ascii_group(ranges, negated);
                self.emit(self.pos - at, at, self.pos)?;
                self.charge_ast(1)?;
                emitted_members += 1;
                continue;
            }
            if b == b'\\' && self.class_escape()? {
                self.charge_ast(1)?;
                emitted_members += 1;
                continue;
            }
            let lo = self.class_rune(start)?;
            let hi = if self.pattern.as_bytes().get(self.pos) == Some(&b'-')
                && self.pattern.as_bytes().get(self.pos + 1).is_some_and(|&b| b != b']')
            {
                self.pos += 1;
                self.class_rune(start)?
            } else {
                lo
            };
            if hi < lo {
                return Err(self.invalid("invalid character class range", at, self.pos));
            }
            // Surrogates stay in the Go rune set but are unrepresentable in the input domain.
            // Account for the old translator's splitting without materializing its output.
            self.charge_ast(1)?;
            for (a, b) in [(lo, hi.min(0xD7FF)), (lo.max(0xE000), hi)] {
                if a <= b {
                    let n = literal_bytes(a) + if a == b { 0 } else { 1 + literal_bytes(b) };
                    self.emit(n, at, self.pos)?;
                    emitted_members += 1;
                }
            }
            self.materialize_class();
            if self.class != [(0, MAX_RUNE)] {
                append_range(&mut self.class, lo, hi, self.flags);
                if self.class.len() <= SMALL_CLASS {
                    clean(&mut self.class);
                }
            }
        }
        clean(&mut self.class);
        if negated {
            self.materialize_class();
            negate_class(&mut self.class);
        }
        self.push_class()
    }

    fn class_rune(&mut self, class_start: usize) -> Result<u32, Error> {
        if self.pattern.as_bytes().get(self.pos) == Some(&b'\\') {
            self.escape_rune()
        } else {
            self.take_rune()
                .ok_or_else(|| self.invalid("missing closing bracket", class_start, self.pos))
        }
    }

    fn class_escape(&mut self) -> Result<bool, Error> {
        let at = self.pos;
        let Some(&b) = self.pattern.as_bytes().get(at + 1) else {
            return Ok(false);
        };
        let group = match b.to_ascii_lowercase() {
            b'd' => (DIGIT, 5),
            b'w' => (WORD, 12),
            b's' => (SPACE, 11),
            b'p' => {
                self.unicode_group(b == b'P')?;
                return Ok(true);
            }
            _ => return Ok(false),
        };
        let negated = b.is_ascii_uppercase();
        self.pos += 2;
        self.emit(2, at, self.pos)?;
        self.add_ascii_group(group.0, negated);
        let expanded = group.1 + usize::from(negated);
        self.normalized = self.normalized.saturating_add(expanded - 2);
        Ok(true)
    }

    fn add_ascii_group(&mut self, ranges: &'static [RuneRange], negated: bool) {
        if self.class == [(0, MAX_RUNE)] || self.class_base == [(0, MAX_RUNE)] {
            return;
        }
        if self.flags.has(Flags::FOLD_CASE) {
            self.materialize_class();
            self.class_tmp.clear();
            for &(lo, hi) in ranges {
                fold_range(&mut self.class_tmp, lo, hi);
            }
            clean(&mut self.class_tmp);
            append_group(&mut self.class, &self.class_tmp, negated);
        } else {
            self.add_static_group(ranges, negated);
        }
    }

    fn unicode_group(&mut self, mut negated: bool) -> Result<(), Error> {
        let at = self.pos;
        self.pos += 2;
        let name_start = self.pos;
        let mut name = if self.take_rune() == Some(u32::from(b'{')) {
            let start = self.pos;
            let relative = self.pattern[start..]
                .find('}')
                .ok_or_else(|| self.invalid("missing closing brace in Unicode property", at, self.pattern.len()))?;
            self.pos = start + relative + 1;
            &self.pattern[start..self.pos - 1]
        } else {
            &self.pattern[name_start..self.pos]
        };
        if let Some(rest) = name.strip_prefix('^') {
            negated = !negated;
            name = rest;
        }
        let tables = if self.flags.has(Flags::FOLD_CASE) {
            lookup_unicode_property_tables(name.as_bytes())
        } else {
            lookup_unicode_property(name.as_bytes()).map(|base| (base, None))
        };
        let (base, fold) = tables.ok_or_else(|| self.invalid("invalid Unicode property", at, self.pos))?;
        let property_len = if base == [(0xD800, 0xDFFF)] {
            3
        } else {
            property_emitted_len(name)
        };
        self.emit(4 + property_len, at, self.pos)?;
        if self.class == [(0, MAX_RUNE)] || self.class_base == [(0, MAX_RUNE)] {
            return Ok(());
        }
        if let Some(fold) = fold.filter(|&extra| !std::ptr::eq(base, extra)) {
            if self.class.is_empty() && self.class_base.is_empty() {
                self.class.reserve_exact(base.len() + fold.len() + usize::from(negated));
                sorted_union(&mut self.class, base, fold);
                if negated {
                    negate_class(&mut self.class);
                }
            } else {
                self.materialize_class();
                self.class_tmp.clear();
                self.class_tmp.reserve_exact(base.len() + fold.len());
                sorted_union(&mut self.class_tmp, base, fold);
                append_group(&mut self.class, &self.class_tmp, negated);
            }
        } else {
            self.add_static_group(base, negated);
        }
        Ok(())
    }

    fn add_static_group(&mut self, ranges: &'static [RuneRange], negated: bool) {
        if !negated && self.class.is_empty() {
            if self.class_base.is_empty() {
                self.class_base = ranges;
                return;
            }
            if std::ptr::eq(self.class_base, ranges) {
                return;
            }
        }
        self.materialize_class();
        append_group(&mut self.class, ranges, negated);
    }

    fn materialize_class(&mut self) {
        if !self.class_base.is_empty() {
            self.class.extend_from_slice(std::mem::take(&mut self.class_base));
        }
    }

    fn push_class(&mut self) -> Result<(), Error> {
        self.check_wrapper_height(1)?;
        let ranges = if self.class_base.is_empty() {
            self.class.as_slice()
        } else {
            self.class_base
        };
        let n = ranges.len() * 2;
        if let Some((rune, folded)) = class_literal(ranges) {
            let flags = Flags((self.flags.0 & !Flags::FOLD_CASE) | if folded { Flags::FOLD_CASE } else { 0 });
            return self.literal(rune, flags, n);
        }
        self.charge_runes(n)?;
        self.go_alloc();
        self.merge_tail(None);
        let id = self.store_class(self.flags)?;
        self.check_node(id, self.alts.len())?;
        self.atoms.push(Atom { id, height: 1 });
        self.frame.repeat_depth = 0;
        Ok(())
    }

    fn store_class(&mut self, flags: Flags) -> Result<NodeId, Error> {
        let ranges = if !self.class_base.is_empty() {
            Cow::Borrowed(std::mem::take(&mut self.class_base))
        } else if self.class.len() > SMALL_CLASS {
            Cow::Owned(std::mem::take(&mut self.class))
        } else {
            Cow::Owned(self.class.clone())
        };
        let span = PoolSpan::new(self.regexp.class_pool.len(), ranges.len() * 2);
        self.regexp.class_pool.push(ranges);
        self.leaf(Op::CharClass(span), flags)
    }

    fn clean_alt(&mut self, id: NodeId) -> Result<NodeId, Error> {
        if let Node {
            op: Op::CharClass(s),
            flags,
        } = *self.regexp.node(id)
        {
            match self.regexp.class(s) {
                [(0, MAX_RUNE)] => return self.leaf(Op::AnyChar, flags),
                [(0, 9), (11, MAX_RUNE)] => return self.leaf(Op::AnyCharNotNL, flags),
                _ => {}
            }
        }
        Ok(id)
    }
}

fn unhex(r: u32) -> Option<u32> {
    match r {
        48..=57 => Some(r - 48),
        65..=70 => Some(r - 65 + 10),
        97..=102 => Some(r - 97 + 10),
        _ => None,
    }
}

fn literal_bytes(r: u32) -> usize {
    match r {
        0..=31 | 127 => 4,
        128..=159 => 6,
        0xD800..=0xDFFF => 7,
        _ => {
            let ch = char::from_u32(r).expect("valid Go rune outside the surrogate range");
            ch.len_utf8()
                + usize::from(matches!(
                    ch,
                    '\\' | '.'
                        | '+'
                        | '*'
                        | '?'
                        | '('
                        | ')'
                        | '|'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '^'
                        | '$'
                        | '#'
                        | '&'
                        | '-'
                        | '~'
                ))
        }
    }
}

fn class_literal(class: &[RuneRange]) -> Option<(u32, bool)> {
    let (lo, hi) = match *class {
        [(lo, hi)] if lo == hi => return Some((lo, false)),
        [(lo, hi)] if lo + 1 == hi => (lo, hi),
        [(lo, lo_hi), (hi, hi_hi)] if lo == lo_hi && hi == hi_hi => (lo, hi),
        _ => return None,
    };
    (simple_fold(lo) == hi && simple_fold(hi) == lo).then_some((lo, true))
}

fn append_range(out: &mut Vec<RuneRange>, lo: u32, hi: u32, flags: Flags) {
    if flags.has(Flags::FOLD_CASE) {
        fold_range(out, lo, hi);
    } else {
        out.push((lo, hi));
    }
}

fn clean(ranges: &mut Vec<RuneRange>) {
    if ranges.len() < 2 {
        return;
    }
    ranges.sort_unstable();
    let mut write = 0;
    for i in 1..ranges.len() {
        let (lo, hi) = ranges[i];
        if lo <= ranges[write].1 + 1 {
            ranges[write].1 = ranges[write].1.max(hi);
        } else {
            write += 1;
            ranges[write] = (lo, hi);
        }
    }
    ranges.truncate(write + 1);
}

fn sorted_union(out: &mut Vec<RuneRange>, mut left: &[RuneRange], mut right: &[RuneRange]) {
    while let Some((&a, rest)) = left.split_first() {
        if let Some((&b, rest)) = right.split_first().filter(|(b, _)| b.0 < a.0) {
            push_sorted(out, b);
            right = rest;
        } else {
            push_sorted(out, a);
            left = rest;
        }
    }
    for &range in right {
        push_sorted(out, range);
    }
}

fn push_sorted(out: &mut Vec<RuneRange>, (lo, hi): RuneRange) {
    if let Some(last) = out.last_mut().filter(|last| lo <= last.1 + 1) {
        last.1 = last.1.max(hi);
    } else {
        out.push((lo, hi));
    }
}

// Large unions can repeat the same property thousands of times; charge their final
// endpoints like Go, but do not keep all duplicate temporary ranges until `]`.
fn tidy_class(ranges: &mut Vec<RuneRange>, tidy_at: &mut usize) {
    if ranges.len() >= *tidy_at {
        clean(ranges);
        *tidy_at = 4096.max(ranges.len() * 2);
    }
}

// The former translator used canonical spelling for its byte budget. Only
// spellings whose lengths differ from the normalized lookup key need overrides.
const PROPERTY_EMITTED_LENGTHS: &[(&[u8], usize)] = &[
    (b"anatolianhieroglyphs", 21),
    (b"bassavah", 9),
    (b"canadianaboriginal", 19),
    (b"casedletter", 2),
    (b"caucasianalbanian", 18),
    (b"closepunctuation", 2),
    (b"cntrl", 2),
    (b"combiningmark", 1),
    (b"connectorpunctuation", 2),
    (b"control", 2),
    (b"currencysymbol", 2),
    (b"cyprominoan", 12),
    (b"dashpunctuation", 2),
    (b"decimalnumber", 2),
    (b"digit", 2),
    (b"divesakuru", 11),
    (b"egyptianhieroglyphs", 20),
    (b"enclosingmark", 2),
    (b"finalpunctuation", 2),
    (b"format", 2),
    (b"gunjalagondi", 13),
    (b"gurungkhema", 12),
    (b"hanifirohingya", 15),
    (b"imperialaramaic", 16),
    (b"initialpunctuation", 2),
    (b"inscriptionalpahlavi", 21),
    (b"inscriptionalparthian", 22),
    (b"kayahli", 8),
    (b"khitansmallscript", 19),
    (b"kiratrai", 9),
    (b"letter", 1),
    (b"letternumber", 2),
    (b"lineara", 8),
    (b"linearb", 8),
    (b"lineseparator", 2),
    (b"lowercaseletter", 2),
    (b"mark", 1),
    (b"masaramgondi", 13),
    (b"mathsymbol", 2),
    (b"meeteimayek", 12),
    (b"mendekikakui", 13),
    (b"meroiticcursive", 16),
    (b"meroitichieroglyphs", 20),
    (b"modifierletter", 2),
    (b"modifiersymbol", 2),
    (b"nagmundari", 11),
    (b"newtailue", 11),
    (b"nonspacingmark", 2),
    (b"number", 1),
    (b"nyiakengpuachuehmong", 22),
    (b"olchiki", 8),
    (b"oldhungarian", 13),
    (b"olditalic", 10),
    (b"oldnortharabian", 17),
    (b"oldpermic", 10),
    (b"oldpersian", 11),
    (b"oldsogdian", 11),
    (b"oldsoutharabian", 17),
    (b"oldturkic", 10),
    (b"olduyghur", 10),
    (b"olonal", 7),
    (b"openpunctuation", 2),
    (b"other", 1),
    (b"otherletter", 2),
    (b"othernumber", 2),
    (b"otherpunctuation", 2),
    (b"othersymbol", 2),
    (b"pahawhhmong", 12),
    (b"paragraphseparator", 2),
    (b"paucinhau", 11),
    (b"phagspa", 8),
    (b"privateuse", 2),
    (b"psalterpahlavi", 15),
    (b"punct", 1),
    (b"punctuation", 1),
    (b"separator", 1),
    (b"sorasompeng", 12),
    (b"spaceseparator", 2),
    (b"spacingmark", 2),
    (b"surrogate", 2),
    (b"sylotinagri", 12),
    (b"symbol", 1),
    (b"taile", 6),
    (b"taitham", 8),
    (b"taiviet", 8),
    (b"titlecaseletter", 2),
    (b"tulutigalari", 13),
    (b"unassigned", 2),
    (b"uppercaseletter", 2),
    (b"warangciti", 11),
    (b"zanabazarsquare", 16),
];

fn property_emitted_len(name: &str) -> usize {
    // All resolved Go property lookup keys fit in 21 bytes.
    if name.len() <= 2 {
        return name.bytes().filter(|b| !matches!(b, b'_' | b'-' | b' ')).count();
    }
    let mut key = [0; 21];
    let mut len = 0;
    for b in name.bytes().filter(|b| !matches!(b, b'_' | b'-' | b' ')) {
        key[len] = b.to_ascii_lowercase();
        len += 1;
    }
    PROPERTY_EMITTED_LENGTHS
        .binary_search_by(|&(p, _)| p.cmp(&key[..len]))
        .map_or(len, |i| PROPERTY_EMITTED_LENGTHS[i].1)
}

const SMALL_CLASS: usize = 8;

fn append_group(out: &mut Vec<RuneRange>, ranges: &[RuneRange], negated: bool) {
    if out.as_slice() == [(0, MAX_RUNE)] || ranges.is_empty() && !negated {
        return;
    }
    if !negated && ranges == [(0, MAX_RUNE)] || negated && ranges.is_empty() {
        out.clear();
        out.push((0, MAX_RUNE));
        return;
    }
    let keep_sorted = out.len() <= SMALL_CLASS && ranges.len() <= SMALL_CLASS;
    if !out.is_empty() && out.len() <= SMALL_CLASS && ranges.len() > SMALL_CLASS {
        // Only a few ranges are needed when these gaps cover a small part of the property.
        let mut existing = [(0, 0); SMALL_CLASS];
        existing[..out.len()].copy_from_slice(out);
        let gaps = &existing[..out.len()];
        let mut additional = 0;
        for (lo, hi) in complement_ranges(gaps) {
            additional += overlapping(ranges, lo, hi).len() + usize::from(negated);
        }
        if additional != 0 {
            out.reserve_exact(additional + SMALL_CLASS);
        }
        for (lo, hi) in complement_ranges(gaps) {
            let overlaps = overlapping(ranges, lo, hi);
            if negated {
                out.extend(complement_ranges(overlaps).filter_map(|(start, end)| {
                    let range = (start.max(lo), end.min(hi));
                    (range.0 <= range.1).then_some(range)
                }));
            } else {
                out.extend_from_slice(overlaps);
            }
        }
        clean(out);
        return;
    }
    if negated {
        complement(out, ranges);
    } else {
        if ranges.len() > SMALL_CLASS || out.is_empty() {
            let slack = usize::from(ranges.len() > SMALL_CLASS) * SMALL_CLASS;
            out.reserve_exact(ranges.len() + slack);
        }
        out.extend_from_slice(ranges);
    }
    if keep_sorted {
        clean(out);
    }
}

fn overlapping(ranges: &[RuneRange], lo: u32, hi: u32) -> &[RuneRange] {
    let start = ranges.partition_point(|&(_, end)| end < lo);
    let end = start + ranges[start..].partition_point(|&(start, _)| start <= hi);
    &ranges[start..end]
}

fn complement_ranges(ranges: &[RuneRange]) -> impl Iterator<Item = RuneRange> + '_ {
    let mut next = 0;
    ranges
        .iter()
        .copied()
        .chain(std::iter::once((MAX_RUNE + 1, MAX_RUNE + 1)))
        .filter_map(move |(lo, hi)| {
            let start = std::mem::replace(&mut next, hi + 1);
            (start < lo).then(|| (start, lo - 1))
        })
}

fn negate_class(ranges: &mut Vec<RuneRange>) {
    let mut next = 0;
    let mut at = 0;
    for i in 0..ranges.len() {
        let (lo, hi) = ranges[i];
        if next < lo {
            ranges[at] = (next, lo - 1);
            at += 1;
        }
        next = hi + 1;
    }
    ranges.truncate(at);
    if next <= MAX_RUNE {
        ranges.reserve_exact(1);
        ranges.push((next, MAX_RUNE));
    }
}

fn complement(out: &mut Vec<RuneRange>, ranges: &[RuneRange]) {
    let slack = usize::from(ranges.len() > SMALL_CLASS) * SMALL_CLASS;
    out.reserve_exact(ranges.len() + 1 + slack);
    out.extend(complement_ranges(ranges));
}

const DIGIT: &[RuneRange] = &[(48, 57)];
const SPACE: &[RuneRange] = &[(9, 10), (12, 13), (32, 32)];
const WORD: &[RuneRange] = &[(48, 57), (65, 90), (95, 95), (97, 122)];

fn posix(name: &str) -> Option<&'static [RuneRange]> {
    Some(match name {
        "alnum" => &[(48, 57), (65, 90), (97, 122)],
        "alpha" => &[(65, 90), (97, 122)],
        "ascii" => &[(0, 127)],
        "blank" => &[(9, 9), (32, 32)],
        "cntrl" => &[(0, 31), (127, 127)],
        "digit" => DIGIT,
        "graph" => &[(33, 126)],
        "lower" => &[(97, 122)],
        "print" => &[(32, 126)],
        "punct" => &[(33, 47), (58, 64), (91, 96), (123, 126)],
        "space" => &[(9, 13), (32, 32)],
        "upper" => &[(65, 90)],
        "word" => WORD,
        "xdigit" => &[(48, 57), (65, 70), (97, 102)],
        _ => return None,
    })
}

#[derive(Clone, Copy)]
struct FactorFrame {
    base: usize,
    end: usize,
    read: usize,
    write: usize,
    round: u8,
    prefix: NodeId,
    recycled_size: u32,
}

impl FactorFrame {
    fn new(base: usize, end: usize, prefix: NodeId, recycled_size: u32) -> Self {
        Self {
            base,
            end,
            read: base,
            write: base,
            round: 1,
            prefix,
            recycled_size,
        }
    }
}

impl Parser<'_> {
    fn factor_alternatives(&mut self, base: usize) -> Result<NodeId, Error> {
        // Go merges adjacent character branches while moving each `|` marker, before
        // flattening nested alternatives and factoring prefixes.
        let mut read = base;
        let mut write = base;
        while read < self.alts.len() {
            let mut end = read + 1;
            if char_rank(self.regexp.node(self.alts[read]).op) != 0 {
                while end < self.alts.len() && char_rank(self.regexp.node(self.alts[end]).op) != 0 {
                    end += 1;
                }
            }
            let id = if end == read + 1 {
                self.clean_alt(self.alts[read])?
            } else {
                self.merge_chars(read, end, false)?
            };
            self.alts[write] = id;
            write += 1;
            read = end;
        }
        let collapse_size = if self.frame.go_alts > 1 {
            self.go_alloc()
        } else {
            0
        };
        if write == base + 1 {
            if self.frame.go_alts > 1 {
                self.go_reuse(collapse_size);
            }
            return Ok(self.alts[base]);
        }
        self.factor_work.clear();
        for i in base..write {
            let id = self.alts[i];
            if self.append_factor_input(id) {
                self.go_reuse(self.cost(id).size);
            }
        }
        self.factor_stack.push(FactorFrame::new(0, self.factor_work.len(), 0, collapse_size));
        loop {
            let frame = *self.factor_stack.last().expect("factor frame is present");
            if frame.read == frame.end {
                if frame.round < 4 {
                    let active = self.factor_stack.last_mut().expect("factor frame is present");
                    *active = FactorFrame {
                        round: active.round + 1,
                        end: active.write,
                        read: active.base,
                        write: active.base,
                        ..*active
                    };
                    continue;
                }
                let id = match frame.write - frame.base {
                    0 => self.leaf(Op::NoMatch, Flags(0))?,
                    1 => {
                        self.go_reuse(frame.recycled_size);
                        self.factor_work[frame.base]
                    }
                    _ => {
                        let span = self.regexp.add_children(&self.factor_work[frame.base..frame.write]);
                        let id = self.list(span, true)?;
                        self.remember_reused_size(id, frame.recycled_size)
                    }
                };
                self.factor_work.truncate(frame.base);
                self.factor_stack.pop();
                if let Some(parent) = self.factor_stack.last_mut() {
                    let write = parent.write;
                    parent.write += 1;
                    let recycled_size = self.go_alloc();
                    let span = self.regexp.add_children(&[frame.prefix, id]);
                    let id = self.list(span, false)?;
                    self.factor_work[write] = self.remember_reused_size(id, recycled_size);
                    continue;
                }
                break Ok(id);
            }

            let id = self.factor_work[frame.read];
            let lead = self.leading(id);
            let mut end = frame.read + 1;
            let mut literal_prefix = None;
            match frame.round {
                1 => {
                    if let Node {
                        op: Op::Literal(mut span),
                        flags,
                    } = *self.regexp.node(lead)
                    {
                        while end < frame.end {
                            let rhs = self.leading(self.factor_work[end]);
                            let Node {
                                op: Op::Literal(other),
                                flags: f,
                            } = *self.regexp.node(rhs)
                            else {
                                break;
                            };
                            if (flags.0 ^ f.0) & Flags::FOLD_CASE != 0 {
                                break;
                            }
                            let len = self
                                .regexp
                                .runes(span)
                                .iter()
                                .zip(self.regexp.runes(other))
                                .take_while(|(a, b)| a == b)
                                .count();
                            if len == 0 {
                                break;
                            }
                            span.len = len as u32;
                            end += 1;
                        }
                        literal_prefix = Some((span, Flags(flags.0 & Flags::FOLD_CASE)));
                    }
                }
                2 if self.factorable(lead) => {
                    while end < frame.end && self.equal_leading(lead, self.leading(self.factor_work[end])) {
                        end += 1;
                    }
                }
                3 if char_rank(self.regexp.node(id).op) != 0 => {
                    while end < frame.end && char_rank(self.regexp.node(self.factor_work[end]).op) != 0 {
                        end += 1;
                    }
                }
                4 if matches!(self.regexp.node(id).op, Op::EmptyMatch) => {
                    while end < frame.end && matches!(self.regexp.node(self.factor_work[end]).op, Op::EmptyMatch) {
                        end += 1;
                    }
                }
                _ => {}
            }

            self.factor_stack.last_mut().expect("factor frame is present").read = end;
            if end > frame.read + 1 && frame.round <= 2 {
                let prefix = if let Some((s, f)) = literal_prefix {
                    let recycled_size = self.go_alloc();
                    let id = self.add(
                        Op::Literal(s),
                        f,
                        Cost {
                            size: s.len,
                            ..Cost::LEAF
                        },
                    )?;
                    self.remember_reused_size(id, recycled_size)
                } else {
                    lead
                };
                let suffix_base = self.factor_work.len();
                let mut deferred_end = frame.read;
                for i in frame.read..end {
                    let id = self.factor_work[i];
                    let suffix = self.trim_leading(id, literal_prefix.map(|(span, _)| span.len), i != frame.read)?;
                    self.check_node(suffix, base)?;
                    if self.append_factor_input(suffix) {
                        // Keep sizes in the consumed input slots until the next allocation.
                        self.factor_work[deferred_end] = self.cost(suffix).size;
                        deferred_end += 1;
                    }
                }
                let recycled_size = self.go_alloc();
                self.go_free += deferred_end - frame.read;
                if let Some(sizes) = &mut self.go_sizes {
                    sizes.free.extend_from_slice(&self.factor_work[frame.read..deferred_end]);
                }
                self.factor_stack.push(FactorFrame::new(suffix_base, self.factor_work.len(), prefix, recycled_size));
            } else {
                let id = match frame.round {
                    3 if end > frame.read + 1 => {
                        self.go_free += end - frame.read - 1;
                        if let Some(sizes) = &mut self.go_sizes {
                            sizes.free.resize(sizes.free.len() + end - frame.read - 1, 1);
                        }
                        self.merge_chars(frame.read, end, true)?
                    }
                    4 => self.factor_work[end - 1],
                    _ => id,
                };
                self.factor_work[frame.write] = id;
                self.factor_stack.last_mut().expect("factor frame is present").write += 1;
            }
        }
    }

    fn append_factor_input(&mut self, id: NodeId) -> bool {
        if let Op::Alternate(span) = self.regexp.node(id).op {
            self.factor_work.extend_from_slice(self.regexp.children(span));
            true
        } else {
            self.factor_work.push(id);
            false
        }
    }

    fn leading(&self, id: NodeId) -> NodeId {
        if let Op::Concat(span) = self.regexp.node(id).op {
            self.regexp.children(span)[0]
        } else {
            id
        }
    }

    fn factorable(&self, id: NodeId) -> bool {
        let op = self.regexp.node(id).op;
        char_rank(op) != 0
            || matches!(op, Op::Repeat { child, min, max: Some(max) }
            if min == max && char_rank(self.regexp.node(child).op) != 0)
    }

    fn equal_leading(&self, a: NodeId, b: NodeId) -> bool {
        if a == b {
            return true;
        }
        let (a, b) = (self.regexp.node(a), self.regexp.node(b));
        match (a.op, b.op) {
            (Op::Literal(x), Op::Literal(y)) => {
                (a.flags.0 ^ b.flags.0) & Flags::FOLD_CASE == 0 && self.regexp.runes(x) == self.regexp.runes(y)
            }
            (Op::CharClass(x), Op::CharClass(y)) => {
                (a.flags.0 ^ b.flags.0) & Flags::FOLD_CASE == 0 && self.regexp.class(x) == self.regexp.class(y)
            }
            (Op::AnyChar, Op::AnyChar) | (Op::AnyCharNotNL, Op::AnyCharNotNL) => true,
            (
                Op::Repeat {
                    child: x,
                    min: m,
                    max: n,
                },
                Op::Repeat { child: y, min, max },
            ) => m == min && n == max && (a.flags.0 ^ b.flags.0) & Flags::NON_GREEDY == 0 && self.equal_leading(x, y),
            _ => false,
        }
    }

    fn trim_leading(&mut self, id: NodeId, n: Option<u32>, reuse: bool) -> Result<NodeId, Error> {
        let lead = self.leading(id);
        let replacement = match (*self.regexp.node(lead), n) {
            (
                Node {
                    op: Op::Literal(s),
                    flags,
                },
                Some(n),
            ) if n < s.len => {
                let s = s.skip(n);
                Some(self.add(
                    Op::Literal(s),
                    flags,
                    Cost {
                        size: s.len,
                        ..Cost::LEAF
                    },
                )?)
            }
            _ => None,
        };
        if let Op::Concat(s) = self.regexp.node(id).op {
            let tail = s.skip(1);
            if let Some(first) = replacement {
                if self.go_sizes.is_some() {
                    self.remember_reused_size(first, self.cost(lead).size);
                }
                let start = self.regexp.child_pool.len();
                self.regexp.child_pool.push(first);
                self.regexp.child_pool.extend_from_within(tail.range());
                return self.list(PoolSpan::new(start, s.len as usize), false);
            }
            if n.is_some() || reuse {
                self.go_reuse(self.cost(lead).size);
            }
            return if tail.len == 1 {
                self.go_reuse(self.cost(id).size);
                Ok(self.regexp.children(tail)[0])
            } else {
                self.list(tail, false)
            };
        }
        if let Some(id) = replacement {
            Ok(id)
        } else {
            if n.is_none() {
                if reuse {
                    self.go_reuse(self.cost(id).size);
                }
                self.go_alloc();
            }
            let flags = if n.is_some() {
                self.regexp.node(id).flags
            } else {
                Flags(0)
            };
            self.leaf(Op::EmptyMatch, flags)
        }
    }

    fn merge_chars(&mut self, start: usize, end: usize, factored: bool) -> Result<NodeId, Error> {
        let branches = if factored {
            &self.factor_work[start..end]
        } else {
            &self.alts[start..end]
        };
        let mut best = branches[0];
        let mut best_key = class_key(self.regexp.node(best).op, factored);
        for &id in &branches[1..] {
            let key = class_key(self.regexp.node(id).op, factored);
            if key > best_key {
                best = id;
                best_key = key;
            }
        }
        let node = *self.regexp.node(best);
        match node.op {
            Op::AnyChar => return Ok(best),
            Op::AnyCharNotNL => {
                let has_newline = branches.iter().any(|&id| match self.regexp.node(id).op {
                    Op::Literal(s) => self.regexp.runes(s) == [10],
                    Op::CharClass(s) => self.regexp.class(s).iter().any(|&(lo, hi)| lo <= 10 && 10 <= hi),
                    _ => false,
                });
                return if has_newline { self.leaf(Op::AnyChar, node.flags) } else { Ok(best) };
            }
            Op::Literal(s) if branches.iter().all(|&id| {
                let other = self.regexp.node(id);
                matches!(other.op, Op::Literal(t) if other.flags == node.flags && self.regexp.runes(t) == self.regexp.runes(s))
            }) => return Ok(best),
            Op::CharClass(s) if branches.iter().all(|&id| {
                let other = self.regexp.node(id);
                let base = self.regexp.class(s);
                match other.op {
                    Op::Literal(t) => {
                        let rune = self.regexp.runes(t)[0];
                        let mut next = rune;
                        loop {
                            if !range_covered(base, next, next) {
                                break false;
                            }
                            if !other.flags.has(Flags::FOLD_CASE) {
                                break true;
                            }
                            next = simple_fold(next);
                            if next == rune {
                                break true;
                            }
                        }
                    }
                    Op::CharClass(t) => s == t || {
                        let subset = self.regexp.class(t);
                        std::ptr::eq(subset, base)
                            || subset.iter().all(|&(lo, hi)| range_covered(base, lo, hi))
                    },
                    _ => false,
                }
            }) => return Ok(best),
            _ => {}
        }
        self.class.clear();
        self.class_base = &[];
        let mut tidy_at = 4096;
        for &id in branches {
            tidy_class(&mut self.class, &mut tidy_at);
            let other = self.regexp.node(id);
            match other.op {
                Op::Literal(s) => {
                    let r = self.regexp.runes(s)[0];
                    append_range(&mut self.class, r, r, other.flags);
                }
                Op::CharClass(s) => self.class.extend_from_slice(self.regexp.class(s)),
                _ => unreachable!("char run contains only literals and classes"),
            }
        }
        clean(&mut self.class);
        match self.class.as_slice() {
            [(0, MAX_RUNE)] => self.leaf(Op::AnyChar, node.flags),
            [(0, 9), (11, MAX_RUNE)] => self.leaf(Op::AnyCharNotNL, node.flags),
            _ => self.store_class(node.flags),
        }
    }
}

fn range_covered(ranges: &[RuneRange], lo: u32, hi: u32) -> bool {
    ranges.get(ranges.partition_point(|&(_, end)| end < lo)).is_some_and(|&(start, end)| start <= lo && hi <= end)
}

fn char_rank(op: Op) -> u8 {
    match op {
        Op::Literal(s) if s.len == 1 => 1,
        Op::CharClass(_) => 2,
        Op::AnyCharNotNL => 3,
        Op::AnyChar => 4,
        _ => 0,
    }
}

fn class_key(op: Op, factored: bool) -> (u8, u32) {
    (
        char_rank(op),
        if factored {
            if let Op::CharClass(s) = op { s.len } else { 0 }
        } else {
            0
        },
    )
}

#[derive(Clone, Copy)]
enum Unary {
    Star,
    Plus,
    Quest,
}

impl Unary {
    fn op(self, child: NodeId) -> Op {
        match self {
            Self::Star => Op::Star(child),
            Self::Plus => Op::Plus(child),
            Self::Quest => Op::Quest(child),
        }
    }

    fn redundant(self, child: Node, flags: Flags) -> bool {
        matches!(child.op, Op::EmptyMatch)
            || (matches!(
                (self, child.op),
                (Self::Star, Op::Star(_)) | (Self::Plus, Op::Plus(_)) | (Self::Quest, Op::Quest(_))
            ) && (child.flags.0 ^ flags.0) & Flags::NON_GREEDY == 0)
    }

    fn lower(self, regexp: &mut Regexp, child: NodeId, flags: Flags) -> NodeId {
        if self.redundant(*regexp.node(child), flags) {
            child
        } else {
            regexp.add_node(self.op(child), flags)
        }
    }
}

pub(crate) fn simplify(regexp: &mut Regexp, coalesce: bool) {
    if !regexp.needs_simplify {
        return;
    }
    // Preserve IDs so unchanged parents and repeated copies keep their references.
    // A frame per ancestor (not sibling) bounds traversal scratch by height.
    let mut stack = vec![(regexp.root, 0u32)];
    while let Some((id, cursor)) = stack.last_mut() {
        let id = *id;
        let node = *regexp.node(id);
        let child = match node.op {
            Op::Concat(s) | Op::Alternate(s) if *cursor < s.len => {
                Some(regexp.child_pool[(s.start + *cursor) as usize])
            }
            Op::Capture { child, .. }
            | Op::Star(child)
            | Op::Plus(child)
            | Op::Quest(child)
            | Op::Repeat {
                child,
                max: None | Some(1..),
                ..
            } if *cursor == 0 => Some(child),
            _ => None,
        };
        if let Some(child) = child {
            *cursor += 1;
            stack.push((child, 0));
            continue;
        }
        stack.pop();
        let unary = match node.op {
            Op::Star(child) => Some((Unary::Star, child)),
            Op::Plus(child) => Some((Unary::Plus, child)),
            Op::Quest(child) => Some((Unary::Quest, child)),
            _ => None,
        };
        if let Some((kind, child)) = unary {
            let child = *regexp.node(child);
            if kind.redundant(child, node.flags) {
                regexp.nodes[id as usize] = child;
            }
        } else if let Op::Repeat { child, min, max } = node.op {
            regexp.nodes[id as usize] = lower_repeat(regexp, child, min, max, node.flags);
        } else if let Op::Concat(span) = node.op {
            if coalesce {
                let span = coalesce_concat(&regexp.nodes, &mut regexp.child_pool, span);
                regexp.nodes[id as usize].op = Op::Concat(span);
            }
        }
    }
    regexp.needs_simplify = false;
}

fn coalesce_concat(nodes: &[Node], children: &mut Vec<NodeId>, span: PoolSpan) -> PoolSpan {
    let start = children.len();
    let source = span.start as usize;
    let end = (span.start + span.len) as usize;
    let mut i = source;
    let mut previous = None;
    let mut copied = false;
    while i < end {
        let child = children[i];
        let current = nodes[child as usize].op.empty_width();
        if crate::compile::coalesce_empty_width(previous, current) {
            if !copied {
                let mut j = source;
                while j < i {
                    let retained = children[j];
                    children.push(retained);
                    j += 1;
                }
                copied = true;
            }
        } else if copied {
            children.push(child);
        }
        previous = current;
        i += 1;
    }
    if copied {
        assert!(children.len() <= u32::MAX as usize, "regexp pool exceeds u32");
        PoolSpan {
            start: start as u32,
            len: (children.len() - start) as u32,
        }
    } else {
        span
    }
}

fn lower_repeat(regexp: &mut Regexp, child: NodeId, min: u16, max: Option<u16>, flags: Flags) -> Node {
    let no_flags = Flags(0);
    let concat = |regexp: &mut Regexp, copies: u16, suffix: Option<NodeId>| {
        let start = regexp.child_pool.len();
        regexp.child_pool.resize(start + usize::from(copies), child);
        if let Some(suffix) = suffix {
            regexp.child_pool.push(suffix);
        }
        Node {
            op: Op::Concat(PoolSpan::new(start, regexp.child_pool.len() - start)),
            flags: no_flags,
        }
    };
    match max {
        Some(0) => Node {
            op: Op::EmptyMatch,
            flags: no_flags,
        },
        Some(1) if min == 1 => *regexp.node(child),
        None if min <= 1 => {
            let kind = if min == 0 { Unary::Star } else { Unary::Plus };
            if kind.redundant(*regexp.node(child), flags) {
                *regexp.node(child)
            } else {
                Node {
                    op: kind.op(child),
                    flags,
                }
            }
        }
        None => {
            let suffix = Unary::Plus.lower(regexp, child, flags);
            concat(regexp, min - 1, Some(suffix))
        }
        Some(n) => {
            let mut suffix = None;
            if n > min {
                let mut tail = Unary::Quest.lower(regexp, child, flags);
                for _ in min + 1..n {
                    let pair = regexp.add_children(&[child, tail]);
                    let pair = regexp.add_node(Op::Concat(pair), no_flags);
                    tail = Unary::Quest.lower(regexp, pair, flags);
                }
                suffix = Some(tail);
            }
            if min == 0 {
                *regexp.node(suffix.expect("nonzero repeat has a suffix"))
            } else {
                concat(regexp, min, suffix)
            }
        }
    }
}
