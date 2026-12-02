//! Go-compatible regular expressions backed by C++ `google/re2` over FFI.
//!
//! Compiles patterns directly with C++ `re2::RE2` configured for Go `regexp` Perl-mode semantics and expands
//! replacement templates with Go's `regexp.Regexp.Expand` rules on top of RE2 match offsets.
//!
//! Known upstream C++ RE2 differences from Go remain unrewritten: RE2 without ICU looks up Unicode script names
//! case-sensitively (rejecting `\p{greek}` while accepting `\p{Greek}`), accepts `\C` (offset-returning APIs—`find`,
//! `find_iter`, `captures`, `captures_iter`, and `replace_all`—fail closed with [`MatchErrorKind::NonCharBoundary`]
//! if a match splits a multibyte UTF-8 scalar value, while boolean `is_match` reports whether a match exists without
//! checking UTF-8 boundaries), and parses overflowing repeat counts such as `a{99999999999}` as literal text. See
//! `docs/development/plans/go-regex-re2-comparison.md` for packaging, licensing, cross-platform, and binary-size
//! comparison notes.
#![deny(warnings)]
#![deny(missing_docs)]

mod ffi;
mod replace;

use std::borrow::Cow;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use crate::ffi::{Re2Handle, UNMATCHED_OFFSET};

/// Default memory budget passed to `re2::RE2::Options::set_max_mem` (matches `RE2::Options::kDefaultMaxMem`).
const DEFAULT_MAX_MEM: usize = 8 << 20;

/// Number of capture slots stored inline on the stack before falling back to heap vectors.
const INLINE_SLOTS: usize = 16;

/// Resource limits enforced while compiling a regular expression with RE2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Maximum length in bytes of the input pattern.
    pub input_bytes: usize,
    /// Maximum memory budget in bytes passed to `re2::RE2::Options::set_max_mem`.
    pub max_mem: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            input_bytes: 1 << 20,
            max_mem: DEFAULT_MAX_MEM,
        }
    }
}

/// Category of an error returned while compiling a regular expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The input is not valid RE2 syntax.
    InvalidSyntax,
    /// The input exceeded a configured [`Limits`] bound or RE2's internal size budget.
    ResourceLimit,
    /// An unexpected internal RE2 or FFI error occurred.
    Internal,
}

/// Error returned when a regular expression fails to compile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    kind: ErrorKind,
    message: String,
}

impl Error {
    pub(crate) fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// Returns the category of this error.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Returns a human-readable description of this error.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// Category of an error returned while matching or replacing against UTF-8 text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchErrorKind {
    /// RE2 returned match or capture offsets that split a multibyte UTF-8 scalar value (for example via `\C`).
    NonCharBoundary,
    /// The native C++ RE2 shim reported an internal error or exception during matching.
    NativeError,
}

/// Error returned when matching or replacing fails at runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MatchError {
    kind: MatchErrorKind,
}

impl MatchError {
    pub(crate) const fn new(kind: MatchErrorKind) -> Self {
        Self { kind }
    }

    /// Returns the category of this match error.
    pub const fn kind(&self) -> MatchErrorKind {
        self.kind
    }
}

impl fmt::Display for MatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            MatchErrorKind::NonCharBoundary => {
                f.write_str("RE2 match offsets do not lie on UTF-8 character boundaries")
            }
            MatchErrorKind::NativeError => f.write_str("native C++ RE2 match call failed"),
        }
    }
}

impl std::error::Error for MatchError {}

/// A single match within a haystack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Match<'h> {
    haystack: &'h str,
    start: usize,
    end: usize,
}

