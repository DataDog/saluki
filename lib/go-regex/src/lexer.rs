//! Single-pass lexical frontend for Go's `regexp/syntax` dialect.
//!
//! Translates Go flat character classes, escapes, quoted literals, flag groups, capture group names, and literal
//! braces into syntax that `regex-syntax` accepts. Rejects Rust-only features and invalid Go syntax.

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

/// Start offset and repetition chain depth of the most recent repeatable atom in a scope.
#[derive(Clone, Copy, Debug)]
struct AtomSpan {
    /// Byte offset in the emitted buffer where this atom begins.
    out_start: usize,
    /// Byte offset in the original pattern where this atom begins.
    src_start: usize,
    /// Number of repetition operators already applied to this atom.
    ///
    /// A plain atom has depth 0. When depth is greater than 0, a separated outer quantifier wraps this atom in
    /// `(?:...)` after checking `limits.nesting`.
    repeat_depth: u32,
}

/// Per-group lexical state used to mirror Go's quantifier and bare-flag semantics.
#[derive(Clone, Copy, Debug)]
struct Scope {
    /// Most recent repeatable operand emitted in the current alternation branch.
    last_atom: Option<AtomSpan>,
    /// Emitted byte offset where this group's opening `(` began.
    group_out_start: usize,
    /// Original byte offset where this group's opening `(` began.
    group_src_start: usize,
    /// Go's active non-greedy (`U`) flag in this scope (including buffered bare flag directives).
    ungreedy: bool,
    /// The non-greedy (`U`) flag active in the already-emitted output for this scope.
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
/// The normal path uses `Emit`, which writes into one pre-allocated `String` and avoids allocating a source map.
/// Separated nested quantifiers record deferred `(?:` offsets in `open_wrappers` and append `)` in O(1), then splice
/// all opens in a single O(N) pass at the end. When downstream AST parsing or validation fails, `MapSpan` replays the
/// lexer to map the prepared-pattern byte span back to original UTF-8 char boundaries.
enum Sink {
    Emit {
        buf: String,
        open_wrappers: Vec<usize>,
    },
    MapSpan {
        spans: Vec<(usize, usize)>,
        open_wrappers: Vec<(usize, (usize, usize))>,
    },
}

impl Sink {
    /// Current length of the un-spliced backing buffer, used as stable insertion offsets for deferred `(?:` opens.
    fn len(&self) -> usize {
        match self {
            Self::Emit { buf, .. } => buf.len(),
            Self::MapSpan { spans, .. } => spans.len(),
        }
    }

    /// Total emitted byte length including pending 3-byte `(?:` wrapper opens.
    fn emitted_len(&self) -> usize {
        match self {
            Self::Emit { buf, open_wrappers } => buf.len().saturating_add(open_wrappers.len().saturating_mul(3)),
            Self::MapSpan { spans, open_wrappers } => spans.len().saturating_add(open_wrappers.len().saturating_mul(3)),
        }
    }

    fn push_str(&mut self, text: &str, at: usize, end: usize, limit: usize) -> Result<(), Error> {
        if self.emitted_len().saturating_add(text.len()) > limit {
            return Err(error(
                ErrorKind::ResourceLimit,
                "emitted pattern exceeds byte limit",
                at,
                end,
            ));
        }
        match self {
            Self::Emit { buf, .. } => buf.push_str(text),
            Self::MapSpan { spans, .. } => spans.resize(spans.len() + text.len(), (at, end)),
        }
        Ok(())
    }

    fn push_ascii(&mut self, bytes: &[u8], at: usize, end: usize, limit: usize) -> Result<(), Error> {
        debug_assert!(bytes.is_ascii());
        if self.emitted_len().saturating_add(bytes.len()) > limit {
            return Err(error(
                ErrorKind::ResourceLimit,
                "emitted pattern exceeds byte limit",
                at,
                end,
            ));
        }
        match self {
            Self::Emit { buf, .. } => {
                for &byte in bytes {
                    buf.push(byte as char);
                }
            }
            Self::MapSpan { spans, .. } => spans.resize(spans.len() + bytes.len(), (at, end)),
        }
        Ok(())
    }

