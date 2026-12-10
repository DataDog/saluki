//! Structure-aware, reproducible fuzzing for the 3-way symbolic equivalence checker.
//!
//! [`Fuzzer`] turns the closed-loop feedback corpus plus the live Go `unicode_tables` response into a deterministic
//! stream of [`Case`]s for `Stats::check_pattern`:
//!
//! * every `corpus-feedback.jsonl` entry is replayed exactly (pattern, haystack and replacement), then contributes
//!   one pattern-, one haystack- and one replacement-mutation derivation;
//! * patterns are built as [`Node`] trees and rendered, so the grammar generator only emits syntax this module can
//!   also parse, and subtree mutation wraps, quantifies, duplicates, alternates and deletes real AST nodes;
//! * every Go category, script, category alias and `unicode.SimpleFold` orbit is walked in table order, so a long
//!   enough run reaches every name and every fold member, not just a random subset;
//! * haystacks draw uniform valid scalars from `0..=0x10FFFF` (surrogates excluded), table samples, fold partners
//!   and ASCII / word / space / encoding-width boundaries, then splice, insert, delete and overwrite them;
//! * targeted families cover the D1 anchored and unanchored surrogate escapes (`\x{D800}` and friends evaluated on
//!   U+FFFD), nested quantifiers, multi-branch alternation, `{0}` capture participation, and duplicate or
//!   digit-leading names with `$` templates.
//!
//! [`Fuzzer::next`] is a pure function of [`SEED`], the feedback order and the oracle's table order: a shorter run is
//! a prefix of a longer one. Expensive seeds (long patterns or big counted repeats such as `{0,1000}`) keep exactly
//! one derivation per field, but their pattern derivation only shrinks and their haystacks stay short, so the
//! product-DFA checker is never asked to unroll a repeated 1000-count construction. Every call still returns a case;
//! no generated case is dropped.

use std::collections::HashMap;

use serde::Deserialize;

/// Seed of the fuzz stream printed by `--fuzz-patterns` / `--fuzz-seconds`.
pub const SEED: u64 = 0xF0_9A_2C_5B_7D_31_E4_19;

/// One Unicode property as go-oracle reports it: its Go name and sampled members (the endpoints of up to eight
/// evenly spaced ranges of its table plus its fold table). Samples are signed because they are Go runes; `Cs`
/// samples are surrogates and are filtered out of haystacks only.
#[derive(Deserialize)]
struct UnicodeProperty {
    name: String,
    #[serde(default, alias = "members")]
    samples: Vec<i32>,
}

/// Response of go-oracle's `unicode_tables` op. The oracle also reports `go_version` and `unicode_version`; they are
/// ignored here because `main` reports them separately. `aliases`/`members` are accepted as aliases of the current
/// `category_aliases`/`samples` spellings.
#[derive(Deserialize)]
pub struct UnicodeTables {
    #[serde(default)]
    categories: Vec<UnicodeProperty>,
    #[serde(default)]
    scripts: Vec<UnicodeProperty>,
    #[serde(default, alias = "aliases")]
    category_aliases: Vec<UnicodeProperty>,
    #[serde(default)]
    fold_orbits: Vec<Vec<i32>>,
}

/// One generated differential case: a Go pattern, one or more UTF-8 haystacks, and a replacement template.
#[derive(Clone, Debug)]
pub struct Case {
    pub pattern: String,
    pub inputs: Vec<String>,
    pub replacement: String,
}

/// Longest haystack, in chars and in bytes.
const MAX_INPUT_CHARS: usize = 400;
const MAX_INPUT_BYTES: usize = 1200;
/// Longest rendered pattern; derivations that grow past this are replaced by a bounded fresh subtree.
const MAX_PATTERN: usize = 2048;
/// Parsed ASTs available as mutation bases.
const RESERVOIR: usize = 48;
/// Derivations emitted for each feedback corpus entry: pattern, haystack, replacement.
const DERIVATIONS: usize = 3;
/// Recursion bound for the corpus-pattern parser.
const MAX_PARSE_DEPTH: u8 = 32;

// ---------- SplitMix64 ----------

/// SplitMix64; each run is a reproducible prefix because the stream is the seed.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n`; callers pass `n > 0`.
    fn below(&mut self, n: usize) -> usize {
        debug_assert!(n > 0);
        ((u128::from(self.next_u64()) * n as u128) >> 64) as usize
    }

    /// Uniform in `lo..=hi`; callers pass `lo <= hi`.
    fn range(&mut self, lo: usize, hi: usize) -> usize {
        lo + self.below(hi - lo + 1)
    }

    fn percent(&mut self, p: usize) -> bool {
        self.below(100) < p
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }
}

// ---------- Unicode tables ----------

struct Property {
    name: String,
    /// Valid scalar samples; surrogate and out-of-range samples are dropped here.
    samples: Vec<char>,
}

struct Tables {
    /// Categories, then scripts, then category aliases, in the oracle's sorted order.
    properties: Vec<Property>,
    /// Every `unicode.SimpleFold` cycle of length at least two, starting at its smallest member.
    orbits: Vec<Vec<char>>,
    /// Valid scalar samples of every property, in table order.
    samples: Vec<char>,
    orbit_of: HashMap<char, usize>,
}

impl Tables {
    fn build(tables: UnicodeTables) -> Self {
        let mut properties = Vec::new();
        let all = tables.categories.into_iter().chain(tables.scripts).chain(tables.category_aliases);
        for property in all {
            let samples = property
                .samples
                .iter()
                .filter_map(|&scalar| u32::try_from(scalar).ok())
                .filter_map(char::from_u32)
                .collect();
            properties.push(Property { name: property.name, samples });
        }

        let mut orbits: Vec<Vec<char>> = Vec::new();
        let mut orbit_of = HashMap::new();
        for orbit in tables.fold_orbits {
            let orbit: Vec<char> = orbit
                .iter()
                .filter_map(|&scalar| u32::try_from(scalar).ok())
                .filter_map(char::from_u32)
                .collect();
            if orbit.is_empty() {
                continue;
            }
            let index = orbits.len();
            for &member in &orbit {
                orbit_of.entry(member).or_insert(index);
            }
            orbits.push(orbit);
        }

        let mut samples: Vec<char> = properties.iter().flat_map(|property| property.samples.iter().copied()).collect();
        samples.push('\u{FFFD}');

        Self { properties, orbits, samples, orbit_of }
    }

    /// The other members of `ch`'s fold orbit; empty when `ch` has no partner.
    fn fold_partners(&self, ch: char) -> Vec<char> {
        match self.orbit_of.get(&ch) {
            Some(&index) => self.orbits[index].iter().copied().filter(|&other| other != ch).collect(),
            None => Vec::new(),
        }
    }
}

// ---------- AST ----------

#[derive(Clone)]
enum Node {
    /// `(?:)`; the always-valid empty expression.
    Empty,
    Literal(char),
    /// A raw backslash escape, e.g. `\d`, `\p{L}`, `\x{1F600}` or `\Q..\E`.
    Escape(String),
    Class(Class),
    Any,
    /// `^`, `$`, `\A`, `\z`, `\b` or `\B`.
    Anchor(&'static str),
    /// `(?i)` / `(?-i)` flag directive.
    Directive(String),
    Group(Group, Box<Node>),
    Repeat(Box<Node>, Rep, bool),
    Seq(Vec<Node>),
    Alt(Vec<Node>),
}

#[derive(Clone)]
enum Group {
    Capture,
    NonCapture,
    Named { name: String, angle: bool },
    /// `(?flags:...)`.
    Flags(String),
}

#[derive(Clone)]
struct Class {
    negated: bool,
    /// Class fragments, each already escaped: `a`, `a-z`, `\d`, `\p{L}`, `[:alpha:]`.
    items: Vec<String>,
}

#[derive(Clone, Copy)]
enum Rep {
    Star,
    Plus,
    Opt,
    Exact(u32),
    Bounded(u32, u32),
    AtLeast(u32),
}

impl Rep {
    fn render(self, out: &mut String) {
        match self {
            Rep::Star => out.push('*'),
            Rep::Plus => out.push('+'),
            Rep::Opt => out.push('?'),
            Rep::Exact(count) => {
                out.push('{');
                out.push_str(&count.to_string());
                out.push('}');
            }
            Rep::Bounded(min, max) => {
                out.push('{');
                out.push_str(&min.to_string());
                out.push(',');
                out.push_str(&max.to_string());
                out.push('}');
            }
            Rep::AtLeast(min) => {
                out.push('{');
                out.push_str(&min.to_string());
                out.push_str(",}");
            }
        }
    }
}

impl Class {
    fn render(&self, out: &mut String) {
        out.push('[');
        if self.negated {
            out.push('^');
        }
        for item in &self.items {
            out.push_str(item);
        }
        out.push(']');
    }
}

impl Node {
    fn child_count(&self) -> usize {
        match self {
            Node::Seq(items) | Node::Alt(items) => items.len(),
            Node::Group(..) | Node::Repeat(..) => 1,
            _ => 0,
        }
    }

