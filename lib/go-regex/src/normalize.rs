//! Translation of a Go pattern into a pattern that `regex` compiles.

use regex_syntax::ast::parse::ParserBuilder;

use crate::error::{error, parse_error, Error, ErrorKind};
use crate::{ast, lexer, Limits};

/// A Go pattern translated into a pattern that `regex` compiles, with Go's capture name table.
pub(crate) struct Normalized {
    pub(crate) pattern: String,
    pub(crate) subexp_names: Box<[String]>,
}

/// Extra nesting that `regex` allows above `parser_nest_limit`.
///
/// `ast::normalize` can nest a rewritten node deeper than its source: `\d` becomes a bracketed class, `[\d]` a nested
/// class, `\b` a `(?-u:\b)` group, and a zero-count repetition with captures a group of groups. The deepest of these
/// adds 2 levels, for a negated Perl class in a negated class such as `[^\W]`. The source pattern already passed
/// `parser_nest_limit`, so this headroom keeps a valid pattern at that limit from failing in `regex`.
pub(crate) const NORMALIZE_NEST_HEADROOM: u32 = 2;

/// Returns the syntactic nesting limit that `regex-syntax` enforces for a `Limits::nesting` value.
pub(crate) fn parser_nest_limit(nesting: u32) -> u32 {
    nesting.saturating_mul(2).saturating_add(16)
}

/// Translates `pattern`, parses it, checks the limits, and rewrites it to Go's semantics.
///
/// # Errors
///
/// Returns an [`Error`] if the pattern is invalid Go syntax or exceeds a limit.
pub(crate) fn normalize_pattern(pattern: &str, limits: Limits) -> Result<Normalized, Error> {
    let prepared = lexer::prepare(pattern, limits)?;

    let mut parser = ParserBuilder::new();
    parser.octal(false).nest_limit(parser_nest_limit(limits.nesting));

    let mut parsed_ast = parser.build().parse(&prepared.pattern).map_err(|err| {
        let span = err.span();
        let mapped = lexer::map_prepared_span(pattern, limits, span.start.offset..span.end.offset);
        let kind = match err.kind() {
            regex_syntax::ast::ErrorKind::NestLimitExceeded(_) => ErrorKind::ResourceLimit,
            _ => ErrorKind::InvalidSyntax,
        };
        parse_error(kind, err.kind().to_string(), mapped, err)
    })?;

    if let Err(err) = ast::validate(&parsed_ast, limits) {
        return Err(match err {
            ast::ValidationError::AstNodes => error(
                ErrorKind::ResourceLimit,
                "AST node count exceeds limit",
                0,
                pattern.len(),
            ),
            ast::ValidationError::Nesting => error(
                ErrorKind::ResourceLimit,
                "expression nesting depth exceeds limit",
                0,
                pattern.len(),
            ),
            ast::ValidationError::Repeat(span) => {
                let mapped = lexer::map_prepared_span(pattern, limits, span);
                error(
                    ErrorKind::InvalidSyntax,
                    "repeat count or nested repeat product exceeds 1000",
                    mapped.start,
                    mapped.end,
                )
            }
        });
    }

    ast::normalize(&mut parsed_ast);

    if ast::check_class_runes(&parsed_ast, limits.class_runes).is_err() {
        return Err(error(
            ErrorKind::ResourceLimit,
            "character classes exceed rune limit",
            0,
            pattern.len(),
        ));
    }

    let normalized = parsed_ast.to_string();
    if normalized.len() > limits.emitted_bytes {
        return Err(error(
            ErrorKind::ResourceLimit,
            "normalized pattern exceeds byte limit",
            0,
            pattern.len(),
        ));
    }

    Ok(Normalized {
        pattern: normalized,
        subexp_names: prepared.subexp_names,
    })
}
