//! Iterative AST validation and rewriting for Go regular expression semantics.
//!
//! Rewrites Perl character classes (`\d`, `\w`, `\s`, and their negations) and word boundaries (`\b`, `\B`) to
//! Go's ASCII definitions while preserving Unicode case folding under `(?i)` (including inside negated classes).

use std::ops::Range;

use regex_syntax::ast::{
    Assertion, AssertionKind, Ast, ClassBracketed, ClassPerl, ClassPerlKind, ClassSet, ClassSetItem, ClassSetRange,
    ClassSetUnion, Flag, Flags, FlagsItem, FlagsItemKind, Group, GroupKind, Literal, LiteralKind, RepetitionKind,
    RepetitionRange, Span, SpecialLiteralKind,
};

use crate::Limits;

/// Error reported by [`validate`] with a prepared-pattern byte span when applicable.
pub(crate) enum ValidationError {
    /// Total AST node count exceeds `Limits::ast_nodes`.
    AstNodeLimit,
    /// A capturing group appears inside a zero-count repetition such as `(a){0}`.
    ZeroCountCapture(Range<usize>),
    /// A repetition count or nested repetition product exceeds Go's limit of 1000.
    RepeatLimit(Range<usize>),
}

/// Validates Go AST invariants and resource limits iteratively.
pub(crate) fn validate(ast: &Ast, limits: Limits) -> Result<(), ValidationError> {
    let mut stack = vec![(ast, 1u64)];
    let mut nodes = 0usize;

    while let Some((node, mut product)) = stack.pop() {
        nodes += 1;
        if let Ast::ClassBracketed(class) = node {
            nodes += count_class_nodes(&class.kind);
        }
        if nodes > limits.ast_nodes {
            return Err(ValidationError::AstNodeLimit);
        }

        match node {
            Ast::Repetition(rep) => {
                if matches!(
                    rep.op.kind,
                    RepetitionKind::Range(RepetitionRange::Exactly(0) | RepetitionRange::Bounded(0, 0))
                ) && contains_capturing_group(&rep.ast)
                {
                    return Err(ValidationError::ZeroCountCapture(
                        rep.span.start.offset..rep.span.end.offset,
                    ));
                }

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
                        return Err(ValidationError::RepeatLimit(span.start.offset..span.end.offset));
                    }
                }

                stack.push((&rep.ast, product));
            }
            Ast::Group(group) => stack.push((&group.ast, product)),
            Ast::Concat(concat) => stack.extend(concat.asts.iter().map(|child| (child, product))),
            Ast::Alternation(alt) => stack.extend(alt.asts.iter().map(|child| (child, product))),
            _ => {}
        }
    }

    Ok(())
}

/// Rewrites Go Perl classes and word boundaries in place iteratively.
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
            Ast::Group(group) => stack.push(&mut group.ast),
            Ast::Repetition(rep) => stack.push(&mut rep.ast),
            Ast::Concat(concat) => stack.extend(&mut concat.asts),
            Ast::Alternation(alt) => stack.extend(&mut alt.asts),
            _ => {}
        }
    }
}

fn contains_capturing_group(root: &Ast) -> bool {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node {
            Ast::Group(group) => {
                if group.is_capturing() {
                    return true;
                }
                stack.push(&group.ast);
            }
            Ast::Repetition(rep) => stack.push(&rep.ast),
            Ast::Concat(concat) => stack.extend(&concat.asts),
            Ast::Alternation(alt) => stack.extend(&alt.asts),
            _ => {}
        }
    }
    false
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