    fn child_mut(&mut self, index: usize) -> Option<&mut Node> {
        match self {
            Node::Seq(items) | Node::Alt(items) => items.get_mut(index),
            Node::Group(_, inner) | Node::Repeat(inner, _, _) => {
                if index == 0 {
                    Some(inner.as_mut())
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

// ---------- Rendering ----------

fn render(node: &Node, out: &mut String) {
    match node {
        Node::Empty => out.push_str("(?:)"),
        Node::Literal(ch) => push_literal(out, *ch),
        Node::Escape(raw) => out.push_str(raw),
        Node::Class(class) => class.render(out),
        Node::Any => out.push('.'),
        Node::Anchor(text) => out.push_str(text),
        Node::Directive(flags) => {
            out.push_str("(?");
            out.push_str(flags);
            out.push(')');
        }
        Node::Group(kind, inner) => {
            match kind {
                Group::Capture => out.push('('),
                Group::NonCapture => out.push_str("(?:"),
                Group::Named { name, angle } => {
                    out.push_str(if *angle { "(?<" } else { "(?P<" });
                    out.push_str(name);
                    out.push('>');
                }
                Group::Flags(flags) => {
                    out.push_str("(?");
                    out.push_str(flags);
                    out.push(':');
                }
            }
            render(inner, out);
            out.push(')');
        }
        Node::Repeat(inner, rep, lazy) => {
            let wrap = matches!(&**inner, Node::Anchor(_) | Node::Repeat(..) | Node::Alt(_) | Node::Seq(_))
                || matches!(&**inner, Node::Escape(text) if text.starts_with("\\Q"));
            if wrap {
                out.push_str("(?:");
                render(inner, out);
                out.push(')');
            } else {
                render(inner, out);
            }
            rep.render(out);
            if *lazy {
                out.push('?');
            }
        }
        Node::Seq(items) => {
            for item in items {
                render(item, out);
            }
        }
        Node::Alt(branches) => {
            for (index, branch) in branches.iter().enumerate() {
                if index > 0 {
                    out.push('|');
                }
                render(branch, out);
            }
        }
    }
}

/// Renders `ch` outside a character class, escaping every Go metacharacter.
fn push_literal(out: &mut String, ch: char) {
    if ch.is_ascii() {
        let plain = ch.is_ascii_alphanumeric()
            || matches!(
                ch,
                '_' | ' ' | '-' | ':' | '<' | '>' | '=' | ',' | '"' | '\'' | '/' | '@' | '#' | '%' | '&' | '~' | '!'
            );
        if plain {
            out.push(ch);
            return;
        }
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x0b' => out.push_str("\\v"),
            '\x0c' => out.push_str("\\f"),
            _ => out.push_str(&format!("\\x{{{:X}}}", u32::from(ch))),
        }
        return;
    }
    out.push(ch);
}

/// Renders `ch` inside a character class.
fn class_char(ch: char) -> String {
    match ch {
        '\\' | ']' | '[' | '^' | '-' => format!("\\{ch}"),
        '\n' => "\\n".into(),
        '\r' => "\\r".into(),
        '\t' => "\\t".into(),
        '\x0b' => "\\v".into(),
        '\x0c' => "\\f".into(),
        other if other.is_ascii_control() => format!("\\x{{{:X}}}", u32::from(other)),
        other => other.to_string(),
    }
}

fn hex_escape(value: u32) -> String {
    format!("\\x{{{value:X}}}")
}

/// Wraps anything that cannot directly carry a repetition operator in a non-capturing group.
fn wrap_before_repeat(node: Node) -> Node {
    let wrap = match &node {
        Node::Anchor(_) | Node::Directive(_) | Node::Repeat(..) | Node::Alt(_) | Node::Seq(_) => true,
        Node::Escape(text) => text.starts_with("\\Q"),
        _ => false,
    };
    if wrap {
        Node::Group(Group::NonCapture, Box::new(node))
    } else {
        node
    }
}

// ---------- Corpus-pattern parser ----------

struct Parser {
    chars: Vec<char>,
    at: usize,
}

impl Parser {
    fn new(text: &str) -> Self {
        Self { chars: text.chars().collect(), at: 0 }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.at + offset).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek();
        if ch.is_some() {
            self.at += 1;
        }
        ch
    }

    fn eat(&mut self, ch: char) -> bool {
        if self.peek() == Some(ch) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn alternation(&mut self, depth: u8) -> Option<Node> {
        if depth > MAX_PARSE_DEPTH {
            return None;
        }
        let mut branches = vec![self.concat(depth)?];
        while self.eat('|') {
            branches.push(self.concat(depth)?);
        }
        Some(if branches.len() == 1 { branches.pop().unwrap() } else { Node::Alt(branches) })
    }

    fn concat(&mut self, depth: u8) -> Option<Node> {
        let mut items = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == ')' || ch == '|' {
                break;
            }
            items.push(self.repeated(depth)?);
        }
        Some(match items.len() {
            0 => Node::Empty,
            1 => items.pop().unwrap(),
            _ => Node::Seq(items),
        })
    }

    fn repeated(&mut self, depth: u8) -> Option<Node> {
        let mut node = self.atom(depth)?;
        while let Some((rep, lazy)) = self.repeat_spec() {
            node = Node::Repeat(Box::new(node), rep, lazy);
        }
        Some(node)
    }

    fn repeat_spec(&mut self) -> Option<(Rep, bool)> {
        match self.peek()? {
            '*' => {
                self.at += 1;
                Some((Rep::Star, self.eat('?')))
            }
            '+' => {
                self.at += 1;
                Some((Rep::Plus, self.eat('?')))
            }
            '?' => {
                self.at += 1;
                Some((Rep::Opt, self.eat('?')))
            }
            '{' => {
                let saved = self.at;
                self.at += 1;
                let min = match self.take_digits() {
                    Some(value) => value,
                    None => {
                        self.at = saved;
                        return None;
                    }
                };
                let rep = if self.eat(',') {
                    let max = self.take_digits();
                    if !self.eat('}') {
                        self.at = saved;
                        return None;
                    }
                    match max {
                        Some(max) => Rep::Bounded(min, max),
                        None => Rep::AtLeast(min),
                    }
                } else {
                    if !self.eat('}') {
                        self.at = saved;
                        return None;
                    }
                    Rep::Exact(min)
                };
                Some((rep, self.eat('?')))
            }
            _ => None,
        }
    }

    fn take_digits(&mut self) -> Option<u32> {
        let start = self.at;
        let mut value: u32 = 0;
        while let Some(ch) = self.peek() {
            match ch.to_digit(10) {
                Some(digit) => {
                    value = value.saturating_mul(10).saturating_add(digit);
                    self.at += 1;
                }
                None => break,
            }
        }
        if self.at == start {
            None
        } else {
            Some(value)
        }
    }

    fn atom(&mut self, depth: u8) -> Option<Node> {
        let ch = self.peek()?;
        match ch {
            '(' => {
                self.at += 1;
                self.group(depth)
            }
            '[' => {
                self.at += 1;
                self.class()
            }
            '\\' => {
                self.at += 1;
                self.escape_atom()
            }
            '.' => {
                self.at += 1;
                Some(Node::Any)
            }
            '^' => {
                self.at += 1;
                Some(Node::Anchor("^"))
            }
            '$' => {
                self.at += 1;
                Some(Node::Anchor("$"))
            }
            '*' | '+' | '?' | ')' | '|' => None,
            _ => {
                self.at += 1;
                Some(Node::Literal(ch))
            }
        }
    }

    fn group(&mut self, depth: u8) -> Option<Node> {
        if self.eat('?') {
            if self.eat('P') {
                if !self.eat('<') {
                    return None;
                }
                return self.named_group(false, depth);
            }
            if self.eat('<') {
                return self.named_group(true, depth);
            }
            let mut flags = String::new();
            while let Some(ch) = self.peek() {
                if ch == ':' || ch == ')' {
                    break;
                }
                if ch.is_ascii_alphabetic() || ch == '-' {
                    flags.push(ch);
                    self.at += 1;
                } else {
                    return None;
                }
            }
            if self.eat(':') {
                let inner = self.alternation(depth + 1)?;
                if !self.eat(')') {
                    return None;
                }
                return Some(Node::Group(Group::Flags(flags), Box::new(inner)));
            }
            if self.eat(')') {
                if flags.is_empty() {
                    return None;
                }
                return Some(Node::Directive(flags));
            }
            return None;
        }
        let inner = self.alternation(depth + 1)?;
        if !self.eat(')') {
            return None;
        }
        Some(Node::Group(Group::Capture, Box::new(inner)))
    }

    fn named_group(&mut self, angle: bool, depth: u8) -> Option<Node> {
        let mut name = String::new();
        while let Some(ch) = self.peek() {
            if ch == '>' {
                break;
            }
            if ch == '(' || ch == ')' || ch == '<' {
                return None;
            }
            name.push(ch);
            self.at += 1;
        }
        if name.is_empty() || !self.eat('>') {
            return None;
        }
        let inner = self.alternation(depth + 1)?;
        if !self.eat(')') {
            return None;
        }
        Some(Node::Group(Group::Named { name, angle }, Box::new(inner)))
    }

    fn class(&mut self) -> Option<Node> {
        let negated = self.eat('^');
        let mut items: Vec<String> = Vec::new();
        let mut first = true;
        loop {
            let ch = self.peek()?;
            if ch == ']' && !first {
                self.at += 1;
                break;
            }
            first = false;
            if ch == '[' && self.peek_at(1) == Some(':') {
                let start = self.at;
                self.at += 2;
                let mut closed = false;
                while let Some(inner) = self.bump() {
                    if inner == ':' && self.peek() == Some(']') {
                        self.at += 1;
                        closed = true;
                        break;
                    }
                }
                if !closed {
                    return None;
                }
                items.push(self.chars[start..self.at].iter().copied().collect());
                continue;
            }
            if ch == '\\' {
                self.at += 1;
                items.push(self.escape_text()?);
                continue;
            }
            self.at += 1;
            let low = class_char(ch);
            let dash = self.peek() == Some('-')
                && self.peek_at(1).is_some()
                && self.peek_at(1) != Some(']')
                && self.peek_at(1) != Some('-');
            if dash {
                self.at += 1;
                let high = self.bump()?;
                let high = if high == '\\' { self.escape_text()? } else { class_char(high) };
                items.push(format!("{low}-{high}"));
            } else {
                items.push(low);
            }
        }
        if items.is_empty() {
            items.push("a".into());
        }
        Some(Node::Class(Class { negated, items }))
    }

    fn escape_atom(&mut self) -> Option<Node> {
        match self.peek()? {
            'A' => {
                self.at += 1;
                Some(Node::Anchor("\\A"))
            }
            'z' => {
                self.at += 1;
                Some(Node::Anchor("\\z"))
            }
            'b' => {
                self.at += 1;
                Some(Node::Anchor("\\b"))
            }
            'B' => {
                self.at += 1;
                Some(Node::Anchor("\\B"))
            }
            'Q' => {
                self.at += 1;
                Some(Node::Escape(self.quoted()))
            }
            _ => Some(Node::Escape(self.escape_text()?)),
        }
    }

    fn quoted(&mut self) -> String {
        let mut out = String::from("\\Q");
        while let Some(ch) = self.bump() {
            if ch == '\\' && self.peek() == Some('E') {
                self.at += 1;
                out.push_str("\\E");
                break;
            }
            out.push(ch);
        }
        out
    }

    fn escape_text(&mut self) -> Option<String> {
        let ch = self.bump()?;
        let mut out = String::from("\\");
        out.push(ch);
        match ch {
            'x' => {
                if self.eat('{') {
                    let mut hex = String::new();
                    while let Some(inner) = self.peek() {
                        if inner == '}' {
                            self.at += 1;
                            break;
                        }
                        hex.push(inner);
                        self.at += 1;
                    }
                    out.push('{');
                    out.push_str(&hex);
                    out.push('}');
                } else {
                    for _ in 0..2 {
                        match self.peek() {
                            Some(inner) if inner.is_ascii_hexdigit() => {
                                out.push(inner);
                                self.at += 1;
                            }
                            _ => break,
                        }
                    }
                }
            }
            'p' | 'P' => {
                if self.eat('{') {
                    let mut name = String::new();
                    while let Some(inner) = self.peek() {
                        if inner == '}' {
                            self.at += 1;
                            break;
                        }
                        name.push(inner);
                        self.at += 1;
                    }
                    out.push('{');
                    out.push_str(&name);
                    out.push('}');
                } else if let Some(inner) = self.bump() {
                    out.push(inner);
                }
            }
            '0'..='7' => {
                for _ in 0..2 {
                    match self.peek() {
                        Some(inner) if inner.is_digit(8) => {
                            out.push(inner);
                            self.at += 1;
                        }
                        _ => break,
                    }
                }
            }
            _ => {}
        }
        Some(out)
    }
}

fn parse_pattern(pattern: &str) -> Option<Node> {
    let mut parser = Parser::new(pattern);
    let node = parser.alternation(0)?;
    if parser.at == parser.chars.len() {
        Some(node)
    } else {
        None
    }
}

// ---------- Capture census ----------

fn counted(node: &Node) -> (usize, Vec<String>) {
    let mut captures = 0;
    let mut names = Vec::new();
    census(node, &mut captures, &mut names);
    (captures, names)
}

fn census(node: &Node, captures: &mut usize, names: &mut Vec<String>) {
    match node {
        Node::Group(Group::Capture, inner) => {
            *captures += 1;
            census(inner, captures, names);
        }
        Node::Group(Group::Named { name, .. }, inner) => {
            *captures += 1;
            names.push(name.clone());
            census(inner, captures, names);
        }
        Node::Group(_, inner) | Node::Repeat(inner, ..) => census(inner, captures, names),
        Node::Seq(items) | Node::Alt(items) => {
            for item in items {
                census(item, captures, names);
            }
        }
        _ => {}
    }
}

// ---------- Static generation tables ----------

/// Literal characters that are valid anywhere in a Go pattern once rendered through [`push_literal`].
const LITERALS: &[char] = &[
    'a', 'b', 'c', 'k', 'K', 's', 'S', 'A', 'B', 'x', 'y', 'z', '0', '1', '9', '_', '-', ' ', '\t', '\n', '\r', '\x0b',
    '\x0c', '\x00', '<', '>', '/', ':', ',', '"', '\'', '@', '#', '%', '&', '~', '!', 'é', 'É', '\u{212A}', 'ſ', 'İ',
    'ı', 'ß', 'Σ', 'σ', 'ς', 'ǅ', '中', '😀', '\u{0661}', '\u{00A0}', 'e', '\u{0301}', '\u{FFFD}', '\u{A7CF}',
];

/// Scalars on ASCII / non-ASCII word, space, digit, fold and encoding-width boundaries.
const BOUNDARY_CHARS: &[char] = &[
    'a', 'A', 'z', 'Z', '0', '9', '_', ' ', '\t', '\n', '\r', '\x0b', '\x0c', '\x00', '\x7f', '\u{80}', '\u{85}',
    '\u{a0}', '\u{ad}', 'é', 'ſ', '\u{212A}', 'İ', 'ı', 'ß', 'ẞ', 'Σ', 'ς', 'ǅ', '\u{0661}', '\u{0663}', '\u{07ff}',
    '\u{0800}', '\u{1680}', '\u{180e}', '\u{2000}', '\u{200b}', '\u{2028}', '\u{2029}', '\u{202f}', '\u{205f}',
    '\u{3000}', '\u{feff}', '\u{fffd}', '\u{ffff}', '\u{10000}', '\u{d7ff}', '\u{e000}', '\u{10ffff}', '中', '😀',
    '\u{1d7ce}', '\u{ff10}', '\u{ff21}', '\u{A7CF}',
];

/// Always-valid escapes: Perl classes, control escapes, octal / hex scalars and quoted literals.
const ESCAPES: &[&str] = &[
    "\\d", "\\D", "\\s", "\\S", "\\w", "\\W", "\\a", "\\f", "\\n", "\\r", "\\t", "\\v", "\\0", "\\00", "\\012",
    "\\141", "\\x41", "\\x7f", "\\x{61}", "\\x{10FFFF}", "\\x{212A}", "\\Qa+b\\E", "\\Q[a-z]{2}\\E", "\\Q\\E",
];

const ANCHORS: &[&str] = &["^", "$", "\\A", "\\z", "\\b", "\\B"];

const FLAGS: &[&str] = &[
    "i", "m", "s", "U", "im", "is", "i-s", "imsU", "-i", "-m", "-s", "-U", "is-mU",
];

/// Valid names, including digit-leading ones and repeats (Go allows duplicate names).
const GROUP_NAMES: &[&str] = &[
    "x", "y", "x", "a_1", "1", "01", "1W", "0", "foo", "_", "X", "name", "x", "group", "g2",
];

const PERL_CLASSES: &[&str] = &[
    "\\d", "\\D", "\\s", "\\S", "\\w", "\\W", "\\p{L}", "\\P{Lu}", "\\p{Nd}", "\\x{212A}", "\\x{1F600}",
];

const POSIX_CLASSES: &[&str] = &[
    "[:alpha:]", "[:^alpha:]", "[:digit:]", "[:^digit:]", "[:word:]", "[:^word:]", "[:space:]", "[:^space:]",
    "[:upper:]", "[:^upper:]", "[:lower:]", "[:^lower:]", "[:xdigit:]", "[:^xdigit:]", "[:print:]", "[:^print:]",
];

const PROPERTY_FALLBACKS: &[&str] = &[
    "L", "Lu", "Nd", "Zs", "C", "Cs", "Any", "ASCII", "Greek", "Latin", "Han", "Cyrillic", "Common", "Cased_Letter",
];

const REPL_TOKENS: &[&str] = &[
    "$$", "$0", "$1", "$2", "$3", "$01", "$00", "${0}", "${1}", "${2}", "${01}", "$x", "${x}", "$y", "$1W", "${1}W",
    "$1x", "${1}x", "$é", "$1²", "$1\u{0661}", "${1}\u{0661}", "${}", "${ 1}", "${a-b}", "${1", "$", "$-", "|", "X",
    "", "$name", "${name}", "$_", "$a_1", "${a_1}", "$99999999", "$100000000", "${100000000}", "$1\u{A7CF}",
    "${1\u{A7CF}}", "$0$0", "$$1", "${1}${2}", "$name$1", "$1꟏",
];

const LITERAL_REPLACEMENTS: &[&str] = &["<", ">", "[", "]", "-", "REDACTED", "é", "中", "😀", "\\", "\\1", "&", " ", "\n", "***"];

// ---------- Targeted D1 families ----------

const SURROGATE_ESCAPES: &[&str] = &[
    "\\x{D800}",
    "\\x{DBFF}",
    "\\x{DC00}",
    "\\x{DFFF}",
    "[\\x{D800}-\\x{DFFF}]",
    "[^\\x{D800}-\\x{DFFF}]",
    "\\p{Cs}",
    "\\P{Cs}",
    "\\x{D7FF}\\x{D800}",
    "\\x{D800}\\x{E000}",
];

const SURROGATE_FORMS: &[&str] = &[
    "{}",
    "^{}",
    "{}$",
    "^{}$",
    "\\A{}",
    "{}\\z",
    "(?m)^{}",
    "(?m){}$",
    "\\b{}",
    "(?:{})|a",
    "a(?:{})",
    "(?i){}",
    "^.*{}$",
    "{}\\b",
    "(?:{})+",
];

const SURROGATE_INPUTS: &[&str] = &[
    "\u{FFFD}",
    "a\u{FFFD}",
    "\u{FFFD}b",
    "\u{FFFD}\u{FFFD}",
    "\u{FFFD}\n\u{FFFD}",
    "a",
    "",
    "\n",
    "\u{D7FF}\u{FFFD}",
    "\u{E000}\u{FFFD}",
    "\u{FFFD}\u{FFFD}\u{FFFD}",
];

const NESTED_QUANTIFIERS: &[&str] = &[
    "(a*)*",
    "(a+)+",
    "(a?)*",
    "(a*)+",
    "(a+)*",
    "((a*)*)*",
    "(a{0,3}){2}",
    "((a{0,3}){2})*",
    "(a|aa)*",
    "(a|a)*b",
    "(?:a*)*b",
    "(a*?)*?",
    "(?U)(a+)*",
    "(?i)(a+)+",
    "(a+)+\\z",
    "^(a*)*$",
    "(?:ab|a)*?c",
    "((a)|(b))*",
    "(a?){2}",
    "(a{0})*",
    "(?:(?:(?:a)*)*)*",
    "(a+?)+?",
    "(a*)*(b*)",
    "(a{0,2}){0,2}",
];

const QUANTIFIER_INPUTS: &[&str] = &[
    "",
    "a",
    "aa",
    "b",
    "ab",
    "aaaab",
    "aaaaaaaaaa",
    "aaaaaaaaaab",
    "aaaa\n",
    "éa",
    "a\u{212A}",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "abababab",
    "\u{FFFD}",
];

const ALTERNATIONS: &[&str] = &[
    "a|b",
    "a|b|c",
    "foo|bar|baz",
    "(?:foo|bar|baz)+",
    "(a)|(b)|(c)",
    "|a",
    "a|",
    "(|a)",
    "(a|)",
    "(a||b)|",
    "ab|a",
    "a|ab",
    "(?:ab|cd|ef){1,2}",
    "(?i)(?:abc|DEF|Ghi)",
    "(?:a|b)*c",
    "(x|y|z)?",
    "(?:\\p{L}|\\d)+",
    "((a)|(b))|((c)|(d))",
    "(?:a|b|c|d|e|f|g|h)",
    "^(?:foo|fo|f)$",
];

const ALTERNATION_INPUTS: &[&str] = &[
    "", "a", "b", "c", "ab", "abc", "foo", "bar", "fooBARbaz", "x", "xyz", "DEFdef", "é1", "abcd", "ffff", "abcdefgh",
];

const ZERO_REPEATS: &[(&str, &str)] = &[
    ("(a){0}", "[$1]"),
    ("(a)(b){0}(c)", "[$1|$2|$3]"),
    ("(?P<x>a){0}(?P<x>b)", "[${x}]"),
    ("((a)+|(b)c){0}", "[$1|$2|$3]"),
    ("(?P<outer>(?P<rep>a)+|(?P<left>b)(?P<right>c)){0,0}", "$outer-$rep-$left-$right"),
    ("(P){0,1000}", "[$1]"),
    ("(?P<1>a)(?P<x>hi)|(?P<x>bye)(b){0}", "[${x}|$1|$2|$3]"),
    ("(a*){0}", "<$0>"),
    ("(a){0}?", "$$$1"),
    ("((?:a|b)){0}", "$1$2"),
    ("(a){0}(b)?", "<$1:$2>"),
    ("(.){0}()", "[$1$2]"),
    ("(?P<x>a)?(?P<x>b){0}", "${x}"),
    ("(a{0}){2}", "<$1>"),
    ("(a|b){0,0}(c)", "$1$2"),
];

const ZERO_INPUTS: &[&str] = &["", "a", "ab", "abc", "bc", "σPP}P", "σ}L", "ahi bye", "aK", "aa", "P", "aP"];

const NAME_PATTERNS: &[&str] = &[
    "(?P<x>a)(?P<x>b)",
    "(?P<x>a)(?<x>K)",
    "(?P<1>a)(?P<01>b)",
    "(?P<x>a)|(?P<x>b)",
    "(?P<a_1>a)(?P<_>b)",
    "(?P<1W>a)(?P<X>b)",
    "(?P<x>a+)(?P<x>b+)",
    "(?<x>a)(?P<x>b)?",
    "(?P<name>a)(?P<name>b)(?P<name>c)",
    "(?P<1>a)(?P<1>b)",
];

const NAME_TEMPLATES: &[&str] = &[
    "<$0>",
    "[${x}]",
    "${x}$x",
    "$1$2",
    "${1}${01}",
    "${1W}",
    "$1W",
    "${}",
    "${1",
    "$",
    "$$",
    "$name",
    "${name}",
    "$x$1",
    "$1\u{A7CF}",
    "${1\u{A7CF}}",
    "${x}${x}",
    "$01",
    "$00",
    "${0}",
    "$1꟏",
];

const NAME_INPUTS: &[&str] = &["", "a", "ab", "abc", "aK", "abb", "aaa", "aKb"];

// ---------- Cost heuristics ----------

/// Largest lower bound and largest finite upper bound of every counted repeat, ignoring quoted literals and
/// escaped braces. Used to keep repeated expensive seeds out of the product DFA.
fn repeat_bounds(pattern: &str) -> (usize, usize) {
    let bytes = pattern.as_bytes();
    let mut at = 0;
    let mut quoted = false;
    let mut max_min = 0;
    let mut max_max = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => {
                if at + 1 < bytes.len() {
                    match bytes[at + 1] {
                        b'Q' => quoted = true,
                        b'E' => quoted = false,
                        _ => {}
                    }
                    at += 2;
                } else {
                    at += 1;
                }
            }
            b'{' if !quoted => {
                let start = at + 1;
                let mut end = start;
                while end < bytes.len() && bytes[end].is_ascii_digit() {
                    end += 1;
                }
                if end == start {
                    at += 1;
                    continue;
                }
                let min: usize = pattern[start..end].parse().unwrap_or(usize::MAX);
                let (max, close) = if end < bytes.len() && bytes[end] == b',' {
                    let max_start = end + 1;
                    let mut max_end = max_start;
                    while max_end < bytes.len() && bytes[max_end].is_ascii_digit() {
                        max_end += 1;
                    }
                    let max = if max_end == max_start {
                        usize::MAX
                    } else {
                        pattern[max_start..max_end].parse().unwrap_or(usize::MAX)
                    };
                    (max, max_end)
                } else {
                    (min, end)
                };
                if close < bytes.len() && bytes[close] == b'}' {
                    max_min = max_min.max(min);
                    if max != usize::MAX {
                        max_max = max_max.max(max);
                    }
                    at = close + 1;
                } else {
                    at += 1;
                }
            }
            _ => at += 1,
        }
    }
    (max_min, max_max)
}

fn is_expensive(pattern: &str) -> bool {
    if pattern.len() > 512 {
        return true;
    }
    let (min, max) = repeat_bounds(pattern);
    min > 64 || max > 256
}

// ---------- Generation ----------

fn scalar_between(rng: &mut Rng, lo: u32, hi: u32) -> char {
    let mut hi = hi.min(0x10_FFFF);
    let mut lo = lo.min(hi);
    if lo >= 0xD800 && hi <= 0xDFFF {
        lo = 0xE000;
        hi = 0xE000;
    }
    for _ in 0..64 {
        let value = lo + rng.below((hi - lo + 1) as usize) as u32;
        if let Some(ch) = char::from_u32(value) {
            return ch;
        }
    }
    '\u{FFFD}'
}

/// The nearest scalar a UTF-8 haystack can hold: surrogates move just outside `D800..=DFFF`.
fn haystack_char(value: i64) -> char {
    let value = value.clamp(0, 0x10_FFFF) as u32;
    char::from_u32(value).unwrap_or(if value < 0xDC00 { '\u{D7FF}' } else { '\u{E000}' })
}

fn push_char(out: &mut String, ch: char) {
    if out.len() + ch.len_utf8() <= MAX_INPUT_BYTES {
        out.push(ch);
    }
}

fn unicode_char(rng: &mut Rng, tables: &Tables) -> char {
    match rng.below(100) {
        0..=39 if !tables.samples.is_empty() => {
            let index = rng.below(tables.samples.len());
            let value = i64::from(u32::from(tables.samples[index]));
            haystack_char(value + rng.range(0, 2) as i64 - 1)
        }
        40..=69 if !tables.orbits.is_empty() => {
            let orbit = &tables.orbits[rng.below(tables.orbits.len())];
            orbit[rng.below(orbit.len())]
        }
        _ => scalar_between(rng, 0, 0x10_FFFF),
    }
}

fn random_input_char(rng: &mut Rng, tables: &Tables) -> char {
    match rng.below(100) {
        0..=29 => rng.pick(LITERALS),
        30..=59 => rng.pick(BOUNDARY_CHARS),
        60..=84 => unicode_char(rng, tables),
        _ => scalar_between(rng, 0, 0x10_FFFF),
    }
}

fn property_escape(rng: &mut Rng, tables: &Tables) -> String {
    let name = if tables.properties.is_empty() {
        rng.pick(PROPERTY_FALLBACKS).to_string()
    } else {
        tables.properties[rng.below(tables.properties.len())].name.clone()
    };
    let polarity = if rng.percent(30) { 'P' } else { 'p' };
    let caret = if rng.percent(20) { "^" } else { "" };
    if name.chars().count() == 1 && rng.percent(40) {
        format!("\\{polarity}{name}")
    } else {
        format!("\\{polarity}{{{caret}{name}}}")
    }
}

fn property_node(rng: &mut Rng, tables: &Tables) -> Node {
    if rng.percent(60) {
        Node::Escape(property_escape(rng, tables))
    } else {
        Node::Escape(hex_escape(u32::from(scalar_between(rng, 0, 0x10_FFFF))))
    }
}

fn class_item(rng: &mut Rng, tables: &Tables) -> String {
    match rng.below(100) {
        0..=34 => class_char(rng.pick(LITERALS)),
        35..=49 => {
            let low = scalar_between(rng, 0, 0x10_FFFF);
            let high = scalar_between(rng, u32::from(low), 0x10_FFFF);
            format!("{}-{}", hex_escape(u32::from(low)), hex_escape(u32::from(high)))
        }
        50..=64 => rng.pick(PERL_CLASSES).to_string(),
        65..=79 => rng.pick(POSIX_CLASSES).to_string(),
        80..=94 if !tables.properties.is_empty() => property_escape(rng, tables),
        _ => hex_escape(u32::from(scalar_between(rng, 0, 0x10_FFFF))),
    }
}

fn class_node(rng: &mut Rng, tables: &Tables) -> Node {
    let mut items = Vec::new();
    for _ in 0..1 + rng.below(3) {
        items.push(class_item(rng, tables));
    }
    Node::Class(Class { negated: rng.percent(25), items })
}

fn random_rep(rng: &mut Rng) -> Rep {
    match rng.below(12) {
        0 => Rep::Star,
        1 => Rep::Plus,
        2 => Rep::Opt,
        3 => Rep::Exact(0),
        4 => Rep::Exact(1),
        5 => Rep::Exact(2),
        6 => Rep::Exact(3),
        7 => Rep::Bounded(0, 1),
        8 => Rep::Bounded(0, 2),
        9 => Rep::Bounded(1, 3),
        10 => Rep::Bounded(2, 5),
        _ => Rep::AtLeast(1),
    }
}

fn leaf(rng: &mut Rng, tables: &Tables) -> Node {
    match rng.below(100) {
        0..=49 => Node::Literal(rng.pick(LITERALS)),
        50..=69 => Node::Escape(rng.pick(ESCAPES).to_string()),
        70..=84 => class_node(rng, tables),
        _ => property_node(rng, tables),
    }
}

fn atom(rng: &mut Rng, tables: &Tables) -> Node {
    match rng.below(100) {
        0..=29 => property_node(rng, tables),
        30..=54 => class_node(rng, tables),
        55..=69 => Node::Escape(rng.pick(ESCAPES).to_string()),
        70..=84 => Node::Any,
        85..=94 => Node::Anchor(rng.pick(ANCHORS)),
        _ => Node::Empty,
    }
}

fn random_node(rng: &mut Rng, tables: &Tables, depth: u8, budget: &mut usize) -> Node {
    if *budget == 0 || depth == 0 {
        return leaf(rng, tables);
    }
    *budget -= 1;
    match rng.below(100) {
        0..=19 => leaf(rng, tables),
        20..=29 => atom(rng, tables),
        30..=49 => {
            let kind = match rng.below(100) {
                0..=39 => Group::Capture,
                40..=59 => Group::NonCapture,
                60..=84 => Group::Named { name: rng.pick(GROUP_NAMES).to_string(), angle: rng.percent(50) },
                85..=94 => Group::Flags(rng.pick(FLAGS).to_string()),
                _ => return Node::Directive(rng.pick(FLAGS).to_string()),
            };
            Node::Group(kind, Box::new(random_node(rng, tables, depth - 1, budget)))
        }
        50..=59 => {
            let count = 2 + rng.below(3);
            let mut branches = Vec::with_capacity(count);
            for _ in 0..count {
                if rng.percent(8) {
                    branches.push(Node::Empty);
                } else {
                    branches.push(random_node(rng, tables, depth - 1, budget));
                }
            }
            Node::Alt(branches)
        }
        60..=74 => {
            let base = wrap_before_repeat(random_node(rng, tables, depth - 1, budget));
            Node::Repeat(Box::new(base), random_rep(rng), rng.percent(30))
        }
        _ => {
            let count = 2 + rng.below(3);
            let mut items = Vec::with_capacity(count);
            for _ in 0..count {
                items.push(random_node(rng, tables, depth - 1, budget));
            }
            Node::Seq(items)
        }
    }
}

// ---------- AST mutation ----------

fn mutate_subtree(rng: &mut Rng, tables: &Tables, node: &mut Node, depth: u8) {
    let children = node.child_count();
    if children == 0 || depth == 0 || rng.percent(30) {
        rewrite(rng, tables, node, depth);
        return;
    }
    let index = rng.below(children);
    match node.child_mut(index) {
        Some(child) => mutate_subtree(rng, tables, child, depth - 1),
        None => rewrite(rng, tables, node, depth),
    }
}

fn rewrite(rng: &mut Rng, tables: &Tables, node: &mut Node, depth: u8) {
    if let Node::Class(class) = node {
        if rng.percent(60) {
            mutate_class(rng, tables, class);
            return;
        }
    }
    match rng.below(100) {
        0..=19 => {
            let mut budget = 16;
            let replacement = random_node(rng, tables, if depth > 1 { 2 } else { 1 }, &mut budget);
            *node = replacement;
        }
        20..=29 => {
            let old = std::mem::replace(node, Node::Empty);
            *node = Node::Group(Group::NonCapture, Box::new(old));
        }
        30..=39 => {
            let old = std::mem::replace(node, Node::Empty);
            *node = Node::Repeat(Box::new(wrap_before_repeat(old)), random_rep(rng), rng.percent(35));
        }
        40..=49 => {
            let old = std::mem::replace(node, Node::Empty);
            let mut budget = 12;
            let branch = random_node(rng, tables, 2, &mut budget);
            let branches = match old {
                Node::Alt(mut branches) => {
                    branches.push(branch);
                    branches
                }
                other => vec![other, branch],
            };
            *node = Node::Alt(branches);
        }
        50..=59 => {
            let copy = node.clone();
            let old = std::mem::replace(node, Node::Empty);
            *node = Node::Seq(vec![old, copy]);
        }
        60..=69 => {
            let old = std::mem::replace(node, Node::Empty);
            let kind = match rng.below(3) {
                0 => Group::Capture,
                1 => Group::NonCapture,
                _ => Group::Named { name: rng.pick(GROUP_NAMES).to_string(), angle: rng.percent(50) },
            };
            *node = Node::Group(kind, Box::new(old));
        }
        70..=79 => {
            let old = std::mem::replace(node, Node::Empty);
            let anchor = rng.pick(ANCHORS);
            let sequence = if rng.percent(50) {
                vec![Node::Anchor(anchor), old]
            } else {
                vec![old, Node::Anchor(anchor)]
            };
            *node = Node::Seq(sequence);
        }
        80..=89 => {
            let old = std::mem::replace(node, Node::Empty);
            if rng.percent(50) {
                *node = Node::Seq(vec![Node::Directive(rng.pick(FLAGS).to_string()), old]);
            } else {
                *node = Node::Group(Group::Flags(rng.pick(FLAGS).to_string()), Box::new(old));
            }
        }
        90..=95 => {
            let old = std::mem::replace(node, Node::Empty);
            *node = Node::Alt(vec![old, Node::Empty]);
        }
        _ => *node = Node::Empty,
    }
}

fn mutate_class(rng: &mut Rng, tables: &Tables, class: &mut Class) {
    match rng.below(4) {
        0 => class.negated = !class.negated,
        1 if class.items.len() > 1 => {
            let index = rng.below(class.items.len());
            class.items.remove(index);
        }
        2 if !class.items.is_empty() => {
            let index = rng.below(class.items.len());
            let item = class.items[index].clone();
            class.items.push(item);
        }
        _ => class.items.push(class_item(rng, tables)),
    }
    if class.items.is_empty() {
        class.items.push("a".into());
    }
}

/// Deletes structure instead of growing it, for seeds whose pattern is already expensive.
fn shrink(rng: &mut Rng, node: &mut Node) {
    let replacement = match node {
        Node::Seq(items) | Node::Alt(items) if items.len() > 1 => {
            let index = rng.below(items.len());
            Some(items.remove(index))
        }
        Node::Repeat(inner, ..) | Node::Group(_, inner) => Some(std::mem::replace(inner.as_mut(), Node::Empty)),
        _ => None,
    };
    match replacement {
        Some(replacement) => *node = replacement,
        None => *node = Node::Literal(rng.pick(LITERALS)),
    }
}

// ---------- Haystack and replacement helpers ----------

/// Characters a pattern can plausibly match: its own alphanumerics and `\x{H}` scalars, their fold partners, table
/// samples and U+FFFD.
fn pool_for(pattern: &str, tables: &Tables) -> Vec<char> {
    let mut pool = Vec::new();
    let chars: Vec<char> = pattern.chars().collect();
    let mut at = 0;
    while at < chars.len() {
        if chars[at] == '\\' {
            if at + 2 < chars.len() && chars[at + 1] == 'x' && chars[at + 2] == '{' {
                let mut end = at + 3;
                let mut hex = String::new();
                while end < chars.len() && chars[end] != '}' {
                    hex.push(chars[end]);
                    end += 1;
                }
                if end < chars.len() {
                    if let Ok(value) = u32::from_str_radix(&hex, 16) {
                        if let Some(ch) = char::from_u32(value) {
                            pool.push(ch);
                        }
                    }
                    at = end + 1;
                    continue;
                }
            }
            at += 2;
            continue;
        }
        let ch = chars[at];
        if ch.is_alphanumeric() {
            pool.push(ch);
        }
        at += 1;
    }
    let step = (tables.samples.len() / 8).max(1);
    for &sample in tables.samples.iter().step_by(step).take(8) {
        pool.push(sample);
    }
    pool.push('\u{FFFD}');
    let original = pool.len();
    for index in 0..original {
        let ch = pool[index];
        for partner in tables.fold_partners(ch) {
            pool.push(partner);
        }
    }
    if pool.is_empty() {
        pool.push('a');
    }
    pool
}

/// Applies 1-3 structural edits (insert, delete, overwrite, splice, duplicate) on scalar boundaries.
fn perturb_input(rng: &mut Rng, base: &str, tables: &Tables) -> String {
    let mut chars: Vec<char> = base.chars().collect();
    for _ in 0..1 + rng.below(3) {
        let len = chars.len();
        match rng.below(6) {
            0 => {
                let at = rng.range(0, len);
                chars.insert(at, random_input_char(rng, tables));
            }
            1 if len > 0 => {
                let at = rng.below(len);
                let end = (at + 1 + rng.below(3)).min(len);
                let _ = chars.drain(at..end);
            }
            2 if len > 0 => {
                let at = rng.below(len);
                chars[at] = random_input_char(rng, tables);
            }
            3 if len > 0 => {
                let from = rng.below(len);
                let end = (from + 1 + rng.below(6)).min(len);
                let piece: Vec<char> = chars[from..end].to_vec();
                let at = rng.range(0, len);
                let _ = chars.splice(at..at, piece);
            }
            4 => {
                let ch = random_input_char(rng, tables);
                for _ in 0..1 + rng.below(4) {
                    chars.push(ch);
                }
            }
            _ => {
                let at = rng.range(0, len);
                chars.insert(at, scalar_between(rng, 0, 0x10_FFFF));
            }
        }
        if chars.len() > MAX_INPUT_CHARS {
            chars.truncate(MAX_INPUT_CHARS);
        }
    }
    chars.into_iter().collect()
}

fn mutate_replacement(rng: &mut Rng, base: &str) -> String {
    let mut chars: Vec<char> = base.chars().collect();
    for _ in 0..1 + rng.below(3) {
        match rng.below(6) {
            0 => {
                let at = rng.range(0, chars.len());
                chars.insert(at, rng.pick(&['$', '{', '}', '0', '1', '9', 'x', '_', '\u{A7CF}']));
            }
            1 if !chars.is_empty() => {
                let at = rng.below(chars.len());
                chars.remove(at);
            }
            2 => {
                chars.push('$');
                chars.push('1');
            }
            3 if chars.len() > 1 => {
                let from = rng.below(chars.len());
                let end = (from + 1 + rng.below(4)).min(chars.len());
                let piece: Vec<char> = chars[from..end].to_vec();
                chars.extend(piece);
            }
            4 => chars.insert(0, '{'),
            _ => {
                let at = rng.range(0, chars.len());
                chars.insert(at, '\u{A7CF}');
            }
        }
    }
    if chars.len() > 64 {
        chars.truncate(64);
    }
    chars.into_iter().collect()
}

fn sample_strings(rng: &mut Rng, pool: &[&str], count: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(count);
    if pool.is_empty() {
        return out;
    }
    out.push(pool[0].to_string());
    for _ in 1..count {
        out.push(pool[rng.below(pool.len())].to_string());
    }
    out
}

// ---------- Fuzzer ----------

pub struct Fuzzer {
    rng: Rng,
    tables: Tables,
    /// Feedback corpus entries, in file order.
    seeds: Vec<Case>,
    replay: usize,
    derived: usize,
    tick: u64,
    property_cursor: usize,
    orbit_cursor: usize,
    target_cursor: usize,
    /// Recent ASTs (corpus patterns and generated subtrees) used as mutation bases.
    reservoir: Vec<Node>,
    last_pattern: Option<String>,
    last_input: Option<String>,
    last_replacement: Option<String>,
}

impl Fuzzer {
    /// Seeds the stream with every feedback entry and the live Go Unicode tables.
    pub fn new(feedback: &[crate::corpus::FeedbackEntry], unicode: UnicodeTables) -> Self {
        let tables = Tables::build(unicode);
        let mut reservoir = Vec::new();
        for pattern in ["a+", "(a|b)*c", "\\p{L}+", "(?i:é)", "(?:ab|cd)+", "\\d{0,3}"] {
            if let Some(node) = parse_pattern(pattern) {
                reservoir.push(node);
            }
        }
        let mut seeds = Vec::with_capacity(feedback.len());
        for entry in feedback {
            if let Some(node) = parse_pattern(&entry.pattern) {
                if reservoir.len() < RESERVOIR {
                    reservoir.push(node);
                }
            }
            seeds.push(Case {
                pattern: entry.pattern.clone(),
                inputs: vec![entry.input.clone()],
                replacement: entry.replacement.clone(),
            });
        }
        Self {
            rng: Rng::new(SEED),
            tables,
            seeds,
            replay: 0,
            derived: 0,
            tick: 0,
            property_cursor: 0,
            orbit_cursor: 0,
            target_cursor: 0,
            reservoir,
            last_pattern: None,
            last_input: None,
            last_replacement: None,
        }
    }

