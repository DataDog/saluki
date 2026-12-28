//! Structure-aware Go regular expression generator shared by `go-regex` fuzz targets.

use arbitrary::{Arbitrary, Unstructured};

const LITERALS: &[char] = &[
    'a',
    'b',
    'c',
    'k',
    'K',
    's',
    'S',
    'A',
    'B',
    '0',
    '1',
    '_',
    '-',
    ' ',
    '\t',
    '\n',
    '\r',
    '\x0b',
    '\x0c',
    '\x00',
    '.',
    '*',
    '+',
    '?',
    '[',
    ']',
    '(',
    ')',
    '{',
    '}',
    '|',
    '^',
    '$',
    '\\',
    '<',
    '>',
    '/',
    ':',
    'é',
    'É',
    'K',
    'ſ',
    'İ',
    'ı',
    'ß',
    '中',
    '😀',
    '\u{0661}',
    '\u{00a0}',
    '\u{D7FF}',
    '\u{E000}',
    '\u{10FFFF}',
];

/// Valid Go character-class items, including sequences that Rust `regex-syntax` treats specially (`&&`, `--`, `~~`).
const VALID_CLASS_ITEMS: &[&str] = &[
    "a",
    "b",
    "A",
    "k",
    "K",
    "s",
    "0",
    "-",
    "]",
    "[",
    "^",
    "&&",
    "--",
    "~~",
    "\\]",
    "\\-",
    "\\\\",
    "\\a",
    "\\f",
    "\\n",
    "\\r",
    "\\t",
    "\\v",
    "\\d",
    "\\D",
    "\\s",
    "\\S",
    "\\w",
    "\\W",
    "a-z",
    "A-Z",
    "0-9",
    "é-É",
    "K",
    "ſ",
    "İ",
    "ı",
    "ß",
    "\\0",
    "\\012-\\141",
    "\\x41",
    "\\x{61}",
    "\\x{D7FF}-\\x{E000}",
    "\\x{10FFFF}",
    "\\Qabc\\E",
    "[:alpha:]",
    "[:^alpha:]",
    "[:alnum:]",
    "[:^alnum:]",
    "[:lower:]",
    "[:^lower:]",
    "[:upper:]",
    "[:^upper:]",
    "[:digit:]",
    "[:^digit:]",
    "[:space:]",
    "[:^space:]",
    "[:word:]",
    "[:^word:]",
    "[:ascii:]",
    "[:^ascii:]",
    "[:blank:]",
    "[:^blank:]",
    "[:cntrl:]",
    "[:^cntrl:]",
    "[:graph:]",
    "[:^graph:]",
    "[:print:]",
    "[:^print:]",
    "[:punct:]",
    "[:^punct:]",
    "[:xdigit:]",
    "[:^xdigit:]",
    "\\pL",
    "\\PL",
    "\\p{Lu}",
    "\\p{^Lu}",
    "\\P{Lu}",
    "\\P{^Lu}",
    "\\p{ASCII}",
    "\\p{^ASCII}",
    "\\P{ASCII}",
    "\\P{^ASCII}",
    "\\p{Any}",
    "\\p{^Any}",
    "\\P{^Any}",
    "\\p{Assigned}",
];

/// Malformed or dialect-boundary character-class items.
const ADVERSARIAL_CLASS_ITEMS: &[&str] = &[
    "a-b-c",
    "a-\\d",
    "\\d-z",
    "a-[:alpha:]",
    "[:alpha:]-z",
    "\\400",
    "\\x{D800}",
    "\\x{D900}-\\x{D800}",
    "\\x{110000}",
    "\\u0041",
    "\\b",
    "\\B",
    "\\A",
    "\\z",
    "\\Z",
    "\\☃",
    "[:foo:]",
    "\\p{Cs}",
    "\\p{^Cs}",
    "\\P{Cs}",
    "\\P{^Cs}",
    "\\p{Surrogate}",
    "\\P{^Surrogate}",
];