impl<'h> Match<'h> {
    /// Returns the matched substring.
    pub fn as_str(&self) -> &'h str {
        &self.haystack[self.start..self.end]
    }

    /// Returns the starting byte offset of the match in the haystack.
    pub fn start(&self) -> usize {
        self.start
    }

    /// Returns the ending byte offset (exclusive) of the match in the haystack.
    pub fn end(&self) -> usize {
        self.end
    }

    /// Returns the byte range of the match in the haystack.
    pub fn range(&self) -> Range<usize> {
        self.start..self.end
    }

    /// Returns `true` if the matched substring is empty.
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    /// Returns the length of the matched substring in bytes.
    pub fn len(&self) -> usize {
        self.end - self.start
    }
}

/// Capture groups from a single regular expression match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Captures<'h> {
    haystack: &'h str,
    slots: Vec<Option<Range<usize>>>,
    subexp_names: Arc<[String]>,
}

impl<'h> Captures<'h> {
    /// Returns the match for capture group `index` (group 0 is the full match).
    pub fn get(&self, index: usize) -> Option<Match<'h>> {
        let range = self.slots.get(index)?.as_ref()?;
        Some(Match {
            haystack: self.haystack,
            start: range.start,
            end: range.end,
        })
    }

    /// Returns the match for the first participating capture group with the given `name`.
    pub fn name(&self, name: &str) -> Option<Match<'h>> {
        if name.is_empty() {
            return None;
        }
        for (idx, candidate) in self.subexp_names.iter().enumerate().skip(1) {
            if candidate == name {
                if let Some(matched) = self.get(idx) {
                    return Some(matched);
                }
            }
        }
        None
    }

    /// Returns the total number of capture slots, including group 0.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Returns `true` if there are no capture slots.
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Iterates over every capture slot in index order, starting at group 0.
    pub fn iter(&self) -> impl Iterator<Item = Option<Match<'h>>> + '_ {
        (0..self.slots.len()).map(|idx| self.get(idx))
    }

    /// Expands `template` against these captures using Go's `regexp.Regexp.Expand` rules and appends the result to
    /// `dst`.
    pub fn expand(&self, template: &str, dst: &mut String) {
        let mut offsets = OffsetBuf::new(self.slots.len());
        let (starts, ends) = offsets.slices_mut();
        for (idx, slot) in self.slots.iter().enumerate() {
            if let Some(range) = slot {
                starts[idx] = range.start;
                ends[idx] = range.end;
            }
        }
        let (starts, ends) = offsets.slices();
        replace::expand_into(template, self.haystack, starts, ends, &self.subexp_names, dst);
    }
}

/// Stack-backed buffer for RE2 submatch offsets when capture count is small, falling back to heap storage only for
/// patterns with more than [`INLINE_SLOTS`] capture slots.
#[allow(clippy::large_enum_variant)]
enum OffsetBuf {
    Inline {
        starts: [usize; INLINE_SLOTS],
        ends: [usize; INLINE_SLOTS],
        len: usize,
    },
    Heap {
        starts: Vec<usize>,
        ends: Vec<usize>,
    },
}

impl OffsetBuf {
    fn new(len: usize) -> Self {
        if len <= INLINE_SLOTS {
            Self::Inline {
                starts: [UNMATCHED_OFFSET; INLINE_SLOTS],
                ends: [UNMATCHED_OFFSET; INLINE_SLOTS],
                len,
            }
        } else {
            Self::Heap {
                starts: vec![UNMATCHED_OFFSET; len],
                ends: vec![UNMATCHED_OFFSET; len],
            }
        }
    }

    fn slices(&self) -> (&[usize], &[usize]) {
        match self {
            Self::Inline { starts, ends, len } => (&starts[..*len], &ends[..*len]),
            Self::Heap { starts, ends } => (starts.as_slice(), ends.as_slice()),
        }
    }

    fn slices_mut(&mut self) -> (&mut [usize], &mut [usize]) {
        match self {
            Self::Inline { starts, ends, len } => (&mut starts[..*len], &mut ends[..*len]),
            Self::Heap { starts, ends } => (starts.as_mut_slice(), ends.as_mut_slice()),
        }
    }
}