    /// Next case in the deterministic stream: exact corpus replay, then one pattern/haystack/replacement derivation
    /// per entry, then a fixed mix of table sweeps, structured generation, AST mutation, targeted D1 families and
    /// haystack stress.
    pub fn next(&mut self) -> Case {
        let case = if self.replay < self.seeds.len() {
            let case = self.seeds[self.replay].clone();
            self.replay += 1;
            case
        } else if self.derived < self.seeds.len() * DERIVATIONS {
            let index = self.derived;
            self.derived += 1;
            let seed = self.seeds[index / DERIVATIONS].clone();
            self.derive(&seed, index % DERIVATIONS)
        } else {
            let tick = self.tick;
            self.tick += 1;
            match tick % 8 {
                0 => self.property_case(),
                1 => self.orbit_case(),
                2 | 6 => self.structured_case(),
                3 | 7 => self.mutation_case(),
                4 => self.targeted_case(),
                _ => self.haystack_case(),
            }
        };
        self.remember(&case);
        case
    }

    fn remember(&mut self, case: &Case) {
        self.last_pattern = Some(case.pattern.clone());
        self.last_input = case.inputs.first().cloned();
        self.last_replacement = Some(case.replacement.clone());
    }

    /// Derives one mutation of the named field of `seed`; the other two fields stay as the feedback entry had them.
    fn derive(&mut self, seed: &Case, kind: usize) -> Case {
        let mut case = seed.clone();
        let base_input = case.inputs.first().cloned().unwrap_or_default();
        match kind {
            0 => {
                let expensive = is_expensive(&case.pattern);
                case.pattern = self.mutated_pattern(&case.pattern, expensive);
                let pool = pool_for(&case.pattern, &self.tables);
                case.inputs = self.inputs_from(&pool);
            }
            1 => {
                case.inputs = vec![perturb_input(&mut self.rng, &base_input, &self.tables)];
                if self.rng.percent(50) {
                    case.inputs.push(perturb_input(&mut self.rng, &base_input, &self.tables));
                }
            }
            _ => case.replacement = mutate_replacement(&mut self.rng, &case.replacement),
        }
        case
    }

