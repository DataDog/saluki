//! Go-compatible replacement template expansion (`regexp.Regexp.Expand`).

use std::{borrow::Cow, cell::RefCell};

use memchr::memchr;

use crate::{
    CaptureView, Captures, INLINE_SLOT_COUNT,
    exec::{self, UNMATCHED},
    prog::Prog,
    unicode_tables::is_unicode_letter_or_digit,
};

/// Maximum numeric group index prefix before Go treats the reference as a group name.
const MAX_GROUP_INDEX_PREFIX: usize = 100_000_000;

thread_local! {
    static REPLACEMENT_SLOTS: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// Replacement template following Go's `regexp.Regexp.ReplaceAll` expansion rules.
///
/// Expands `$$`, `$num`, `${num}`, `$name`, and `${name}` references according to
/// Go's `extract` and `expand` semantics:
///
/// - Leading zeros such as `$01`, `${01}`, and `$00` are treated as group names rather than numeric
///   indices.
/// - Malformed braced references such as `${}`, `${ 1}`, `${a-b}`, and
///   `${1` are emitted literally.
/// - Unbraced names scan Unicode letters (`L`), decimal digits (`Nd`), and `_` (so `$é` looks up group name
///   `"é"` and expands to an empty string when unmatched, while non-decimal numbers like `²` terminate the name).
#[derive(Clone, Copy, Debug)]
pub struct GoReplacement<'a> {
    template: &'a str,
}

impl<'a> GoReplacement<'a> {
    /// Creates a Go replacement template from `template`.
    pub const fn new(template: &'a str) -> Self {
        Self { template }
    }

    /// Appends the expanded template for `captures` to `dst`.
    pub fn replace_append(&mut self, captures: &Captures<'_>, dst: &mut String) {
        self.append(captures.view(), dst);
    }

    fn append(self, caps: CaptureView<'_, '_>, dst: &mut String) {
        expand_kernel(self.template, caps, |piece| dst.push_str(piece));
    }

    fn initial_capacity(self, caps: CaptureView<'_, '_>) -> usize {
        // Reserve for the untouched input and the first expanded replacement.
        // Capture text can be much longer than the reference that expands to it.
        let mut capacity = caps.haystack.len() - (caps.slots[1] - caps.slots[0]);
        expand_kernel(self.template, caps, |piece| capacity = capacity.saturating_add(piece.len()));
        capacity
    }
}

fn expand_kernel(template: &str, caps: CaptureView<'_, '_>, mut emit: impl FnMut(&str)) {
    let mut rest = template;
    while let Some(dollar) = memchr(b'$', rest.as_bytes()) {
        let (next, prefix) = after_dollar(rest.as_bytes(), dollar);
        emit(&rest[..dollar]);
        rest = &rest[next..];

        match prefix {
            DollarPrefix::Escaped => {
                emit("$");
                rest = &rest[1..];
            }
            DollarPrefix::Braced | DollarPrefix::Bare => {
                let braced = matches!(prefix, DollarPrefix::Braced);
                let body = if braced { &rest[1..] } else { rest };
                match extract(body, braced) {
                    Some((name, num, remaining)) => {
                        rest = remaining;
                        if let Some((start, end)) =
                            lookup_capture(caps.slots, caps.names, num, |candidate| candidate == name)
                        {
                            emit(&caps.haystack[start..end]);
                        }
                    }
                    None => emit("$"),
                }
            }
        }
    }
    emit(rest);
}

#[inline]
fn capture_range(slots: &[usize], index: usize) -> Option<(usize, usize)> {
    if index >= slots.len() / 2 {
        return None;
    }
    let offset = 2 * index;
    let start = slots[offset];
    if start == UNMATCHED {
        return None;
    }
    Some((start, slots[offset + 1]))
}

#[inline]
fn lookup_capture(
    slots: &[usize], names: &[String], index: Option<usize>, name_matches: impl Fn(&String) -> bool,
) -> Option<(usize, usize)> {
    if let Some(index) = index {
        return capture_range(slots, index);
    }
    // The named path receives a nonempty name from `extract`. Group zero has no name.
    let mut i = 1;
    while i < names.len() {
        if name_matches(&names[i]) {
            if let Some(range) = capture_range(slots, i) {
                return Some(range);
            }
        }
        i += 1;
    }
    None
}

#[inline]
fn should_expand_template(dollar: Option<usize>) -> bool {
    match dollar {
        Some(_) => true,
        None => false,
    }
}