    /// Records a deferred `(?:` open at `out_start` and appends `)` in O(1).
    ///
    /// Wraps a preceding repetition when an empty `\Q\E` or bare flag directive separates two quantifiers, without
    /// shifting earlier bytes in the buffer.
    fn wrap_non_capturing(
        &mut self, out_start: usize, src_start: usize, close_at: usize, close_end: usize, limit: usize,
    ) -> Result<(), Error> {
        if self.emitted_len().saturating_add(4) > limit {
            return Err(error(
                ErrorKind::ResourceLimit,
                "emitted pattern exceeds byte limit",
                close_at,
                close_end,
            ));
        }
        match self {
            Self::Emit { buf, open_wrappers } => {
                open_wrappers.push(out_start);
                buf.push(')');
            }
            Self::MapSpan { spans, open_wrappers } => {
                let open_span = spans.get(out_start).copied().unwrap_or((src_start, src_start));
                open_wrappers.push((out_start, open_span));
                spans.push((close_at, close_end));
            }
        }
        Ok(())
    }

    fn into_emitted(self) -> String {
        let Self::Emit { buf, mut open_wrappers } = self else {
            unreachable!("only `prepare` calls `into_emitted`, on an `Emit` sink")
        };
        if open_wrappers.is_empty() {
            return buf;
        }
        open_wrappers.sort_unstable();
        let mut out = String::with_capacity(buf.len() + open_wrappers.len() * 3);
        let mut cursor = 0;
        for offset in open_wrappers {
            out.push_str(&buf[cursor..offset]);
            out.push_str("(?:");
            cursor = offset;
        }
        out.push_str(&buf[cursor..]);
        out
    }

    fn into_spans(self) -> Vec<(usize, usize)> {
        let Self::MapSpan {
            spans,
            mut open_wrappers,
        } = self
        else {
            unreachable!("only `map_prepared_span` calls `into_spans`, on a `MapSpan` sink")
        };
        if open_wrappers.is_empty() {
            return spans;
        }
        open_wrappers.sort_by_key(|&(offset, _)| offset);
        let mut out = Vec::with_capacity(spans.len() + open_wrappers.len() * 3);
        let mut cursor = 0;
        for (offset, open_span) in open_wrappers {
            out.extend_from_slice(&spans[cursor..offset]);
            out.extend_from_slice(&[open_span; 3]);
            cursor = offset;
        }
        out.extend_from_slice(&spans[cursor..]);
        out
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
    /// `true` once a search finds no `:]` after the current position. `pos` only moves forward, so later searches
    /// also find none, and skipping them keeps repeated `[:` in a class linear.
    posix_close_absent: bool,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str, sink: Sink, limits: Limits) -> Self {
        let subexp_names = match sink {
            Sink::Emit { .. } => vec![String::new()],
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
                last_atom: None,
                group_out_start: 0,
                group_src_start: 0,
                ungreedy: false,
                emitted_ungreedy: false,
            }],
            pending_flags: Vec::new(),
            posix_close_absent: false,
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

    /// Emits `ch` as a literal with minimal escaping.
    ///
    /// Escapes only `regex-syntax` meta-characters (`\<c>`) and control characters (`\xNN` for ASCII controls,
    /// `\x{...}` for non-ASCII controls). Ordinary printable characters pass through unchanged.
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
    /// escapes `0xD800..=0xDFFF`) that can act as a character class range endpoint. Returns `None` for class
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

