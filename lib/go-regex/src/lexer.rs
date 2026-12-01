//! Bounded lexical frontend for Go's `regexp/syntax` dialect.
//!
//! Translates Go flat character classes, escapes, quoted literals, flag groups, capture group names, and literal
//! braces into input accepted by `regex-syntax`, while rejecting Rust-only and invalid Go syntax.

use std::collections::HashSet;
use std::ops::Range;

use crate::{error, Error, ErrorKind, Limits};

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

const POSIX_CLASSES: &[&str] = &[
    "alnum", "alpha", "ascii", "blank", "cntrl", "digit", "graph", "lower", "print", "punct", "space", "upper", "word",
    "xdigit",
];

/// Result of lexical preparation: translated pattern text and Go's 1-based capture name table.
pub(crate) struct Prepared {
    pub(crate) pattern: String,
    pub(crate) subexp_names: Box<[String]>,
}

/// Tracks whether the immediately preceding token was a repetition operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrevToken {
    /// Any ordinary atom, group start, alternation, separator, or start of pattern.
    Other,
    /// A repetition operator (including an optional lazy `?` suffix).
    Repetition,
}

/// Per-group lexical state used to mirror Go's quantifier and bare-flag semantics.
#[derive(Clone, Copy, Debug)]
struct Scope {
    /// Whether the current alternation branch has a repeatable operand on the stack.
    has_atom: bool,
    /// Go's active ungreedy (`U`) flag in this scope (including buffered bare flag directives).
    ungreedy: bool,
    /// The ungreedy (`U`) flag active in the already-emitted output for this scope.
    emitted_ungreedy: bool,
}

/// A bare flag directive such as `(?i)` buffered until the next non-quantifier token.
#[derive(Clone, Copy, Debug)]
struct PendingFlag {
    bytes: [u8; 8],
    len: u8,
    start: usize,
    end: usize,
}

/// Output sink for the lexer.
///
/// The happy path uses `Emit` with a single pre-allocated `String` and no source-map table. When downstream AST
/// parsing or validation fails, `MapSpan` replays the same lexer without emitting output to map a prepared-pattern
/// byte span back to original UTF-8 char boundaries.
enum Sink {
    Emit(String),
    MapSpan {
        emitted: usize,
        query_start: usize,
        query_end: usize,
        orig_start: Option<usize>,
        orig_end: Option<usize>,
    },
}

impl Sink {
    #[allow(clippy::too_many_arguments)]
    fn record_map_span(
        emitted: &mut usize, query_start: usize, query_end: usize, orig_start: &mut Option<usize>,
        orig_end: &mut Option<usize>, len: usize, at: usize, end: usize,
    ) {
        if len == 0 {
            return;
        }
        let next = *emitted + len;
        if orig_start.is_none() && query_start >= *emitted && query_start < next {
            *orig_start = Some(at);
        }
        if query_start < query_end {
            let last_byte = query_end - 1;
            if last_byte >= *emitted && last_byte < next {
                *orig_end = Some(end);
            }
        } else if orig_end.is_none() && query_end >= *emitted && query_end < next {
            *orig_end = Some(at);
        }
        *emitted = next;
    }

    fn push_str(&mut self, text: &str, at: usize, end: usize, limit: usize) -> Result<(), Error> {
        match self {
            Self::Emit(buf) => {
                if buf.len() + text.len() > limit {
                    return Err(error(
                        ErrorKind::ResourceLimit,
                        "emitted pattern exceeds byte limit",
                        at,
                        end,
                    ));
                }
                buf.push_str(text);
            }
            Self::MapSpan {
                emitted,
                query_start,
                query_end,
                orig_start,
                orig_end,
            } => {
                Self::record_map_span(
                    emitted,
                    *query_start,
                    *query_end,
                    orig_start,
                    orig_end,
                    text.len(),
                    at,
                    end,
                );
            }
        }
        Ok(())
    }

    fn push_ascii(&mut self, bytes: &[u8], at: usize, end: usize, limit: usize) -> Result<(), Error> {
        debug_assert!(bytes.is_ascii());
        match self {
            Self::Emit(buf) => {
                if buf.len() + bytes.len() > limit {
                    return Err(error(
                        ErrorKind::ResourceLimit,
                        "emitted pattern exceeds byte limit",
                        at,
                        end,
                    ));
                }
                for &byte in bytes {
                    buf.push(byte as char);
                }
            }
            Self::MapSpan {
                emitted,
                query_start,
                query_end,
                orig_start,
                orig_end,
            } => {
                Self::record_map_span(
                    emitted,
                    *query_start,
                    *query_end,
                    orig_start,
                    orig_end,
                    bytes.len(),
                    at,
                    end,
                );
            }
        }
        Ok(())
    }
}

