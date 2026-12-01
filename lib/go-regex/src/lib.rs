//! Go-compatible regular expressions backed by Rust's `regex` crate.
//!
//! Compiles patterns written in Go's `regexp/syntax` dialect into standard `regex::Regex` instances and expands
//! replacement templates with Go's `regexp.Regexp.ReplaceAll` rules. Unicode property tables and case-folding tables
//! follow the Rust `regex` crate.
#![deny(warnings)]
#![deny(missing_docs)]

mod ast;
mod lexer;
mod properties;
mod replace;

use std::borrow::Cow;
use std::fmt;
use std::ops::Range;

use regex_syntax::ast::parse::ParserBuilder;

pub use crate::replace::GoReplacement;

/// Resource limits enforced while compiling a Go regular expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Maximum length in bytes of the input pattern.
    pub input_bytes: usize,
    /// Maximum length in bytes of the translated pattern emitted to `regex`.
    pub emitted_bytes: usize,
    /// Maximum number of AST nodes allowed in the parsed pattern.
    pub ast_nodes: usize,
    /// Maximum group and character-class nesting depth.
    pub nesting: u32,
    /// Maximum compiled NFA size in bytes passed to `regex::RegexBuilder::size_limit`.
    pub compiled_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            input_bytes: 1 << 20,
            emitted_bytes: 8 << 20,
            ast_nodes: 1_000_000,
            nesting: 250,
            compiled_bytes: 10 << 20,
        }
    }
}

/// Category of an error returned while compiling a Go regular expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The input is not valid Go regular expression syntax.
    InvalidSyntax,
    /// The input uses a valid Go feature that cannot be preserved faithfully on Rust's `regex` engine.
    UnsupportedFeature,
    /// The input exceeded a configured [`Limits`] bound.
    ResourceLimit,
}

/// Error returned when a Go regular expression fails to compile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    kind: ErrorKind,
    message: String,
    span: Option<Range<usize>>,
}

impl Error {
    /// Returns the category of this error.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Returns a human-readable description of this error.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the byte range in the original pattern associated with this error, if available.
    pub fn span(&self) -> Option<Range<usize>> {
        self.span.clone()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.span {
            Some(span) => write!(f, "{} (at {}..{})", self.message, span.start, span.end),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for Error {}

pub(crate) fn error(kind: ErrorKind, message: impl Into<String>, start: usize, end: usize) -> Error {
    Error {
        kind,
        message: message.into(),
        span: Some(start..end),
    }
}

/// A compiled Go-compatible regular expression.
#[derive(Clone, Debug)]
pub struct Regex {
    inner: regex::Regex,
}

impl Regex {
    /// Compiles `pattern` using Go regular expression semantics and default [`Limits`].
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if `pattern` is invalid Go syntax, uses an unsupported Go construct, or exceeds a
    /// resource limit.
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

    /// Returns the capture groups for the leftmost-first match in `haystack`, if any.
    pub fn captures<'h>(&self, haystack: &'h str) -> Option<regex::Captures<'h>> {
        self.inner.captures(haystack)
    }

    /// Returns an iterator over all non-overlapping capture matches in `haystack`.
    pub fn captures_iter<'r, 'h>(&'r self, haystack: &'h str) -> regex::CaptureMatches<'r, 'h> {
        self.inner.captures_iter(haystack)
    }

    /// Replaces all non-overlapping matches in `haystack` using Go's replacement template rules.
    ///
    /// Returns `Cow::Borrowed(haystack)` when `haystack` has no match.
    pub fn replace_all<'h>(&self, haystack: &'h str, replacement: &str) -> Cow<'h, str> {
        self.inner.replace_all(haystack, GoReplacement::new(replacement))
    }

    /// Returns a reference to the underlying `regex::Regex`.
    pub fn as_regex(&self) -> &regex::Regex {
        &self.inner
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
    /// Returns an [`Error`] if the pattern is invalid Go syntax, uses an unsupported Go construct, or exceeds a
    /// resource limit.
    pub fn build(&self) -> Result<Regex, Error> {
        let normalized = normalize_pattern(self.pattern, self.limits)?;
        let inner = regex::RegexBuilder::new(&normalized)
            .nest_limit(self.limits.nesting.saturating_add(8))
            .size_limit(self.limits.compiled_bytes)
            .build()
            .map_err(|err| match err {
                regex::Error::CompiledTooBig(_) => {
                    error(ErrorKind::ResourceLimit, err.to_string(), 0, self.pattern.len())
                }
                _ => error(ErrorKind::UnsupportedFeature, err.to_string(), 0, self.pattern.len()),
            })?;

        Ok(Regex { inner })
    }
}