    fn mutated_pattern(&mut self, pattern: &str, expensive: bool) -> String {
        if let Some(mut node) = parse_pattern(pattern) {
            if expensive {
                shrink(&mut self.rng, &mut node);
            } else {
                mutate_subtree(&mut self.rng, &self.tables, &mut node, 2);
            }
            let mut rendered = String::new();
            render(&node, &mut rendered);
            if rendered.len() <= MAX_PATTERN && !is_expensive(&rendered) {
                return rendered;
            }
        }
        let mut rendered = String::new();
        push_literal(&mut rendered, self.rng.pick(LITERALS));
        rendered
    }

    fn inputs_from(&mut self, pool: &[char]) -> Vec<String> {
        let count = 1 + self.rng.below(4);
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(self.input_from_pool(pool));
        }
        out
    }

    fn input_from_pool(&mut self, pool: &[char]) -> String {
        let length = match self.rng.below(100) {
            0..=9 => 0,
            10..=54 => 1 + self.rng.below(8),
            55..=89 => 8 + self.rng.below(32),
            _ => 40 + self.rng.below(80),
        };
        let mut out = String::new();
        for _ in 0..length {
            let ch = match self.rng.below(100) {
                0..=49 if !pool.is_empty() => {
                    let index = self.rng.below(pool.len());
                    pool[index]
                }
                50..=69 => self.rng.pick(BOUNDARY_CHARS),
                70..=84 => scalar_between(&mut self.rng, 0, 0x10_FFFF),
                85..=94 => self.rng.pick(LITERALS),
                _ => unicode_char(&mut self.rng, &self.tables),
            };
            push_char(&mut out, ch);
        }
        out
    }

