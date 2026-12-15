//! Iterative AST validation and rewriting for Go regular expression semantics.
//!
//! Validates resource bounds and Go repetition limits without recursion on the call stack. Rewrites Perl classes
//! (`\d`, `\w`, `\s`, and their negations), word boundaries (`\b`, `\B`), and zero-count repetitions while preserving
//! Unicode case folding under `(?i)`.

use std::{collections::HashMap, ops::Range};

use regex_syntax::{
    ast::{
        Alternation, Assertion, AssertionKind, Ast, ClassBracketed, ClassPerl, ClassPerlKind, ClassSet, ClassSetItem,
        ClassSetRange, ClassSetUnion, ClassUnicode, ClassUnicodeKind, Concat, Flag, Flags, FlagsItem, FlagsItemKind,
        Group, GroupKind, Literal, LiteralKind, RepetitionKind, RepetitionRange, Span, SpecialLiteralKind, Visitor,
    },
    hir::{Class, HirKind},
};

use crate::Limits;

/// Error reported by [`validate`] with a prepared-pattern byte span when applicable.
pub(crate) enum ValidationError {
    /// Total AST node count exceeds `Limits::ast_nodes`.
    AstNodes,
    /// Expression tree height exceeds `Limits::nesting`.
    Nesting,
    /// A repetition count or nested repetition product exceeds Go's limit of 1000.
    Repeat(Range<usize>),
}

/// Validates Go AST invariants and resource limits iteratively.
///
/// Checks three bounds:
/// - Total AST node count against `Limits::ast_nodes`.
/// - Expression tree height against `Limits::nesting`, counting non-capturing groups as zero height. This
///   approximates Go's `calcHeight`, which runs on Go's simplified parse tree, so it can count more levels than Go
///   (see `Limits::nesting`).
/// - Repetition counts and nested repetition products against Go's limit of 1000.
pub(crate) fn validate(ast: &Ast, limits: Limits) -> Result<(), ValidationError> {
    let mut stack = vec![(ast, 1u64, 0u32)];
    let mut nodes = 0usize;

    while let Some((node, mut product, depth)) = stack.pop() {
        nodes += 1;
        if let Ast::ClassBracketed(class) = node {
            nodes += count_class_nodes(&class.kind);
        }
        if nodes > limits.ast_nodes {
            return Err(ValidationError::AstNodes);
        }

        if let Ast::Concat(concat) = node {
            // Go applies bare flag directives such as `(?i)` directly to subsequent atoms without inserting a Concat
            // wrapper node. Exclude `Ast::Flags` children from height: 0 non-flag children has height 1 (empty match),
            // 1 non-flag child inherits that child's height (weight 0), and >=2 non-flag children adds 1.
            let mut flag_count = 0usize;
            let mut non_flag_count = 0usize;
            for child in &concat.asts {
                if matches!(child, Ast::Flags(_)) {
                    flag_count += 1;
                } else {
                    non_flag_count += 1;
                }
            }

            nodes = nodes.saturating_add(flag_count);
            if nodes > limits.ast_nodes {
                return Err(ValidationError::AstNodes);
            }

            let weight = if non_flag_count == 1 { 0 } else { 1 };
            let next_depth = depth.saturating_add(weight);
            if next_depth > limits.nesting {
                return Err(ValidationError::Nesting);
            }

            for child in &concat.asts {
                if !matches!(child, Ast::Flags(_)) {
                    stack.push((child, product, next_depth));
                }
            }
            continue;
        }

        let weight = if matches!(node, Ast::Group(group) if !group.is_capturing()) {
            0
        } else {
            1
        };
        let next_depth = depth.saturating_add(weight);
        if next_depth > limits.nesting {
            return Err(ValidationError::Nesting);
        }

        match node {
            Ast::Repetition(rep) => {
                if let RepetitionKind::Range(ref range) = rep.op.kind {
                    let count = match *range {
                        RepetitionRange::Exactly(n) | RepetitionRange::AtLeast(n) => n,
                        RepetitionRange::Bounded(_, n) => n,
                    };
                    product = match *range {
                        RepetitionRange::Exactly(0) | RepetitionRange::Bounded(0, 0) => 1,
                        RepetitionRange::AtLeast(0) => product,
                        _ => product.saturating_mul(u64::from(count)),
                    };
                    if count > 1000 || product > 1000 {
                        let span = rep.op.span;
                        return Err(ValidationError::Repeat(span.start.offset..span.end.offset));
                    }
                }

                stack.push((&rep.ast, product, next_depth));
            }
            Ast::Group(group) => stack.push((&group.ast, product, next_depth)),
            Ast::Alternation(alt) => stack.extend(alt.asts.iter().map(|child| (child, product, next_depth))),
            _ => {}
        }
    }

    Ok(())
}

