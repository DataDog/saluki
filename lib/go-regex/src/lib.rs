//! Go-compatible regular expressions for strings and byte slices.
//!
//! This crate implements the Perl-mode dialect of Go 1.26.11 `regexp` natively in Rust. It uses leftmost-first
//! matching, Go replacement expansion, and Unicode 15.0.0 tables. Runtime dependencies are `memchr` and `aho-corasick`.
//!
//! # Scope
//!
//! The crate matches Go on these observable results:
//!
//! - compile admission of a pattern (`regexp.Compile`),
//! - `NumSubexp`, `SubexpNames`, and `SubexpIndex`,
//! - match and capture-group byte offsets, for strings and arbitrary byte slices,
//! - `ReplaceAll`, `ReplaceAllString`, and `ExpandString` output.
//!
//! These Go features are outside the API:
//!
//! - POSIX syntax and leftmost-longest matching (`CompilePOSIX`, `Longest`),
//! - rune readers.
//!
//! On byte-slice inputs each invalid UTF-8 byte matches as U+FFFD, like Go's `utf8.DecodeRune`.
//! Offsets, matches, and replacements refer to the original bytes, not a lossy decoding.
//!
//! `lib/go-regex/lean/source-departures.md` lists every permitted difference from Go.
//!
//! # Examples
//!
//! ```
//! use go_regex::Regex;
//!
//! let re = Regex::new(r"(?P<key>\w+)=(\d+)").unwrap();
//! assert_eq!(re.num_subexp(), 2);
//! assert_eq!(re.subexp_names(), ["", "key", ""]);
//!
//! let caps = re.captures("a=1 b=2").unwrap();
//! assert_eq!(caps.name("key").unwrap().as_str(), "a");
//! assert_eq!(caps.get(2).unwrap().range(), 2..3);
//!
//! // Go reads `$2x` as the group named `2x`, which does not exist, so it expands to "".
//! assert_eq!(re.replace_all("a=1 b=2", "${key}:$2 [$2x]"), "a:1 [] b:2 []");
//! ```
//!
//! # Design
//!
//! [`RegexBuilder::build`] runs this pipeline:
//!
//! 1. A literal-only pattern skips the parser and compiles to a complete literal prefix.
//! 2. The iterative parser builds an arena AST and enforces [`Limits`] and Go's size and height limits.
//! 3. `simplify` lowers counted repeats. An exact-zero repeat such as `(a){0}` becomes an empty match, but its
//!    capture groups keep their indices and names.
//! 4. The compiler emits 16-byte instructions that share one flat rune pool. It also derives a literal prefix and,
//!    if the program is one-pass, a dispatch table.
//!
//! A search uses the cheapest tier that applies: a `memchr` literal scan, the anchored straight-line runner, the
//! one-pass runner, a bounded backtracking runner (BitState), or the PikeVM. All tiers return the same results as the
//! PikeVM. The search state lives in thread-local scratch, so a search does not allocate in the common case.
//!
//! `lib/go-regex/docs/architecture.md` describes the engine in detail. `lib/go-regex/docs/methodology.md` describes
//! how the engine is checked against Go.
#![deny(warnings)]
#![deny(missing_docs)]

use std::{borrow::Cow, fmt, iter::FusedIterator, ops::Range, sync::Arc};

/// Compiler from the simplified AST to rune bytecode, literal prefix, and one-pass tables.
mod compile;
mod dfa;
/// Execution tiers and capture reconstruction.
mod exec;
mod prefilter;
/// The packed 16-byte instruction, the compiled program, and rune-matching kernels.
mod prog;
/// Go `$`-template expansion and `ReplaceAll` loops.
mod replace;
/// Iterative Go Perl-mode parser, resource limit checks, and counted-repeat lowering.
mod syntax;
/// Generated Unicode property and simple case-folding tables in static memory.
mod unicode_tables;

use self::exec::{FindAll, FindAllBytes, UNMATCHED};
use self::prog::Prog;
pub use self::replace::GoReplacement;

/// Execution controls for differential verification. Unavailable tiers fall back to the rune VM.
#[doc(hidden)]
pub mod verify_tiers {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Tier {
        Auto,
        PrefilterLazyDfa,
        LazyDfaOnly,
        TinyCacheLazyDfa,
        BitState,
        OnePass,
        PikeOnly,
    }

