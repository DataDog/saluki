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
const SIMD_LITERAL_MIN: usize = 16;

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
        if self.template.len() >= SIMD_LITERAL_MIN {
            let mut pos = 0;
            while pos < self.template.len() {
                let (next, piece) = self.next_piece(&caps, pos);
                dst.push_str(piece);
                pos = next;
            }
            return;
        }
        // SAFETY: literal spans begin and end at template rune boundaries.
        // The scanner checks both capture endpoints before appending any bytes.
        expand_bytes_kernel(
            self.template.as_bytes(),
            caps.haystack.as_bytes(),
            caps.slots,
            caps.names,
            |name, query| name.as_bytes() == query,
            unsafe { dst.as_mut_vec() },
        );
    }

    fn next_piece<'h>(self, caps: &CaptureView<'_, 'h>, pos: usize) -> (usize, &'h str)
    where
        'a: 'h,
    {
        let bytes = self.template.as_bytes();
        let rest = &bytes[pos..];
        if rest[0] != b'$' && rest.len() >= SIMD_LITERAL_MIN {
            let end = pos + memchr(b'$', rest).unwrap_or(rest.len());
            return (end, &self.template[pos..end]);
        }
        let (next, piece) = expansion_piece(
            bytes,
            caps.haystack.as_bytes(),
            caps.slots,
            caps.names,
            &|name: &String, query: &[u8]| name.as_bytes() == query,
            pos,
        );
        let text = match piece {
            Piece::Literal(start, end) => &self.template[start..end],
            Piece::Capture(start, end) => &caps.haystack[start..end],
            Piece::Absent => "",
        };
        (next, text)
    }

    fn first_expansion(self, caps: CaptureView<'_, '_>) -> String {
        // Keep ordinary templates' first expansion pieces for the exact-size
        // allocation. For longer piece sequences, rescan only the overflow.
        let start = caps.slots[0];
        let mut capacity = caps.haystack.len() - (caps.slots[1] - start);
        let mut pieces = [""; 8];
        let mut pos = 0;
        for part in &mut pieces {
            if pos == self.template.len() {
                break;
            }
            (pos, *part) = self.next_piece(&caps, pos);
            capacity = capacity.saturating_add(part.len());
        }
        let overflow = pos;
        while pos < self.template.len() {
            let (next, part) = self.next_piece(&caps, pos);
            capacity = capacity.saturating_add(part.len());
            pos = next;
        }
        let mut dst = String::with_capacity(capacity);
        dst.push_str(&caps.haystack[..start]);
        for part in pieces {
            dst.push_str(part);
        }
        pos = overflow;
        while pos < self.template.len() {
            let (next, part) = self.next_piece(&caps, pos);
            dst.push_str(part);
            pos = next;
        }
        dst
    }
}

enum Piece {
    Literal(usize, usize),
    Capture(usize, usize),
    Absent,
}

fn expand_bytes_kernel(
    template: &[u8], source: &[u8], slots: &[usize], names: &[String], compare_name: impl Fn(&String, &[u8]) -> bool,
    dst: &mut Vec<u8>,
) {
    let mut pos = 0;
    while pos < template.len() {
        let (next, piece) = expansion_piece(template, source, slots, names, &compare_name, pos);
        match piece {
            Piece::Literal(start, end) => dst.extend_from_slice(&template[start..end]),
            Piece::Capture(start, end) => dst.extend_from_slice(&source[start..end]),
            Piece::Absent => {}
        }
        pos = next;
    }
}