pub(crate) fn replace_all<'h>(
    prog: &Prog, names: &[String], haystack: &'h str, replacement: GoReplacement<'_>,
) -> Cow<'h, str> {
    if haystack.len() < prog.min_input_len {
        return Cow::Borrowed(haystack);
    }
    let expand = should_expand_template(memchr(b'$', replacement.template.as_bytes()));
    if prog.is_unconditionally_empty() {
        return Cow::Owned(replace_empty(haystack, replacement, !expand));
    }

    if !expand {
        return replace_matches::<true>(prog, haystack, replacement);
    }
    if prog.slots == 2 {
        return replace_matches::<false>(prog, haystack, replacement);
    }

    if prog.slots <= INLINE_SLOT_COUNT {
        let mut slots = [UNMATCHED; INLINE_SLOT_COUNT];
        replace_captures(prog, names, haystack, replacement, &mut slots[..prog.slots])
    } else {
        REPLACEMENT_SLOTS.with_borrow_mut(|slots| {
            // Do not grow the capture buffer until we know there is a match.
            if slots.capacity() < prog.slots && exec::find(prog, haystack, 0).is_none() {
                return Cow::Borrowed(haystack);
            }
            slots.resize(prog.slots, UNMATCHED);
            replace_captures(prog, names, haystack, replacement, slots)
        })
    }
}

fn replace_matches<'h, const LITERAL: bool>(
    prog: &Prog, haystack: &'h str, replacement: GoReplacement<'_>,
) -> Cow<'h, str> {
    let mut matches = exec::find_all(prog, haystack);
    let Some((start, end)) = matches.next_match() else {
        return Cow::Borrowed(haystack);
    };

    let template = replacement.template;
    let capacity = if LITERAL {
        if template.len() < end - start {
            start + template.len()
        } else {
            (haystack.len() - (end - start)).saturating_add(template.len())
        }
    } else {
        replacement.initial_capacity(CaptureView {
            haystack,
            slots: &[start, end],
            names: &[],
        })
    };
    let mut slots = [start, end];
    Cow::Owned(replace_all_kernel::<LITERAL>(
        haystack, replacement, &[], &mut slots, capacity, |slots| {
            if let Some((start, end)) = matches.next_match() {
                slots[0] = start;
                slots[1] = end;
                true
            } else {
                false
            }
        },
    ))
}

fn replace_captures<'h>(
    prog: &Prog, names: &[String], haystack: &'h str, replacement: GoReplacement<'_>, slots: &mut [usize],
) -> Cow<'h, str> {
    let mut matches = exec::find_all(prog, haystack);
    if !matches.next_captures(slots) {
        return Cow::Borrowed(haystack);
    }

    let capacity = replacement.initial_capacity(CaptureView { haystack, slots, names });
    Cow::Owned(replace_all_kernel::<false>(
        haystack, replacement, names, slots, capacity, |slots| matches.next_captures(slots),
    ))
}

// The caller supplies the first accepted row and reuses its storage for each successor.
fn replace_all_kernel<const LITERAL: bool>(
    haystack: &str, replacement: GoReplacement<'_>, names: &[String], slots: &mut [usize], capacity: usize,
    mut next_row: impl FnMut(&mut [usize]) -> bool,
) -> String {
    let mut dst = String::with_capacity(capacity);
    let mut last_end = 0;
    loop {
        dst.push_str(&haystack[last_end..slots[0]]);
        if LITERAL {
            dst.push_str(replacement.template);
        } else {
            replacement.append(CaptureView { haystack, slots, names }, &mut dst);
        }
        last_end = slots[1];
        if !next_row(slots) {
            break;
        }
    }
    dst.push_str(&haystack[last_end..]);
    dst
}

// Each byte accounts for at most one rune boundary. Use this bound to avoid a rune-counting pass.
fn empty_capacity(haystack: &str, replacement_len: usize) -> usize {
    (haystack.len() + 1)
        .checked_mul(replacement_len)
        .and_then(|bytes| haystack.len().checked_add(bytes))
        .filter(|&total| total <= isize::MAX as usize)
        .unwrap_or(haystack.len())
}

fn replace_empty(haystack: &str, replacement: GoReplacement<'_>, literal: bool) -> String {
    if literal {
        let template = replacement.template;
        if template.is_empty() {
            return haystack.to_owned();
        }
        let mut dst = String::with_capacity(empty_capacity(haystack, template.len()));
        dst.push_str(template);
        for ch in haystack.chars() {
            dst.push(ch);
            dst.push_str(template);
        }
        dst
    } else {
        let mut dst = String::new();
        replacement.append(
            CaptureView {
                haystack,
                slots: &[0, 0],
                names: &[],
            },
            &mut dst,
        );
        let len = dst.len();
        if len == 0 {
            return haystack.to_owned();
        }
        dst.reserve_exact(empty_capacity(haystack, len).saturating_sub(len));
        for ch in haystack.chars() {
            dst.push(ch);
            dst.extend_from_within(..len);
        }
        dst
    }
}

enum DollarPrefix {
    Escaped,
    Braced,
    Bare,
}