/// Error reported by [`check_class_runes`] when the character classes exceed the rune limit.
pub(crate) struct ClassRunesExceeded;

/// Counts the runes of the character classes in `ast` as Go's parser does, and fails past `limit`.
///
/// Go's parser adds 2 runes for each range of each character class, and rejects a pattern past `maxRunes` as
/// `expression too large`. `regex` translates every class before it checks the compiled size, so a long run of large
/// classes such as `\pL` uses gigabytes of memory first. This check translates one class at a time, reuses the count
/// of an identical class, and stops at the first class past the limit.
///
/// The count can differ slightly from Go's, because the Unicode tables and case folding come from `regex-syntax`. It
/// also leaves out the classes that [`normalize`] removes, such as the `[a-c]` of `[a-c]{0}`, which Go counts while it
/// parses. Those classes take no memory here.
pub(crate) fn check_class_runes(ast: &Ast, limit: usize) -> Result<(), ClassRunesExceeded> {
    regex_syntax::ast::visit(
        ast,
        ClassRunes {
            limit,
            runes: 0,
            case_insensitive: vec![false],
            counts: HashMap::new(),
        },
    )
}

struct ClassRunes {
    limit: usize,
    runes: usize,
    /// The `i` flag of each open group, innermost last.
    case_insensitive: Vec<bool>,
    /// The rune count of each class seen, keyed by its text and `i` flag.
    counts: HashMap<(String, bool), usize>,
}

impl ClassRunes {
    fn current_case_insensitive(&self) -> bool {
        self.case_insensitive.last().copied().unwrap_or(false)
    }
}

impl Visitor for ClassRunes {
    type Output = ();
    type Err = ClassRunesExceeded;

    fn finish(self) -> Result<(), ClassRunesExceeded> {
        Ok(())
    }