    /// Backend that decided the result, and forward cache resets during this search.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct TierOutcome {
        pub executed_tier: Tier,
        pub cache_evictions: usize,
    }

    impl TierOutcome {
        pub(crate) const INITIAL: Self = Self {
            executed_tier: Tier::Auto,
            cache_evictions: 0,
        };
    }
}

use self::verify_tiers::{Tier, TierOutcome};

const INLINE_SLOT_COUNT: usize = 32;

/// Resource limits enforced while compiling a Go regular expression.
///
/// Set a field to enforce an additional compile budget. By default, admission uses Go's fixed parser limits:
///
/// - A repeat count above 1,000 or a nested repeat product above 1,000 fails with [`ErrorKind::InvalidSyntax`].
/// - An expression above Go's height, estimated instruction count, or rune count limit fails with
///   [`ErrorKind::ResourceLimit`].
///
/// # Examples
///
/// ```
/// use go_regex::{ErrorKind, Limits, RegexBuilder};
///
/// let limits = Limits { compiled_bytes: 64, ..Limits::default() };
/// let err = RegexBuilder::new(r"\pL+\d+").limits(limits).build().unwrap_err();
/// assert_eq!(err.kind(), ErrorKind::ResourceLimit);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Maximum length in bytes of the input pattern.
    ///
    /// Defaults to `usize::MAX` (no additional limit).
    pub input_bytes: usize,
    /// Maximum length in bytes of the pattern text that the parser prepares and normalizes.
    ///
    /// The parser charges this budget for literals, escapes, classes, group openers, and expanded Unicode
    /// properties. Defaults to `usize::MAX` (no additional limit).
    pub emitted_bytes: usize,
    /// Maximum number of input nodes before merging literals and alternatives.
    ///
    /// Defaults to `usize::MAX` (no additional limit).
    pub ast_nodes: usize,
    /// Maximum expression tree height.
    ///
    /// Defaults to Go's limit of 1,000, measured after merging literals and factoring alternatives. A tighter limit
    /// measures the input structure before those transformations. Non-capturing groups add zero height.
    pub nesting: u32,
    /// Maximum compiled program size in bytes.
    ///
    /// The compiler charges 16 bytes for each instruction, the rune pool, and the literal prefix. The one-pass tables
    /// use only the budget that remains; if they do not fit, the program uses another tier. Defaults to `usize::MAX`.
    pub compiled_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            input_bytes: usize::MAX,
            emitted_bytes: usize::MAX,
            ast_nodes: usize::MAX,
            nesting: u32::from(syntax::MAX_HEIGHT),
            compiled_bytes: usize::MAX,
        }
    }
}

/// Category of an error returned while compiling a Go regular expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The input is not valid Go regular expression syntax.
    InvalidSyntax,
    /// An unsupported feature. Kept for API stability; no Go Perl-mode construct triggers this variant.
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
///
/// A `Regex` is immutable after compilation. Cloning it increments a reference count, and clones share one compiled
/// program. A `Regex` is `Send` and `Sync`. Each thread keeps its own search scratch, so threads can search with
/// the same `Regex` at the same time.
#[derive(Clone)]
pub struct Regex {
    inner: Arc<SharedRegex>,
}

struct SharedRegex {
    prog: Prog,
    subexp_names: Box<[String]>,
}

impl SharedRegex {
    fn names(&self) -> &[String] {
        static WHOLE_MATCH: [String; 1] = [String::new()];
        if self.subexp_names.is_empty() {
            &WHOLE_MATCH
        } else {
            &self.subexp_names
        }
    }
}