    /// Every boundary scalar plus a spread of the oracle's samples, fold-orbit heads and random Unicode scalars.
    fn boundary_input(&mut self) -> String {
        let mut out = String::new();
        for &ch in BOUNDARY_CHARS {
            push_char(&mut out, ch);
        }
        if !self.tables.samples.is_empty() {
            let step = (self.tables.samples.len() / 48).max(1);
            for &sample in self.tables.samples.iter().step_by(step).take(48) {
                push_char(&mut out, sample);
            }
        }
        for orbit in self.tables.orbits.iter().take(8) {
            if let Some(&member) = orbit.first() {
                push_char(&mut out, member);
            }
        }
        for _ in 0..16 {
            push_char(&mut out, unicode_char(&mut self.rng, &self.tables));
        }
        out
    }

    fn build_replacement(&mut self, captures: usize, names: &[String]) -> String {
        let mut out = String::new();
        for _ in 0..self.rng.range(0, 4) {
            match self.rng.below(100) {
                0..=29 => out.push_str(REPL_TOKENS[self.rng.below(REPL_TOKENS.len())]),
                30..=49 => {
                    let group = self.rng.range(0, captures + 1);
                    if self.rng.percent(50) {
                        out.push('$');
                        out.push_str(&group.to_string());
                    } else {
                        out.push_str("${");
                        out.push_str(&group.to_string());
                        out.push('}');
                    }
                }
                50..=69 if !names.is_empty() => {
                    let index = self.rng.below(names.len());
                    if self.rng.percent(50) {
                        out.push('$');
                        out.push_str(&names[index]);
                    } else {
                        out.push_str("${");
                        out.push_str(&names[index]);
                        out.push('}');
                    }
                }
                70..=89 => out.push_str(LITERAL_REPLACEMENTS[self.rng.below(LITERAL_REPLACEMENTS.len())]),
                90..=94 => out.push('\u{A7CF}'),
                _ => out.push(self.rng.pick(LITERALS)),
            }
        }
        out
    }