    fn visit_pre(&mut self, ast: &Ast) -> Result<(), ClassRunesExceeded> {
        match ast {
            Ast::Group(group) => {
                let mut case_insensitive = self.current_case_insensitive();
                if let GroupKind::NonCapturing(flags) = &group.kind {
                    case_insensitive = apply_case_insensitive(flags, case_insensitive);
                }
                self.case_insensitive.push(case_insensitive);
            }
            // A bare flag directive applies until the end of the enclosing group.
            Ast::Flags(set) => {
                let case_insensitive = apply_case_insensitive(&set.flags, self.current_case_insensitive());
                if let Some(current) = self.case_insensitive.last_mut() {
                    *current = case_insensitive;
                }
            }
            Ast::ClassUnicode(_) | Ast::ClassPerl(_) | Ast::ClassBracketed(_) => {
                let key = (ast.to_string(), self.current_case_insensitive());
                let runes = match self.counts.get(&key) {
                    Some(runes) => *runes,
                    None => {
                        let runes = class_runes(&key.0, key.1);
                        self.counts.insert(key, runes);
                        runes
                    }
                };
                self.runes = self.runes.saturating_add(runes);
                if self.runes > self.limit {
                    return Err(ClassRunesExceeded);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn visit_post(&mut self, ast: &Ast) -> Result<(), ClassRunesExceeded> {
        if let Ast::Group(_) = ast {
            self.case_insensitive.pop();
        }
        Ok(())
    }
}

/// Returns the `i` flag after `flags` apply to `case_insensitive`.
fn apply_case_insensitive(flags: &Flags, mut case_insensitive: bool) -> bool {
    let mut negated = false;
    for item in &flags.items {
        match item.kind {
            FlagsItemKind::Negation => negated = true,
            FlagsItemKind::Flag(Flag::CaseInsensitive) => case_insensitive = !negated,
            FlagsItemKind::Flag(_) => {}
        }
    }
    case_insensitive
}

/// Returns the rune count of the class `class`: 2 for each range, as Go counts it.
fn class_runes(class: &str, case_insensitive: bool) -> usize {
    let parsed = regex_syntax::ParserBuilder::new()
        .octal(false)
        .case_insensitive(case_insensitive)
        .build()
        .parse(class);
    // The class already parsed as part of the whole pattern, so this parse doesn't fail. If it did, `regex` would
    // reject the pattern anyway.
    let Ok(hir) = parsed else {
        return 0;
    };
    match hir.kind() {
        HirKind::Class(Class::Unicode(class)) => class.ranges().len().saturating_mul(2),
        HirKind::Class(Class::Bytes(class)) => class.ranges().len().saturating_mul(2),
        // `regex-syntax` turns a class of one character into a literal. Go counts it as one range before it does the
        // same.
        HirKind::Literal(_) => 2,
        _ => 0,
    }
}

/// Rewrites Go Perl classes, word boundaries, and zero-count repetitions in place.
///
/// Uses an explicit work stack to avoid call-stack recursion.
pub(crate) fn normalize(ast: &mut Ast) {
    let mut stack = vec![ast];

    while let Some(node) = stack.pop() {
        match node {
            Ast::ClassPerl(perl) => {
                *node = Ast::ClassBracketed(Box::new(ascii_perl_class(perl)));
            }
            Ast::ClassBracketed(class) => {
                normalize_class_set(&mut class.kind);
            }
            Ast::Assertion(assertion)
                if matches!(
                    assertion.kind,
                    AssertionKind::WordBoundary | AssertionKind::NotWordBoundary
                ) =>
            {
                *node = ascii_word_boundary(assertion.span, assertion.kind.clone());
            }
            Ast::Repetition(rep) => {
                let replacement = if matches!(
                    rep.op.kind,
                    RepetitionKind::Range(RepetitionRange::Exactly(0) | RepetitionRange::Bounded(0, 0))
                ) {
                    // `regex` also reduces `x{0}` to an empty match, so only the capture slots need keeping. Neither
                    // rewrite is visited again, so nested zero-count repetitions take linear time.
                    let captures = collect_capturing_groups(&rep.ast);
                    if captures.is_empty() {
                        Some(Ast::Empty(Box::new(rep.span)))
                    } else {
                        Some(zero_count_captures(rep.span, captures))
                    }
                } else {
                    None
                };

                // `node` is always a repetition here. The match is repeated because the borrow checker rejects
                // pushing `&mut rep.ast` in one branch and assigning to `*node` in the other.
                if let Some(rewritten) = replacement {
                    *node = rewritten;
                } else if let Ast::Repetition(rep) = node {
                    stack.push(&mut rep.ast);
                }
            }
            Ast::Group(group) => stack.push(&mut group.ast),
            Ast::Concat(concat) => stack.extend(&mut concat.asts),
            Ast::Alternation(alt) => stack.extend(&mut alt.asts),
            _ => {}
        }
    }
}

/// Collects all capturing group kinds inside `root` in left-to-right pre-order.
fn collect_capturing_groups(root: &Ast) -> Vec<GroupKind> {
    let mut captures = Vec::new();
    let mut stack = vec![root];

    while let Some(node) = stack.pop() {
        match node {
            Ast::Group(group) => {
                if group.is_capturing() {
                    captures.push(group.kind.clone());
                }
                stack.push(&group.ast);
            }
            Ast::Repetition(rep) => stack.push(&rep.ast),
            Ast::Concat(concat) => stack.extend(concat.asts.iter().rev()),
            Ast::Alternation(alt) => stack.extend(alt.asts.iter().rev()),
            _ => {}
        }
    }

    captures
}

/// Builds `(?:|\P{Any}<cap1><cap2>...)` for a zero-count repetition that contains captures.
///
/// The empty first branch always matches. The unreachable second branch keeps Go's exact capture slot indices without
/// ever participating in a match.
fn zero_count_captures(span: Span, captures: Vec<GroupKind>) -> Ast {
    let mut fail_branch = Vec::with_capacity(1 + captures.len());
    fail_branch.push(Ast::ClassUnicode(Box::new(ClassUnicode {
        span,
        negated: true,
        kind: ClassUnicodeKind::Named("Any".to_string()),
    })));
    for kind in captures {
        fail_branch.push(Ast::Group(Box::new(Group {
            span,
            kind,
            ast: Box::new(Ast::Empty(Box::new(span))),
        })));
    }

    Ast::Group(Box::new(Group {
        span,
        kind: GroupKind::NonCapturing(Flags {
            span,
            items: Vec::new(),
        }),
        ast: Box::new(Ast::Alternation(Box::new(Alternation {
            span,
            asts: vec![
                Ast::Empty(Box::new(span)),
                Ast::Concat(Box::new(Concat {
                    span,
                    asts: fail_branch,
                })),
            ],
        }))),
    }))
}

enum ClassRef<'a> {
    Set(&'a ClassSet),
    Item(&'a ClassSetItem),
}

/// Counts the nodes in a bracketed class.
///
/// The lexer emits only flat classes, so the class set operation and nested class arms are unreachable. They keep the
/// traversal complete.
fn count_class_nodes(root: &ClassSet) -> usize {
    let mut count = 0;
    let mut stack = vec![ClassRef::Set(root)];

    while let Some(work) = stack.pop() {
        count += 1;
        match work {
            ClassRef::Set(ClassSet::BinaryOp(op)) => {
                stack.push(ClassRef::Set(&op.lhs));
                stack.push(ClassRef::Set(&op.rhs));
            }
            ClassRef::Set(ClassSet::Item(item)) => stack.push(ClassRef::Item(item)),
            ClassRef::Item(ClassSetItem::Bracketed(class)) => stack.push(ClassRef::Set(&class.kind)),
            ClassRef::Item(ClassSetItem::Union(union)) => {
                stack.extend(union.items.iter().map(ClassRef::Item));
            }
            ClassRef::Item(_) => {}
        }
    }

    count
}

enum ClassMut<'a> {
    Set(&'a mut ClassSet),
    Item(&'a mut ClassSetItem),
}

/// Rewrites the Perl classes in a bracketed class to their ASCII forms.
///
/// The lexer emits only flat classes, so the class set operation and nested class arms are unreachable. They keep the
/// traversal complete.
fn normalize_class_set(root: &mut ClassSet) {
    let mut stack = vec![ClassMut::Set(root)];

    while let Some(work) = stack.pop() {
        match work {
            ClassMut::Set(ClassSet::BinaryOp(op)) => {
                stack.push(ClassMut::Set(&mut op.lhs));
                stack.push(ClassMut::Set(&mut op.rhs));
            }
            ClassMut::Set(ClassSet::Item(item)) => stack.push(ClassMut::Item(item)),
            ClassMut::Item(item) => match item {
                ClassSetItem::Perl(perl) => {
                    *item = ClassSetItem::Bracketed(Box::new(ascii_perl_class(perl)));
                }
                ClassSetItem::Bracketed(class) => stack.push(ClassMut::Set(&mut class.kind)),
                ClassSetItem::Union(union) => {
                    stack.extend(union.items.iter_mut().map(ClassMut::Item));
                }
                _ => {}
            },
        }
    }
}

fn verbatim_literal(span: Span, c: char) -> Literal {
    Literal {
        span,
        kind: LiteralKind::Verbatim,
        c,
    }
}

fn special_literal(span: Span, c: char, special: SpecialLiteralKind) -> Literal {
    Literal {
        span,
        kind: LiteralKind::Special(special),
        c,
    }
}

fn char_range(span: Span, start: char, end: char) -> ClassSetItem {
    ClassSetItem::Range(ClassSetRange {
        span,
        start: verbatim_literal(span, start),
        end: verbatim_literal(span, end),
    })
}

fn ascii_perl_class(perl: &ClassPerl) -> ClassBracketed {
    let span = perl.span;
    let kind = match perl.kind {
        ClassPerlKind::Digit => ClassSet::Item(char_range(span, '0', '9')),
        ClassPerlKind::Word => ClassSet::Item(ClassSetItem::Union(ClassSetUnion {
            span,
            items: vec![
                char_range(span, 'A', 'Z'),
                char_range(span, 'a', 'z'),
                char_range(span, '0', '9'),
                ClassSetItem::Literal(verbatim_literal(span, '_')),
            ],
        })),
        ClassPerlKind::Space => ClassSet::Item(ClassSetItem::Union(ClassSetUnion {
            span,
            items: vec![
                ClassSetItem::Literal(special_literal(span, '\t', SpecialLiteralKind::Tab)),
                ClassSetItem::Literal(special_literal(span, '\n', SpecialLiteralKind::LineFeed)),
                ClassSetItem::Literal(special_literal(span, '\x0c', SpecialLiteralKind::FormFeed)),
                ClassSetItem::Literal(special_literal(span, '\r', SpecialLiteralKind::CarriageReturn)),
                ClassSetItem::Literal(verbatim_literal(span, ' ')),
            ],
        })),
    };

    ClassBracketed {
        span,
        negated: perl.negated,
        kind,
    }
}

fn ascii_word_boundary(span: Span, kind: AssertionKind) -> Ast {
    Ast::Group(Box::new(Group {
        span,
        kind: GroupKind::NonCapturing(Flags {
            span,
            items: vec![
                FlagsItem {
                    span,
                    kind: FlagsItemKind::Negation,
                },
                FlagsItem {
                    span,
                    kind: FlagsItemKind::Flag(Flag::Unicode),
                },
            ],
        }),
        ast: Box::new(Ast::Assertion(Box::new(Assertion { span, kind }))),
    }))
}

#[cfg(test)]
mod tests;