impl fmt::Debug for Regex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Regex")
            .field("subexp_names", &self.subexp_names())
            .finish_non_exhaustive()
    }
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
    #[inline]
    pub fn is_match(&self, haystack: &str) -> bool {
        exec::is_match(&self.inner.prog, haystack)
    }

    /// Returns the leftmost-first match in `haystack`, if any.
    pub fn find<'h>(&self, haystack: &'h str) -> Option<Match<'h>> {
        let (start, end) = exec::find(&self.inner.prog, haystack, 0)?;
        Some(Match { haystack, start, end })
    }

    /// Returns an iterator over all non-overlapping matches in `haystack`.
    pub fn find_iter<'r, 'h>(&'r self, haystack: &'h str) -> Matches<'r, 'h> {
        Matches {
            haystack,
            inner: exec::find_all(&self.inner.prog, haystack),
        }
    }

    /// Returns the capture groups for the leftmost-first match in `haystack`, if any.
    pub fn captures<'h>(&self, haystack: &'h str) -> Option<Captures<'h>> {
        let prog = &self.inner.prog;
        let start = if prog.slots <= INLINE_SLOT_COUNT {
            0
        } else {
            exec::find(prog, haystack, 0)?.0
        };
        let mut slots = CaptureSlots::new(prog.slots);
        exec::captures_read(prog, haystack, start, slots.as_mut_slice(prog.slots)).then(|| Captures {
            haystack,
            slots,
            shared: Arc::clone(&self.inner),
        })
    }

    /// Returns an iterator over all non-overlapping capture matches in `haystack`.
    pub fn captures_iter<'r, 'h>(&'r self, haystack: &'h str) -> CaptureMatches<'r, 'h> {
        CaptureMatches {
            regex: self,
            haystack,
            inner: exec::find_all(&self.inner.prog, haystack),
            done: false,
        }
    }

    /// Returns `true` if this regular expression matches `haystack` under Go's byte-slice semantics.
    pub fn is_match_bytes(&self, haystack: &[u8]) -> bool {
        exec::is_match_bytes(&self.inner.prog, haystack)
    }

    /// Returns the leftmost-first match as a range in the original bytes.
    pub fn find_bytes<'h>(&self, haystack: &'h [u8]) -> Option<BytesMatch<'h>> {
        let (start, end) = exec::find_bytes(&self.inner.prog, haystack)?;
        Some(BytesMatch { haystack, start, end })
    }

    /// Returns an iterator over the non-overlapping matches in `haystack`, in byte order.
    pub fn find_iter_bytes<'r, 'h>(&'r self, haystack: &'h [u8]) -> BytesMatches<'r, 'h> {
        self.find_iter_bytes_with_tier(haystack, Tier::Auto)
    }

    /// Returns the capture groups for the leftmost-first match as ranges in the original bytes.
    pub fn captures_bytes<'h>(&self, haystack: &'h [u8]) -> Option<BytesCaptures<'h>> {
        let prog = &self.inner.prog;
        let mut slots = CaptureSlots::new(prog.slots);
        exec::search_bytes(prog, haystack, slots.as_mut_slice(prog.slots), Tier::Auto, None).then(|| BytesCaptures {
            haystack,
            slots,
            shared: Arc::clone(&self.inner),
        })
    }

    #[doc(hidden)]
    pub fn is_match_bytes_with_tier_report(&self, haystack: &[u8], tier: Tier) -> (bool, TierOutcome) {
        self.captures_read_bytes_with_tier_report(haystack, &mut [], tier)
    }

    #[doc(hidden)]
    pub fn captures_read_bytes_with_tier_report(
        &self, haystack: &[u8], slots: &mut [usize], tier: Tier,
    ) -> (bool, TierOutcome) {
        let mut report = TierOutcome::INITIAL;
        let matched = exec::search_bytes(&self.inner.prog, haystack, slots, tier, Some(&mut report));
        (matched, report)
    }

    #[doc(hidden)]
    pub fn find_iter_bytes_with_tier<'r, 'h>(&'r self, haystack: &'h [u8], tier: Tier) -> BytesMatches<'r, 'h> {
        BytesMatches {
            haystack,
            inner: exec::find_all_bytes(&self.inner.prog, haystack, tier),
        }
    }

    #[doc(hidden)]
    pub fn is_match_with_tier(&self, haystack: &str, tier: Tier) -> bool {
        exec::is_match_with_tier(&self.inner.prog, haystack, tier)
    }

    #[doc(hidden)]
    pub fn find_with_tier<'h>(&self, haystack: &'h str, tier: Tier) -> Option<Match<'h>> {
        let (start, end) = exec::find_with_tier(&self.inner.prog, haystack, 0, tier)?;
        Some(Match { haystack, start, end })
    }

    /// On return, unused or nonparticipating groups have both slots set to `usize::MAX`.
    #[doc(hidden)]
    pub fn captures_read_with_tier(&self, haystack: &str, slots: &mut [usize], tier: Tier) -> bool {
        exec::captures_read_with_tier(&self.inner.prog, haystack, 0, slots, tier)
    }

    #[doc(hidden)]
    pub fn is_match_with_tier_report(&self, haystack: &str, tier: Tier) -> (bool, TierOutcome) {
        let mut report = TierOutcome::INITIAL;
        let matched = exec::search_with_report(&self.inner.prog, None, haystack, 0, &mut [], tier, Some(&mut report));
        (matched, report)
    }

    #[doc(hidden)]
    pub fn find_with_tier_report<'h>(&self, haystack: &'h str, tier: Tier) -> (Option<Match<'h>>, TierOutcome) {
        let mut slots = [UNMATCHED; 2];
        let (matched, report) = self.captures_read_with_tier_report(haystack, &mut slots, tier);
        (
            matched.then_some(Match {
                haystack,
                start: slots[0],
                end: slots[1],
            }),
            report,
        )
    }

    #[doc(hidden)]
    pub fn captures_read_with_tier_report(
        &self, haystack: &str, slots: &mut [usize], tier: Tier,
    ) -> (bool, TierOutcome) {
        let mut report = TierOutcome::INITIAL;
        let matched = exec::read_captures(&self.inner.prog, None, haystack, 0, slots, tier, Some(&mut report));
        (matched, report)
    }

    #[doc(hidden)]
    pub fn find_iter_with_tier<'r, 'h>(&'r self, haystack: &'h str, tier: Tier) -> Matches<'r, 'h> {
        Matches {
            haystack,
            inner: exec::find_all_with_tier(&self.inner.prog, haystack, tier),
        }
    }

    #[doc(hidden)]
    pub fn captures_iter_with_tier<'r, 'h>(&'r self, haystack: &'h str, tier: Tier) -> CaptureMatches<'r, 'h> {
        CaptureMatches {
            regex: self,
            haystack,
            inner: exec::find_all_with_tier(&self.inner.prog, haystack, tier),
            done: false,
        }
    }

    /// Returns the number of parenthesized subexpressions in this regular expression, matching Go's `NumSubexp`.
    pub fn num_subexp(&self) -> usize {
        self.subexp_names().len() - 1
    }

    /// Returns the names of the parenthesized subexpressions in this regular expression, matching Go's `SubexpNames`.
    ///
    /// Index 0 is always `""` (the entire expression), and unnamed capture groups have `""`.
    pub fn subexp_names(&self) -> &[String] {
        self.inner.names()
    }

    /// Returns the index of the first subexpression with the given `name`, or `None` if `name` is empty or absent,
    /// matching Go's `SubexpIndex`.
    pub fn subexp_index(&self, name: &str) -> Option<usize> {
        if name.is_empty() {
            return None;
        }
        self.subexp_names().iter().position(|candidate| candidate == name)
    }

    /// Replaces all non-overlapping matches in `haystack` using Go's replacement template rules.
    ///
    /// Returns `Cow::Borrowed(haystack)` when `haystack` has no match.
    pub fn replace_all<'h>(&self, haystack: &'h str, replacement: &str) -> Cow<'h, str> {
        self.replace_all_with(haystack, GoReplacement::new(replacement))
    }

    /// Replaces all non-overlapping matches using the given Go replacement template.
    pub fn replace_all_with<'h>(&self, haystack: &'h str, replacement: GoReplacement<'_>) -> Cow<'h, str> {
        replace::replace_all(&self.inner.prog, &self.inner.subexp_names, haystack, replacement)
    }

    /// Replaces all non-overlapping matches using Go's `$`-template rules.
    ///
    /// Both `haystack` and `replacement` may contain invalid UTF-8. Captures and literal text are copied as bytes.
    /// Returns `Cow::Borrowed(haystack)` if there is no match.
    pub fn replace_all_bytes<'h>(&self, haystack: &'h [u8], replacement: &[u8]) -> Cow<'h, [u8]> {
        replace::replace_all_bytes(&self.inner.prog, &self.inner.subexp_names, haystack, replacement)
    }

    /// Returns an upper bound on retained heap payload in bytes for this compiled regular expression.
    ///
    /// Clones share this allocation. The count includes space for lazy prefilters, but excludes the `Regex` value
    /// and per-thread search state. Components that hold a `Regex` add this value to their memory bounds.
    pub fn memory_usage(&self) -> usize {
        size_of::<SharedRegex>()
            + self.inner.prog.memory_usage()
            + size_of_val(&*self.inner.subexp_names)
            + self.inner.subexp_names.iter().map(String::capacity).sum::<usize>()
    }
}