    fn simple_replacement(&mut self) -> String {
        let tokens: &[&str] = &["<$0>", "", "$$", "[$1]", "${1}", "$0$0", "$1W", "${1}${2}"];
        tokens[self.rng.below(tokens.len())].to_string()
    }

    fn push_reservoir(&mut self, node: Node) {
        if self.reservoir.len() < RESERVOIR {
            self.reservoir.push(node);
        } else {
            let index = (self.tick as usize) % RESERVOIR;
            self.reservoir[index] = node;
        }
    }

    fn structured_case(&mut self) -> Case {
        let mut budget = 40;
        let node = random_node(&mut self.rng, &self.tables, 3, &mut budget);
        let mut pattern = String::new();
        render(&node, &mut pattern);
        let (captures, names) = counted(&node);
        let pool = pool_for(&pattern, &self.tables);
        let inputs = self.inputs_from(&pool);
        let replacement = self.build_replacement(captures, &names);
        self.push_reservoir(node);
        Case { pattern, inputs, replacement }
    }

    fn mutation_case(&mut self) -> Case {
        let mut node = if self.reservoir.is_empty() {
            let mut budget = 24;
            random_node(&mut self.rng, &self.tables, 2, &mut budget)
        } else {
            let index = self.rng.below(self.reservoir.len());
            self.reservoir[index].clone()
        };
        let mut pattern = String::new();
        render(&node, &mut pattern);
        if is_expensive(&pattern) {
            shrink(&mut self.rng, &mut node);
        }
        for _ in 0..1 + self.rng.below(3) {
            mutate_subtree(&mut self.rng, &self.tables, &mut node, 2);
        }
        pattern.clear();
        render(&node, &mut pattern);
        if pattern.len() > MAX_PATTERN || is_expensive(&pattern) {
            let mut budget = 16;
            node = random_node(&mut self.rng, &self.tables, 2, &mut budget);
            pattern.clear();
            render(&node, &mut pattern);
        }
        let (captures, names) = counted(&node);
        let pool = pool_for(&pattern, &self.tables);
        let inputs = self.inputs_from(&pool);
        let replacement = self.build_replacement(captures, &names);
        self.push_reservoir(node);
        Case { pattern, inputs, replacement }
    }