fn expansion_piece(
    template: &[u8], source: &[u8], slots: &[usize], names: &[String], compare_name: &impl Fn(&String, &[u8]) -> bool,
    pos: usize,
) -> (usize, Piece) {
    if template[pos] != b'$' {
        let mut end = pos + 1;
        while end < template.len() && template[end] != b'$' {
            end += 1;
        }
        return (end, Piece::Literal(pos, end));
    }
    let (next, prefix) = after_dollar(template, pos);
    if matches!(prefix, DollarPrefix::Escaped) {
        return (next + 1, Piece::Literal(pos, next));
    }
    let braced = matches!(prefix, DollarPrefix::Braced);
    let start = if braced { next + 1 } else { next };
    let body = &template[start..];
    let chars = ReferenceChars { bytes: body, pos: 0 };
    if let Some((name_end, rest_start)) = reference_bounds(body, chars, braced) {
        let name = &body[..name_end];
        let index = parse_group_index(name);
        let piece = match lookup_capture(slots, names, index, |candidate| compare_name(candidate, name)) {
            Some((start, end)) => {
                assert!(start <= end && is_utf8_boundary(source, start) && is_utf8_boundary(source, end));
                Piece::Capture(start, end)
            }
            None => Piece::Absent,
        };
        (start + rest_start, piece)
    } else {
        (next, Piece::Literal(pos, next))
    }
}

