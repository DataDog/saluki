//! Go-compatible regular expressions backed by Rust's `regex` crate.
//!
//! This crate compiles patterns written in Go's `regexp/syntax` Perl dialect into [`regex::Regex`] instances.
//! It also expands replacement templates using Go's `regexp.Regexp.ReplaceAll` rules.
//!
//! # Usage
//!
//! Compile a Go pattern with [`Regex::new`], then match with [`Regex::is_match`] or rewrite with
//! [`Regex::replace_all`]:
//!
//! ```
//! use go_regex::Regex;
//!
//! let re = Regex::new(r"\b(?P<key>token|secret)\s*=\s*\w+").unwrap();
//! assert!(re.is_match("user=alice token=abc123"));
//!
//! let masked = re.replace_all("user=alice token=abc123", "$key=[REDACTED]");
//! assert_eq!(masked, "user=alice token=[REDACTED]");
//! ```
//!
//! # How it works
//!
//! [`RegexBuilder::build`] compiles a Go pattern in four stages:
//!
//! 1. **Lexical translation (`lexer`)**: Scans the Go pattern in one pass. It translates flat character classes,
//!    octal and hex escapes, `\Q...\E` quotes, flag directives, literal braces, and named capture groups into syntax
//!    that `regex-syntax` accepts. It rejects Rust-only features and invalid Go syntax, and records Go's capture
//!    name table (`subexp_names`).
//! 2. **AST parsing (`regex-syntax`)**: Parses the translated pattern into a `regex_syntax::ast::Ast`. If parsing
//!    fails, the lexer replays into a span map to report the error against the original UTF-8 pattern.
//! 3. **AST validation and normalization (`ast`)**: Walks the AST iteratively to enforce [`Limits::ast_nodes`],
//!    [`Limits::nesting`], and Go's 1000 repetition limit. It then rewrites `\d`, `\w`, `\s`, `\b`, and their
//!    negations to Go's ASCII definitions, and rewrites `{0}` repetitions that contain captures so capture slots
//!    keep Go's numbering and never match. Last, it counts the runes of the character classes against
//!    [`Limits::class_runes`], as Go's parser does.
//! 4. **Engine compilation (`regex`)**: Formats the normalized AST and compiles it with `regex::RegexBuilder`,
//!    enforcing [`Limits::emitted_bytes`] and [`Limits::compiled_bytes`].
//!
//! For example, a masking rule pattern translates as follows before `regex` compiles it:
//!
//! ```text
//! Go input:    \b(?P<key>token|secret)\s*=\s*\w+
//! Translated:  (?-u:\b)(token|secret)[\t\n\f\r ]*=[\t\n\f\r ]*[A-Za-z0-9_]+
//! ```
//!
//! At replacement time, [`Regex::replace_all`] expands `$` references using Go's rules and resolves named groups
//! against the crate's `subexp_names` table.
//!
//! # Caveats and scope
//!
//! - **Go version**: The crate follows Go 1.27.4. The Datadog Agent can build with an older Go version, which then
//!   rejects some patterns that this crate accepts. Go 1.26, for example, doesn't accept loose script names such as
//!   `\p{old_italic}`, and its Unicode 15.0 tables don't have the scripts that Unicode 16.0 adds, such as `\p{Garay}`.
//! - **Unicode version**: Unicode property and case-folding tables come from `regex-syntax` (Unicode 16.0 in
//!   `regex-syntax 0.8.12`), while Go 1.27.4 ships Unicode 17.0. Go's tables also change between Go versions.
//!   Properties can match different code points, and `\p{...}` and `\P{...}` reject the script names that a newer
//!   Unicode version adds.
//! - **UTF-8 input only**: Matching operates on valid UTF-8 `&str` slices. Matching raw Go `[]byte` slices with
//!   invalid UTF-8 decoded as `U+FFFD` is out of scope.
//! - **Leftmost-first mode only**: Matches follow Go's default Perl leftmost-first semantics (`regexp.Compile`).
//!   Go's POSIX leftmost-longest mode (`regexp.CompilePOSIX` and `Regexp.Longest`) is out of scope.
//! - **Default nesting limit**: [`Limits::nesting`] approximates Go's expression height, where non-capturing groups
//!   add zero height. It defaults to `250` rather than Go's `1000` because `regex-automata`'s Thompson NFA compiler
//!   recurses on the call stack, which can overflow a 2 MiB thread stack at deeper nesting. Callers with larger
//!   stacks can raise it via [`RegexBuilder::limits`]. Non-capturing groups also count against the parser limit of
//!   `2 * nesting + 16` levels of syntactic nesting.
//! - **Capture name lookup**: Use [`Regex::subexp_index`] instead of [`regex::Captures::name`]. The emitted pattern
//!   leaves every capture group unnamed, since Go allows duplicate and digit-leading names that Rust's `regex`
//!   rejects, and since `regex-syntax` parses many names in quadratic time.
#![deny(warnings)]
#![deny(missing_docs)]
#![forbid(unsafe_code)]
#![deny(
    clippy::get_unwrap,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::todo,
    clippy::unimplemented,
    clippy::unwrap_used
)]
#![cfg_attr(test, allow(clippy::panic, clippy::unwrap_used))]