/// Compiled Go-compatible regular expression backed by C++ `re2::RE2`.
#[derive(Clone)]
pub struct Regex {
    inner: Arc<Re2Handle>,
    pattern: Arc<str>,
    subexp_names: Arc<[String]>,
}

impl fmt::Debug for Regex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Regex").field(&self.pattern).finish()
    }
}

impl Regex {
    /// Compiles `pattern` with Go-compatible RE2 options and default [`Limits`].
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if `pattern` is invalid RE2 syntax or exceeds a resource limit.
    pub fn new(pattern: &str) -> Result<Self, Error> {
        RegexBuilder::new(pattern).build()
    }

    /// Returns the original pattern string.
    pub fn as_str(&self) -> &str {
        &self.pattern
    }

    /// Returns `Ok(true)` if `haystack` matches this regular expression.
    ///
    /// # Errors
    ///
    /// Returns a [`MatchError`] if the native RE2 match call fails.
    pub fn is_match(&self, haystack: &str) -> Result<bool, MatchError> {
        self.inner.is_match(haystack)
    }

    /// Returns the leftmost-first match in `haystack`, if any.
    ///
    /// # Errors
    ///
    /// Returns a [`MatchError`] if RE2 reports a native error or returns non-UTF-8-boundary offsets.
    pub fn find<'h>(&self, haystack: &'h str) -> Result<Option<Match<'h>>, MatchError> {
        let mut starts = [UNMATCHED_OFFSET; 1];
        let mut ends = [UNMATCHED_OFFSET; 1];
        if !self.inner.match_offsets(haystack, 0, &mut starts, &mut ends)? {
            return Ok(None);
        }
        if starts[0] == UNMATCHED_OFFSET || ends[0] == UNMATCHED_OFFSET {
            return Ok(None);
        }
        Ok(Some(Match {
            haystack,
            start: starts[0],
            end: ends[0],
        }))
    }

    /// Returns an iterator over all non-overlapping matches in `haystack` using Go's stepping rules.
    pub fn find_iter<'r, 'h>(&'r self, haystack: &'h str) -> Matches<'r, 'h> {
        Matches {
            regex: self,
            haystack,
            pos: 0,
            prev_match_end: None,
        }
    }

    /// Returns the capture groups for the leftmost-first match in `haystack`, if any.
    ///
    /// # Errors
    ///
    /// Returns a [`MatchError`] if RE2 reports a native error or returns non-UTF-8-boundary offsets.
    pub fn captures<'h>(&self, haystack: &'h str) -> Result<Option<Captures<'h>>, MatchError> {
        let nsubmatch = self.subexp_names.len();
        if nsubmatch > INLINE_SLOTS && !self.inner.is_match(haystack)? {
            return Ok(None);
        }
        let mut offsets = OffsetBuf::new(nsubmatch);
        let (starts, ends) = offsets.slices_mut();
        if !self.inner.match_offsets(haystack, 0, starts, ends)? {
            return Ok(None);
        }
        let (starts, ends) = offsets.slices();
        Ok(Some(self.build_captures(haystack, starts, ends)))
    }

    /// Returns an iterator over all non-overlapping capture matches in `haystack` using Go's stepping rules.
    pub fn captures_iter<'r, 'h>(&'r self, haystack: &'h str) -> CaptureMatches<'r, 'h> {
        CaptureMatches {
            regex: self,
            haystack,
            pos: 0,
            prev_match_end: None,
            offsets: None,
        }
    }

    /// Returns the number of parenthesized subexpressions in this regular expression, matching Go's `NumSubexp`.
    pub fn num_subexp(&self) -> usize {
        self.subexp_names.len().saturating_sub(1)
    }

    /// Returns the names of the parenthesized subexpressions in this regular expression, matching Go's `SubexpNames`.
    ///
    /// Index 0 is always `""` (the entire expression), and unnamed capture groups have `""`.
    pub fn subexp_names(&self) -> &[String] {
        &self.subexp_names
    }

    /// Returns the index of the first subexpression with the given `name`, or `None` if `name` is empty or absent,
    /// matching Go's `SubexpIndex`.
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

    /// Replaces all non-overlapping matches in `haystack` using Go's `Regexp.Expand` replacement template rules.
    ///
    /// Returns `Ok(Cow::Borrowed(haystack))` without Rust wrapper heap allocation when `haystack` has no match
    /// (RE2 itself can still allocate native DFA cache state on a cold search).
    ///
    /// # Errors
    ///
    /// Returns a [`MatchError`] if RE2 reports a native error or produces non-UTF-8-boundary offsets.
    pub fn replace_all<'h>(&self, haystack: &'h str, replacement: &str) -> Result<Cow<'h, str>, MatchError> {
        if !replacement.contains('$') {
            return self.replace_all_literal(haystack, replacement);
        }

        let nsubmatch = self.subexp_names.len();
        if nsubmatch > INLINE_SLOTS && !self.inner.is_match(haystack)? {
            return Ok(Cow::Borrowed(haystack));
        }

        let mut offsets = OffsetBuf::new(nsubmatch);
        let mut pos = 0usize;
        let mut prev_match_end = None;
        let mut out: Option<String> = None;
        let mut last_end = 0usize;

        while pos <= haystack.len() {
            let matched = {
                let (starts, ends) = offsets.slices_mut();
                self.inner.match_offsets(haystack, pos, starts, ends)?
            };
            if !matched {
                break;
            }

            let (starts, ends) = offsets.slices();
            let start = starts[0];
            let end = ends[0];
            let accept = advance_go_match(haystack, &mut pos, &mut prev_match_end, start, end);
            if accept {
                let dst = out.get_or_insert_with(|| String::with_capacity(haystack.len()));
                dst.push_str(&haystack[last_end..start]);
                replace::expand_into(replacement, haystack, starts, ends, &self.subexp_names, dst);
                last_end = end;
            }
        }

        match out {
            None => Ok(Cow::Borrowed(haystack)),
            Some(mut dst) => {
                dst.push_str(&haystack[last_end..]);
                Ok(Cow::Owned(dst))
            }
        }
    }

    fn replace_all_literal<'h>(&self, haystack: &'h str, replacement: &str) -> Result<Cow<'h, str>, MatchError> {
        let mut iter = self.find_iter(haystack);
        let Some(first) = iter.next().transpose()? else {
            return Ok(Cow::Borrowed(haystack));
        };

        let mut out = String::with_capacity(haystack.len());
        let mut last_end = 0;

        out.push_str(&haystack[last_end..first.start()]);
        out.push_str(replacement);
        last_end = first.end();

        for matched in iter {
            let matched = matched?;
            out.push_str(&haystack[last_end..matched.start()]);
            out.push_str(replacement);
            last_end = matched.end();
        }

        out.push_str(&haystack[last_end..]);
        Ok(Cow::Owned(out))
    }

    fn build_captures<'h>(&self, haystack: &'h str, starts: &[usize], ends: &[usize]) -> Captures<'h> {
        let slots = starts
            .iter()
            .zip(ends.iter())
            .map(|(&start, &end)| {
                if start == UNMATCHED_OFFSET || end == UNMATCHED_OFFSET {
                    None
                } else {
                    Some(start..end)
                }
            })
            .collect();
        Captures {
            haystack,
            slots,
            subexp_names: Arc::clone(&self.subexp_names),
        }
    }
}

