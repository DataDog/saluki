//! Go-compatible replacement template expansion (`regexp.Regexp.Expand`).

use std::borrow::Cow;

use regex::{Captures, Replacer};

/// Maximum numeric group index prefix before Go treats the reference as a group name.
const MAX_GROUP_INDEX_PREFIX: usize = 100_000_000;

/// Replacement template following Go's `regexp.Regexp.ReplaceAll` expansion rules.
///
/// Expands `$$`, `$num`, `${num}`, `$name`, and `${name}` references according to
/// Go's `extract` and `expand` semantics:
///
/// - Leading zeros such as `$01`, `${01}`, and `$00` are treated as group names rather than numeric
///   indices.
/// - Malformed braced references such as `${}`, `${ 1}`, `${a-b}`, and
///   `${1` are emitted literally.
/// - Unbraced names scan Unicode letters, numbers, and `_` (so `$é` looks up group name `"é"` and expands to an
///   empty string when unmatched).
#[derive(Clone, Copy, Debug)]
pub struct GoReplacement<'a> {
    template: &'a str,
}

impl<'a> GoReplacement<'a> {
    /// Creates a Go replacement template from `template`.
    pub const fn new(template: &'a str) -> Self {
        Self { template }
    }
}

impl<'a> Replacer for GoReplacement<'a> {
    fn replace_append(&mut self, caps: &Captures<'_>, dst: &mut String) {
        let mut rest = self.template;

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
                    if let Some(matched) = caps.get(index) {
                        dst.push_str(matched.as_str());
                    }
                }
                None => {
                    if let Some(matched) = caps.name(name) {
                        dst.push_str(matched.as_str());
                    }
                }
            }
        }

        dst.push_str(rest);
    }

    fn no_expansion<'r>(&'r mut self) -> Option<Cow<'r, str>> {
        if self.template.contains('$') {
            None
        } else {
            Some(Cow::Borrowed(self.template))
        }
    }
}

/// Parses a Go replacement reference immediately after `$`.
///
/// Returns `Some((name, parsed_index, rest))` on a valid reference, or `None` when the `$` must be emitted
/// literally.
fn extract(after_dollar: &str) -> Option<(&str, Option<usize>, &str)> {
    let (braced, body) = match after_dollar.strip_prefix('{') {
        Some(inner) => (true, inner),
        None => (false, after_dollar),
    };

    let mut name_end = 0;
    for (idx, ch) in body.char_indices() {
        if !(ch == '_' || ch.is_alphabetic() || ch.is_numeric()) {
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