/// Valid Go escapes (heavily exercises `\d`/`\w`/`\s`/`\b`/`\B`, octal, hex, properties, and `\Q...\E`).
const VALID_ESCAPES: &[&str] = &[
    "\\d",
    "\\D",
    "\\s",
    "\\S",
    "\\w",
    "\\W",
    "\\b",
    "\\B",
    "\\A",
    "\\z",
    "\\a",
    "\\f",
    "\\n",
    "\\r",
    "\\t",
    "\\v",
    "\\<",
    "\\>",
    "\\{",
    "\\}",
    "\\[",
    "\\]",
    "\\.",
    "\\*",
    "\\+",
    "\\?",
    "\\\\",
    "\\0",
    "\\00",
    "\\012",
    "\\141",
    "\\377",
    "\\x00",
    "\\x41",
    "\\x{61}",
    "\\x{000061}",
    "\\x{D7FF}",
    "\\x{E000}",
    "\\x{10FFFF}",
    "\\pL",
    "\\PL",
    "\\p{Lu}",
    "\\p{^Lu}",
    "\\P{Lu}",
    "\\P{^Lu}",
    "\\p{ASCII}",
    "\\p{^ASCII}",
    "\\P{ASCII}",
    "\\P{^ASCII}",
    "\\p{Any}",
    "\\p{^Any}",
    "\\P{Any}",
    "\\P{^Any}",
    "\\p{Assigned}",
    "\\p{^Assigned}",
    "\\P{^Assigned}",
    "\\p{__upper case-let ter}",
    "\\p{Latin}",
    "\\Q\\E",
    "\\Qabc\\E",
    "\\Q[a-z]*+\\E",
    "\\Q\\\\E",
    "\\Q\\\\\\E",
];

/// Malformed or non-Go escapes for syntax-rejection and boundary testing.
const ADVERSARIAL_ESCAPES: &[&str] = &[
    "\\Z",
    "\\400",
    "\\777",
    "\\8",
    "\\9",
    "\\1",
    "\\C",
    "\\G",
    "\\k<x>",
    "\\x",
    "\\x1",
    "\\x{}",
    "\\x{D800}",
    "\\x{DFFF}",
    "\\x{110000}",
    "\\x{FFFFFFFF}",
    "\\u0041",
    "\\U00000041",
    "\\☃",
    "\\p",
    "\\p{",
    "\\p{}",
    "\\p{^}",
    "\\p{Cs}",
    "\\p{^Cs}",
    "\\P{Cs}",
    "\\P{^Cs}",
    "\\p{Surrogate}",
    "\\p{^Surrogate}",
    "\\P{Surrogate}",
    "\\P{^Surrogate}",
    "\\p{Garay}",
    "\\Qend[",
    "\\",
];

const VALID_FLAG_DIRECTIVES: &[&str] = &[
    "(?i)", "(?-i)", "(?m)", "(?-m)", "(?s)", "(?-s)", "(?U)", "(?-U)", "(?imsU)", "(?-imsU)", "(?i-m)", "(?i-i)",
];

const ADVERSARIAL_FLAG_DIRECTIVES: &[&str] = &[
    "(?ii)", "(?--i)", "(?-)", "(?i-)", "(?-i-m)", "(?x)", "(?u)", "(?R)", "(?)",
];

const VALID_SCOPED_FLAGS: &[&str] = &["i", "-i", "m", "-m", "s", "-s", "U", "-U", "im", "i-s", "sU", "i-i"];

const ADVERSARIAL_SCOPED_FLAGS: &[&str] = &["x", "u", "R", "-", "i-", "-i-m", "ii", "--i"];

const VALID_GROUP_NAMES: &[&str] = &["x", "y", "a_1", "1", "01", "1W", "0", "foo", "999999999", "1000000000"];

const ADVERSARIAL_GROUP_NAMES: &[&str] = &["", "a-b", "é", "1 2"];

/// Small valid quantifiers that keep NFA compilation fast.
const VALID_QUANTIFIERS: &[&str] = &[
    "*", "+", "?", "*?", "+?", "??", "{0}", "{0,0}", "{0,1}", "{1}", "{1,2}", "{2}", "{3}", "{0,}", "{1,}", "{0}?",
    "{0,0}?", "{1,2}?", "{01}", "{1,02}",
];

/// Large, nested-product, or invalid quantifiers for limit and syntax testing.
const ADVERSARIAL_QUANTIFIERS: &[&str] = &[
    "{,2}",
    "{2,1}",
    "{10}",
    "{31}",
    "{32}",
    "{33}",
    "{100}",
    "{1000}",
    "{1001}",
    "{0,1000}",
    "{0,1001}",
    "{1000,999}",
    "{1001,1000}",
    "{99999999999999999999}",
    "{1,2}+",
    "*+",
    "++",
    "?+",
    "{a}",
    "{1,2",
];