/// Iterator over all non-overlapping matches of a [`Regex`] in a haystack.
pub struct Matches<'r, 'h> {
    regex: &'r Regex,
    haystack: &'h str,
    pos: usize,
    prev_match_end: Option<usize>,
}

impl<'h> Iterator for Matches<'_, 'h> {
    type Item = Result<Match<'h>, MatchError>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut starts = [UNMATCHED_OFFSET; 1];
        let mut ends = [UNMATCHED_OFFSET; 1];

        while self.pos <= self.haystack.len() {
            match self
                .regex
                .inner
                .match_offsets(self.haystack, self.pos, &mut starts, &mut ends)
            {
                Ok(false) => {
                    self.pos = self.haystack.len() + 1;
                    return None;
                }
                Err(err) => {
                    self.pos = self.haystack.len() + 1;
                    return Some(Err(err));
                }
                Ok(true) => {}
            }

            let start = starts[0];
            let end = ends[0];
            let accept = advance_go_match(self.haystack, &mut self.pos, &mut self.prev_match_end, start, end);
            if accept {
                return Some(Ok(Match {
                    haystack: self.haystack,
                    start,
                    end,
                }));
            }
        }

        None
    }
}

/// Iterator over all non-overlapping capture matches of a [`Regex`] in a haystack.
pub struct CaptureMatches<'r, 'h> {
    regex: &'r Regex,
    haystack: &'h str,
    pos: usize,
    prev_match_end: Option<usize>,
    offsets: Option<OffsetBuf>,
}