    /// Walks categories, scripts and aliases in oracle order; a run of `3 * property_count` calls covers them all.
    fn property_case(&mut self) -> Case {
        if self.tables.properties.is_empty() {
            return self.structured_case();
        }
        let index = self.property_cursor % self.tables.properties.len();
        self.property_cursor = index + 1;
        let (name, samples) = {
            let property = &self.tables.properties[index];
            (property.name.clone(), property.samples.clone())
        };
        let braced = name.chars().count() > 1;
        let polarity = if self.rng.percent(30) { 'P' } else { 'p' };
        let caret = if self.rng.percent(25) { "^" } else { "" };
        let pattern = if !braced && self.rng.percent(40) {
            format!("\\{polarity}{name}")
        } else {
            format!("\\{polarity}{{{caret}{name}}}")
        };
        let mut inputs = Vec::new();
        if !samples.is_empty() {
            let direct: String = samples.iter().take(16).copied().collect();
            inputs.push(direct);
            let mut folds = String::new();
            for &sample in samples.iter().take(16) {
                for partner in self.tables.fold_partners(sample) {
                    push_char(&mut folds, partner);
                }
            }
            if folds.is_empty() {
                folds.push('\u{FFFD}');
            }
            folds.push_str("aA _1\n");
            inputs.push(folds);
            let mut neighbours = String::new();
            for &sample in samples.iter().take(8) {
                let value = i64::from(u32::from(sample));
                push_char(&mut neighbours, haystack_char(value - 1));
                push_char(&mut neighbours, haystack_char(value + 1));
            }
            inputs.push(neighbours);
        }
        inputs.push(self.boundary_input());
        if self.rng.percent(50) {
            let pool = pool_for(&pattern, &self.tables);
            inputs.push(self.input_from_pool(&pool));
        }
        let replacement = self.simple_replacement();
        Case { pattern, inputs, replacement }
    }