/// A match at a UTF-8 byte range in the searched string.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Match<'h> {
    haystack: &'h str,
    start: usize,
    end: usize,
}

impl fmt::Debug for Match<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Match")
            .field("start", &self.start)
            .field("end", &self.end)
            .field("string", &self.as_str())
            .finish()
    }
}

impl<'h> Match<'h> {
    /// Returns the byte offset at the start of the match.
    pub fn start(&self) -> usize {
        self.start
    }

    /// Returns the byte offset after the end of the match.
    pub fn end(&self) -> usize {
        self.end
    }

    /// Returns the length of the match in bytes.
    pub fn len(&self) -> usize {
        self.end - self.start
    }

    /// Returns `true` if the match contains no bytes.
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    /// Returns the byte range of the match.
    pub fn range(&self) -> Range<usize> {
        self.start..self.end
    }

    /// Returns the matched substring.
    pub fn as_str(&self) -> &'h str {
        &self.haystack[self.range()]
    }
}

impl<'h> From<Match<'h>> for &'h str {
    fn from(matched: Match<'h>) -> Self {
        matched.as_str()
    }
}

impl From<Match<'_>> for Range<usize> {
    fn from(matched: Match<'_>) -> Self {
        matched.range()
    }
}

/// Capture groups for one match of a Go regular expression.
pub struct Captures<'h> {
    haystack: &'h str,
    slots: CaptureSlots,
    shared: Arc<SharedRegex>,
}