mod ast;
mod lexer;
mod properties;
mod replace;

use std::borrow::Cow;
use std::ops::Range;

use regex_syntax::ast::parse::ParserBuilder;
use snafu::Snafu;

use crate::replace::GoReplacement;

/// Resource limits enforced while compiling a Go regular expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Maximum length in bytes of the input pattern. Defaults to 1 MiB.
    pub input_bytes: usize,
    /// Maximum length in bytes of the translated pattern emitted to `regex`. Defaults to 8 MiB.
    pub emitted_bytes: usize,
    /// Maximum number of AST nodes allowed in the parsed pattern. Defaults to 1,000,000.
    pub ast_nodes: usize,
    /// Maximum expression tree height, an approximation of Go's height metric. Defaults to 250.
    ///
    /// The check computes the height on the `regex-syntax` AST, where non-capturing groups add zero height. Go
    /// computes it after its parser simplifies the pattern: it merges runs of literals, and it merges concatenations
    /// and alternations in non-capturing groups into the enclosing ones. A pattern can therefore count more levels
    /// here than in Go. For example, `abc` has a height of 1 in Go and 2 here.
    ///
    /// Go's `maxHeight` is 1000, but `regex-automata`'s Thompson NFA compiler recurses on the call stack, so the
    /// default stays at 250 for 2 MiB thread stacks. Callers with larger stacks can raise this limit to Go's 1000. A
    /// higher value accepts patterns that Go rejects.
    ///
    /// The `regex-syntax` parser also limits all syntactic nesting, non-capturing groups included, to
    /// `2 * nesting + 16`. At the default, about 516 nested `(?:` groups fail with [`ErrorKind::ResourceLimit`].
    pub nesting: u32,
    /// Maximum compiled NFA size in bytes passed to `regex::RegexBuilder::size_limit`. Defaults to 10 MiB.
    pub compiled_bytes: usize,
    /// Maximum number of runes across all character classes, counting 2 for each range as Go does.
    ///
    /// Defaults to 33,554,432, Go's `maxRunes`. Go rejects a pattern past it as `expression too large`.
    pub class_runes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            input_bytes: 1 << 20,
            emitted_bytes: 8 << 20,
            ast_nodes: 1_000_000,
            nesting: 250,
            compiled_bytes: 10 << 20,
            class_runes: (128 << 20) / 4,
        }
    }
}

/// Category of an error returned while compiling a Go regular expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The input is not valid Go regular expression syntax.
    InvalidSyntax,
    /// The input exceeded a configured [`Limits`] bound.
    ResourceLimit,
    /// The `regex` crate rejected the translated pattern.
    ///
    /// The input passed `go-regex`'s syntax checks, so this error indicates a bug in `go-regex`: either it accepted
    /// invalid Go syntax or it emitted a pattern that `regex` does not accept.
    Internal,
}

