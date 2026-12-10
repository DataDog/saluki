//! Structure-aware Go regular expression generator shared by `go-regex` fuzz targets.

use arbitrary::{Arbitrary, Unstructured};

#[cfg(feature = "go-oracle")]
pub mod oracle;

const LITERALS: &[char] = &[
    'a', 'b', 'c', 'k', 'K', 's', 'S', 'A', 'B', '0', '1', '_', '-', ' ', '\t', '\n', '\r', '\x0b', '\x0c', '\x00',
    '.', '*', '+', '?', '[', ']', '(', ')', '{', '}', '|', '^', '$', '\\', '<', '>', '/', ':', 'é', 'É', 'K', 'ſ', 'İ',
    'ı', 'ß', '中', '😀', '\u{0661}', '\u{00a0}',
];

const CLASS_ITEMS: &[&str] = &[
    "a",
    "b",
    "A",
    "k",
    "s",
    "0",
    "-",
    "]",
    "[",
    "^",
    "\\]",
    "\\-",
    "\\\\",
    "\\d",
    "\\D",
    "\\s",
    "\\S",
    "\\w",
    "\\W",
    "a-z",
    "A-Z",
    "0-9",
    "a-b-c",
    "a-\\d",
    "\\d-z",
    "a-[:alpha:]",
    "[:alpha:]-z",
    "\\0",
    "\\012-\\141",
    "\\400",
    "\\x41",
    "\\x{61}",
    "\\x{D800}",
    "\\x{D900}-\\x{D800}",
    "\\x{D7FF}-\\x{E000}",
    "\\x{10FFFF}",
    "\\x{110000}",
    "[:alpha:]",
    "[:alnum:]",
    "[:^alnum:]",
    "[:lower:]",
    "[:^lower:]",
    "[:upper:]",
    "[:^upper:]",
    "[:digit:]",
    "[:space:]",
    "[:word:]",
    "[:ascii:]",
    "[:^ascii:]",
    "[:blank:]",
    "[:cntrl:]",
    "[:^cntrl:]",
    "[:graph:]",
    "[:print:]",
    "[:punct:]",
    "[:xdigit:]",
    "[:foo:]",
    "\\p{Lu}",
    "\\p{^Lu}",
    "\\P{Lu}",
    "\\P{^Lu}",
    "\\p{ASCII}",
    "\\p{^ASCII}",
    "\\P{ASCII}",
    "\\P{^ASCII}",
    "\\p{Cs}",
    "\\p{^Cs}",
    "\\P{Cs}",
    "\\P{^Cs}",
    "\\p{Surrogate}",
    "\\P{^Surrogate}",
    "\\p{Any}",
    "\\p{^Any}",
    "\\P{^Any}",
];

const ESCAPES: &[&str] = &[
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
    "\\Z",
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
    "\\400",
    "\\777",
    "\\8",
    "\\9",
    "\\1",
    "\\x",
    "\\x1",
    "\\x00",
    "\\x41",
    "\\x{}",
    "\\x{61}",
    "\\x{000061}",
    "\\x{D800}",
    "\\x{DFFF}",
    "\\x{10FFFF}",
    "\\x{110000}",
    "\\x{FFFFFFFF}",
    "\\u0041",
    "\\pL",
    "\\PL",
    "\\p",
    "\\p{",
    "\\p{}",
    "\\p{^}",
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
    "\\p{Cs}",
    "\\p{^Cs}",
    "\\P{Cs}",
    "\\P{^Cs}",
    "\\p{Surrogate}",
    "\\p{^Surrogate}",
    "\\P{Surrogate}",
    "\\P{^Surrogate}",
    "\\p{__upper case-let ter}",
    "\\p{Latin}",
    "\\p{Garay}",
    "\\Q\\E",
    "\\Qabc\\E",
    "\\Q[a-z]*+\\E",
    "\\Q\\\\E",
    "\\Q\\\\\\E",
    "\\Qend[",
];

const FLAG_DIRECTIVES: &[&str] = &[
    "(?i)", "(?-i)", "(?m)", "(?-m)", "(?s)", "(?-s)", "(?U)", "(?-U)", "(?imsU)", "(?-imsU)", "(?i-m)", "(?i-i)",
    "(?ii)", "(?--i)", "(?x)", "(?u)", "(?R)", "(?)",
];