impl<'h> Captures<'h> {
    /// Returns the capture at index `i` if that group participated. Index zero is the entire match.
    pub fn get(&self, i: usize) -> Option<Match<'h>> {
        self.view().get(i)
    }

    /// Returns the entire match.
    pub fn get_match(&self) -> Match<'h> {
        self.get(0).expect("group zero contains the entire match")
    }

    /// Returns the first participating capture group with the given nonempty name.
    pub fn name(&self, name: &str) -> Option<Match<'h>> {
        self.view().name(name)
    }

    /// Returns the number of declared groups, including the entire match at index zero.
    pub fn len(&self) -> usize {
        self.shared.names().len()
    }

    /// Returns `true` if there are no groups. The entire match is always present.
    pub fn is_empty(&self) -> bool {
        false
    }

    fn view(&self) -> CaptureView<'_, 'h> {
        let slots = match &self.slots {
            CaptureSlots::Inline(slots) => &slots[..self.shared.prog.slots],
            CaptureSlots::Heap(slots) => slots,
        };
        CaptureView {
            haystack: self.haystack,
            slots,
            names: self.shared.names(),
        }
    }

    /// Returns an iterator over all capture group matches, starting with group 0 (the full match).
    pub fn iter(&self) -> impl Iterator<Item = Option<Match<'h>>> + '_ {
        (0..self.len()).map(|i| self.get(i))
    }
}

struct CaptureView<'a, 'h> {
    haystack: &'h str,
    slots: &'a [usize],
    names: &'a [String],
}

impl<'h> CaptureView<'_, 'h> {
    fn get(&self, i: usize) -> Option<Match<'h>> {
        let offset = i.checked_mul(2)?;
        let &[start, end] = self.slots.get(offset..=offset + 1)? else {
            return None;
        };
        (start != UNMATCHED).then_some(Match {
            haystack: self.haystack,
            start,
            end,
        })
    }

    fn name(&self, name: &str) -> Option<Match<'h>> {
        if name.is_empty() {
            return None;
        }
        self.names
            .iter()
            .enumerate()
            .skip(1)
            .filter(|(_, candidate)| candidate.as_str() == name)
            .find_map(|(i, _)| self.get(i))
    }
}