/// Error returned when a Go regular expression fails to compile.
///
/// When `regex-syntax` or `regex` rejects the translated pattern, [`std::error::Error::source`] returns their error.
#[derive(Clone, Debug, PartialEq, Snafu)]
pub struct Error(Box<ErrorRepr>);

#[derive(Clone, Debug, PartialEq, Snafu)]
enum ErrorRepr {
    #[snafu(display("{message} (at {}..{})", span.start, span.end))]
    Pattern {
        kind: ErrorKind,
        message: String,
        span: Range<usize>,
    },
    #[snafu(display("{message} (at {}..{})", span.start, span.end))]
    Parse {
        kind: ErrorKind,
        message: String,
        span: Range<usize>,
        source: regex_syntax::ast::Error,
    },
    #[snafu(display("{message} (at {}..{})", span.start, span.end))]
    Engine {
        kind: ErrorKind,
        message: String,
        span: Range<usize>,
        source: regex::Error,
    },
}

impl Error {
    /// Returns the category of this error.
    pub fn kind(&self) -> ErrorKind {
        match &*self.0 {
            ErrorRepr::Pattern { kind, .. } | ErrorRepr::Parse { kind, .. } | ErrorRepr::Engine { kind, .. } => *kind,
        }
    }

    /// Returns a human-readable description of this error.
    pub fn message(&self) -> &str {
        match &*self.0 {
            ErrorRepr::Pattern { message, .. }
            | ErrorRepr::Parse { message, .. }
            | ErrorRepr::Engine { message, .. } => message,
        }
    }

    /// Returns the byte range in the original pattern for this error.
    pub fn span(&self) -> Range<usize> {
        match &*self.0 {
            ErrorRepr::Pattern { span, .. } | ErrorRepr::Parse { span, .. } | ErrorRepr::Engine { span, .. } => {
                span.clone()
            }
        }
    }
}

pub(crate) fn error(kind: ErrorKind, message: impl Into<String>, start: usize, end: usize) -> Error {
    Error(Box::new(ErrorRepr::Pattern {
        kind,
        message: message.into(),
        span: start..end,
    }))
}

/// A compiled Go-compatible regular expression.
#[derive(Clone, Debug)]
pub struct Regex {
    inner: regex::Regex,
    subexp_names: Box<[String]>,
}

impl Regex {
    /// Compiles `pattern` using Go regular expression semantics and default [`Limits`].
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if `pattern` is invalid Go syntax or exceeds a resource limit.
    pub fn new(pattern: &str) -> Result<Self, Error> {
        RegexBuilder::new(pattern).build()
    }

    /// Returns `true` if `haystack` matches this regular expression.
    pub fn is_match(&self, haystack: &str) -> bool {
        self.inner.is_match(haystack)
    }

