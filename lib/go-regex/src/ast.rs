//! Iterative AST validation and rewriting for Go regular expression semantics.
//!
//! Rewrites Perl character classes (`\d`, `\w`, `\s`, and their negations), word boundaries (`\b`, `\B`),
//! and captures inside zero-count repetitions to match Go's `regexp` semantics while preserving Unicode case folding
//! under `(?i)` (including inside negated classes).

use std::ops::Range;

use regex_syntax::ast::{
    Alternation, Assertion, AssertionKind, Ast, ClassBracketed, ClassPerl, ClassPerlKind, ClassSet, ClassSetItem,
    ClassSetRange, ClassSetUnion, ClassUnicode, ClassUnicodeKind, Concat, Flag, Flags, FlagsItem, FlagsItemKind, Group,
    GroupKind, Literal, LiteralKind, RepetitionKind, RepetitionRange, Span, SpecialLiteralKind,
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
/// Enforces total AST node count, Go's expression tree height limit (counting non-capturing groups as zero height,
/// matching Go's `calcHeight`), and Go's 1000 repetition count and nested repetition product limit.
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

/// Rewrites Go Perl classes, word boundaries, and zero-count capture repetitions in place iteratively.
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
                    let captures = collect_capturing_groups(&rep.ast);
                    if captures.is_empty() {
                        None
                    } else {
                        Some(zero_count_captures(rep.span, captures))
                    }
                } else {
                    None
                };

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

/// Builds `(?:|\P{Any}<cap1><cap2>...)` so zero-count repetitions preserve exact capture slots that never match.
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