impl<'h> Iterator for CaptureMatches<'_, 'h> {
    type Item = Result<Captures<'h>, MatchError>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.pos <= self.haystack.len() {
            let nsubmatch = self.regex.subexp_names.len();
            if self.offsets.is_none() && nsubmatch > INLINE_SLOTS {
                match self.regex.inner.is_match(self.haystack) {
                    Ok(false) => {
                        self.pos = self.haystack.len() + 1;
                        return None;
                    }
                    Err(err) => {
                        self.pos = self.haystack.len() + 1;
                        return Some(Err(err));
                    }
                    Ok(true) => {}
                }
            }

            let offsets = self.offsets.get_or_insert_with(|| OffsetBuf::new(nsubmatch));
            let (starts, ends) = offsets.slices_mut();
            match self.regex.inner.match_offsets(self.haystack, self.pos, starts, ends) {
                Ok(false) => {
                    self.pos = self.haystack.len() + 1;
                    return None;
                }
                Err(err) => {
                    self.pos = self.haystack.len() + 1;
                    return Some(Err(err));
                }
                Ok(true) => {}
            }

            let (starts, ends) = offsets.slices();
            let start = starts[0];
            let end = ends[0];
            let accept = advance_go_match(self.haystack, &mut self.pos, &mut self.prev_match_end, start, end);
            if accept {
                return Some(Ok(self.regex.build_captures(self.haystack, starts, ends)));
            }
        }

        None
    }
}

/// Applies Go's `Regexp.allMatches` advancement rule and reports whether the current match should be emitted.
///
/// Advances `pos` by one UTF-8 scalar value on an empty match at `pos`, and suppresses an empty match whose start
/// equals the previous match's end.
fn advance_go_match(
    haystack: &str, pos: &mut usize, prev_match_end: &mut Option<usize>, start: usize, end: usize,
) -> bool {
    let mut accept = true;
    if end == *pos {
        if *pos < haystack.len() {
            let width = haystack[*pos..].chars().next().map_or(1, char::len_utf8);
            *pos += width;
        } else {
            *pos = haystack.len() + 1;
        }
        if *prev_match_end == Some(start) {
            accept = false;
        }
    } else {
        *pos = end;
    }
    *prev_match_end = Some(end);
    accept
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
    /// Returns an [`Error`] if the pattern exceeds [`Limits::input_bytes`], is invalid RE2 syntax, or exceeds
    /// [`Limits::max_mem`].
    pub fn build(&self) -> Result<Regex, Error> {
        if self.pattern.len() > self.limits.input_bytes {
            return Err(Error::new(
                ErrorKind::ResourceLimit,
                format!(
                    "pattern length {} exceeds input_bytes limit {}",
                    self.pattern.len(),
                    self.limits.input_bytes
                ),
            ));
        }

        let handle = Re2Handle::compile(self.pattern, self.limits.max_mem)?;
        let subexp_names: Arc<[String]> = Arc::from(handle.subexp_names());

        Ok(Regex {
            inner: Arc::new(handle),
            pattern: Arc::from(self.pattern),
            subexp_names,
        })
    }
}