/// Lexical translator from Go's regular expression syntax to `regex-syntax` input.
struct Lexer<'a> {
    src: &'a str,
    pos: usize,
    sink: Sink,
    limits: Limits,
    subexp_names: Vec<String>,
    seen_rust_names: HashSet<&'a str>,
    scopes: Vec<Scope>,
    pending_flags: Vec<PendingFlag>,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str, sink: Sink, limits: Limits) -> Self {
        let subexp_names = match sink {
            Sink::Emit(_) => vec![String::new()],
            Sink::MapSpan { .. } => Vec::new(),
        };
        Self {
            src,
            pos: 0,
            sink,
            limits,
            subexp_names,
            seen_rust_names: HashSet::new(),
            scopes: vec![Scope {
                has_atom: false,
                ungreedy: false,
                emitted_ungreedy: false,
            }],
            pending_flags: Vec::new(),
        }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn take(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn current_scope(&self) -> Scope {
        *self.scopes.last().expect("scope stack always has root")
    }

    fn current_scope_mut(&mut self) -> &mut Scope {
        self.scopes.last_mut().expect("scope stack always has root")
    }

    fn fail(&self, message: &str, at: usize) -> Error {
        let end = if self.pos > at {
            self.pos
        } else {
            self.src[at..]
                .chars()
                .next()
                .map_or(self.src.len(), |ch| at + ch.len_utf8())
        };
        error(ErrorKind::InvalidSyntax, message, at, end)
    }

    fn emit_str(&mut self, text: &str, at: usize) -> Result<(), Error> {
        self.sink
            .push_str(text, at, self.pos.max(at), self.limits.emitted_bytes)
    }

    fn emit_str_span(&mut self, text: &str, start: usize, end: usize) -> Result<(), Error> {
        self.sink.push_str(text, start, end, self.limits.emitted_bytes)
    }

    fn emit_ascii(&mut self, bytes: &[u8], at: usize) -> Result<(), Error> {
        self.sink
            .push_ascii(bytes, at, self.pos.max(at), self.limits.emitted_bytes)
    }

    fn emit_ascii_span(&mut self, bytes: &[u8], start: usize, end: usize) -> Result<(), Error> {
        self.sink.push_ascii(bytes, start, end, self.limits.emitted_bytes)
    }

    fn emit_char(&mut self, ch: char, at: usize) -> Result<(), Error> {
        let mut buf = [0u8; 4];
        let encoded = ch.encode_utf8(&mut buf);
        self.emit_str(encoded, at)
    }

    fn flush_pending_flags(&mut self) -> Result<(), Error> {
        if self.pending_flags.is_empty() {
            return Ok(());
        }
        for i in 0..self.pending_flags.len() {
            let flag = self.pending_flags[i];
            self.sink.push_ascii(
                &flag.bytes[..usize::from(flag.len)],
                flag.start,
                flag.end,
                self.limits.emitted_bytes,
            )?;
        }
        self.pending_flags.clear();
        let scope = self.current_scope_mut();
        scope.emitted_ungreedy = scope.ungreedy;
        Ok(())
    }

    /// Emits `ch` as a literal using minimal readable escaping.
    ///
    /// Escapes only `regex-syntax` metacharacters (`\<c>`) and control characters (`\xNN` for ASCII controls,
    /// `\x{...}` for non-ASCII controls). Ordinary printable ASCII and non-ASCII characters pass through directly.
    fn emit_literal_span(&mut self, ch: char, start: usize, end: usize) -> Result<(), Error> {
        if regex_syntax::is_meta_character(ch) {
            debug_assert!(ch.is_ascii());
            return self.emit_ascii_span(&[b'\\', ch as u8], start, end);
        }

        if ch.is_control() {
            if ch.is_ascii() {
                let byte = ch as u8;
                let buf = [
                    b'\\',
                    b'x',
                    HEX_UPPER[(byte >> 4) as usize],
                    HEX_UPPER[(byte & 0x0F) as usize],
                ];
                return self.emit_ascii_span(&buf, start, end);
            }

            let mut code = ch as u32;
            let mut digits = [0u8; 6];
            let mut count = 0;
            while code > 0 {
                digits[count] = HEX_UPPER[(code & 0x0F) as usize];
                code >>= 4;
                count += 1;
            }
            let mut buf = [0u8; 10];
            buf[0] = b'\\';
            buf[1] = b'x';
            buf[2] = b'{';
            for i in 0..count {
                buf[3 + i] = digits[count - 1 - i];
            }
            buf[3 + count] = b'}';
            return self.emit_ascii_span(&buf[..4 + count], start, end);
        }

        let mut buf = [0u8; 4];
        let encoded = ch.encode_utf8(&mut buf);
        self.emit_str_span(encoded, start, end)
    }

    fn emit_literal(&mut self, ch: char, at: usize) -> Result<(), Error> {
        self.emit_literal_span(ch, at, self.pos.max(at))
    }

    /// Scans an escape sequence starting at `\`.
    ///
    /// Returns `Some(code_point)` when the escape resolves to a single Unicode code point (including Go surrogate
    /// escapes `0xD800..=0xDFFF`) that can serve as a range endpoint inside a character class, or `None` for class
    /// shorthands, Unicode properties, and assertions.
    fn scan_escape(&mut self, in_class: bool, emit_scalar: bool) -> Result<Option<u32>, Error> {
        let at = self.pos;
        self.take();
        let ch = self.take().ok_or_else(|| self.fail("trailing backslash", at))?;

        match ch {
            'd' | 'D' | 's' | 'S' | 'w' | 'W' => {
                self.emit_ascii(&[b'\\', ch as u8], at)?;
                return Ok(None);
            }
            'p' | 'P' => {
                let mut negated = ch == 'P';
                let mut single_buf = [0u8; 4];
                let raw_name = if self.peek() == Some('{') {
                    self.take();
                    let name_start = self.pos;
                    while let Some(next) = self.peek() {
                        if next == '}' {
                            break;
                        }
                        self.take();
                    }
                    let name_end = self.pos;
                    if self.take() != Some('}') {
                        return Err(self.fail("unclosed Unicode property escape", at));
                    }
                    let raw = &self.src[name_start..name_end];
                    if let Some(stripped) = raw.strip_prefix('^') {
                        negated = !negated;
                        stripped
                    } else {
                        raw
                    }
                } else {
                    let single = self
                        .take()
                        .ok_or_else(|| self.fail("missing Unicode property name", at))?;
                    single.encode_utf8(&mut single_buf)
                };

                let Some(canonical) = crate::properties::lookup(raw_name) else {
                    return Err(self.fail("invalid Go Unicode property", at));
                };

                // Surrogates (Cs) cannot exist in valid UTF-8 and are absent from regex-syntax's tables.
                let (emitted_name, emitted_negated) = if canonical == "Cs" {
                    ("Any", !negated)
                } else {
                    (canonical, negated)
                };
                self.emit_str(if emitted_negated { "\\P{" } else { "\\p{" }, at)?;
                self.emit_str(emitted_name, at)?;
                self.emit_str("}", at)?;
                return Ok(None);
            }
            'A' | 'z' | 'b' | 'B' if !in_class => {
                self.emit_ascii(&[b'\\', ch as u8], at)?;
                return Ok(None);
            }
            _ => {}
        }

        let code = match ch {
            'a' => 0x07,
            'f' => 0x0c,
            't' => 0x09,
            'n' => 0x0a,
            'r' => 0x0d,
            'v' => 0x0b,
            'x' => {
                let hex = if self.peek() == Some('{') {
                    self.take();
                    let hex_start = self.pos;
                    while let Some(next) = self.peek() {
                        if next == '}' {
                            break;
                        }
                        self.take();
                    }
                    let hex_end = self.pos;
                    if self.take() != Some('}') {
                        return Err(self.fail("unclosed hex escape", at));
                    }
                    &self.src[hex_start..hex_end]
                } else {
                    let hex_start = self.pos;
                    for _ in 0..2 {
                        self.take().ok_or_else(|| self.fail("incomplete hex escape", at))?;
                    }
                    &self.src[hex_start..self.pos]
                };

                if hex.is_empty() {
                    return Err(self.fail("invalid hex escape", at));
                }
                let mut value = 0u32;
                for byte in hex.bytes() {
                    let digit = match byte {
                        b'0'..=b'9' => u32::from(byte - b'0'),
                        b'a'..=b'f' => u32::from(byte - b'a' + 10),
                        b'A'..=b'F' => u32::from(byte - b'A' + 10),
                        _ => return Err(self.fail("invalid hex escape", at)),
                    };
                    value = value * 16 + digit;
                    if value > 0x10_FFFF {
                        return Err(self.fail("hex escape overflow", at));
                    }
                }
                value
            }
            '0'..='7' => {
                let mut value = u32::from(ch as u8 - b'0');
                let mut digits = 1u8;
                for _ in 0..2 {
                    if let Some(digit @ '0'..='7') = self.peek() {
                        self.take();
                        value = value * 8 + u32::from(digit as u8 - b'0');
                        digits += 1;
                    } else {
                        break;
                    }
                }
                if ch != '0' && digits == 1 {
                    return Err(self.fail("single nonzero octal digit is invalid in Go", at));
                }
                value
            }
            _ if ch.is_alphanumeric() || !ch.is_ascii() => {
                return Err(self.fail("invalid Go escape sequence", at));
            }
            _ => ch as u32,
        };

        if emit_scalar {
            if let Some(scalar) = char::from_u32(code) {
                self.emit_literal(scalar, at)?;
            } else {
                // Go accepts surrogate hex escapes (0xD800..=0xDFFF), which can never match any UTF-8 character.
                self.emit_str("\\P{Any}", at)?;
            }
        }
        Ok(Some(code))
    }

    fn scan_class_char(&mut self) -> Result<(u32, usize, usize), Error> {
        let at = self.pos;
        if self.peek() == Some('\\') {
            let code = self
                .scan_escape(true, false)?
                .ok_or_else(|| self.fail("character class shorthand cannot be a range endpoint", at))?;
            Ok((code, at, self.pos))
        } else {
            let ch = self.take().ok_or_else(|| self.fail("unclosed character class", at))?;
            Ok((ch as u32, at, self.pos))
        }
    }

    /// Emits `lo..=hi` inside a character class, splitting around Unicode surrogates (`0xD800..=0xDFFF`).
    ///
    /// Returns `true` if at least one non-surrogate scalar was emitted.
    fn emit_class_range(&mut self, lo: u32, hi: u32, start: usize, end: usize) -> Result<bool, Error> {
        let mut emitted = false;
        if lo < 0xD800 {
            let c_lo = char::from_u32(lo).expect("below surrogate range");
            let c_hi = char::from_u32(hi.min(0xD7FF)).expect("below surrogate range");
            self.emit_literal_span(c_lo, start, end)?;
            if c_lo != c_hi {
                self.emit_ascii_span(b"-", start, end)?;
                self.emit_literal_span(c_hi, start, end)?;
            }
            emitted = true;
        }
        if hi > 0xDFFF {
            let c_lo = char::from_u32(lo.max(0xE000)).expect("above surrogate range");
            let c_hi = char::from_u32(hi).expect("at most 0x10FFFF");
            self.emit_literal_span(c_lo, start, end)?;
            if c_lo != c_hi {
                self.emit_ascii_span(b"-", start, end)?;
                self.emit_literal_span(c_hi, start, end)?;
            }
            emitted = true;
        }
        Ok(emitted)
    }

    /// Scans a flat Go character class starting at `[`.
    fn scan_class(&mut self) -> Result<(), Error> {
        let start = self.pos;
        self.take();
        self.emit_str("[", start)?;

        if self.peek() == Some('^') {
            let at = self.pos;
            self.take();
            self.emit_str("^", at)?;
        }

        let mut first = true;
        let mut emitted_items = false;
        loop {
            let at = self.pos;
            if self.peek().is_none() {
                return Err(self.fail("unclosed character class", start));
            }
            if self.peek() == Some(']') && !first {
                self.take();
                if !emitted_items {
                    self.emit_str_span("\\P{Any}", start, at)?;
                }
                self.emit_str("]", at)?;
                break;
            }
            first = false;

            if self.rest().starts_with("[:") {
                if let Some(rel_end) = self.rest()[2..].find(":]") {
                    let end = self.pos + 2 + rel_end + 2;
                    let name = &self.src[self.pos + 2..end - 2];
                    let bare = name.strip_prefix('^').unwrap_or(name);
                    if !POSIX_CLASSES.contains(&bare) {
                        return Err(self.fail("invalid POSIX character class", at));
                    }
                    let slice = &self.src[self.pos..end];
                    self.pos = end;
                    self.emit_str(slice, at)?;
                    emitted_items = true;
                    continue;
                }
            }

            if self.peek() == Some('\\')
                && self.src[self.pos + 1..]
                    .chars()
                    .next()
                    .is_some_and(|ch| matches!(ch, 'd' | 'D' | 's' | 'S' | 'w' | 'W' | 'p' | 'P'))
            {
                self.scan_escape(true, true)?;
                emitted_items = true;
                continue;
            }

            let (lo, lo_start, lo_end) = self.scan_class_char()?;
            if self.peek() == Some('-') && !self.rest().starts_with("-]") {
                self.take();
                let (hi, _, hi_end) = self.scan_class_char()?;
                if hi < lo {
                    return Err(self.fail("descending character class range", at));
                }
                if self.emit_class_range(lo, hi, lo_start, hi_end)? {
                    emitted_items = true;
                }
            } else if let Some(scalar) = char::from_u32(lo) {
                self.emit_literal_span(scalar, lo_start, lo_end)?;
                emitted_items = true;
            }
        }

        Ok(())
    }

    /// Scans a `\Q...\E` (or unterminated `\Q...`) literal quote sequence.
    ///
    /// Returns `true` if the quoted sequence emitted zero characters.
    fn scan_quoted(&mut self) -> Result<bool, Error> {
        let after_q = &self.src[self.pos + 2..];
        if after_q.is_empty() {
            self.pos += 2;
            return Ok(true);
        }
        if after_q.starts_with("\\E") {
            self.pos += 4;
            return Ok(true);
        }

        self.flush_pending_flags()?;
        self.pos += 2;
        while self.pos < self.src.len() {
            if self.rest().starts_with("\\E") {
                self.pos += 2;
                break;
            }
            let at = self.pos;
            let ch = self.take().expect("pos is before end of src");
            self.emit_literal(ch, at)?;
        }
        Ok(false)
    }

    /// Scans a `(?...` group header or flag directive.
    fn scan_group_header(&mut self) -> Result<(), Error> {
        let at = self.pos;
        let rest = &self.src[at + 2..];

        let named_prefix = rest
            .strip_prefix("P<")
            .map(|after| (4usize, after))
            .or_else(|| rest.strip_prefix('<').map(|after| (3usize, after)));
        if let Some((prefix_len, after_open)) = named_prefix {
            let Some(end) = after_open.find('>') else {
                return Err(self.fail("unterminated capture group name", at));
            };
            let name = &after_open[..end];
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return Err(self.fail("invalid Go capture group name", at));
            }

            self.flush_pending_flags()?;
            let end_pos = at + prefix_len + end + 1;
            self.pos = end_pos;

            if matches!(self.sink, Sink::Emit(_)) {
                self.subexp_names.push(name.to_string());
            }

            let rust_valid_unique = !name.as_bytes()[0].is_ascii_digit() && self.seen_rust_names.insert(name);
            if rust_valid_unique {
                self.emit_str(&self.src[at..end_pos], at)?;
            } else {
                // Emit an unnamed capture so Rust preserves exact capture indices while GoReplacement resolves names
                // from Go's full subexp_names table.
                self.emit_str("(", at)?;
            }

            let parent = self.current_scope();
            self.scopes.push(Scope {
                has_atom: false,
                ungreedy: parent.ungreedy,
                emitted_ungreedy: parent.emitted_ungreedy,
            });
            return Ok(());
        }

        if rest.starts_with(':') {
            self.flush_pending_flags()?;
            self.pos = at + 3;
            self.emit_str("(?:", at)?;
            let parent = self.current_scope();
            self.scopes.push(Scope {
                has_atom: false,
                ungreedy: parent.ungreedy,
                emitted_ungreedy: parent.emitted_ungreedy,
            });
            return Ok(());
        }

        let mut flags = [None; 4];
        let mut enabled = true;
        let mut minus = false;
        let mut terminator = None;

        for (offset, ch) in rest.char_indices() {
            match ch {
                ':' | ')' => {
                    terminator = Some((offset, ch));
                    break;
                }
                '-' => {
                    if minus {
                        return Err(self.fail("repeated flag negation", at));
                    }
                    minus = true;
                    enabled = false;
                }
                'i' => flags[0] = Some(enabled),
                'm' => flags[1] = Some(enabled),
                's' => flags[2] = Some(enabled),
                'U' => flags[3] = Some(enabled),
                _ => return Err(self.fail("invalid Go group or flag", at)),
            }
        }

        let Some((end_offset, term)) = terminator else {
            return Err(self.fail("unterminated flag group", at));
        };
        if minus && !flags.contains(&Some(false)) {
            return Err(self.fail("missing flag after negation", at));
        }

        self.pos = at + 2 + end_offset + 1;

        let mut buf = [0u8; 8];
        buf[0] = b'(';
        buf[1] = b'?';
        let mut len = 2;
        const FLAG_BYTES: [u8; 4] = [b'i', b'm', b's', b'U'];

        for (&flag, &byte) in flags.iter().zip(&FLAG_BYTES) {
            if flag == Some(true) {
                buf[len] = byte;
                len += 1;
            }
        }
        if flags.contains(&Some(false)) {
            buf[len] = b'-';
            len += 1;
            for (&flag, &byte) in flags.iter().zip(&FLAG_BYTES) {
                if flag == Some(false) {
                    buf[len] = byte;
                    len += 1;
                }
            }
        }

        if term == ':' {
            self.flush_pending_flags()?;
            buf[len] = b':';
            len += 1;
            self.emit_ascii(&buf[..len], at)?;
            let parent = self.current_scope();
            let child_ungreedy = flags[3].unwrap_or(parent.ungreedy);
            self.scopes.push(Scope {
                has_atom: false,
                ungreedy: child_ungreedy,
                emitted_ungreedy: child_ungreedy,
            });
        } else {
            if let Some(ungreedy) = flags[3] {
                self.current_scope_mut().ungreedy = ungreedy;
            }
            if len > 2 {
                buf[len] = b')';
                len += 1;
                self.pending_flags.push(PendingFlag {
                    bytes: buf,
                    len: u8::try_from(len).expect("flag directive fits in 8 bytes"),
                    start: at,
                    end: self.pos,
                });
            }
        }

        Ok(())
    }

    /// Checks whether `self.src[self.pos..]` starts with a Go counted repetition `{n}`, `{n,}`, or `{n,m}`.
    ///
    /// Leading zeros such as `{01}` or `{1,02}` are not repetitions in Go; returning `None` lets the caller emit
    /// `{` as a literal character instead.
    fn try_parse_repeat(&self) -> Option<usize> {
        let bytes = self.src.as_bytes();
        let mut idx = self.pos + 1;

        let min_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == min_start || (bytes[min_start] == b'0' && idx > min_start + 1) {
            return None;
        }

        if idx < bytes.len() && bytes[idx] == b',' {
            idx += 1;
            let max_start = idx;
            while idx < bytes.len() && bytes[idx].is_ascii_digit() {
                idx += 1;
            }
            if idx > max_start + 1 && bytes[max_start] == b'0' {
                return None;
            }
        }

        if idx < bytes.len() && bytes[idx] == b'}' {
            Some(idx + 1)
        } else {
            None
        }
    }

    fn run(mut self) -> Result<(Sink, Vec<String>), Error> {
        let mut prev = PrevToken::Other;

        while let Some(ch) = self.peek() {
            let at = self.pos;

            if ch == '[' {
                self.flush_pending_flags()?;
                self.scan_class()?;
                self.current_scope_mut().has_atom = true;
                prev = PrevToken::Other;
                continue;
            }

            if ch == '\\' {
                if self.rest().starts_with("\\Q") {
                    let is_empty = self.scan_quoted()?;
                    if !is_empty {
                        self.current_scope_mut().has_atom = true;
                    }
                    prev = PrevToken::Other;
                } else {
                    self.flush_pending_flags()?;
                    self.scan_escape(false, true)?;
                    self.current_scope_mut().has_atom = true;
                    prev = PrevToken::Other;
                }
                continue;
            }

            if ch == '(' {
                if self.rest().starts_with("(?") {
                    self.scan_group_header()?;
                } else {
                    self.flush_pending_flags()?;
                    self.take();
                    if matches!(self.sink, Sink::Emit(_)) {
                        self.subexp_names.push(String::new());
                    }
                    self.emit_str("(", at)?;
                    let parent = self.current_scope();
                    self.scopes.push(Scope {
                        has_atom: false,
                        ungreedy: parent.ungreedy,
                        emitted_ungreedy: parent.emitted_ungreedy,
                    });
                }
                prev = PrevToken::Other;
                continue;
            }

            if ch == ')' {
                self.flush_pending_flags()?;
                self.take();
                self.emit_str(")", at)?;
                if self.scopes.len() > 1 {
                    self.scopes.pop();
                    self.current_scope_mut().has_atom = true;
                }
                prev = PrevToken::Other;
                continue;
            }

            if ch == '|' {
                self.flush_pending_flags()?;
                self.take();
                self.emit_str("|", at)?;
                self.current_scope_mut().has_atom = false;
                prev = PrevToken::Other;
                continue;
            }

            let repeat_end = if ch == '{' { self.try_parse_repeat() } else { None };
            if matches!(ch, '*' | '+' | '?') || repeat_end.is_some() {
                if !self.current_scope().has_atom {
                    let end = repeat_end.unwrap_or(at + 1);
                    return Err(error(
                        ErrorKind::InvalidSyntax,
                        "missing argument to repetition operator",
                        at,
                        end,
                    ));
                }
                if prev == PrevToken::Repetition {
                    return Err(self.fail("nested repetition operator", at));
                }

                let end = repeat_end.unwrap_or(at + 1);
                let token = &self.src[at..end];
                self.pos = end;
                self.emit_str(token, at)?;

                let lazy_at = self.pos;
                let has_lazy_q = if self.peek() == Some('?') {
                    self.take();
                    true
                } else {
                    false
                };

                let scope = self.current_scope();
                let emit_q = has_lazy_q ^ (scope.emitted_ungreedy != scope.ungreedy);
                if emit_q {
                    if has_lazy_q {
                        self.emit_str("?", lazy_at)?;
                    } else {
                        self.emit_str_span("?", at, end)?;
                    }
                }

                prev = PrevToken::Repetition;
                continue;
            }

            self.flush_pending_flags()?;
            prev = PrevToken::Other;
            self.take();
            if ch == '{' {
                self.emit_literal(ch, at)?;
            } else {
                self.emit_char(ch, at)?;
            }
            self.current_scope_mut().has_atom = true;
        }

        self.flush_pending_flags()?;
        Ok((self.sink, self.subexp_names))
    }
}

