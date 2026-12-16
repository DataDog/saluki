//! Errors returned while compiling a Go regular expression.

use std::ops::Range;

use snafu::Snafu;

/// Category of an error returned while compiling a Go regular expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The input is not valid Go regular expression syntax.
    InvalidSyntax,
    /// The input exceeded a configured [`Limits`](crate::Limits) bound.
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

/// Returns an error for the original pattern at `start..end`.
pub(crate) fn error(kind: ErrorKind, message: impl Into<String>, start: usize, end: usize) -> Error {
    Error(Box::new(ErrorRepr::Pattern {
        kind,
        message: message.into(),
        span: start..end,
    }))
}

/// Returns an error for a translated pattern that `regex-syntax` rejects, at `span` in the original pattern.
pub(crate) fn parse_error(
    kind: ErrorKind, message: String, span: Range<usize>, source: regex_syntax::ast::Error,
) -> Error {
    Error(Box::new(ErrorRepr::Parse {
        kind,
        message,
        span,
        source,
    }))
}

/// Returns an error for a translated pattern that `regex` rejects, at `span` in the original pattern.
pub(crate) fn engine_error(kind: ErrorKind, message: String, span: Range<usize>, source: regex::Error) -> Error {
    Error(Box::new(ErrorRepr::Engine {
        kind,
        message,
        span,
        source,
    }))
}