/// Validates a `multi_line` processing-rule pattern the same way the Datadog Agent does.
///
/// Compiles both `pattern` and `^` followed by `pattern` with RE2, matching the Agent's `ValidateProcessingRules` and
/// `CompileProcessingRules`.
///
/// # Errors
///
/// Returns an [`Error`] if either `pattern` or its anchored form fails to compile.
pub fn validate_multiline_pattern(pattern: &str) -> Result<(), Error> {
    validate_multiline_pattern_with_limits(pattern, Limits::default())
}

/// Validates a `multi_line` processing-rule pattern using explicit [`Limits`].
///
/// Compiles both `pattern` and `^` followed by `pattern` with RE2 under `limits`.
///
/// # Errors
///
/// Returns an [`Error`] if either `pattern` or its anchored form fails to compile.
pub fn validate_multiline_pattern_with_limits(pattern: &str, limits: Limits) -> Result<(), Error> {
    RegexBuilder::new(pattern).limits(limits).build()?;
    let mut anchored = String::with_capacity(pattern.len() + 1);
    anchored.push('^');
    anchored.push_str(pattern);
    RegexBuilder::new(&anchored).limits(limits).build()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    #[test]
    fn expand_handles_go_template_edge_cases() {
        let cases = [
            ("(a)", "[$01]", "a", "[]"),
            ("(a)", "[${01}]", "a", "[]"),
            ("(a)", "[$00]", "a", "[]"),
            ("(a)", "[${}]", "a", "[${}]"),
            ("(a)", "[${ 1}]", "a", "[${ 1}]"),
            ("(a)", "[${a-b}]", "a", "[${a-b}]"),
            ("(a)", "[${1]", "a", "[${1]"),
            ("(a)", "[$é]", "a", "[]"),
            ("(a)", "[$$1]", "a", "[$1]"),
            ("(a)", "[$]", "a", "[$]"),
            ("(a)", "[$-]", "a", "[$-]"),
            ("(a)", "[$1x]", "a", "[]"),
            ("(a)", "[${1}x]", "a", "[ax]"),
            ("(a)", "[$0|${0}]", "a", "[a|a]"),
            ("(a)", "[$10]", "a", "[]"),
            ("(a)", "[$1000000000]", "a", "[]"),
            ("(a)", "$1²", "a", "a²"),
            ("(a)(b)?", "[$2]", "a", "[]"),
            ("(?P<n>a)", "[${n}|$n]", "a", "[a|a]"),
            ("(?P<x>hi)|(?P<x>bye)", "[$x]", "hi and bye", "[hi] and [bye]"),
            ("(?P<01>a)", "[$01|${01}]", "a", "[a|a]"),
            ("a(?P<1W>x*)b", "$1W", "-ab-axxb-", "--xx-"),
            ("(a)(b){0}(c)", ".$1|$3.", "xacx", "x.a|c.x"),
        ];

        for (pattern, template, input, expected) in cases {
            let re = Regex::new(pattern).unwrap_or_else(|err| panic!("pattern {pattern:?} failed: {err}"));
            assert_eq!(
                re.replace_all(input, template).expect("replace should succeed"),
                expected,
                "pattern={pattern:?} template={template:?} input={input:?}"
            );
        }
    }

    #[test]
    fn replace_all_borrows_when_no_match() {
        let re = Regex::new("secret").unwrap();
        let input = "no match here";
        assert!(matches!(
            re.replace_all(input, "X").unwrap(),
            Cow::Borrowed(s) if s.as_ptr() == input.as_ptr()
        ));
        assert!(matches!(
            re.replace_all(input, "$0").unwrap(),
            Cow::Borrowed(s) if s.as_ptr() == input.as_ptr()
        ));

        // Exercise the > INLINE_SLOTS capture path as well.
        let many_groups = Regex::new("(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)(k)(l)(m)(n)(o)(p)(q)(r)").unwrap();
        assert!(matches!(
            many_groups.replace_all(input, "$1").unwrap(),
            Cow::Borrowed(s) if s.as_ptr() == input.as_ptr()
        ));
        assert_eq!(many_groups.replace_all("abcdefghijklmnopqr", "$1-$18").unwrap(), "a-r");
    }

    #[test]
    fn byte_splitting_re2_match_returns_non_char_boundary_error_instead_of_panicking() {
        // RE2 accepts \C (match single byte). Matching ^\C against "é" (0xC3 0xA9) yields [0, 1), which splits a
        // multibyte UTF-8 scalar value and must return MatchErrorKind::NonCharBoundary instead of panicking.
        let re = Regex::new(r"^\C").expect(r"RE2 compiles ^\C");
        assert_eq!(
            re.find("é").expect_err("must reject mid-codepoint match").kind(),
            MatchErrorKind::NonCharBoundary
        );
        assert_eq!(
            re.captures("é").expect_err("must reject mid-codepoint captures").kind(),
            MatchErrorKind::NonCharBoundary
        );
        assert_eq!(
            re.replace_all("é", "X")
                .expect_err("must reject mid-codepoint literal replace")
                .kind(),
            MatchErrorKind::NonCharBoundary
        );
        assert_eq!(
            re.replace_all("é", "[$0]")
                .expect_err("must reject mid-codepoint template replace")
                .kind(),
            MatchErrorKind::NonCharBoundary
        );
        let first_match = re.find_iter("é").next().expect("iterator yields error");
        assert_eq!(first_match.unwrap_err().kind(), MatchErrorKind::NonCharBoundary);
        let first_caps = re.captures_iter("é").next().expect("iterator yields error");
        assert_eq!(first_caps.unwrap_err().kind(), MatchErrorKind::NonCharBoundary);

        // A capture group inside a full-codepoint match that splits UTF-8 must also fail safely.
        let split_capture = Regex::new(r"^(\C)(\C)").expect(r"RE2 compiles ^(\C)(\C)");
        assert_eq!(
            split_capture
                .captures("é")
                .expect_err("must reject mid-codepoint capture")
                .kind(),
            MatchErrorKind::NonCharBoundary
        );
        assert_eq!(
            split_capture
                .replace_all("é", "$1")
                .expect_err("must reject mid-codepoint capture replace")
                .kind(),
            MatchErrorKind::NonCharBoundary
        );

        // ASCII bytes lie on UTF-8 char boundaries and continue to work normally.
        assert_eq!(re.replace_all("a", "X").unwrap(), "X");
    }

    #[test]
    fn zero_length_matches_step_by_utf8_scalar() {
        let re = Regex::new("b*").unwrap();
        assert_eq!(re.replace_all("abc", "-").unwrap(), "-a-c-");
        assert_eq!(re.replace_all("é", "-").unwrap(), "-é-");
        assert_eq!(re.replace_all("", "-").unwrap(), "-");

        let empty = Regex::new("").unwrap();
        assert_eq!(empty.replace_all("aé中", "-").unwrap(), "-a-é-中-");

        let end_anchor = Regex::new("$").unwrap();
        assert_eq!(end_anchor.replace_all("ab", "!").unwrap(), "ab!");
    }

    #[test]
    fn empty_haystack_distinguishes_matched_empty_group_from_unmatched_group() {
        let re = Regex::new("(a*)(b)?").unwrap();
        let caps = re.captures("").unwrap().expect("pattern matches empty string");
        assert_eq!(caps.get(0).map(|m| m.as_str()), Some(""));
        assert_eq!(caps.get(1).map(|m| m.as_str()), Some(""));
        assert_eq!(caps.get(2), None);
    }

    #[test]
    fn subexp_metadata_and_duplicate_names() {
        let re = Regex::new("(?P<x>a)(b)(?P<x>c)").unwrap();
        assert_eq!(re.num_subexp(), 3);
        assert_eq!(re.subexp_names(), &["", "x", "", "x"]);
        assert_eq!(re.subexp_index("x"), Some(1));
        assert_eq!(re.subexp_index(""), None);
        assert_eq!(re.subexp_index("missing"), None);
    }

    #[test]
    fn validate_multiline_pattern_checks_both_bare_and_anchored_forms() {
        assert!(validate_multiline_pattern(r"\d{4}-\d{2}-\d{2}").is_ok());
        assert!(validate_multiline_pattern(r"[[]").is_ok());
        assert!(validate_multiline_pattern("(").is_err());
        assert!(validate_multiline_pattern("(?x)a").is_err());

        // Pin the second ("^" + pattern) compile: "abc" (3 bytes) passes the bare compile with input_bytes = 3,
        // while "^abc" (4 bytes) fails the anchored compile.
        let limits = Limits {
            input_bytes: 3,
            ..Limits::default()
        };
        assert!(RegexBuilder::new("abc").limits(limits).build().is_ok());
        let err = validate_multiline_pattern_with_limits("abc", limits)
            .expect_err("anchored form exceeds input_bytes limit and must fail");
        assert_eq!(err.kind(), ErrorKind::ResourceLimit);
    }

    #[test]
    fn limits_enforce_input_bytes_and_max_mem() {
        let err = RegexBuilder::new("abcd")
            .limits(Limits {
                input_bytes: 3,
                ..Limits::default()
            })
            .build()
            .expect_err("input_bytes must reject oversized pattern");
        assert_eq!(err.kind(), ErrorKind::ResourceLimit);

        // A tiny max_mem budget forces RE2 to reject a large repetition program.
        let err = RegexBuilder::new("(a|b){500}(c|d){500}")
            .limits(Limits {
                max_mem: 64,
                ..Limits::default()
            })
            .build()
            .expect_err("small max_mem must reject large compiled program");
        assert_eq!(err.kind(), ErrorKind::ResourceLimit);
    }

    #[test]
    fn captures_expand_handles_unset_optional_and_more_than_16_groups() {
        // Unset optional capture groups expand to empty strings by both number and name.
        let opt = Regex::new("(?P<head>a)(?P<opt>b)?(?P<tail>c)").unwrap();
        let caps = opt.captures("ac").unwrap().unwrap();
        assert_eq!(caps.get(2), None);
        let mut out = String::new();
        caps.expand("[$head|$opt|$2|$tail|$0]", &mut out);
        assert_eq!(out, "[a|||c|ac]");

        // More than INLINE_CAPTURE_SLOTS (16) total capture slots exercises the heap-backed OffsetBuf path in
        // Captures::expand (18 capture groups + group 0 = 19 slots).
        let many = Regex::new("(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)(k)(l)(m)(n)(o)(p)(q)?(?P<eighteenth>r)").unwrap();
        let caps = many.captures("abcdefghijklmnopr").unwrap().unwrap();
        assert_eq!(caps.len(), 19);
        assert_eq!(caps.get(17), None);
        assert_eq!(caps.get(18).map(|m| m.as_str()), Some("r"));
        let mut expanded = String::new();
        caps.expand("1=$1 16=$16 17=$17 18=${18} named=$eighteenth", &mut expanded);
        assert_eq!(expanded, "1=a 16=p 17= 18=r named=r");
    }

    #[test]
    fn concurrent_matching_across_threads() {
        let re = Regex::new(r"(?P<user>\w+)=(?P<val>\d+)").unwrap();
        let handles: Vec<_> = (0..4)
            .map(|id| {
                let re = re.clone();
                thread::spawn(move || {
                    for i in 0..200 {
                        let input = format!("user{id}={i} other=99");
                        assert!(re.is_match(&input).unwrap());
                        let out = re.replace_all(&input, "${user}:[masked]").unwrap();
                        assert_eq!(out, format!("user{id}:[masked] other:[masked]"));
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("thread should succeed");
        }
    }
}