/// Translates a Go regular expression pattern into input for `regex-syntax`.
pub(crate) fn prepare(pattern: &str, limits: Limits) -> Result<Prepared, Error> {
    if pattern.len() > limits.input_bytes {
        return Err(error(
            ErrorKind::ResourceLimit,
            "input pattern exceeds byte limit",
            0,
            pattern.len(),
        ));
    }

    let lexer = Lexer::new(pattern, Sink::Emit(String::with_capacity(pattern.len())), limits);

    match lexer.run()? {
        (Sink::Emit(text), subexp_names) => Ok(Prepared {
            pattern: text,
            subexp_names: subexp_names.into_boxed_slice(),
        }),
        (Sink::MapSpan { .. }, _) => unreachable!(),
    }
}

/// Maps a byte span in the prepared pattern back to original UTF-8 byte boundaries in `pattern`.
///
/// Called only on AST parse or validation errors so the happy path pays no source-map allocation cost.
pub(crate) fn map_prepared_span(pattern: &str, limits: Limits, span: Range<usize>) -> Range<usize> {
    let lexer = Lexer::new(
        pattern,
        Sink::MapSpan {
            emitted: 0,
            query_start: span.start,
            query_end: span.end,
            orig_start: None,
            orig_end: None,
        },
        limits,
    );

    match lexer.run() {
        Ok((
            Sink::MapSpan {
                orig_start, orig_end, ..
            },
            _,
        )) => {
            let start = orig_start.unwrap_or(pattern.len());
            let end = orig_end.unwrap_or(pattern.len());
            if start <= end {
                start..end
            } else {
                end..start
            }
        }
        Ok((Sink::Emit(_), _)) => unreachable!(),
        Err(_) => 0..pattern.len(),
    }
}