const REPL_TOKENS: &[&str] = &[
    "$$",
    "$0",
    "$1",
    "$2",
    "$3",
    "$01",
    "$00",
    "${0}",
    "${1}",
    "${2}",
    "${01}",
    "$999999999",
    "${999999999}",
    "$1000000000",
    "${1000000000}",
    "$x",
    "${x}",
    "$y",
    "$1W",
    "${1}W",
    "$1x",
    "${1}x",
    "$é",
    "$1²",
    "$1\u{0661}",
    "${1}\u{0661}",
    "${}",
    "${ 1}",
    "${a-b}",
    "${1",
    "$",
    "$-",
    "|",
    "X",
    "",
];

/// Maximum number of terms emitted in a single structured pattern.
const MAX_TERMS: usize = 24;

/// Returns true when `pattern` contains Go's `\B`.
///
/// `go_regex` emits Go's `\B` as `(?-u:\B)`. A bug in the `regex` crate makes `is_match` return false when an empty
/// `(?-u:\B)` match splits a multi-byte character before a real match ends, although `find` finds that match. Go
/// correctly reports a match. The bug doesn't affect matches, captures, or replacements, so the fuzz targets skip
/// only their `is_match` checks for these patterns. Remove this skip when
/// <https://github.com/rust-lang/regex/issues/1425> is fixed.
pub fn has_not_word_boundary(pattern: &str) -> bool {
    pattern.contains(r"\B")
}

/// Generated fuzz input containing a Go pattern, haystack, and replacement template.
#[derive(Debug)]
pub struct FuzzCase {
    pub pattern: String,
    pub input: String,
    pub replacement: String,
}

impl<'a> Arbitrary<'a> for FuzzCase {
    fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
        let mode: u8 = u.arbitrary()?;
        if mode % 8 < 2 {
            let mut pattern = String::arbitrary(u)?;
            let mut input = String::arbitrary(u)?;
            let mut replacement = String::arbitrary(u)?;
            truncate_utf8(&mut pattern, 256);
            truncate_utf8(&mut input, 256);
            truncate_utf8(&mut replacement, 128);
            return Ok(Self {
                pattern,
                input,
                replacement,
            });
        }

        // Split structured generation into valid-biased (37.5%) and adversarial (37.5%) modes so valid patterns
        // frequently compile, reach AST normalization, match haystacks, and exercise replacement expansion.
        let adversarial = mode % 8 >= 5;

        // Reserve a small portion of entropy for `input` and `replacement` so deep patterns cannot starve them.
        let repl_parts = if u.is_empty() {
            0
        } else {
            usize::from(u.int_in_range(0u8..=4)?)
        };
        let mut replacement = String::with_capacity(24);
        for _ in 0..repl_parts {
            if u.is_empty() {
                break;
            }
            replacement.push_str(u.choose(REPL_TOKENS)?);
        }

        let input_len = if u.is_empty() {
            0
        } else {
            usize::from(u.int_in_range(0u8..=24)?)
        };
        let mut input = String::with_capacity(input_len);
        for _ in 0..input_len {
            if u.is_empty() {
                break;
            }
            input.push(*u.choose(LITERALS)?);
        }

        let mut pattern = String::with_capacity(64);
        let mut budget = MAX_TERMS;
        gen_expr(u, &mut pattern, 0, adversarial, &mut budget)?;

        Ok(Self {
            pattern,
            input,
            replacement,
        })
    }
}

fn truncate_utf8(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
}

fn gen_expr(
    u: &mut Unstructured<'_>, out: &mut String, depth: u8, adversarial: bool, budget: &mut usize,
) -> arbitrary::Result<()> {
    if u.is_empty() || *budget == 0 {
        return Ok(());
    }
    let branches = if depth >= 3 { 1 } else { u.int_in_range(1u8..=3)? };
    for b in 0..branches {
        if b > 0 {
            if u.is_empty() || *budget == 0 {
                break;
            }
            out.push('|');
        }
        let terms = if depth >= 3 {
            u.int_in_range(0u8..=2)?
        } else {
            u.int_in_range(0u8..=4)?
        };
        for _ in 0..terms {
            if u.is_empty() || *budget == 0 {
                break;
            }
            gen_term(u, out, depth, adversarial, budget)?;
        }
    }
    Ok(())
}

