//! `--smallcheck` mode: SmallCheck-style exhaustive enumeration of every small pattern AST over a minimal distinguishing
//! basis, and of every small replacement template, each checked for three-way agreement (Lean <-> Go <-> Rust).
//!
//! The basis holds one representative of each behaviour the Go engine distinguishes: case-fold partners (`a`/`A`,
//! `k`/`K`/Kelvin sign, `s`/`ſ`), `.`, line and text anchors, word boundaries, ASCII Perl classes, the four flags, an
//! empty `\Q\E`, plain / named / non-capturing / flag groups (duplicate names included), the `{0}` / `{0,1}` / `*` /
//! `?` / `*?` repetitions, concatenation and alternation. Every AST up to [`MAX_SIZE`] nodes is rendered and evaluated
//! on every haystack of up to two scalars over [`ALPHABET`]. Quantifiers are appended to an already-quantified operand
//! without grouping, so nested-repetition rejections (`a**`) and lazy suffixes (`a*?` from `a*` + `?`) are covered too.

use std::collections::HashSet;

use go_regex::Limits;

use crate::round_trip::RoundTrip;
use crate::{eval_rust, Differential, Req, GO_NESTING};

/// Largest AST size enumerated exhaustively over the full basis. Atoms, unary and binary nodes each count 1.
const MAX_SIZE: usize = 4;

const ATOMS: &[&str] = &[
    "a", "A", "k", "K", "s", "ſ", "\u{212A}", ".", "^", "$", "\\A", "\\z", "\\b", "\\B", "\\d", "\\w", "\\s", "\\Q\\E",
    "(?i)", "(?m)", "(?s)", "(?U)",
];

/// Group openers; each is closed by `)`. The named openers all use `x`, so two of them form duplicate names.
const GROUPS: &[&str] = &["(", "(?P<x>", "(?<x>", "(?:", "(?i:"];

const QUANTIFIERS: &[&str] = &["{0}", "{0,1}", "*", "?", "*?"];

/// Reduced basis for the size-5 `binary(unary(atom), unary(atom))` family, which reaches duplicate names such as
/// `(?P<x>a)(?<x>K)` and alternated captures.
const REDUCED_ATOMS: &[&str] = &["a", "K", "\u{212A}", "$", "\\B"];

/// Haystack alphabet: fold partners, a digit, word / non-word ASCII, a newline and a non-ASCII non-word letter.
const ALPHABET: &[char] = &['a', 'A', 'k', 'K', 's', 'ſ', '\u{212A}', '1', '_', ' ', '\n', 'é'];

/// Replacement template tokens; juxtaposition yields `$1x`, `${1}1`, `$$1`, `$x}` and similar.
const TEMPLATE_TOKENS: &[&str] = &["$0", "$1", "${1}", "$x", "${x}", "$$", "$01", "$", "x", "1", "{", "}"];

/// Longest template enumerated exhaustively, in tokens.
const MAX_TEMPLATE_TOKENS: u32 = 3;

/// Patterns every template is expanded against: no groups, numbered, named, duplicate-named, unmatched optional,
/// empty, digit-leading and all-digit names.
const TEMPLATE_PATTERNS: &[&str] = &[
    "a", "(a)", "(?P<x>a)", "(?P<x>a)(?P<x>k)", "(a)(?P<x>k)?", "(?P<x>)", "(?P<x1>a)(K)", "(?P<01>a)", "(?P<1>a)(?P<x>k)",
];

const TEMPLATE_INPUTS: &[&str] = &["", "a", "ak", "akK", "a\nk", "Ka", "kak"];

/// Number of Go<->Rust differences printed in full.
const REPORT_LIMIT: usize = 25;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Prec {
    /// An atom, group or quantified operand: quantifiers append directly.
    Atom,
    Concat,
    Alt,
}

#[derive(Clone)]
struct Node {
    text: String,
    prec: Prec,
}

impl Node {
    fn atom(text: &str) -> Self {
        Self { text: text.to_owned(), prec: Prec::Atom }
    }

    fn group(open: &str, inner: &Self) -> Self {
        Self { text: format!("{open}{})", inner.text), prec: Prec::Atom }
    }

    fn quantify(inner: &Self, quantifier: &str) -> Self {
        let text = match inner.prec {
            Prec::Atom => format!("{}{quantifier}", inner.text),
            _ => format!("(?:{}){quantifier}", inner.text),
        };
        Self { text, prec: Prec::Atom }
    }