/// Validates a `multi_line` processing-rule pattern the same way the Datadog Agent does.
///
/// Compiles both `pattern` and `^` followed by `pattern` under Go syntax rules, matching
/// `ValidateProcessingRules` and `CompileProcessingRules`.
///
/// # Errors
///
/// Returns an [`Error`] if either `pattern` or its anchored form fails to compile.
pub fn validate_multiline_pattern(pattern: &str) -> Result<(), Error> {
    Regex::new(pattern)?;
    let mut anchored = String::with_capacity(pattern.len() + 1);
    anchored.push('^');
    anchored.push_str(pattern);
    Regex::new(&anchored)?;
    Ok(())
}

pub(crate) fn normalize_pattern(pattern: &str, limits: Limits) -> Result<String, Error> {
    let prepared = lexer::prepare(pattern, limits)?;

    let mut parser = ParserBuilder::new();
    parser.octal(false).nest_limit(limits.nesting);

    let mut parsed_ast = parser.build().parse(&prepared).map_err(|err| {
        let span = err.span();
        let mapped = lexer::map_prepared_span(pattern, limits, span.start.offset..span.end.offset);
        let kind = match err.kind() {
            regex_syntax::ast::ErrorKind::NestLimitExceeded(_) => ErrorKind::ResourceLimit,
            regex_syntax::ast::ErrorKind::GroupNameDuplicate { .. }
            | regex_syntax::ast::ErrorKind::GroupNameInvalid => ErrorKind::UnsupportedFeature,
            _ => ErrorKind::InvalidSyntax,
        };
        error(kind, err.kind().to_string(), mapped.start, mapped.end)
    })?;

    if let Err(err) = ast::validate(&parsed_ast, limits) {
        return Err(match err {
            ast::ValidationError::AstNodeLimit => error(
                ErrorKind::ResourceLimit,
                "AST node count exceeds limit",
                0,
                pattern.len(),
            ),
            ast::ValidationError::ZeroCountCapture(span) => {
                let mapped = lexer::map_prepared_span(pattern, limits, span);
                error(
                    ErrorKind::UnsupportedFeature,
                    "captures inside zero-count repetition are not supported",
                    mapped.start,
                    mapped.end,
                )
            }
            ast::ValidationError::RepeatLimit(span) => {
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

    let normalized = parsed_ast.to_string();
    if normalized.len() > limits.emitted_bytes {
        return Err(error(
            ErrorKind::ResourceLimit,
            "normalized pattern exceeds byte limit",
            0,
            pattern.len(),
        ));
    }

    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_readable_escaping_keeps_ordinary_characters() {
        let normalized = normalize_pattern(r"\<ERROR\> foo/bar=123 é", Limits::default()).unwrap();
        assert_eq!(normalized, "<ERROR> foo/bar=123 é");

        let quoted = normalize_pattern(r"\Q[\w]{...}\E", Limits::default()).unwrap();
        assert_eq!(quoted, r"\[\\w\]\{\.\.\.\}");

        let octal = normalize_pattern(r"\033\[3[0-9]m", Limits::default()).unwrap();
        assert_eq!(octal, r"\x1B\[3[0-9]m");
    }

    #[test]
    fn direct_ast_rewrite_matches_expected_ascii_forms() {
        assert_eq!(normalize_pattern(r"\d", Limits::default()).unwrap(), "[0-9]");
        assert_eq!(normalize_pattern(r"\D", Limits::default()).unwrap(), "[^0-9]");
        assert_eq!(normalize_pattern(r"\w", Limits::default()).unwrap(), "[A-Za-z0-9_]");
        assert_eq!(normalize_pattern(r"\W", Limits::default()).unwrap(), "[^A-Za-z0-9_]");
        assert_eq!(normalize_pattern(r"\s", Limits::default()).unwrap(), r"[\t\n\f\r ]");
        assert_eq!(normalize_pattern(r"\S", Limits::default()).unwrap(), r"[^\t\n\f\r ]");
        assert_eq!(normalize_pattern(r"\b", Limits::default()).unwrap(), r"(?-u:\b)");
        assert_eq!(normalize_pattern(r"\B", Limits::default()).unwrap(), r"(?-u:\B)");
    }
}
