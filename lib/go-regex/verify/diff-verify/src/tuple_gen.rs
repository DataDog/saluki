//! Deterministic generator of arbitrary `(pattern, input, replacement)` tuples across the Go regex grammar.
//!
//! The grammar building blocks mirror `lib/go-regex/fuzz/src/lib.rs` (literals, escapes, character classes, POSIX and
//! Unicode properties, `\Q...\E`, flag directives, capture / named / duplicate / digit-leading groups, quantifiers,
//! alternations, anchors, `\b` / `\B`, UTF-8 haystacks and Go replacement templates), split into entries that are valid
//! Go syntax and *edge* entries that are invalid or sit on a Go limit, so one run spans both accepted and rejected
//! patterns. Tuple `i` of seed `s` depends only on `(s, i)`, so any run is exactly reproducible and a smaller run is a
//! prefix of a larger one.
//!
//! Unicode tokens are not a hardcoded subset: every category, script and category-alias name and every case-fold orbit
//! comes from go-oracle's `unicode_tables` op (see [`install`]), and scalars are drawn from all of `0..=0x10FFFF`. The
//! stream mixes three [`TupleKind`]s: grammar-structured tuples, unrestricted UTF-8 tuples (pure random scalars or
//! splice / insert / delete perturbations of grammar tuples) and full-Unicode tuples. [`unicode_sweep`] additionally
//! covers every property name and fold orbit deterministically.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::Deserialize;

/// Which sub-stream produced a tuple.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TupleKind {
    Grammar,
    Unrestricted,
    Unicode,
}

impl TupleKind {
    pub(crate) const ALL: [Self; 3] = [Self::Grammar, Self::Unrestricted, Self::Unicode];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Grammar => "grammar",
            Self::Unrestricted => "unrestricted UTF-8",
            Self::Unicode => "full-Unicode",
        }
    }
}

/// One generated differential case.
#[derive(Clone, Debug)]
pub(crate) struct Tuple {
    pub(crate) pattern: String,
    pub(crate) input: String,
    pub(crate) replacement: String,
    pub(crate) kind: TupleKind,
}

impl std::fmt::Display for Tuple {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "(pattern={:?}, input={:?}, replacement={:?})", self.pattern, self.input, self.replacement)
    }
}

/// One Unicode property as go-oracle reports it: its name and sample members (endpoints of its table ranges, including
/// its fold table). Samples are `u32` because `Cs` samples are surrogates.
#[derive(Deserialize, Debug)]
pub(crate) struct UnicodeProperty {
    pub(crate) name: String,
    pub(crate) samples: Vec<u32>,
}

/// Response of go-oracle's `unicode_tables` op.
#[derive(Deserialize, Debug)]
pub(crate) struct UnicodeTablesResp {
    go_version: String,
    unicode_version: String,
    categories: Vec<UnicodeProperty>,
    scripts: Vec<UnicodeProperty>,
    category_aliases: Vec<UnicodeProperty>,
    fold_orbits: Vec<Vec<u32>>,
}

/// The complete Go Unicode tables every generator draws from.
pub(crate) struct Tables {
    pub(crate) go_version: String,
    pub(crate) unicode_version: String,
    pub(crate) categories: Vec<UnicodeProperty>,
    pub(crate) scripts: Vec<UnicodeProperty>,
    pub(crate) category_aliases: Vec<UnicodeProperty>,
    /// Every `unicode.SimpleFold` cycle of length at least 2, starting at its smallest member.
    pub(crate) fold_orbits: Vec<Vec<char>>,
    /// Valid scalar samples of every property, in table order.
    samples: Vec<char>,
    /// Index in `fold_orbits` of every scalar that has a fold partner.
    orbit_of: HashMap<char, usize>,
}

impl Tables {
    fn new(resp: UnicodeTablesResp) -> Result<Self, String> {
        if resp.categories.is_empty() || resp.scripts.is_empty() {
            return Err("unicode_tables returned an empty category or script list".into());
        }
        let mut fold_orbits = Vec::with_capacity(resp.fold_orbits.len());
        let mut orbit_of = HashMap::new();
        for orbit in resp.fold_orbits {
            let orbit: Vec<char> = orbit
                .iter()
                .map(|&scalar| char::from_u32(scalar).ok_or(format!("fold orbit member {scalar:#x} is not a scalar")))
                .collect::<Result<_, _>>()?;
            if orbit.len() < 2 {
                return Err(format!("fold orbit {orbit:?} has fewer than 2 members"));
            }
            for &member in &orbit {
                if orbit_of.insert(member, fold_orbits.len()).is_some() {
                    return Err(format!("{member:?} appears in two fold orbits"));
                }
            }
            fold_orbits.push(orbit);
        }
        let mut tables = Self {
            go_version: resp.go_version,
            unicode_version: resp.unicode_version,
            categories: resp.categories,
            scripts: resp.scripts,
            category_aliases: resp.category_aliases,
            fold_orbits,
            samples: Vec::new(),
            orbit_of,
        };
        tables.samples = tables.properties().flat_map(|p| &p.samples).filter_map(|&s| char::from_u32(s)).collect();
        if tables.fold_orbits.is_empty() || tables.samples.is_empty() {
            return Err("unicode_tables returned no fold orbits or no samples".into());
        }
        Ok(tables)
    }

    /// Every property: categories, then scripts, then category aliases.
    pub(crate) fn properties(&self) -> impl Iterator<Item = &UnicodeProperty> {
        self.categories.iter().chain(&self.scripts).chain(&self.category_aliases)
    }

    fn property_count(&self) -> usize {
        self.categories.len() + self.scripts.len() + self.category_aliases.len()
    }

    fn property(&self, index: usize) -> &UnicodeProperty {
        self.properties().nth(index).expect("index below property_count")
    }

    /// The other members of `ch`'s fold orbit.
    fn fold_partners(&self, ch: char) -> impl Iterator<Item = char> + '_ {
        self.orbit_of.get(&ch).into_iter().flat_map(move |&orbit| self.fold_orbits[orbit].iter().copied()).filter(move |&c| c != ch)
    }
}