#[inline]
fn is_utf8_boundary(bytes: &[u8], at: usize) -> bool {
    at == bytes.len() || (at < bytes.len() && bytes[at] & 0xc0 != 0x80)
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

    let mut slots = [start, end];
    Cow::Owned(replace_all_kernel::<LITERAL>(
        haystack,
        replacement,
        &[],
        &mut slots,
        |slots| {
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

    Cow::Owned(replace_all_kernel::<false>(
        haystack,
        replacement,
        names,
        slots,
        |slots| matches.next_captures(slots),
    ))
}

// The caller supplies the first accepted row and reuses its storage for each successor.
fn replace_all_kernel<const LITERAL: bool>(
    haystack: &str, replacement: GoReplacement<'_>, names: &[String], slots: &mut [usize],
    mut next_row: impl FnMut(&mut [usize]) -> bool,
) -> String {
    let mut dst = if LITERAL {
        let (start, end) = (slots[0], slots[1]);
        let template = replacement.template;
        let capacity = if template.len() < end - start {
            start + template.len()
        } else {
            (haystack.len() - (end - start)).saturating_add(template.len())
        };
        let mut dst = String::with_capacity(capacity);
        dst.push_str(&haystack[..start]);
        dst.push_str(template);
        dst
    } else {
        replacement.first_expansion(CaptureView { haystack, slots, names })
    };
    let mut last_end = slots[1];
    while next_row(slots) {
        dst.push_str(&haystack[last_end..slots[0]]);
        if LITERAL {
            dst.push_str(replacement.template);
        } else {
            replacement.append(CaptureView { haystack, slots, names }, &mut dst);
        }
        last_end = slots[1];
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

struct ReferenceChars<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Iterator for ReferenceChars<'_> {
    type Item = Option<(usize, usize)>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.pos == self.bytes.len() {
            return None;
        }
        let at = self.pos;
        let (rune, width) = decode_rune(self.bytes, at);
        self.pos += width;
        if is_name_rune(rune) { Some(Some((at, width))) } else { Some(None) }
    }
}

// `at` is a rune boundary in a valid UTF-8 template.
#[inline]
fn decode_rune(bytes: &[u8], at: usize) -> (u32, usize) {
    let b = u32::from(bytes[at]);
    if b < 0x80 {
        return (b, 1);
    }
    let c = u32::from(bytes[at + 1]) & 0x3f;
    if b < 0xe0 {
        return ((b & 0x1f) << 6 | c, 2);
    }
    let d = u32::from(bytes[at + 2]) & 0x3f;
    if b < 0xf0 {
        return ((b & 0x0f) << 12 | c << 6 | d, 3);
    }
    let e = u32::from(bytes[at + 3]) & 0x3f;
    ((b & 0x07) << 18 | c << 12 | d << 6 | e, 4)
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

pub(crate) fn replace_all_bytes<'h>(
    prog: &Prog, names: &[String], haystack: &'h [u8], replacement: &[u8],
) -> Cow<'h, [u8]> {
    let expand = memchr(b'$', replacement).is_some();
    let len = if expand { prog.slots } else { 2 };
    let mut matches = exec::find_all_bytes(prog, haystack, crate::Tier::Auto);
    let replace = |matches: &mut exec::FindAllBytes<'_, '_>, slots: &mut [usize]| {
        if !matches.next_captures(slots) {
            return Cow::Borrowed(haystack);
        }
        let mut dst = Vec::with_capacity(haystack.len());
        let mut last_end = 0;
        loop {
            dst.extend_from_slice(&haystack[last_end..slots[0]]);
            if expand {
                append_byte_expansion(&mut dst, replacement, haystack, slots, names);
            } else {
                dst.extend_from_slice(replacement);
            }
            last_end = slots[1];
            if !matches.next_captures(slots) {
                break;
            }
        }
        dst.extend_from_slice(&haystack[last_end..]);
        Cow::Owned(dst)
    };

    if len <= INLINE_SLOT_COUNT {
        let mut slots = [UNMATCHED; INLINE_SLOT_COUNT];
        replace(&mut matches, &mut slots[..len])
    } else {
        REPLACEMENT_SLOTS.with_borrow_mut(|slots| {
            if slots.capacity() < len && !matches.has_next_match() {
                return Cow::Borrowed(haystack);
            }
            slots.resize(len, UNMATCHED);
            replace(&mut matches, slots)
        })
    }
}

fn append_byte_expansion(dst: &mut Vec<u8>, template: &[u8], source: &[u8], slots: &[usize], names: &[String]) {
    let mut pos = 0;
    while let Some(delta) = memchr(b'$', &template[pos..]) {
        let dollar = pos + delta;
        dst.extend_from_slice(&template[pos..dollar]);
        let (next, prefix) = after_dollar(template, dollar);
        if matches!(prefix, DollarPrefix::Escaped) {
            dst.push(b'$');
            pos = next + 1;
            continue;
        }

        let braced = matches!(prefix, DollarPrefix::Braced);
        let start = next + usize::from(braced);
        let body = &template[start..];
        let mut at = 0;
        let chars = std::iter::from_fn(|| {
            let &byte = body.get(at)?;
            let (rune, width) = match byte {
                0..=0x7f => (u32::from(byte), 1),
                0xc2..=0xf4 => {
                    let width = if byte < 0xe0 {
                        2
                    } else if byte < 0xf0 {
                        3
                    } else {
                        4
                    };
                    // Invalid input decodes to RuneError, which is never a name rune.
                    let rune = std::str::from_utf8(body.get(at..at + width)?).ok()?.chars().next()?;
                    (rune as u32, width)
                }
                _ => return None,
            };
            let offset = at;
            at += width;
            Some(is_name_rune(rune).then_some((offset, width)))
        });
        if let Some((name_end, rest_start)) = reference_bounds(body, chars, braced) {
            let name = &body[..name_end];
            if let Some((start, end)) = lookup_capture(slots, names, parse_group_index(name), |candidate| {
                candidate.as_bytes() == name
            }) {
                dst.extend_from_slice(&source[start..end]);
            }
            pos = start + rest_start;
        } else {
            dst.push(b'$');
            pos = next;
        }
    }
    dst.extend_from_slice(&template[pos..]);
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
        assert_eq!(regex.replace_all("", "$中/${中}/$😀/${a😀}"), "//$😀/${a😀}");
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
    fn long_replacements_preserve_utf8_literals_and_overflow_pieces() {
        let regex = Regex::new("(?<name>é|β)").unwrap();
        let literal = "前缀".repeat(16);
        let template = format!("{literal}{}", "[${name}]$$".repeat(6));
        let expected = |ch| format!("{literal}{}", format!("[{ch}]$").repeat(6));
        assert_eq!(
            regex.replace_all("é β", &template),
            format!("{} {}", expected('é'), expected('β'))
        );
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
