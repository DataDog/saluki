//! Go-compatible replacement template expansion (`regexp.Regexp.Expand`).

use std::borrow::Cow;
use std::cmp::Ordering;
use std::sync::LazyLock;

use regex::{Captures, Replacer};
use regex_syntax::hir::{Class, ClassUnicode, HirKind};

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
/// - Unbraced names scan Unicode letters (`L`), decimal digits (`Nd`), and `_` (so `$é` looks up group name
///   `"é"` and expands to an empty string when unmatched, while non-decimal numbers like `²` terminate the name).
#[derive(Clone, Copy, Debug)]
pub struct GoReplacement<'a> {
    template: &'a str,
    subexp_names: Option<&'a [String]>,
}

impl<'a> GoReplacement<'a> {
    /// Creates a Go replacement template from `template`.
    pub const fn new(template: &'a str) -> Self {
        Self {
            template,
            subexp_names: None,
        }
    }

    /// Creates a Go replacement template backed by Go's full subexpression name table.
    ///
    /// Resolves duplicate and digit-leading capture names using Go's `Regexp.expand` rule: pick the first
    /// participating capture group whose name matches.
    pub(crate) const fn with_subexp_names(template: &'a str, subexp_names: &'a [String]) -> Self {
        Self {
            template,
            subexp_names: Some(subexp_names),
        }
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
                    if let Some(names) = self.subexp_names {
                        for (idx, subexp_name) in names.iter().enumerate().skip(1) {
                            if subexp_name == name {
                                if let Some(matched) = caps.get(idx) {
                                    dst.push_str(matched.as_str());
                                    break;
                                }
                            }
                        }
                    } else if let Some(matched) = caps.name(name) {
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

    static UNICODE_NAME_CHARS: LazyLock<ClassUnicode> = LazyLock::new(|| {
        let hir = regex_syntax::parse(r"[\p{L}\p{Nd}]").expect("constant Unicode class parses");
        match hir.into_kind() {
            HirKind::Class(Class::Unicode(class)) => class,
            _ => unreachable!("constant Unicode class produces Class::Unicode"),
        }
    });

    UNICODE_NAME_CHARS
        .ranges()
        .binary_search_by(|range| {
            if ch < range.start() {
                Ordering::Greater
            } else if ch > range.end() {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        })
        .is_ok()
}