// Box only the large result so typical capture searches do not allocate.
#[allow(clippy::large_enum_variant)]
enum CaptureSlots {
    Inline([usize; INLINE_SLOT_COUNT]),
    Heap(Box<[usize]>),
}

impl CaptureSlots {
    fn new(len: usize) -> Self {
        if len <= INLINE_SLOT_COUNT {
            Self::Inline([UNMATCHED; INLINE_SLOT_COUNT])
        } else {
            Self::Heap(vec![UNMATCHED; len].into_boxed_slice())
        }
    }

    fn as_mut_slice(&mut self, len: usize) -> &mut [usize] {
        match self {
            Self::Inline(slots) => &mut slots[..len],
            Self::Heap(slots) => slots,
        }
    }
}

/// An iterator over non-overlapping matches in a string.
pub struct Matches<'r, 'h> {
    haystack: &'h str,
    inner: FindAll<'r, 'h>,
}

impl<'h> Iterator for Matches<'_, 'h> {
    type Item = Match<'h>;

    fn next(&mut self) -> Option<Self::Item> {
        let (start, end) = self.inner.next_match()?;
        Some(Match {
            haystack: self.haystack,
            start,
            end,
        })
    }
}

impl FusedIterator for Matches<'_, '_> {}

/// An iterator over the capture groups of non-overlapping matches in a string.
pub struct CaptureMatches<'r, 'h> {
    regex: &'r Regex,
    haystack: &'h str,
    inner: FindAll<'r, 'h>,
    done: bool,
}

impl<'h> Iterator for CaptureMatches<'_, 'h> {
    type Item = Captures<'h>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let len = self.regex.inner.prog.slots;
        if len > INLINE_SLOT_COUNT && !self.inner.has_next_match() {
            self.done = true;
            return None;
        }
        let mut slots = CaptureSlots::new(len);
        if !self.inner.next_captures(slots.as_mut_slice(len)) {
            self.done = true;
            return None;
        }
        Some(Captures {
            haystack: self.haystack,
            slots,
            shared: Arc::clone(&self.regex.inner),
        })
    }
}

impl FusedIterator for CaptureMatches<'_, '_> {}

/// A match in the original byte slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BytesMatch<'h> {
    haystack: &'h [u8],
    start: usize,
    end: usize,
}

impl<'h> BytesMatch<'h> {
    /// Returns the byte offset at the start of the match.
    pub fn start(&self) -> usize {
        self.start
    }

    /// Returns the byte offset after the match.
    pub fn end(&self) -> usize {
        self.end
    }

    /// Returns the length of the match in bytes.
    pub fn len(&self) -> usize {
        self.end - self.start
    }

    /// Returns `true` if the match contains no bytes.
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    /// Returns the byte range of the match.
    pub fn range(&self) -> Range<usize> {
        self.start..self.end
    }

    /// Returns the matched bytes verbatim, including any invalid UTF-8.
    pub fn as_bytes(&self) -> &'h [u8] {
        &self.haystack[self.range()]
    }
}

impl<'h> From<BytesMatch<'h>> for &'h [u8] {
    fn from(matched: BytesMatch<'h>) -> Self {
        matched.as_bytes()
    }
}

impl From<BytesMatch<'_>> for Range<usize> {
    fn from(matched: BytesMatch<'_>) -> Self {
        matched.range()
    }
}

/// Capture groups for one match in a byte slice.
pub struct BytesCaptures<'h> {
    haystack: &'h [u8],
    slots: CaptureSlots,
    shared: Arc<SharedRegex>,
}