const GROUP_NAMES: &[&str] = &["x", "y", "a_1", "1", "01", "1W", "0", "foo", "", "a-b"];

const QUANTIFIERS: &[&str] = &[
    "*",
    "+",
    "?",
    "*?",
    "+?",
    "??",
    "{0}",
    "{0,0}",
    "{0,1}",
    "{1}",
    "{1,2}",
    "{0,}",
    "{1,}",
    "{0}?",
    "{1,2}?",
    "{01}",
    "{1,02}",
    "{,2}",
    "{2,1}",
    "{1000}",
    "{1001}",
    "{0,1000}",
    "{0,1001}",
    "{1000,999}",
    "{1001,1000}",
    "{99999999999999999999}",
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
        if mode.is_multiple_of(4) {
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

        let mut pattern = String::with_capacity(64);
        gen_expr(u, &mut pattern, 0)?;

        let input_len = usize::from(u.int_in_range(0u8..=40)?);
        let mut input = String::with_capacity(input_len);
        for _ in 0..input_len {
            let ch = *u.choose(LITERALS)?;
            input.push(ch);
        }

        let repl_parts = usize::from(u.int_in_range(0u8..=6)?);
        let mut replacement = String::with_capacity(32);
        for _ in 0..repl_parts {
            replacement.push_str(u.choose(REPL_TOKENS)?);
        }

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

fn gen_expr(u: &mut Unstructured<'_>, out: &mut String, depth: u8) -> arbitrary::Result<()> {
    let branches = if depth >= 4 { 1 } else { u.int_in_range(1u8..=3)? };
    for b in 0..branches {
        if b > 0 {
            out.push('|');
        }
        let terms = if depth >= 4 {
            u.int_in_range(0u8..=2)?
        } else {
            u.int_in_range(0u8..=4)?
        };
        for _ in 0..terms {
            gen_term(u, out, depth)?;
        }
    }
    Ok(())
}

fn gen_term(u: &mut Unstructured<'_>, out: &mut String, depth: u8) -> arbitrary::Result<()> {
    let kind = u.int_in_range(0u8..=9)?;
    match kind {
        0 => {
            let ch = *u.choose(LITERALS)?;
            out.push(ch);
        }
        1 => {
            out.push_str(u.choose(&["^", "$", "."])?);
        }
        2 => {
            out.push_str(u.choose(ESCAPES)?);
        }
        3 => {
            out.push_str(u.choose(FLAG_DIRECTIVES)?);
        }
        4 => {
            out.push('[');
            if bool::arbitrary(u)? {
                out.push('^');
            }
            let count = u.int_in_range(1u8..=4)?;
            for _ in 0..count {
                out.push_str(u.choose(CLASS_ITEMS)?);
            }
            out.push(']');
        }
        5..=8 if depth < 4 => {
            match u.int_in_range(0u8..=6)? {
                0 => out.push('('),
                1 => out.push_str("(?:"),
                2 => {
                    let flags = u.choose(&["i", "-i", "m", "-m", "s", "-s", "U", "-U", "im", "i-s", "sU", "i-i"])?;
                    out.push_str("(?");
                    out.push_str(flags);
                    out.push(':');
                }
                3 => {
                    let name = u.choose(GROUP_NAMES)?;
                    out.push_str("(?P<");
                    out.push_str(name);
                    out.push('>');
                }
                4 => {
                    let name = u.choose(GROUP_NAMES)?;
                    out.push_str("(?<");
                    out.push_str(name);
                    out.push('>');
                }
                5 => {
                    out.push_str("(?P=x)");
                    return Ok(());
                }
                _ => out.push('('),
            }
            gen_expr(u, out, depth + 1)?;
            out.push(')');
        }
        _ => {
            out.push(*u.choose(&['a', 'b', 'c', '0', '_'])?);
        }
    }

    if u.int_in_range(0u8..=2)? == 0 {
        out.push_str(u.choose(QUANTIFIERS)?);
        if u.int_in_range(0u8..=3)? == 0 {
            out.push_str(u.choose(&["\\Q\\E", "(?i)", "(?-i)", "(?U)", "(?-U)", "(?m)", "(?)"])?);
            if u.int_in_range(0u8..=1)? == 0 {
                out.push_str(u.choose(QUANTIFIERS)?);
            }
        }
    }

    Ok(())
}