    /// Returns the leftmost-first match in `haystack`, if any.
    pub fn find<'h>(&self, haystack: &'h str) -> Option<regex::Match<'h>> {
        self.inner.find(haystack)
    }

    /// Returns an iterator over all non-overlapping matches in `haystack`.
    pub fn find_iter<'r, 'h>(&'r self, haystack: &'h str) -> regex::Matches<'r, 'h> {
        self.inner.find_iter(haystack)
    }

    /// Returns the capture groups for the leftmost-first match in `haystack`, if any.
    ///
    /// Look up groups by index using [`Regex::subexp_index`]. [`regex::Captures::name`] finds no group, because the
    /// emitted Rust pattern leaves every capture group unnamed.
    pub fn captures<'h>(&self, haystack: &'h str) -> Option<regex::Captures<'h>> {
        self.inner.captures(haystack)
    }

    /// Returns an iterator over all non-overlapping capture matches in `haystack`.
    ///
    /// Look up groups by index using [`Regex::subexp_index`], as with [`Regex::captures`].
    pub fn captures_iter<'r, 'h>(&'r self, haystack: &'h str) -> regex::CaptureMatches<'r, 'h> {
        self.inner.captures_iter(haystack)
    }

    /// Returns the number of parenthesized subexpressions, matching Go's `NumSubexp`.
    pub fn num_subexp(&self) -> usize {
        self.subexp_names.len().saturating_sub(1)
    }

    /// Returns the names of the parenthesized subexpressions, matching Go's `SubexpNames`.
    ///
    /// Index 0 is always `""` (the whole expression). Unnamed capture groups also have `""`.
    pub fn subexp_names(&self) -> &[String] {
        &self.subexp_names
    }

    /// Returns the index of the first subexpression with `name`, matching Go's `SubexpIndex`.
    ///
    /// Returns `None` if `name` is empty or does not match any capture group.
    pub fn subexp_index(&self, name: &str) -> Option<usize> {
        if name.is_empty() {
            return None;
        }
        self.subexp_names
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(idx, candidate)| (candidate == name).then_some(idx))
    }

    /// Replaces all non-overlapping matches in `haystack` using Go's replacement template rules.
    ///
    /// Returns `Cow::Borrowed(haystack)` when `haystack` has no match.
    pub fn replace_all<'h>(&self, haystack: &'h str, replacement: &str) -> Cow<'h, str> {
        self.inner
            .replace_all(haystack, GoReplacement::new(replacement, &self.subexp_names))
    }
}

/// Configurable builder for a [`Regex`].
#[derive(Clone, Copy, Debug)]
pub struct RegexBuilder<'a> {
    pattern: &'a str,
    limits: Limits,
}

impl<'a> RegexBuilder<'a> {
    /// Creates a new builder for `pattern` with default [`Limits`].
    pub fn new(pattern: &'a str) -> Self {
        Self {
            pattern,
            limits: Limits::default(),
        }
    }

    /// Sets the resource limits used while compiling the pattern.
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Compiles the pattern into a [`Regex`].
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if the pattern is invalid Go syntax or exceeds a resource limit.
    pub fn build(&self) -> Result<Regex, Error> {
        let normalized = normalize_pattern(self.pattern, self.limits)?;
        let inner = regex::RegexBuilder::new(&normalized.pattern)
            .nest_limit(parser_nest_limit(self.limits.nesting).saturating_add(NORMALIZE_NEST_HEADROOM))
            .size_limit(self.limits.compiled_bytes)
            .build()
            .map_err(|err| {
                let kind = match err {
                    regex::Error::CompiledTooBig(_) => ErrorKind::ResourceLimit,
                    _ => ErrorKind::Internal,
                };
                Error(Box::new(ErrorRepr::Engine {
                    kind,
                    message: err.to_string(),
                    span: 0..self.pattern.len(),
                    source: err,
                }))
            })?;

        Ok(Regex {
            inner,
            subexp_names: normalized.subexp_names,
        })
    }
}

struct Normalized {
    pattern: String,
    subexp_names: Box<[String]>,
}

/// Extra nesting that `regex` allows above `parser_nest_limit`.
///
/// `ast::normalize` can nest a rewritten node deeper than its source: `\d` becomes a bracketed class, `[\d]` a nested
/// class, `\b` a `(?-u:\b)` group, and a zero-count repetition with captures a group of groups. The deepest of these
/// adds 2 levels, for a negated Perl class in a negated class such as `[^\W]`. The source pattern already passed
/// `parser_nest_limit`, so this headroom keeps a valid pattern at that limit from failing in `regex`.
const NORMALIZE_NEST_HEADROOM: u32 = 2;

fn parser_nest_limit(nesting: u32) -> u32 {
    nesting.saturating_mul(2).saturating_add(16)
}

fn normalize_pattern(pattern: &str, limits: Limits) -> Result<Normalized, Error> {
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
        Error(Box::new(ErrorRepr::Parse {
            kind,
            message: err.kind().to_string(),
            span: mapped,
            source: err,
        }))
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

#[cfg(test)]
mod tests;