impl<'h> BytesCaptures<'h> {
    /// Returns the capture at index `i` if it participated. Index zero is the entire match.
    pub fn get(&self, i: usize) -> Option<BytesMatch<'h>> {
        let slots = match &self.slots {
            CaptureSlots::Inline(slots) => &slots[..self.shared.prog.slots],
            CaptureSlots::Heap(slots) => slots,
        };
        let offset = i.checked_mul(2)?;
        let &[start, end] = slots.get(offset..=offset + 1)? else {
            return None;
        };
        (start != UNMATCHED).then_some(BytesMatch {
            haystack: self.haystack,
            start,
            end,
        })
    }

    /// Returns the entire match.
    pub fn get_match(&self) -> BytesMatch<'h> {
        self.get(0).expect("group zero contains the entire match")
    }

    /// Returns the first participating capture group with the given nonempty name.
    pub fn name(&self, name: &str) -> Option<BytesMatch<'h>> {
        if name.is_empty() {
            return None;
        }
        self.shared
            .names()
            .iter()
            .enumerate()
            .skip(1)
            .filter(|(_, candidate)| candidate.as_str() == name)
            .find_map(|(i, _)| self.get(i))
    }

    /// Returns the number of declared groups, including the entire match at index zero.
    pub fn len(&self) -> usize {
        self.shared.names().len()
    }

    /// Returns `false` because the entire match at index zero is always present.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Returns an iterator over capture group matches starting with group zero.
    pub fn iter(&self) -> impl Iterator<Item = Option<BytesMatch<'h>>> + '_ {
        (0..self.len()).map(|i| self.get(i))
    }
}

/// An iterator over non-overlapping matches in a byte slice.
pub struct BytesMatches<'r, 'h> {
    haystack: &'h [u8],
    inner: FindAllBytes<'r, 'h>,
}

impl<'h> Iterator for BytesMatches<'_, 'h> {
    type Item = BytesMatch<'h>;

    fn next(&mut self) -> Option<Self::Item> {
        let (start, end) = self.inner.next_match()?;
        Some(BytesMatch {
            haystack: self.haystack,
            start,
            end,
        })
    }
}

