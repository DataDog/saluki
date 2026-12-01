//! Go-compatible replacement template expansion (`regexp.Regexp.Expand`).

use icu_properties::{
    props::{GeneralCategory, GeneralCategoryGroup},
    CodePointMapData,
};

use crate::ffi::UNMATCHED_OFFSET;

/// Maximum numeric group index prefix before Go treats the reference as a group name.
const MAX_GROUP_INDEX_PREFIX: usize = 100_000_000;

/// Expands `template` against RE2 submatch byte offsets using Go's `regexp.Regexp.Expand` rules and appends
/// the result to `dst`.
///
/// Expands `$$`, `$num`, `${num}`, `$name`, and `${name}` references:
///
/// - Leading zeros such as `$01`, `${01}`, and `$00` act as group names rather than numeric indices.
/// - Malformed braced references such as `${}`, `${ 1}`, `${a-b}`, and `${1` stay literal.
/// - Unbraced names scan Unicode letters (`L`), decimal digits (`Nd`), and `_`.
/// - Duplicate capture group names resolve to the first participating group with that name.
pub(crate) fn expand_into(
    template: &str, haystack: &str, starts: &[usize], ends: &[usize], subexp_names: &[String], dst: &mut String,
) {
    let mut rest = template;

    while let Some((before, after)) = rest.split_once('$') {
        dst.push_str(before);
        rest = after;

        if let Some(after_dollar) = rest.strip_prefix('$') {
            dst.push('$');
            rest = after_dollar;
            continue;
        }

        let Some((name, num, remaining)) = extract(rest) else {
            dst.push('$');
            continue;
        };
        rest = remaining;

        match num {
            Some(index) => {
                if let Some(matched) = group_slice(haystack, starts, ends, index) {
                    dst.push_str(matched);
                }
            }
            None => {
                if !name.is_empty() {
                    for (idx, candidate) in subexp_names.iter().enumerate().skip(1) {
                        if candidate == name {
                            if let Some(matched) = group_slice(haystack, starts, ends, idx) {
                                dst.push_str(matched);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    dst.push_str(rest);
}

fn group_slice<'h>(haystack: &'h str, starts: &[usize], ends: &[usize], index: usize) -> Option<&'h str> {
    let &start = starts.get(index)?;
    let &end = ends.get(index)?;
    if start == UNMATCHED_OFFSET || end == UNMATCHED_OFFSET {
        return None;
    }
    Some(&haystack[start..end])
}

/// Parses a Go replacement reference immediately after `$`.
///
/// Returns `Some((name, parsed_index, rest))` on a valid reference, or `None` when `$` stays literal.
fn extract(after_dollar: &str) -> Option<(&str, Option<usize>, &str)> {
    let (braced, body) = match after_dollar.strip_prefix('{') {
        Some(inner) => (true, inner),
        None => (false, after_dollar),
    };

    let mut name_end = 0;
    for (idx, ch) in body.char_indices() {
        if !is_name_char(ch) {
            break;
        }
        name_end = idx + ch.len_utf8();
    }

    if name_end == 0 {
        return None;
    }

    let name = &body[..name_end];
    let rest = if braced {
        body[name_end..].strip_prefix('}')?
    } else {
        &body[name_end..]
    };

    let num = parse_group_index(name);
    Some((name, num, rest))
}

fn parse_group_index(name: &str) -> Option<usize> {
    if name.len() > 1 && name.as_bytes()[0] == b'0' {
        return None;
    }

    let mut num = 0usize;
    for byte in name.bytes() {
        if !byte.is_ascii_digit() || num >= MAX_GROUP_INDEX_PREFIX {
            return None;
        }
        num = num * 10 + usize::from(byte - b'0');
    }

    Some(num)
}

/// Returns `true` if `ch` is a valid Go replacement reference name character (Unicode `L`, `Nd`, or `_`).
fn is_name_char(ch: char) -> bool {
    if ch.is_ascii() {
        return ch.is_ascii_alphanumeric() || ch == '_';
    }

    let category = CodePointMapData::<GeneralCategory>::new().get(ch);
    GeneralCategoryGroup::Letter.contains(category) || category == GeneralCategory::DecimalNumber
}