    fn concat(left: &Self, right: &Self) -> Self {
        let part = |node: &Self| if node.prec == Prec::Alt { format!("(?:{})", node.text) } else { node.text.clone() };
        Self { text: format!("{}{}", part(left), part(right)), prec: Prec::Concat }
    }

    fn alternate(left: &Self, right: &Self) -> Self {
        Self { text: format!("{}|{}", left.text, right.text), prec: Prec::Alt }
    }

    /// Every unary extension of `self`.
    fn unary(&self) -> impl Iterator<Item = Self> + '_ {
        GROUPS.iter().map(|open| Self::group(open, self)).chain(QUANTIFIERS.iter().map(|q| Self::quantify(self, q)))
    }
}

/// Every AST of size `1..=MAX_SIZE` over the full basis, then the reduced size-5 family, deduplicated by rendering.
fn patterns() -> Vec<String> {
    let mut levels: Vec<Vec<Node>> = vec![Vec::new(), ATOMS.iter().map(|a| Node::atom(a)).collect()];
    for size in 2..=MAX_SIZE {
        let mut level: Vec<Node> = levels[size - 1].iter().flat_map(Node::unary).collect();
        for left in 1..size - 1 {
            let right = size - 1 - left;
            for l in &levels[left] {
                for r in &levels[right] {
                    level.push(Node::concat(l, r));
                    level.push(Node::alternate(l, r));
                }
            }
        }
        levels.push(level);
    }
    let reduced: Vec<Node> = REDUCED_ATOMS.iter().flat_map(|a| Node::atom(a).unary().collect::<Vec<_>>()).collect();
    let mut seen = HashSet::new();
    let mut out = vec![String::new()];
    seen.insert(String::new());
    let full = levels.iter().flatten().map(|node| node.text.clone());
    let pairs = reduced.iter().flat_map(|l| {
        reduced.iter().flat_map(move |r| [Node::concat(l, r).text, Node::alternate(l, r).text])
    });
    for pattern in full.chain(pairs) {
        if seen.insert(pattern.clone()) {
            out.push(pattern);
        }
    }
    out
}

/// Every haystack of at most two scalars over [`ALPHABET`], plus a few three-scalar line and word boundaries.
fn haystacks() -> Vec<String> {
    let mut out = vec![String::new()];
    out.extend(ALPHABET.iter().map(char::to_string));
    for &a in ALPHABET {
        for &b in ALPHABET {
            out.push([a, b].iter().collect());
        }
    }
    out.extend(["a\na", "\na\n", "aka", "k K", "_é_"].map(str::to_owned));
    out
}

/// Every template of at most [`MAX_TEMPLATE_TOKENS`] tokens over [`TEMPLATE_TOKENS`], deduplicated.
fn templates() -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let base = TEMPLATE_TOKENS.len();
    for len in 0..=MAX_TEMPLATE_TOKENS {
        for mut code in 0..base.pow(len) {
            let mut template = String::new();
            for _ in 0..len {
                template.push_str(TEMPLATE_TOKENS[code % base]);
                code /= base;
            }
            if seen.insert(template.clone()) {
                out.push(template);
            }
        }
    }
    out
}

pub(crate) struct Summary {
    /// Patterns enumerated from the AST basis.
    pub(crate) patterns: usize,
    pub(crate) go_valid: usize,
    pub(crate) haystacks: usize,
    pub(crate) templates: usize,
    /// `(pattern, template)` evaluation calls, each over all of its haystacks.
    pub(crate) cases: usize,
    /// Individual `(pattern, haystack, template)` evaluations.
    pub(crate) evaluations: usize,
    /// Cases where at least one oracle pair disagreed.
    pub(crate) failures: usize,
}

struct Checker<'d, 'o> {
    diff: &'d mut Differential<'o>,
    round_trip: &'d mut RoundTrip,
    limits: Limits,
    printed: usize,
    cases: usize,
    evaluations: usize,
    go_valid: usize,
    failures: usize,
}