impl FusedIterator for BytesMatches<'_, '_> {}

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
        let (prog, subexp_names) = if let Some(literal) = syntax::simple_literal(self.pattern, self.limits) {
            (
                compile::literal(literal?, self.pattern.len(), self.limits)?,
                Box::default(),
            )
        } else {
            compile::compile(syntax::parse_perl(self.pattern, self.limits)?, self.limits)?
        };
        Ok(Regex {
            inner: Arc::new(SharedRegex { prog, subexp_names }),
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_outlive_the_regex() {
        let captures = Regex::new("(?<letter>é)").unwrap().captures("!é!").unwrap();
        assert_eq!(Range::from(captures.get_match()), 1..3);
        assert_eq!(<&str>::from(captures.name("letter").unwrap()), "é");
    }

    #[test]
    fn many_capture_results_preserve_empty_match_iteration() {
        let re = Regex::new(&format!("{}(?<last>é*)", "()".repeat(INLINE_SLOT_COUNT / 2))).unwrap();
        let first = re.captures("é!").unwrap();
        assert_eq!(first.name("last").unwrap().range(), 0..2);
        let mut all = re.captures_iter("é!");
        assert_eq!(all.next().unwrap().name("last").unwrap().range(), 0..2);
        assert_eq!(all.next().unwrap().name("last").unwrap().range(), 3..3);
        assert!(all.next().is_none());
        assert!(all.next().is_none());
    }

    #[test]
    fn fixed_anchor_bounds_utf8_bytes_without_treating_line_end_as_text_end() {
        let text = "a😀終";
        let re = Regex::new(r"^a..$").unwrap();
        assert_eq!(re.find(text).unwrap().as_str(), text);
        assert!(!re.is_match(&format!("{text} trailing")));

        let re = Regex::new(r"\A(?m:a..$)").unwrap();
        let lines = format!("{text}\ntrailing input");
        assert_eq!(re.find(&lines).unwrap().as_str(), text);
    }

    #[test]
    fn literal_fast_path_preserves_resource_boundaries() {
        let pattern = r"İ\$";
        let limits = Limits {
            compiled_bytes: 67,
            ..Limits::default()
        };
        let re = RegexBuilder::new(pattern).limits(limits).build().unwrap();
        assert_eq!(re.find("İİ&İ$!").map(|matched| matched.range()), Some(5..8));
        assert_eq!(re.subexp_names(), &[""]);

        let err = RegexBuilder::new(pattern)
            .limits(Limits {
                compiled_bytes: 66,
                ..limits
            })
            .build()
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ResourceLimit);
        assert_eq!(err.span(), Some(0..4));

        let err = RegexBuilder::new(pattern)
            .limits(Limits {
                emitted_bytes: 3,
                ..limits
            })
            .build()
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ResourceLimit);
        assert_eq!(err.span(), Some(2..4));
    }

    #[test]
    fn surrogate_in_go_one_pass_prefix() {
        type Case = (&'static str, &'static str, &'static [(usize, usize)], &'static str);
        // Go 1.26.11 FindAllStringSubmatchIndex and ReplaceAllString.
        let cases: &[Case] = &[
            (r"^\x{D800}", "�", &[(0, 3)], "X"),
            (r"\x{D800}", "�", &[], "�"),
            (r"^\x{DFFF}$", "�", &[(0, 3)], "X"),
            (r"^[\x{D800}]", "�", &[(0, 3)], "X"),
            (r"^[\x{D800}-\x{DFFF}]", "�", &[], "�"),
            (r"^\x{D800}(a)", "�a", &[(0, 4), (3, 4)], "Xa"),
            (r"^(\x{D800})", "�", &[], "�"),
            (r"(^\x{D800})", "�", &[], "�"),
            (r"^\b\x{D800}", "�", &[], "�"),
            (r"^^\x{D800}", "�", &[], "�"),
            (r"(?m)^\x{D800}", "�", &[], "�"),
            (r"^�\x{D800}", "��", &[], "��"),
            (r"^\x{D800}�", "��", &[(0, 6)], "X"),
            (r"^a(?:)\x{D800}", "a�", &[], "a�"),
            (r"^(?:)\x{D800}", "�", &[(0, 3)], "X"),
            (r"^\x{D800}+$", "�", &[(0, 3)], "X"),
            (r"^\x{D800}+$", "��", &[], "��"),
            (r"^\x{D800}*", "�", &[(0, 0)], "X�"),
            (r"^\x{D800}(?:a|bb)$", "�bb", &[(0, 5)], "X"),
            (r"^\x{D800}(?:a|bb)", "�bb", &[], "�bb"),
            (r"^\x{D800}(?:a|ab)$", "�ab", &[(0, 5)], "X"),
        ];
        for &(pattern, input, groups, replacement) in cases {
            let re = Regex::new(pattern).unwrap();
            let range = |m: Match<'_>| (m.start(), m.end());
            assert_eq!(re.is_match(input), !groups.is_empty(), "{pattern}");
            assert_eq!(re.find(input).map(range), groups.first().copied(), "{pattern}");
            let rows: Vec<_> = re.captures_iter(input).collect();
            assert_eq!(rows.len(), usize::from(!groups.is_empty()), "{pattern}");
            if let Some(captures) = rows.first() {
                for (i, expected) in groups.iter().enumerate() {
                    assert_eq!(captures.get(i).map(range), Some(*expected), "{pattern}, group {i}");
                }
            }
            assert_eq!(re.replace_all(input, "X$1"), replacement, "{pattern}");
        }

        for (n, expected) in [(995, true), (996, false)] {
            let re = Regex::new(&format!(r"^\x{{D800}}{}", "a".repeat(n))).unwrap();
            assert_eq!(re.is_match(&format!("�{}", "a".repeat(n))), expected, "{n}");
        }
    }

    #[test]
    fn adjacent_assertions_coalesce_after_go_size_check() {
        for (assertion, matching, failing) in [("^", "", ""), (r"\b", "a", "!")] {
            for n in [3354, 3355] {
                let re = Regex::new(&format!("(?:{}){{1000}}", assertion.repeat(n))).unwrap();
                assert_eq!(re.find(matching).unwrap().range(), 0..0);
                if matching != failing {
                    assert!(!re.is_match(failing));
                }
            }
            let err = Regex::new(&format!("(?:{}){{1000}}", assertion.repeat(3356))).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ResourceLimit);
        }
        let re = Regex::new(r"^(\b)\b(\b)a\b").unwrap();
        let caps = re.captures("a").unwrap();
        assert_eq!(caps.get(1).unwrap().range(), 0..0);
        assert_eq!(caps.get(2).unwrap().range(), 0..0);
        assert!(!Regex::new(r"\ba\b").unwrap().is_match("ab"));
    }
}