#[inline]
fn dollar_prefix(next: Option<u8>) -> DollarPrefix {
    match next {
        Some(b'$') => DollarPrefix::Escaped,
        Some(b'{') => DollarPrefix::Braced,
        _ => DollarPrefix::Bare,
    }
}

#[inline]
fn after_dollar(bytes: &[u8], dollar: usize) -> (usize, DollarPrefix) {
    let next = dollar + 1;
    let byte = if next < bytes.len() { Some(bytes[next]) } else { None };
    (next, dollar_prefix(byte))
}

#[inline]
fn is_name_rune(rune: u32) -> bool {
    rune == u32::from(b'_') || is_unicode_letter_or_digit(rune)
}

/// Parses a Go replacement reference after `$` and any opening brace.
///
/// Returns `Some((name, parsed_index, rest))` on a valid reference, or `None` when the `$` must be emitted
/// literally.
fn extract(body: &str, braced: bool) -> Option<(&str, Option<usize>, &str)> {
    let chars = ReferenceChars(body.char_indices());
    let Some((name_end, rest_start)) = reference_bounds(body.as_bytes(), chars, braced) else {
        return None;
    };
    let name = &body[..name_end];
    let num = parse_group_index(name.as_bytes());
    Some((name, num, &body[rest_start..]))
}

struct ReferenceChars<'a>(std::str::CharIndices<'a>);

impl Iterator for ReferenceChars<'_> {
    type Item = Option<(usize, usize)>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self.0.next() {
            Some((idx, ch)) if is_name_rune(ch as u32) => Some(Some((idx, ch.len_utf8()))),
            Some(_) => Some(None),
            None => None,
        }
    }
}

// Each iterator item records an accepted rune's byte offset and width, or a rejected rune.
#[inline]
fn reference_bounds(
    bytes: &[u8], mut chars: impl Iterator<Item = Option<(usize, usize)>>, braced: bool,
) -> Option<(usize, usize)> {
    let mut end = 0;
    while let Some(Some((idx, width))) = chars.next() {
        end = idx + width;
    }
    if end == 0 {
        None
    } else if braced {
        match bytes.get(end) {
            Some(b'}') => Some((end, end + 1)),
            _ => None,
        }
    } else {
        Some((end, end))
    }
}

fn parse_group_index(name: &[u8]) -> Option<usize> {
    if name.len() > 1 && name[0] == b'0' {
        return None;
    }

    let mut num = 0usize;
    let mut valid = true;
    let mut i = 0;
    while i < name.len() {
        let digit = name[i].wrapping_sub(b'0');
        if digit > 9 || num >= MAX_GROUP_INDEX_PREFIX {
            valid = false;
            break;
        }
        num = num * 10 + usize::from(digit);
        i += 1;
    }

    if valid { Some(num) } else { None }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use crate::Regex;

    #[test]
    fn empty_pattern_replaces_at_utf8_boundaries() {
        let regex = Regex::new("").unwrap();
        assert_eq!(regex.replace_all("é😀", "x"), "xéx😀x");
        assert_eq!(regex.replace_all("é😀", "${0}$$${1}"), "$é$😀$");
        assert_eq!(regex.replace_all("", "${0}$$"), "$");
    }

    #[test]
    fn replacement_keeps_the_first_participating_duplicate_name() {
        let regex = Regex::new("(?<x>a*)(?<x>b)").unwrap();
        assert_eq!(regex.replace_all("b ab", "[$x|$2]"), "[|b] [a|b]");

        let regex = Regex::new("(?<x>a)|(?<x>b)").unwrap();
        assert_eq!(regex.replace_all("b", "[$x|$1]"), "[b|]");
    }

    #[test]
    fn first_expansion_reserves_room_for_capture_text_and_untouched_input() {
        let input = format!("{}MATCH", "x".repeat(8192));
        let expected = format!("{}<MATCH>", &input[..8192]);
        for (pattern, replacement) in [("MATCH", "<$0>"), ("(?<hit>MATCH)", "<${hit}>")] {
            let regex = Regex::new(pattern).unwrap();
            let Cow::Owned(output) = regex.replace_all(&input, replacement) else {
                panic!("expected a replacement for {pattern}");
            };
            assert_eq!(output, expected);
            assert_eq!(output.capacity(), expected.len());
            assert!(matches!(regex.replace_all("still absent", replacement), Cow::Borrowed("still absent")));
        }
    }

    #[test]
    fn large_capture_sets_expand_across_matches() {
        let regex = Regex::new(&format!("{}(?<last>b)", "(a)".repeat(16))).unwrap();
        assert!(matches!(regex.replace_all("clean", "$last"), Cow::Borrowed("clean")));
        let starts = "a".repeat(16);
        let input = format!("{starts}b {starts}b");
        assert_eq!(regex.replace_all(&input, "${17}:$last"), "b:b b:b");
    }
}