            if !self.posix_close_absent && self.rest().starts_with("[:") {
                let close = self.rest()[2..].find(":]");
                self.posix_close_absent = close.is_none();
                if let Some(rel_end) = close {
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
    /// Returns `Some((out_start, src_start))` for the last emitted literal, or `None` if the sequence is empty.
    fn scan_quoted(&mut self) -> Result<Option<(usize, usize)>, Error> {
        let after_q = &self.src[self.pos + 2..];
        if after_q.is_empty() {
            self.pos += 2;
            return Ok(None);
        }
        if after_q.starts_with("\\E") {
            self.pos += 4;
            return Ok(None);
        }

        self.flush_pending_flags()?;
        self.pos += 2;
        let mut last_char = None;
        while self.pos < self.src.len() {
            if self.rest().starts_with("\\E") {
                self.pos += 2;
                break;
            }
            let at = self.pos;
            let atom_out = self.sink.len();
            let ch = self.take().expect("pos is before end of src");
            self.emit_literal(ch, at)?;
            last_char = Some((atom_out, at));
        }
        Ok(last_char)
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
            let group_out_start = self.sink.len();
            let end_pos = at + prefix_len + end + 1;
            self.pos = end_pos;

            if matches!(self.sink, Sink::Emit { .. }) {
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
                last_atom: None,
                group_out_start,
                group_src_start: at,
                ungreedy: parent.ungreedy,
                emitted_ungreedy: parent.emitted_ungreedy,
            });
            return Ok(());
        }

        if rest.starts_with(':') {
            self.flush_pending_flags()?;
            let group_out_start = self.sink.len();
            self.pos = at + 3;
            self.emit_str("(?:", at)?;
            let parent = self.current_scope();
            self.scopes.push(Scope {
                last_atom: None,
                group_out_start,
                group_src_start: at,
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
            let group_out_start = self.sink.len();
            buf[len] = b':';
            len += 1;
            self.emit_ascii(&buf[..len], at)?;
            let parent = self.current_scope();
            let child_ungreedy = flags[3].unwrap_or(parent.ungreedy);
            self.scopes.push(Scope {
                last_atom: None,
                group_out_start,
                group_src_start: at,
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

    /// Checks whether `self.src[self.pos..]` starts with a Go counted repetition (`{n}`, `{n,}`, or `{n,m}`).
    ///
    /// Returns the byte offset after `}` on a match, or `None` if the brace starts a literal. Leading zeros such as
    /// `{01}` and `{1,02}` are not repetitions in Go.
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
                let out_start = self.sink.len();
                self.scan_class()?;
                self.current_scope_mut().last_atom = Some(AtomSpan {
                    out_start,
                    src_start: at,
                    repeat_depth: 0,
                });
                prev = PrevToken::Other;
                continue;
            }

            if ch == '\\' {
                if self.rest().starts_with("\\Q") {
                    if let Some((out_start, src_start)) = self.scan_quoted()? {
                        self.current_scope_mut().last_atom = Some(AtomSpan {
                            out_start,
                            src_start,
                            repeat_depth: 0,
                        });
                    }
                    prev = PrevToken::Other;
                } else {
                    self.flush_pending_flags()?;
                    let out_start = self.sink.len();
                    self.scan_escape(false, true)?;
                    self.current_scope_mut().last_atom = Some(AtomSpan {
                        out_start,
                        src_start: at,
                        repeat_depth: 0,
                    });
                    prev = PrevToken::Other;
                }
                continue;
            }

            if ch == '(' {
                if self.rest().starts_with("(?") {
                    self.scan_group_header()?;
                } else {
                    self.flush_pending_flags()?;
                    let group_out_start = self.sink.len();
                    self.take();
                    if matches!(self.sink, Sink::Emit { .. }) {
                        self.subexp_names.push(String::new());
                    }
                    self.emit_str("(", at)?;
                    let parent = self.current_scope();
                    self.scopes.push(Scope {
                        last_atom: None,
                        group_out_start,
                        group_src_start: at,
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
                    let closed = self.scopes.pop().expect("len > 1");
                    self.current_scope_mut().last_atom = Some(AtomSpan {
                        out_start: closed.group_out_start,
                        src_start: closed.group_src_start,
                        repeat_depth: 0,
                    });
                }
                prev = PrevToken::Other;
                continue;
            }

            if ch == '|' {
                self.flush_pending_flags()?;
                self.take();
                self.emit_str("|", at)?;
                self.current_scope_mut().last_atom = None;
                prev = PrevToken::Other;
                continue;
            }

            let repeat_end = if ch == '{' { self.try_parse_repeat() } else { None };
            if matches!(ch, '*' | '+' | '?') || repeat_end.is_some() {
                let Some(atom) = self.current_scope().last_atom else {
                    let end = repeat_end.unwrap_or(at + 1);
                    return Err(error(
                        ErrorKind::InvalidSyntax,
                        "missing argument to repetition operator",
                        at,
                        end,
                    ));
                };
                if prev == PrevToken::Repetition {
                    return Err(self.fail("nested repetition operator", at));
                }

                let end = repeat_end.unwrap_or(at + 1);
                if atom.repeat_depth > 0 {
                    // Every base atom has AST height >= 1, so applying another repetition yields height >=
                    // repeat_depth + 2. Fail fast before `wrap_non_capturing` records another deferred wrapper.
                    if atom.repeat_depth.saturating_add(2) > self.limits.nesting {
                        return Err(error(
                            ErrorKind::ResourceLimit,
                            "pattern nesting depth exceeds limit",
                            at,
                            end,
                        ));
                    }
                    // An empty `\Q\E` or bare flag directive separated a previous repetition from this quantifier.
                    // Wrap the inner repetition in `(?:...)` so the outer quantifier wraps it instead of turning a
                    // trailing `?` into a lazy suffix or failing to parse as stacked quantifiers.
                    self.sink
                        .wrap_non_capturing(atom.out_start, atom.src_start, at, end, self.limits.emitted_bytes)?;
                }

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

                self.current_scope_mut().last_atom = Some(AtomSpan {
                    repeat_depth: atom.repeat_depth.saturating_add(1),
                    ..atom
                });
                prev = PrevToken::Repetition;
                continue;
            }

            self.flush_pending_flags()?;
            let out_start = self.sink.len();
            prev = PrevToken::Other;
            self.take();
            if ch == '{' {
                self.emit_literal(ch, at)?;
            } else {
                self.emit_char(ch, at)?;
            }
            self.current_scope_mut().last_atom = Some(AtomSpan {
                out_start,
                src_start: at,
                repeat_depth: 0,
            });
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

    let lexer = Lexer::new(
        pattern,
        Sink::Emit {
            buf: String::with_capacity(pattern.len()),
            open_wrappers: Vec::new(),
        },
        limits,
    );

    let (sink, subexp_names) = lexer.run()?;
    Ok(Prepared {
        pattern: sink.into_emitted(),
        subexp_names: subexp_names.into_boxed_slice(),
    })
}

/// Maps a byte span in the prepared pattern back to original UTF-8 byte boundaries in `pattern`.
///
/// Runs only after an AST parse or validation error so normal compilation pays no source-map allocation cost.
pub(crate) fn map_prepared_span(pattern: &str, limits: Limits, span: Range<usize>) -> Range<usize> {
    let lexer = Lexer::new(
        pattern,
        Sink::MapSpan {
            spans: Vec::with_capacity(pattern.len()),
            open_wrappers: Vec::new(),
        },
        limits,
    );

    match lexer.run() {
        Ok((sink, _)) => {
            let spans = sink.into_spans();
            let start = spans.get(span.start).map_or(pattern.len(), |&(s, _)| s);
            // No known input gives an empty AST parser span or a reversed mapped span, because the lexer rejects
            // those inputs first. The empty-span branch and the swap below are defensive: they prevent an underflow
            // and a reversed range.
            let end = if span.start < span.end {
                spans.get(span.end - 1).map_or(pattern.len(), |&(_, e)| e)
            } else {
                spans.get(span.end).map_or(pattern.len(), |&(s, _)| s)
            };
            if start <= end {
                start..end
            } else {
                end..start
            }
        }
        // Unreachable: `prepare` already lexed the same pattern with the same limits.
        Err(_) => 0..pattern.len(),
    }
}

#[cfg(test)]
mod tests;
