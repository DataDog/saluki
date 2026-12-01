//! Go-compatible regular expressions backed by C++ `google/re2` over FFI.
//!
//! Compiles patterns directly with C++ `re2::RE2` configured for Go `regexp` Perl-mode semantics and expands
//! replacement templates with Go's `regexp.Regexp.Expand` rules on top of RE2 match offsets.
//!
//! # Packaging and Comparison Notes
//!
//! - **Linkage**: `build.rs` compiles a thin C++17 shim (`csrc/re2_shim.cc`) and links against a system `re2`
//!   installation via `pkg-config` (or explicit `RE2_INCLUDE_DIR` / `RE2_LIB_DIR` overrides).
//! - **Go parity**: C++ RE2 matches Go `regexp` across ASCII shorthands (`\d`, `\w`, `\s`, `\b`), flat
//!   character classes (`[[]`, `[^[]`, `[\w-\.]`), literal `{`, `\Q...\E`, octal escapes, and `\<`/`\>`.
//!   Known upstream differences remain unrewritten so comparisons reflect true C++ RE2 behavior: RE2 without ICU
//!   looks up Unicode script names case-sensitively (rejecting `\p{greek}` while accepting `\p{Greek}`),
//!   accepts `\C` (single byte), and treats overflowing repeat counts like `a{99999999999}` as literal text.
//! - **Replacement expansion**: RE2's built-in `GlobalReplace` uses `\1` templates and does not support Go's
//!   `$name` / `$1` / `${name}` / `$$` syntax, so `Regex::replace_all` implements Go's `Regexp.Expand`
//!   directly in Rust over RE2 submatch byte offsets.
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

    /// Returns `true` if `haystack` matches this regular expression.
    pub fn is_match(&self, haystack: &str) -> bool {
        self.inner.is_match(haystack)
    }

    /// Returns the leftmost-first match in `haystack`, if any.
    pub fn find<'h>(&self, haystack: &'h str) -> Option<Match<'h>> {
        let mut starts = [UNMATCHED_OFFSET; 1];
        let mut ends = [UNMATCHED_OFFSET; 1];
        if !self.inner.match_offsets(haystack, 0, &mut starts, &mut ends) {
            return None;
        }
        if starts[0] == UNMATCHED_OFFSET || ends[0] == UNMATCHED_OFFSET {
            return None;
        }
        Some(Match {
            haystack,
            start: starts[0],
            end: ends[0],
        })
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
    pub fn captures<'h>(&self, haystack: &'h str) -> Option<Captures<'h>> {
        let nsubmatch = self.subexp_names.len();
        let mut starts = vec![UNMATCHED_OFFSET; nsubmatch];
        let mut ends = vec![UNMATCHED_OFFSET; nsubmatch];
        if !self.inner.match_offsets(haystack, 0, &mut starts, &mut ends) {
            return None;
        }
        Some(self.build_captures(haystack, &starts, &ends))
    }

    /// Returns an iterator over all non-overlapping capture matches in `haystack` using Go's stepping rules.
    pub fn captures_iter<'r, 'h>(&'r self, haystack: &'h str) -> CaptureMatches<'r, 'h> {
        let nsubmatch = self.subexp_names.len();
        CaptureMatches {
            regex: self,
            haystack,
            pos: 0,
            prev_match_end: None,
            starts: vec![UNMATCHED_OFFSET; nsubmatch],
            ends: vec![UNMATCHED_OFFSET; nsubmatch],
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
    /// Returns `Cow::Borrowed(haystack)` when `haystack` has no match.
    pub fn replace_all<'h>(&self, haystack: &'h str, replacement: &str) -> Cow<'h, str> {
        if !replacement.contains('$') {
            return self.replace_all_literal(haystack, replacement);
        }

        let mut iter = self.captures_iter(haystack);
        let Some(first) = iter.next() else {
            return Cow::Borrowed(haystack);
        };

        let mut out = String::with_capacity(haystack.len());
        let mut last_end = 0;

        let first_range = first.get(0).expect("group 0 always matches").range();
        out.push_str(&haystack[last_end..first_range.start]);
        replace::expand_into(replacement, &first, &mut out);
        last_end = first_range.end;

        for caps in iter {
            let range = caps.get(0).expect("group 0 always matches").range();
            out.push_str(&haystack[last_end..range.start]);
            replace::expand_into(replacement, &caps, &mut out);
            last_end = range.end;
        }

        out.push_str(&haystack[last_end..]);
        Cow::Owned(out)
    }

    fn replace_all_literal<'h>(&self, haystack: &'h str, replacement: &str) -> Cow<'h, str> {
        let mut iter = self.find_iter(haystack);
        let Some(first) = iter.next() else {
            return Cow::Borrowed(haystack);
        };

        let mut out = String::with_capacity(haystack.len());
        let mut last_end = 0;

        out.push_str(&haystack[last_end..first.start()]);
        out.push_str(replacement);
        last_end = first.end();

        for matched in iter {
            out.push_str(&haystack[last_end..matched.start()]);
            out.push_str(replacement);
            last_end = matched.end();
        }

        out.push_str(&haystack[last_end..]);
        Cow::Owned(out)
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
    type Item = Match<'h>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut starts = [UNMATCHED_OFFSET; 1];
        let mut ends = [UNMATCHED_OFFSET; 1];

        while self.pos <= self.haystack.len() {
            if !self
                .regex
                .inner
                .match_offsets(self.haystack, self.pos, &mut starts, &mut ends)
            {
                self.pos = self.haystack.len() + 1;
                return None;
            }

            let start = starts[0];
            let end = ends[0];
            let accept = advance_go_match(self.haystack, &mut self.pos, &mut self.prev_match_end, start, end);
            if accept {
                return Some(Match {
                    haystack: self.haystack,
                    start,
                    end,
                });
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
    starts: Vec<usize>,
    ends: Vec<usize>,
}

impl<'h> Iterator for CaptureMatches<'_, 'h> {
    type Item = Captures<'h>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.pos <= self.haystack.len() {
            if !self
                .regex
                .inner
                .match_offsets(self.haystack, self.pos, &mut self.starts, &mut self.ends)
            {
                self.pos = self.haystack.len() + 1;
                return None;
            }

            let start = self.starts[0];
            let end = self.ends[0];
            let accept = advance_go_match(self.haystack, &mut self.pos, &mut self.prev_match_end, start, end);
            if accept {
                return Some(self.regex.build_captures(self.haystack, &self.starts, &self.ends));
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
    Regex::new(pattern)?;
    let mut anchored = String::with_capacity(pattern.len() + 1);
    anchored.push('^');
    anchored.push_str(pattern);
    Regex::new(&anchored)?;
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
                re.replace_all(input, template),
                expected,
                "pattern={pattern:?} template={template:?} input={input:?}"
            );
        }
    }

    #[test]
    fn replace_all_borrows_when_no_match() {
        let re = Regex::new("secret").unwrap();
        let input = "no match here";
        assert!(matches!(re.replace_all(input, "X"), Cow::Borrowed(s) if s.as_ptr() == input.as_ptr()));
        assert!(matches!(re.replace_all(input, "$0"), Cow::Borrowed(s) if s.as_ptr() == input.as_ptr()));
    }

    #[test]
    fn zero_length_matches_step_by_utf8_scalar() {
        let re = Regex::new("b*").unwrap();
        assert_eq!(re.replace_all("abc", "-"), "-a-c-");
        assert_eq!(re.replace_all("é", "-"), "-é-");
        assert_eq!(re.replace_all("", "-"), "-");

        let empty = Regex::new("").unwrap();
        assert_eq!(empty.replace_all("aé中", "-"), "-a-é-中-");

        let end_anchor = Regex::new("$").unwrap();
        assert_eq!(end_anchor.replace_all("ab", "!"), "ab!");
    }

    #[test]
    fn empty_haystack_distinguishes_matched_empty_group_from_unmatched_group() {
        let re = Regex::new("(a*)(b)?").unwrap();
        let caps = re.captures("").expect("pattern matches empty string");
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
    fn validate_multiline_pattern_checks_both_forms() {
        assert!(validate_multiline_pattern(r"\d{4}-\d{2}-\d{2}").is_ok());
        assert!(validate_multiline_pattern(r"[[]").is_ok());
        assert!(validate_multiline_pattern("(").is_err());
        assert!(validate_multiline_pattern("(?x)a").is_err());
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
    fn concurrent_matching_across_threads() {
        let re = Regex::new(r"(?P<user>\w+)=(?P<val>\d+)").unwrap();
        let handles: Vec<_> = (0..4)
            .map(|id| {
                let re = re.clone();
                thread::spawn(move || {
                    for i in 0..200 {
                        let input = format!("user{id}={i} other=99");
                        assert!(re.is_match(&input));
                        let out = re.replace_all(&input, "${user}:[masked]");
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