fn gen_term(
    u: &mut Unstructured<'_>, out: &mut String, depth: u8, adversarial: bool, budget: &mut usize,
) -> arbitrary::Result<()> {
    if u.is_empty() || *budget == 0 {
        return Ok(());
    }
    *budget -= 1;

    let kind = u.int_in_range(0u8..=9)?;
    let mut quantifiable = true;
    match kind {
        0 => {
            let ch = *u.choose(LITERALS)?;
            if !adversarial
                && matches!(
                    ch,
                    '.' | '*' | '+' | '?' | '[' | ']' | '(' | ')' | '{' | '}' | '|' | '^' | '$' | '\\'
                )
            {
                out.push('\\');
            }
            out.push(ch);
        }
        1 => {
            out.push_str(u.choose(&["^", "$", ".", "\\b", "\\B", "\\A", "\\z"])?);
        }
        2 => {
            if adversarial && u.int_in_range(0u8..=1)? == 1 {
                out.push_str(u.choose(ADVERSARIAL_ESCAPES)?);
            } else {
                out.push_str(u.choose(VALID_ESCAPES)?);
            }
        }
        3 => {
            quantifiable = false;
            if adversarial && u.int_in_range(0u8..=1)? == 1 {
                out.push_str(u.choose(ADVERSARIAL_FLAG_DIRECTIVES)?);
            } else {
                out.push_str(u.choose(VALID_FLAG_DIRECTIVES)?);
            }
        }
        4 => {
            out.push('[');
            if !u.is_empty() && bool::arbitrary(u)? {
                out.push('^');
            }
            let count = if u.is_empty() { 1 } else { u.int_in_range(1u8..=4)? };
            for _ in 0..count {
                if u.is_empty() {
                    break;
                }
                if adversarial && u.int_in_range(0u8..=2)? == 2 {
                    out.push_str(u.choose(ADVERSARIAL_CLASS_ITEMS)?);
                } else {
                    out.push_str(u.choose(VALID_CLASS_ITEMS)?);
                }
            }
            out.push(']');
        }
        5..=8 if depth < 3 => {
            let group_kind = if adversarial {
                u.int_in_range(0u8..=10)?
            } else {
                u.int_in_range(0u8..=4)?
            };
            match group_kind {
                0 => out.push('('),
                1 => out.push_str("(?:"),
                2 => {
                    let flags = u.choose(VALID_SCOPED_FLAGS)?;
                    out.push_str("(?");
                    out.push_str(flags);
                    out.push(':');
                }
                3 | 4 => {
                    let name = if adversarial && u.int_in_range(0u8..=2)? == 2 {
                        u.choose(ADVERSARIAL_GROUP_NAMES)?
                    } else {
                        u.choose(VALID_GROUP_NAMES)?
                    };
                    out.push_str("(?P<");
                    out.push_str(name);
                    out.push('>');
                }
                5 => {
                    let name = u.choose(VALID_GROUP_NAMES)?;
                    out.push_str("(?<");
                    out.push_str(name);
                    out.push('>');
                }
                6 => {
                    let flags = u.choose(ADVERSARIAL_SCOPED_FLAGS)?;
                    out.push_str("(?");
                    out.push_str(flags);
                    out.push(':');
                }
                7 => {
                    out.push_str(u.choose(&["(?=", "(?!", "(?<=", "(?<!", "(?>", "(?#"])?);
                }
                8 => {
                    out.push_str("(?P=x)");
                    return Ok(());
                }
                _ => out.push('('),
            }
            gen_expr(u, out, depth + 1, adversarial, budget)?;
            out.push(')');
        }
        _ => {
            out.push(*u.choose(&['a', 'b', 'c', '0', '_'])?);
        }
    }

    if !u.is_empty() && (quantifiable || adversarial) && u.int_in_range(0u8..=2)? == 2 {
        if adversarial && u.int_in_range(0u8..=1)? == 1 {
            out.push_str(u.choose(ADVERSARIAL_QUANTIFIERS)?);
        } else {
            out.push_str(u.choose(VALID_QUANTIFIERS)?);
        }
        if adversarial && !u.is_empty() && u.int_in_range(0u8..=3)? == 3 {
            out.push_str(u.choose(&["\\Q\\E", "(?i)", "(?-i)", "(?U)", "(?-U)", "(?m)", "(?)"])?);
            if !u.is_empty() && u.int_in_range(0u8..=1)? == 1 {
                out.push_str(u.choose(VALID_QUANTIFIERS)?);
            }
        }
    }

    Ok(())
}