    /// Walks every `unicode.SimpleFold` orbit in oracle order, using each member both as pattern and as haystack.
    fn orbit_case(&mut self) -> Case {
        if self.tables.orbits.is_empty() {
            return self.structured_case();
        }
        let index = self.orbit_cursor % self.tables.orbits.len();
        self.orbit_cursor = index + 1;
        let orbit = self.tables.orbits[index].clone();
        let first = orbit[0];
        let last = orbit[orbit.len() - 1];
        let middle = orbit[orbit.len() / 2];
        let pattern = match self.rng.below(4) {
            0 => format!("(?i){}", hex_escape(u32::from(first))),
            1 => format!("(?i)[{}-{}]", hex_escape(u32::from(first)), hex_escape(u32::from(last))),
            2 => {
                let mut alternation = String::from("(?i)(?:");
                for (position, member) in orbit.iter().enumerate() {
                    if position > 0 {
                        alternation.push('|');
                    }
                    alternation.push_str(&hex_escape(u32::from(*member)));
                }
                alternation.push(')');
                alternation
            }
            _ => hex_escape(u32::from(middle)),
        };
        let orbit_text: String = orbit.iter().copied().collect();
        let mut inputs = Vec::new();
        inputs.push(orbit_text.clone());
        inputs.push(format!("{orbit_text}aA _1\n"));
        let mut neighbours = String::new();
        for member in &orbit {
            let value = i64::from(u32::from(*member));
            push_char(&mut neighbours, haystack_char(value - 1));
            push_char(&mut neighbours, haystack_char(value + 1));
        }
        inputs.push(neighbours);
        inputs.push(self.boundary_input());
        let replacement = self.simple_replacement();
        Case { pattern, inputs, replacement }
    }

    /// Reuses the previous pattern and perturbs the previous haystack, so unrestricted scalars reach a real grammar.
    fn haystack_case(&mut self) -> Case {
        let pattern = match self.last_pattern.clone() {
            Some(pattern) => pattern,
            None => {
                let mut budget = 16;
                let node = random_node(&mut self.rng, &self.tables, 2, &mut budget);
                let mut rendered = String::new();
                render(&node, &mut rendered);
                rendered
            }
        };
        let mut inputs = Vec::new();
        if let Some(previous) = self.last_input.clone() {
            inputs.push(perturb_input(&mut self.rng, &previous, &self.tables));
        }
        inputs.push(self.boundary_input());
        let pool = pool_for(&pattern, &self.tables);
        inputs.push(self.input_from_pool(&pool));
        let replacement = match self.last_replacement.clone() {
            Some(previous) => mutate_replacement(&mut self.rng, &previous),
            None => self.simple_replacement(),
        };
        Case { pattern, inputs, replacement }
    }

    /// Deterministic rotation over the D1 families; every static entry is reached every `5 * family_len` calls.
    fn targeted_case(&mut self) -> Case {
        let ticket = self.target_cursor;
        self.target_cursor = ticket.wrapping_add(1);
        match ticket % 5 {
            0 => {
                let slot = ticket / 5;
                let token = SURROGATE_ESCAPES[slot % SURROGATE_ESCAPES.len()];
                let form = SURROGATE_FORMS[(slot / SURROGATE_ESCAPES.len()) % SURROGATE_FORMS.len()];
                let pattern = form.replace("{}", token);
                let inputs = sample_strings(&mut self.rng, SURROGATE_INPUTS, 4);
                let replacement = self.simple_replacement();
                Case { pattern, inputs, replacement }
            }
            1 => {
                let slot = ticket / 5;
                let base = NESTED_QUANTIFIERS[slot % NESTED_QUANTIFIERS.len()];
                let pattern = if (slot / NESTED_QUANTIFIERS.len()) % 2 == 0 {
                    base.to_string()
                } else {
                    format!("^(?:{base})$")
                };
                let inputs = sample_strings(&mut self.rng, QUANTIFIER_INPUTS, 5);
                let replacement = self.simple_replacement();
                Case { pattern, inputs, replacement }
            }
            2 => {
                let slot = ticket / 5;
                let base = ALTERNATIONS[slot % ALTERNATIONS.len()];
                let pattern = if (slot / ALTERNATIONS.len()) % 2 == 0 {
                    base.to_string()
                } else {
                    format!("(?U){base}")
                };
                let inputs = sample_strings(&mut self.rng, ALTERNATION_INPUTS, 4);
                let replacement = self.simple_replacement();
                Case { pattern, inputs, replacement }
            }
            3 => {
                let slot = ticket / 5;
                let (pattern, template) = ZERO_REPEATS[slot % ZERO_REPEATS.len()];
                let replacement = if (slot / ZERO_REPEATS.len()) % 2 == 0 {
                    template.to_string()
                } else {
                    mutate_replacement(&mut self.rng, template)
                };
                let inputs = sample_strings(&mut self.rng, ZERO_INPUTS, 3);
                Case { pattern: pattern.to_string(), inputs, replacement }
            }
            _ => {
                let slot = ticket / 5;
                let pattern = NAME_PATTERNS[slot % NAME_PATTERNS.len()];
                let template = NAME_TEMPLATES[(slot / NAME_PATTERNS.len()) % NAME_TEMPLATES.len()];
                let inputs = sample_strings(&mut self.rng, NAME_INPUTS, 4);
                Case { pattern: pattern.to_string(), inputs, replacement: template.to_string() }
            }
        }
    }
}