static TABLES: OnceLock<Tables> = OnceLock::new();

/// Installs the Unicode tables go-oracle reported. Must run before [`generate`] or [`unicode_sweep`].
pub(crate) fn install(resp: UnicodeTablesResp) -> Result<&'static Tables, String> {
    let tables = Tables::new(resp)?;
    if TABLES.set(tables).is_err() {
        return Err("tuple_gen Unicode tables are already installed".into());
    }
    Ok(tables_ref())
}

fn tables_ref() -> &'static Tables {
    TABLES.get().expect("tuple_gen::install must run before generating tuples")
}
pub(crate) fn go_unicode_version() -> &'static str {
    &tables_ref().unicode_version
}

/// The nearest scalar to `value` that a UTF-8 haystack can hold: surrogates move to the adjacent scalar outside
/// `D800..=DFFF` and values above `10FFFF` clamp.
fn haystack_char(value: i64) -> char {
    let value = value.clamp(0, 0x10_FFFF) as u32;
    char::from_u32(value).unwrap_or(if value < 0xDC00 { '\u{D7FF}' } else { '\u{E000}' })
}

/// `\x{H}` for any value, including surrogates and values above `10FFFF`.
fn hex_escape(value: u32) -> String {
    format!("\\x{{{value:X}}}")
}

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn for_tuple(seed: u64, index: u64) -> Self {
        let mut a = Self(seed);
        let mut b = Self(index ^ 0xD6E8_FEB8_6659_FD93);
        Self(a.next() ^ b.next().rotate_left(29))
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n`.
    fn below(&mut self, n: usize) -> usize {
        ((u128::from(self.next()) * n as u128) >> 64) as usize
    }

    /// Uniform in `lo..=hi`.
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

/// Literal characters that are valid anywhere in a Go pattern. Includes Unicode case-folding hazards.
const LITERALS: &[char] = &[
    'a', 'b', 'c', 'k', 'K', 's', 'S', 'A', 'B', 'x', 'y', 'z', '0', '1', '9', '_', '-', ' ', '\t', '\n', '\r', '\x0b',
    '\x0c', '\x00', '<', '>', '/', ':', '=', ',', '"', '\'', '@', '#', '%', '&', '~', '!', ']', '}', '{', 'é', 'É',
    '\u{212A}', 'ſ', 'İ', 'ı', 'ß', 'Σ', 'σ', 'ς', 'ǅ', '中', '😀', '\u{0661}', '\u{00a0}', 'e', '\u{0301}',
];

/// Characters with special syntax meaning in Go; without escaping they are usually, but not always, rejected.
const LITERAL_EDGES: &[char] = &['*', '+', '?', '(', ')', '[', '|', '^', '$', '.', '\\', '\u{7f}', '\u{ffff}'];

const ANCHORS: &[&str] = &["^", "$", ".", "\\A", "\\z", "\\b", "\\B", "\\b", "\\B", "^", "$"];

const ESCAPES: &[&str] = &[
    "\\d", "\\D", "\\s", "\\S", "\\w", "\\W", "\\a", "\\f", "\\n", "\\r", "\\t", "\\v", "\\<", "\\>", "\\{", "\\}",
    "\\[", "\\]", "\\.", "\\*", "\\+", "\\?", "\\\\", "\\|", "\\(", "\\)", "\\^", "\\$", "\\-", "\\/", "\\0", "\\00",
    "\\012", "\\141", "\\377", "\\x00", "\\x41", "\\x{61}", "\\x{000061}", "\\x{10FFFF}", "\\x{212A}", "\\pL", "\\PL",
    "\\pN", "\\PN", "\\p{Lu}", "\\p{^Lu}", "\\P{Lu}", "\\P{^Lu}", "\\p{Ll}", "\\p{Nd}", "\\p{Zs}", "\\p{Sc}",
    "\\p{Cf}", "\\p{Co}", "\\p{Any}", "\\p{^Any}", "\\P{Any}", "\\p{ASCII}", "\\P{ASCII}", "\\p{Latin}",
    "\\p{Greek}", "\\p{Han}", "\\p{Cyrillic}", "\\p{Arabic}", "\\p{Hiragana}", "\\p{Common}", "\\pZ", "\\Q\\E",
    "\\Qabc\\E", "\\Q[a-z]*+\\E", "\\Q\\\\E", "\\Q\\\\\\E", "\\Q(?i)\\E",
];

const ESCAPE_EDGES: &[&str] = &[
    "\\Z", "\\z", "\\1", "\\8", "\\9", "\\400", "\\777", "\\x", "\\x1", "\\x{}", "\\x{D800}", "\\x{DFFF}",
    "\\x{110000}", "\\x{FFFFFFFF}", "\\u0041", "\\p", "\\p{", "\\p{}", "\\p{^}", "\\p{Assigned}", "\\p{^Assigned}",
    "\\p{Cs}", "\\p{Surrogate}", "\\p{Foo}", "\\p{Garay}", "\\pX", "\\p{__upper case-let ter}", "\\Qend[", "\\e",
    "\\y", "\\cA", "\\N{LATIN SMALL LETTER A}", "\\g1", "\\k<x>", "\\X", "\\C", "\\G", "\\h", "\\R",
];

const CLASS_ITEMS: &[&str] = &[
    "a", "b", "A", "k", "s", "0", "-", "]", "[", "^", "\\]", "\\-", "\\\\", "\\^", "\\d", "\\D", "\\s", "\\S", "\\w",
    "\\W", "a-z", "A-Z", "0-9", "a-b-c", "a-\\d", "\\d-z", "a-[:alpha:]", "[:alpha:]-z", "\\0", "\\012-\\141",
    "\\x41", "\\x{61}", "\\x{10FFFF}", "\\x{D7FF}-\\x{E000}", "\\x{212A}", "é-ü", "中-龥", "ſ", "\u{212A}", "\\t",
    "\\n", "\\f", "\\a", "\\v", "[:alpha:]", "[:alnum:]", "[:^alnum:]", "[:lower:]", "[:^lower:]", "[:upper:]",
    "[:^upper:]", "[:digit:]", "[:space:]", "[:word:]", "[:ascii:]", "[:^ascii:]", "[:blank:]", "[:cntrl:]",
    "[:^cntrl:]", "[:graph:]", "[:print:]", "[:punct:]", "[:xdigit:]", "[:^word:]", "[:^digit:]", "[:^space:]",
    "[:^punct:]", "[:^xdigit:]", "[:^blank:]", "\\p{Lu}", "\\p{^Lu}", "\\P{Lu}", "\\P{^Lu}",
    "\\pL", "\\PN", "\\p{ASCII}", "\\p{^ASCII}", "\\P{ASCII}", "\\P{^ASCII}", "\\p{Any}", "\\p{^Any}", "\\P{^Any}",
    "\\p{Greek}", "\\p{Han}", "\\p{Cyrillic}", "\\p{Cs}", "\\p{^Cs}", "\\P{Cs}", "\\P{^Cs}", "\\p{Surrogate}",
    "\\P{^Surrogate}",
];

const CLASS_EDGES: &[&str] = &[
    "\\400", "\\x{D800}", "\\x{D900}-\\x{D800}", "z-a", "\\x{110000}", "[:foo:]", "[:alpha:", "[:^foo:]", "\\p{Foo}",
    "\\Z", "\\1", "\\b", "\\B", "\\A", "\\z", "[[:alpha:]-z]", "\\Q\\E", "\\x", "\\p", "a-",
];

const FLAG_DIRECTIVES: &[&str] = &[
    "(?i)", "(?-i)", "(?m)", "(?-m)", "(?s)", "(?-s)", "(?U)", "(?-U)", "(?imsU)", "(?-imsU)", "(?i-m)", "(?is)",
    "(?m-s)", "(?is-mU)",
];

const FLAG_EDGES: &[&str] = &["(?i-i)", "(?ii)", "(?--i)", "(?x)", "(?u)", "(?R)", "(?)", "(?i-)", "(?-)", "(?i"];

const GROUP_FLAGS: &[&str] = &["i", "-i", "m", "-m", "s", "-s", "U", "-U", "im", "i-s", "sU", "is-mU"];

/// Valid names, including digit-leading ones and repeats (Go allows duplicate names).
const GROUP_NAMES: &[&str] = &["x", "y", "x", "a_1", "1", "01", "1W", "0", "foo", "_", "X", "name", "x"];

const GROUP_NAME_EDGES: &[&str] = &["", "a-b", "é", "a b", "a.b", "中"];

const GROUP_EDGES: &[&str] =
    &["(?=", "(?!", "(?<=", "(?<!", "(?>", "(?#c)", "(?P", "(?P<", "(?P<x", "(?<", "(?'x'", "(?P>x)", "(?"];

const QUANTIFIERS: &[&str] = &[
    "*", "+", "?", "*?", "+?", "??", "{0}", "{0,0}", "{0,1}", "{1}", "{1,2}", "{0,}", "{1,}", "{0}?", "{1,2}?", "{01}",
    "{1,02}", "{2,5}", "{3}", "{10,}", "{,2}", "{", "{a}", "{1,a}",
];

const QUANTIFIER_EDGES: &[&str] = &[
    "{2,1}", "{1000}", "{1001}", "{0,1000}", "{0,1001}", "{1000,999}", "{1001,1000}", "{99999999999999999999}", "{}",
    "**", "++", "+*", "?*", "*+", "{1}{2}", "{1}*",
];

const QUANTIFIER_SEPARATORS: &[&str] = &["\\Q\\E", "(?i)", "(?-i)", "(?U)", "(?-U)", "(?m)", "(?)"];

/// Realistic, always-valid fragments so a good share of tuples actually match their haystacks.
const SNIPPETS: &[&str] = &[
    "\\d+", "\\d{1,3}", "[a-z]+", "[A-Za-z0-9_]+", "\\w+", "\\s+", "\\S+", "(?i)abc", "\\bfoo\\b", "\\p{L}+", "[^\\s]+",
    "-?\\d+", "(?:ab|cd)", "a.c", "[aeiou]", "\\p{Lu}\\p{Ll}*", "[[:alpha:]]+", "(?i)k", "(?i)ſ", "(?s).", "(?m)^",
    "x*", "(?i)é", "[\\w.-]+@[\\w.-]+", "\\b\\w+\\b", "(?:\\d{4}[- ]?){3}\\d{4}", "ab|a", "a|ab", "(a|b)*", "\\Qa.b\\E",
];

const REPL_TOKENS: &[&str] = &[
    "$$", "$0", "$1", "$2", "$3", "$01", "$00", "${0}", "${1}", "${2}", "${01}", "$x", "${x}", "$y", "$1W", "${1}W",
    "$1x", "${1}x", "$é", "$1²", "$1\u{0661}", "${1}\u{0661}", "${}", "${ 1}", "${a-b}", "${1", "$", "$-", "|", "X", "",
    "$name", "${name}", "$_", "$a_1", "${a_1}", "$99999999", "$100000000", "${100000000}",
];

const REPL_LITERALS: &[&str] = &["<", ">", "[", "]", "-", "REDACTED", "é", "中", "😀", "\\", "\\1", "&", " ", "\n", "***"];

/// Characters Rust or Go regex syntax treats specially in raw (non-structured) patterns.
const META: &[char] = &['\\', '(', ')', '[', ']', '{', '}', '*', '+', '?', '|', '^', '$', '.', '-', ':', '<', '>', '='];

/// Scalars on ASCII / non-ASCII word, space, digit, fold and encoding-width boundaries.
const BOUNDARY_CHARS: &[char] = &[
    'a', 'A', 'z', 'Z', '0', '9', '_', ' ', '\t', '\n', '\r', '\x0b', '\x0c', '\x00', '\x7f', '\u{80}', '\u{85}',
    '\u{a0}', '\u{ad}', 'é', 'ſ', '\u{212A}', 'İ', 'ı', 'ß', 'ẞ', 'Σ', 'ς', 'ǅ', '\u{0661}', '\u{0663}', '\u{07ff}',
    '\u{0800}', '\u{1680}', '\u{180e}', '\u{2000}', '\u{200b}', '\u{2028}', '\u{2029}', '\u{202f}', '\u{205f}',
    '\u{3000}', '\u{feff}', '\u{fffd}', '\u{ffff}', '\u{10000}', '\u{d7ff}', '\u{e000}', '\u{10ffff}', '中', '😀',
    '\u{1d7ce}', '\u{ff10}', '\u{ff21}',
];

/// Short quantifiers applied to full-Unicode atoms.
const UNICODE_QUANTIFIERS: &[&str] = &["+", "*", "?", "{1,2}", "+?", "{0}", "{2}"];

/// Flag prefixes for full-Unicode patterns; `(?i)` switches property classes and literals to their fold closures.
const UNICODE_FLAGS: &[&str] = &["(?i)", "(?s)", "(?i)(?s)", "(?m)", "(?U)", "(?i)(?U)", "(?-i)"];

/// ASCII and full-range Unicode Perl classes and assertions whose behaviour flips at non-ASCII scalars.
const UNICODE_PERL: &[&str] = &["\\b", "\\B", "\\w", "\\W", "\\s", "\\S", "\\d", "\\D", ".", "^", "$", "\\A", "\\z"];

const MAX_DEPTH: u8 = 4;

/// Longest generated pattern, in bytes.
const MAX_PATTERN: usize = 4096;

struct Gen {
    rng: Rng,
    tables: &'static Tables,
    /// Percent chance that a token comes from an edge (likely invalid or limit-hitting) table.
    edge: usize,
    captures: usize,
    names: Vec<&'static str>,
}

/// Returns tuple `index` of the stream defined by `seed`: 25% unrestricted UTF-8, 15% full-Unicode, 60% grammar.
pub(crate) fn generate(seed: u64, index: u64) -> Tuple {
    let mut gen = Gen { rng: Rng::for_tuple(seed, index), tables: tables_ref(), edge: 0, captures: 0, names: Vec::new() };
    match gen.rng.below(100) {
        0..=24 => gen.unrestricted(),
        25..=39 => gen.unicode(),
        _ => gen.grammar(),
    }
}

impl Gen {
    fn grammar(&mut self) -> Tuple {
        self.edge = if self.rng.percent(36) { 45 } else { 4 };
        let pattern = self.structured();
        let input = self.input(&pattern);
        let replacement = self.replacement();
        Tuple { pattern, input, replacement, kind: TupleKind::Grammar }
    }

    /// Syntax outside the grammar tables: either arbitrary UTF-8 in every field, or a grammar tuple whose fields are
    /// perturbed by splicing, inserting, deleting and overwriting scalars.
    fn unrestricted(&mut self) -> Tuple {
        let (pattern, input, replacement) = if self.rng.percent(50) {
            (self.raw_string(48, 256), self.raw_string(64, 512), self.raw_replacement())
        } else {
            let base = self.grammar();
            let pattern = self.perturb(&base.pattern);
            let input = if self.rng.percent(60) { self.perturb(&base.input) } else { base.input };
            let replacement = if self.rng.percent(60) { self.perturb(&base.replacement) } else { base.replacement };
            (pattern, input, replacement)
        };
        Tuple { pattern, input, replacement, kind: TupleKind::Unrestricted }
    }

    /// Arbitrary UTF-8 of up to `max_chars` scalars and `max_bytes` bytes.
    fn raw_string(&mut self, max_chars: usize, max_bytes: usize) -> String {
        let chars = self.rng.range(0, max_chars);
        let mut out = String::new();
        for _ in 0..chars {
            let ch = self.random_char();
            if out.len() + ch.len_utf8() > max_bytes {
                break;
            }
            out.push(ch);
        }
        out
    }

    /// Arbitrary UTF-8 biased toward `$`, braces, digits and name characters so templates hit expansion edge cases.
    fn raw_replacement(&mut self) -> String {
        let mut out = String::new();
        for _ in 0..self.rng.range(0, 24) {
            if self.rng.percent(40) {
                out.push(self.rng.pick(&['$', '$', '{', '}', '0', '1', '9', 'x', '_', 'é', '\u{0661}']));
            } else {
                out.push(self.random_char());
            }
        }
        out
    }

    /// Applies 1-4 structural splice / insert / delete / overwrite edits to `base`, on scalar boundaries.
    fn perturb(&mut self, base: &str) -> String {
        let mut chars: Vec<char> = base.chars().collect();
        for _ in 0..self.rng.range(1, 4) {
            let len = chars.len();
            match self.rng.below(5) {
                0 => {
                    let at = self.rng.range(0, len);
                    let ch = self.random_char();
                    chars.insert(at, ch);
                }
                1 if len > 0 => {
                    let at = self.rng.below(len);
                    let end = (at + self.rng.range(1, 4)).min(len);
                    chars.drain(at..end);
                }
                2 if len > 0 => {
                    let from = self.rng.below(len);
                    let end = (from + self.rng.range(1, 8)).min(len);
                    let piece: Vec<char> = chars[from..end].to_vec();
                    let at = self.rng.range(0, len);
                    chars.splice(at..at, piece);
                }
                3 if len > 0 => {
                    let at = self.rng.below(len);
                    chars[at] = self.random_char();
                }
                _ => {
                    // Splice in a fresh full-Unicode token.
                    let at = self.rng.range(0, len);
                    let token = self.unicode_atom();
                    chars.splice(at..at, token.chars());
                }
            }
        }
        let mut out = String::new();
        for ch in chars {
            if out.len() + ch.len_utf8() > MAX_PATTERN {
                break;
            }
            out.push(ch);
        }
        out
    }

    fn random_char(&mut self) -> char {
        match self.rng.below(12) {
            0..=4 => char::from(self.rng.range(0x20, 0x7e) as u8),
            5 => self.rng.pick(LITERALS),
            6 => self.scalar(0x80, 0xFFFF),
            7 => self.scalar(0x1_0000, 0x10_FFFF),
            8 => self.rng.pick(META),
            9 => self.scalar(0, 0x10_FFFF),
            10 => self.unicode_char(),
            _ => char::from(self.rng.range(0x00, 0x7f) as u8),
        }
    }

    /// Uniform scalar in `lo..=hi`, skipping surrogates.
    fn scalar(&mut self, lo: usize, hi: usize) -> char {
        loop {
            if let Some(ch) = char::from_u32(self.rng.range(lo, hi) as u32) {
                return ch;
            }
        }
    }

    // ---------- Full-Unicode tokens ----------

    /// A haystack scalar from anywhere in Unicode: property samples and their neighbours, fold-orbit members, uniform
    /// scalars over `0..=0x10FFFF` (surrogates moved to their neighbours) and word / space / width boundaries.
    fn unicode_char(&mut self) -> char {
        match self.rng.below(100) {
            0..=34 => {
                let sample = self.rng.pick(&self.tables.samples);
                haystack_char(i64::from(u32::from(sample)) + self.rng.range(0, 2) as i64 - 1)
            }
            35..=59 => {
                let orbit = &self.tables.fold_orbits[self.rng.below(self.tables.fold_orbits.len())];
                orbit[self.rng.below(orbit.len())]
            }
            60..=84 => haystack_char(self.rng.range(0, 0x10_FFFF) as i64),
            _ => self.rng.pick(BOUNDARY_CHARS),
        }
    }

    /// A property name from the complete tables, sometimes spelled with Unicode TR18 loose matching (case, spaces,
    /// underscores and hyphens are ignored).
    fn property_name(&mut self) -> String {
        let name = &self.tables.property(self.rng.below(self.tables.property_count())).name;
        match self.rng.below(10) {
            0..=5 => name.clone(),
            6 => name.to_ascii_lowercase(),
            7 => name.to_ascii_uppercase(),
            8 => name.replace('_', ""),
            _ => {
                let mut out = String::new();
                for ch in name.chars() {
                    if self.rng.percent(20) {
                        out.push(self.rng.pick(&['_', ' ', '-']));
                    }
                    out.push(if ch == '_' { self.rng.pick(&[' ', '-', '_']) } else { ch });
                }
                out
            }
        }
    }

    /// `\pX`, `\p{Name}`, `\P{Name}`, `\p{^Name}` or `\P{^Name}` over every Go category, script and alias.
    fn property(&mut self) -> String {
        let name = self.property_name();
        let upper = self.rng.percent(35);
        let p = if upper { 'P' } else { 'p' };
        if name.chars().count() == 1 && self.rng.percent(50) {
            return format!("\\{p}{name}");
        }
        let caret = if self.rng.percent(25) { "^" } else { "" };
        format!("\\{p}{{{caret}{name}}}")
    }

    /// A fold-orbit member, raw or as a `\x{H}` escape.
    fn orbit_literal(&mut self) -> String {
        let orbit = &self.tables.fold_orbits[self.rng.below(self.tables.fold_orbits.len())];
        let member = orbit[self.rng.below(orbit.len())];
        if self.rng.percent(30) {
            hex_escape(member.into())
        } else {
            member.to_string()
        }
    }

    /// A scalar escape or class range anywhere in `0..=0x10FFFF`, including surrogates, and rarely beyond it.
    fn scalar_atom(&mut self) -> String {
        let lo = if self.rng.percent(3) { self.rng.range(0x11_0000, 0x11_0100) } else { self.rng.range(0, 0x10_FFFF) };
        if self.rng.percent(50) {
            return hex_escape(lo as u32);
        }
        let hi = if self.rng.percent(5) { lo.saturating_sub(1) } else { (lo + self.rng.range(0, 0x1000)).min(0x10_FFFF) };
        format!("[{}-{}]", hex_escape(lo as u32), hex_escape(hi as u32))
    }

    /// One class item drawn from the full tables.
    fn unicode_class_item(&mut self) -> String {
        match self.rng.below(4) {
            0 | 1 => self.property(),
            2 => self.orbit_literal(),
            _ => {
                let lo = u32::from(self.unicode_char());
                let hi = (lo + self.rng.range(0, 0x200) as u32).min(0x10_FFFF);
                format!("{}-{}", hex_escape(lo), hex_escape(hi))
            }
        }
    }

    fn unicode_atom(&mut self) -> String {
        match self.rng.below(7) {
            0 | 1 => self.property(),
            2 => {
                let mut out = String::from(if self.rng.percent(30) { "[^" } else { "[" });
                for _ in 0..self.rng.range(1, 3) {
                    out.push_str(&self.unicode_class_item());
                }
                out.push(']');
                out
            }
            3 => self.orbit_literal(),
            4 => self.scalar_atom(),
            _ => self.rng.pick(UNICODE_PERL).to_string(),
        }
    }

    /// A tuple concentrated on Unicode tables: properties, fold orbits, full-range scalars and non-ASCII boundaries.
    fn unicode(&mut self) -> Tuple {
        let mut pattern = String::new();
        if self.rng.percent(40) {
            pattern.push_str(self.rng.pick(UNICODE_FLAGS));
        }
        for _ in 0..self.rng.range(1, 3) {
            let atom = self.unicode_atom();
            if self.rng.percent(20) {
                self.captures += 1;
                pattern.push('(');
                pattern.push_str(&atom);
                pattern.push(')');
            } else {
                pattern.push_str(&atom);
            }
            if self.rng.percent(30) {
                pattern.push_str(self.rng.pick(UNICODE_QUANTIFIERS));
            }
            if self.rng.percent(10) {
                pattern.push('|');
            }
        }
        let pool = self.pool(&pattern);
        let input = (0..self.rng.range(0, 24))
            .map(|_| if !pool.is_empty() && self.rng.percent(40) { self.rng.pick(&pool) } else { self.unicode_char() })
            .collect();
        let replacement = self.replacement();
        Tuple { pattern, input, replacement, kind: TupleKind::Unicode }
    }

    fn structured(&mut self) -> String {
        let mut out = String::new();
        self.expr(&mut out, 0);
        out
    }

    fn token(&mut self, valid: &[&'static str], edges: &[&'static str]) -> &'static str {
        if self.rng.percent(self.edge) {
            self.rng.pick(edges)
        } else {
            self.rng.pick(valid)
        }
    }

    fn expr(&mut self, out: &mut String, depth: u8) {
        let branches = if depth >= MAX_DEPTH {
            1
        } else {
            match self.rng.below(10) {
                0..=5 => 1,
                6..=8 => 2,
                _ => 3,
            }
        };
        for branch in 0..branches {
            if branch > 0 {
                out.push('|');
            }
            let terms = match depth {
                0 => self.rng.range(0, 6),
                MAX_DEPTH.. => self.rng.range(0, 2),
                _ => self.rng.range(0, 4),
            };
            for _ in 0..terms {
                self.term(out, depth);
            }
        }
    }

    fn term(&mut self, out: &mut String, depth: u8) {
        match self.rng.below(100) {
            0..=19 => {
                if self.rng.percent(self.edge / 3) {
                    out.push(self.rng.pick(LITERAL_EDGES));
                } else if self.rng.percent(25) {
                    self.unicode_literal(out);
                } else {
                    out.push(self.rng.pick(LITERALS));
                }
            }
            20..=27 => out.push_str(self.rng.pick(ANCHORS)),
            28..=42 if self.rng.percent(30) => {
                let atom = if self.rng.percent(70) { self.property() } else { self.scalar_atom() };
                out.push_str(&atom);
            }
            28..=42 => out.push_str(self.token(ESCAPES, ESCAPE_EDGES)),
            43..=47 => out.push_str(self.token(FLAG_DIRECTIVES, FLAG_EDGES)),
            48..=59 => self.class(out),
            60..=62 => self.quoted(out),
            63..=71 => out.push_str(self.rng.pick(SNIPPETS)),
            72..=94 if depth < MAX_DEPTH => self.group(out, depth),
            _ => out.push(self.rng.pick(&['a', 'b', 'c', '0', '_'])),
        }
        self.quantifier(out);
    }

    fn class(&mut self, out: &mut String) {
        out.push('[');
        if self.rng.percent(30) {
            out.push('^');
        }
        for _ in 0..self.rng.range(1, 4) {
            if self.rng.percent(20) {
                let item = self.unicode_class_item();
                out.push_str(&item);
            } else {
                out.push_str(self.token(CLASS_ITEMS, CLASS_EDGES));
            }
        }
        // An unterminated class is an edge case.
        if !self.rng.percent(self.edge / 8) {
            out.push(']');
        }
    }

    fn quoted(&mut self, out: &mut String) {
        out.push_str("\\Q");
        for _ in 0..self.rng.range(0, 5) {
            let ch = self.random_char();
            out.push(ch);
        }
        // An unterminated `\Q` is an edge case that Go accepts.
        if !self.rng.percent(self.edge / 8) {
            out.push_str("\\E");
        }
    }

    /// A literal from the full tables: a fold-orbit member or any haystack scalar, escaped when it is ASCII punctuation.
    fn unicode_literal(&mut self, out: &mut String) {
        if self.rng.percent(50) {
            let literal = self.orbit_literal();
            out.push_str(&literal);
            return;
        }
        let ch = self.unicode_char();
        if ch.is_ascii_punctuation() {
            out.push('\\');
        }
        out.push(ch);
    }

    fn group(&mut self, out: &mut String, depth: u8) {
        if self.rng.percent(self.edge / 3) {
            out.push_str(self.rng.pick(GROUP_EDGES));
            self.expr(out, depth + 1);
            out.push(')');
            return;
        }
        match self.rng.below(100) {
            0..=29 => {
                self.captures += 1;
                out.push('(');
            }
            30..=49 => out.push_str("(?:"),
            50..=64 => {
                out.push_str("(?");
                out.push_str(self.rng.pick(GROUP_FLAGS));
                out.push(':');
            }
            _ => {
                let name = self.token(GROUP_NAMES, GROUP_NAME_EDGES);
                self.captures += 1;
                self.names.push(name);
                out.push_str(if self.rng.percent(60) { "(?P<" } else { "(?<" });
                out.push_str(name);
                out.push('>');
            }
        }
        self.expr(out, depth + 1);
        out.push(')');
    }

    fn quantifier(&mut self, out: &mut String) {
        if !self.rng.percent(33) {
            return;
        }
        out.push_str(self.token(QUANTIFIERS, QUANTIFIER_EDGES));
        // Quantifier, separator, quantifier: the `a+\Q\E+` family where Go and Rust differ on repetition nesting.
        if self.rng.percent(25) {
            out.push_str(self.rng.pick(QUANTIFIER_SEPARATORS));
            if self.rng.percent(50) {
                out.push_str(self.token(QUANTIFIERS, QUANTIFIER_EDGES));
            }
        }
    }

    /// The pattern's own alphanumerics and `\x{H}` scalars, plus the fold partners of both.
    fn pool(&self, pattern: &str) -> Vec<char> {
        let mut pool: Vec<char> = pattern.chars().filter(|c| c.is_alphanumeric()).collect();
        for escape in pattern.split("\\x{").skip(1) {
            if let Some(value) = escape.split('}').next().and_then(|hex| i64::from_str_radix(hex, 16).ok()) {
                pool.push(haystack_char(value));
            }
        }
        let partners: Vec<char> = pool.iter().flat_map(|&ch| self.tables.fold_partners(ch)).collect();
        pool.extend(partners);
        pool
    }

    /// Haystack biased toward [`Self::pool`] so valid patterns frequently match.
    fn input(&mut self, pattern: &str) -> String {
        let pool = self.pool(pattern);
        let len = if self.rng.percent(12) { self.rng.range(40, 300) } else { self.rng.range(0, 40) };
        let mut out = String::new();
        for _ in 0..len {
            let ch = if !pool.is_empty() && self.rng.percent(55) {
                self.rng.pick(&pool)
            } else if self.rng.percent(12) {
                self.random_char()
            } else if self.rng.percent(15) {
                self.unicode_char()
            } else {
                self.rng.pick(LITERALS)
            };
            out.push(ch);
        }
        out
    }

    fn replacement(&mut self) -> String {
        let mut out = String::new();
        for _ in 0..self.rng.range(0, 6) {
            match self.rng.below(10) {
                0..=3 => out.push_str(self.rng.pick(REPL_TOKENS)),
                4 | 5 => {
                    let group = self.rng.range(0, self.captures + 1);
                    out.push_str(&format!("${group}"));
                }
                6 => {
                    let group = self.rng.range(0, self.captures + 1);
                    out.push_str(&format!("${{{group}}}"));
                }
                7 if !self.names.is_empty() => {
                    let name = self.names[self.rng.below(self.names.len())];
                    if self.rng.percent(50) {
                        out.push_str(&format!("${name}"));
                    } else {
                        out.push_str(&format!("${{{name}}}"));
                    }
                }
                8 => out.push_str(self.rng.pick(REPL_LITERALS)),
                _ => out.push(self.random_char()),
            }
        }
        out
    }
}

/// Deterministic tuples covering every property name, every fold orbit and every `0x1000`-scalar block once.
pub(crate) struct Sweep {
    pub(crate) tuples: Vec<Tuple>,
    pub(crate) categories: usize,
    pub(crate) scripts: usize,
    pub(crate) aliases: usize,
    pub(crate) orbits: usize,
    /// `0x1000`-scalar blocks of `0..=0x10FFFF` plus fixed surrogate / plane / perl-class boundary patterns.
    pub(crate) scalar_patterns: usize,
}

const SWEEP_BLOCK: u32 = 0x1000;

/// Patterns over the whole scalar range whose boundaries sit at surrogates, plane edges or ASCII.
const SWEEP_SCALAR_PATTERNS: &[&str] = &[
    "\\x{D800}", "\\x{DFFF}", "[\\x{D800}-\\x{DFFF}]", "[\\x{D7FF}-\\x{E000}]", "[^\\x{D800}-\\x{DFFF}]", "\\x{110000}",
    "[\\x{0}-\\x{10FFFF}]", "[^\\x{0}-\\x{10FFFF}]", "(?i)[\\x{0}-\\x{10FFFF}]", "(?i)[^\\x{0}-\\x{7F}]", ".", "(?s).",
    "\\p{Cs}", "\\P{Cs}", "\\p{Any}", "\\P{Any}", "\\p{Assigned}", "\\P{Assigned}", "(?i)\\P{Assigned}", "\\p{ASCII}",
    "\\P{ASCII}", "\\w", "\\W", "\\b", "\\B", "\\s", "\\S", "\\d", "\\D", "[[:^alpha:]]", "(?i)[[:upper:]]",
    "(?i)[[:^lower:]]", "[[:space:]]", "[[:print:]]",
];

/// A TR18 loose spelling of `name`: lower case, `_` as space, and a hyphen after the first letter.
fn loose_name(name: &str) -> String {
    let mut out = String::new();
    for (i, ch) in name.chars().enumerate() {
        out.push(if ch == '_' { ' ' } else { ch.to_ascii_lowercase() });
        if i == 0 {
            out.push('-');
        }
    }
    out
}

/// Pushes `value`'s haystack scalar and its fold partners.
fn push_with_partners(tables: &Tables, out: &mut String, value: i64) {
    let ch = haystack_char(value);
    out.push(ch);
    out.extend(tables.fold_partners(ch));
}

/// Returns the deterministic full-Unicode sweep for `seed`.
pub(crate) fn unicode_sweep(seed: u64) -> Sweep {
    let tables = tables_ref();
    let mut rng = Rng::for_tuple(seed, u64::MAX);
    let mut tuples = Vec::new();
    let mut push = |pattern: String, input: &str, replacement: &str| {
        tuples.push(Tuple { pattern, input: input.to_owned(), replacement: replacement.to_owned(), kind: TupleKind::Unicode });
    };
    let random_tail = |rng: &mut Rng, out: &mut String| {
        for _ in 0..8 {
            out.push(haystack_char(rng.range(0, 0x10_FFFF) as i64));
        }
        out.push_str("aA_1 \n");
    };

    for prop in tables.properties() {
        let mut input = String::new();
        for &sample in &prop.samples {
            for delta in -1..=1 {
                push_with_partners(tables, &mut input, i64::from(sample) + delta);
            }
        }
        random_tail(&mut rng, &mut input);
        let name = &prop.name;
        let plain = if name.chars().count() == 1 { format!("\\p{name}") } else { format!("\\p{{{name}}}") };
        push(plain, &input, "<$0>");
        push(format!("(?i)\\p{{{name}}}"), &input, "<$0>");
        push(format!("\\P{{{name}}}"), &input, "");
        push(format!("(?i)[^\\p{{^{name}}}a]"), &input, "$$");
        push(format!("(\\p{{{}}})", loose_name(name)), &input, "${1}");
    }

    for orbit in &tables.fold_orbits {
        let mut input = String::new();
        for &member in orbit {
            for delta in -1..=1 {
                push_with_partners(tables, &mut input, i64::from(u32::from(member)) + delta);
            }
        }
        input.push('a');
        let (first, last) = (u32::from(orbit[0]), u32::from(orbit[orbit.len() - 1]));
        push(format!("(?i){}", hex_escape(first)), &input, "<$0>");
        push(format!("(?i)[{}]", hex_escape(last)), &input, "<$0>");
        push(orbit[orbit.len() / 2].to_string(), &input, "<$0>");
    }

    let mut scalar_patterns = 0;
    for lo in (0..=0x10_FFFF).step_by(SWEEP_BLOCK as usize) {
        let hi = lo + SWEEP_BLOCK - 1;
        let mut input = String::new();
        for value in [i64::from(lo) - 1, lo.into(), i64::from(lo) + 1, i64::from(lo + SWEEP_BLOCK / 2), hi.into(), i64::from(hi) + 1] {
            push_with_partners(tables, &mut input, value);
        }
        for _ in 0..4 {
            input.push(haystack_char(rng.range(lo as usize, hi as usize) as i64));
        }
        let fold = if (lo / SWEEP_BLOCK) % 2 == 1 { "(?i)" } else { "" };
        push(format!("{fold}[{}-{}]", hex_escape(lo), hex_escape(hi)), &input, "<$0>");
        scalar_patterns += 1;
    }
    let mut boundaries: String = BOUNDARY_CHARS.iter().collect();
    for plane in 0..=0x10_i64 {
        for value in [plane << 16, (plane << 16) - 1, (plane << 16) + 0xFFFE] {
            boundaries.push(haystack_char(value));
        }
    }
    for pattern in SWEEP_SCALAR_PATTERNS {
        push((*pattern).to_owned(), &boundaries, "<$0>");
        scalar_patterns += 1;
    }

    Sweep {
        tuples,
        categories: tables.categories.len(),
        scripts: tables.scripts.len(),
        aliases: tables.category_aliases.len(),
        orbits: tables.fold_orbits.len(),
        scalar_patterns,
    }
}

#[cfg(test)]
mod tests {
    use super::{generate, unicode_sweep, Tables, TupleKind, UnicodeProperty, UnicodeTablesResp, TABLES};

    /// Installs a small stand-in for go-oracle's tables; the real ones are loaded at run time.
    fn install_test_tables() {
        TABLES.get_or_init(|| {
            let prop = |name: &str, samples: &[u32]| UnicodeProperty { name: name.into(), samples: samples.to_vec() };
            Tables::new(UnicodeTablesResp {
                go_version: "test".into(),
                unicode_version: "test".into(),
                categories: vec![prop("L", &[0x41, 0x5A, 0x61, 0x2_3456]), prop("Cs", &[0xD800, 0xDFFF]), prop("Nd", &[0x30])],
                scripts: vec![prop("Greek", &[0x370, 0x3FF]), prop("Latin", &[0x41, 0x17F])],
                category_aliases: vec![prop("Cased_Letter", &[0x41, 0x7A])],
                fold_orbits: vec![vec![0x4B, 0x6B, 0x212A], vec![0x53, 0x73, 0x17F], vec![0x41, 0x61]],
            })
            .unwrap()
        });
    }

    #[test]
    fn tuples_depend_only_on_seed_and_index() {
        install_test_tables();
        for index in 0..200 {
            let (a, b) = (generate(42, index), generate(42, index));
            assert_eq!((&a.pattern, &a.input, &a.replacement), (&b.pattern, &b.input, &b.replacement));
        }
        let differing = (0..200).filter(|&i| generate(42, i).pattern != generate(43, i).pattern).count();
        assert!(differing > 150, "seeds must produce different streams, only {differing}/200 differ");
    }

    #[test]
    fn stream_covers_the_go_regex_grammar() {
        install_test_tables();
        let tuples: Vec<_> = (0..5000).map(|i| generate(42, i)).collect();
        for kind in TupleKind::ALL {
            let count = tuples.iter().filter(|t| t.kind == kind).count();
            assert!(count > 500, "{} tuples are under-represented: {count}/5000", kind.name());
        }
        let patterns = || tuples.iter().map(|t| t.pattern.as_str());
        let named = |pattern: &str| -> Vec<String> {
            let mut names = Vec::new();
            for open in ["(?P<", "(?<"] {
                let mut rest = pattern;
                while let Some(at) = rest.find(open) {
                    rest = &rest[at + open.len()..];
                    names.push(rest.split('>').next().unwrap_or("").to_string());
                }
            }
            names
        };
        for feature in [
            "\\Q", "\\E", "(?i)", "(?m)", "(?s)", "(?U)", "(?i:", "(?:", "\\b", "\\B", "\\A", "\\z", "[:alpha:]", "[:^word:]",
            "\\p{Greek}", "\\P{", "\\pL", "\\x{", "|", "{1,2}", "*?", "+?", "{0}", "[^",
        ] {
            assert!(patterns().any(|p| p.contains(feature)), "pattern feature {feature:?} never generated");
        }
        assert!(patterns().any(|p| named(p).iter().any(|n| n.starts_with(|c: char| c.is_ascii_digit()))));
        assert!(patterns().any(|p| {
            let names = named(p);
            names.iter().enumerate().any(|(i, n)| !n.is_empty() && names[..i].contains(n))
        }));
        assert!(tuples.iter().any(|t| !t.input.is_ascii()), "no non-ASCII haystack");
        assert!(tuples.iter().any(|t| t.input.is_empty()) && tuples.iter().any(|t| t.input.len() > 100));
        assert!(tuples.iter().any(|t| t.replacement.contains("${")) && tuples.iter().any(|t| t.replacement.contains("$$")));
        assert!(tuples.iter().any(|t| t.pattern.is_empty()) && tuples.iter().all(|t| t.pattern.len() <= 4096));
        assert!(patterns().any(|p| p.contains("Cased_Letter") || p.contains("cased")), "category alias never generated");
        assert!(patterns().any(|p| p.contains('\u{212A}') || p.contains("\\x{212A}")), "fold orbit never generated");
        assert!(tuples.iter().any(|t| t.input.chars().any(|c| u32::from(c) > 0xFFFF)), "no astral haystack scalar");
    }

    #[test]
    fn sweep_covers_every_table_entry() {
        install_test_tables();
        let sweep = unicode_sweep(42);
        for name in ["\\pL", "\\p{Cs}", "\\p{Greek}", "\\p{Cased_Letter}", "\\p{c-ased letter}", "(?i)\\x{4B}", "\\x{110000}"] {
            assert!(sweep.tuples.iter().any(|t| t.pattern.contains(name)), "sweep misses {name:?}");
        }
        assert_eq!((sweep.categories, sweep.scripts, sweep.aliases, sweep.orbits), (3, 2, 1, 3));
        assert_eq!(sweep.scalar_patterns, 0x110 + super::SWEEP_SCALAR_PATTERNS.len());
        assert!(sweep.tuples.iter().all(|t| t.kind == TupleKind::Unicode));
    }
}