impl Checker<'_, '_> {
    fn check(&mut self, kind: &str, pattern: &str, inputs: &[&str], repl: &str) -> bool {
        let label = format!("smallcheck {kind} (pattern={pattern:?}, replacement={repl:?})");
        let re = self.round_trip.compile(pattern, &label, self.limits);
        let rust = eval_rust(re.as_ref(), inputs, repl);
        let outcome = self.diff.eval_outcome(&label, &Req::eval(pattern, inputs, repl), &rust, self.printed < REPORT_LIMIT);
        self.printed += usize::from(outcome.go_rust.is_some());
        let lean_failed = outcome.lean.as_ref().is_some_and(|lean| lean.go.is_some() || lean.rust.is_some());
        let failed = outcome.go_rust.is_some() || lean_failed;
        self.cases += 1;
        self.evaluations += inputs.len();
        self.failures += usize::from(failed);
        outcome.go_ok
    }
}

pub(crate) fn run(diff: &mut Differential<'_>, round_trip: &mut RoundTrip) -> Summary {
    let three_way = diff.lean.is_some();
    let patterns = patterns();
    let haystacks = haystacks();
    let inputs: Vec<&str> = haystacks.iter().map(String::as_str).collect();
    let templates = templates();
    println!(
        "\n=== SmallCheck: exhaustive ASTs of size <= {MAX_SIZE} over {} atoms, {} groups, {} quantifiers, concat and \
         alternation ({} patterns) x {} haystacks; {} templates of <= {MAX_TEMPLATE_TOKENS} tokens x {} patterns ({}) ===",
        ATOMS.len(),
        GROUPS.len(),
        QUANTIFIERS.len(),
        patterns.len(),
        inputs.len(),
        templates.len(),
        TEMPLATE_PATTERNS.len(),
        if three_way { "Lean <-> Go <-> Rust" } else { "Rust <-> Go" },
    );
    let mut checker = Checker {
        diff,
        round_trip,
        limits: Limits { nesting: GO_NESTING, ..Limits::default() },
        printed: 0,
        cases: 0,
        evaluations: 0,
        go_valid: 0,
        failures: 0,
    };
    for (index, pattern) in patterns.iter().enumerate() {
        let template = &templates[index % templates.len()];
        if checker.check("ast", pattern, &inputs, template) {
            checker.go_valid += 1;
        }
    }
    let ast_failures = checker.failures;
    for pattern in TEMPLATE_PATTERNS {
        for template in &templates {
            checker.check("template", pattern, TEMPLATE_INPUTS, template);
        }
    }
    let summary = Summary {
        patterns: patterns.len(),
        go_valid: checker.go_valid,
        haystacks: inputs.len(),
        templates: templates.len(),
        cases: checker.cases,
        evaluations: checker.evaluations,
        failures: checker.failures,
    };
    println!(
        "  AST patterns: {} (Go-valid {}), each on {} haystacks; disagreements {ast_failures}",
        summary.patterns, summary.go_valid, summary.haystacks,
    );
    println!(
        "  Template cases: {} ({} templates x {} patterns x {} haystacks); disagreements {}",
        TEMPLATE_PATTERNS.len() * templates.len(),
        templates.len(),
        TEMPLATE_PATTERNS.len(),
        TEMPLATE_INPUTS.len(),
        summary.failures - ast_failures,
    );
    println!(
        "  SmallCheck cases: {}, evaluations: {}, 3-way agreement: {}/{} ({})",
        summary.cases,
        summary.evaluations,
        summary.cases - summary.failures,
        summary.cases,
        if summary.failures == 0 { "100%" } else { "DISAGREEMENTS" },
    );
    summary
}

#[cfg(test)]
mod tests {
    use super::{haystacks, patterns, templates, ALPHABET, TEMPLATE_TOKENS};

    #[test]
    fn enumeration_is_exhaustive_and_unique() {
        let patterns = patterns();
        let unique: std::collections::HashSet<_> = patterns.iter().collect();
        assert_eq!(unique.len(), patterns.len());
        for expected in ["", "a", "(?i)k", "a**", "a*?", "(?:a|K)*", "(?P<x>a)(?<x>K)", "\\Q\\E*", "^$", "(?i:ſ)?", "a{0}{0,1}"] {
            assert!(unique.contains(&expected.to_owned()), "{expected:?} not enumerated");
        }
        assert_eq!(haystacks().len(), 1 + ALPHABET.len() + ALPHABET.len().pow(2) + 5);
        let templates = templates();
        for expected in ["", "$0", "$1x", "${1}1", "$$1", "$01", "${x}$"] {
            assert!(templates.contains(&expected.to_owned()), "{expected:?} not enumerated");
        }
        assert!(templates.len() <= 1 + TEMPLATE_TOKENS.len().pow(3) + TEMPLATE_TOKENS.len().pow(2) + TEMPLATE_TOKENS.len());
    }
}
