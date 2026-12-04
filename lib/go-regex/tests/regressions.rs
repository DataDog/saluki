//! Regression, review, fuzz, and coverage-closure tests for `go-regex`.
//!
//! Test vectors derived directly from Go's standard library live in `go_syntax.rs`, `go_regexp.rs`,
//! `go_re2_search.rs`, and `go_re2_exhaustive.rs`. This file holds Saluki-authored regression tests so test
//! provenance stays strictly separated.

use std::borrow::Cow;

use go_regex::{ErrorKind, GoReplacement, Limits, Regex, RegexBuilder};

#[test]
fn default_nesting_and_bare_flag_concat_height_boundaries() {
    // Default nesting limit (250) safely accepts 249 nested captures and 249 nested (?:)* on a 2 MiB stack.
    let nest_249_cap = format!("{}{}", "(".repeat(249), ")".repeat(249));
    let re = Regex::new(&nest_249_cap).expect("249 nested captures must compile under default limits");
    assert_eq!(re.num_subexp(), 249);
    assert!(re.is_match(""));

    let nest_249_noncap_star = format!("{}{}", "(?:".repeat(249), ")*".repeat(249));
    let re = Regex::new(&nest_249_noncap_star).expect("249 nested (?:)* must compile under default limits");
    assert!(re.is_match(""));

    // Bare flags inside Concat must not add an extra height layer: 249 captures around (?i)a has height 250 (passes),
    // while 250 captures around (?i)a has height 251 (exceeds default limit 250).
    let nest_249_flag = format!("{}(?i)a{}", "(".repeat(249), ")".repeat(249));
    let re = Regex::new(&nest_249_flag).expect("249 nested captures around (?i)a must compile under default limits");
    assert!(re.is_match("A"));

    let nest_250_flag = format!("{}(?i)a{}", "(".repeat(250), ")".repeat(250));
    let err = Regex::new(&nest_250_flag).expect_err("250 nested captures around (?i)a must exceed default limit 250");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);

    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let go_limits = Limits {
                nesting: 1000,
                ..Limits::default()
            };
            let nest_999_flag = format!("{}(?i)a{}", "(".repeat(999), ")".repeat(999));
            let re = RegexBuilder::new(&nest_999_flag)
                .limits(go_limits)
                .build()
                .expect("999 nested captures around (?i)a must compile with nesting = 1000");
            assert!(re.is_match("A"));

            let nest_1000_flag = format!("{}(?i)a{}", "(".repeat(1000), ")".repeat(1000));
            let err = RegexBuilder::new(&nest_1000_flag)
                .limits(go_limits)
                .build()
                .expect_err("1000 nested captures around (?i)a must exceed nesting = 1000");
            assert_eq!(err.kind(), ErrorKind::ResourceLimit);
        })
        .expect("spawn 8 MiB stack thread")
        .join()
        .expect("8 MiB stack thread panicked");
}

#[test]
fn zero_count_repetition_preserves_nested_repetition_concat_and_alternation_captures() {
    // Exercises collect_captures across Ast::Repetition, Ast::Concat, and Ast::Alternation inside {0}.
    let re = Regex::new(r"((a)+|(b)c){0}").expect("nested captures inside {0} must compile");
    assert_eq!(re.num_subexp(), 3);
    let caps = re.captures("a").expect("zero-count repetition matches empty");
    assert_eq!(caps.get(0).map(|m| (m.start(), m.end())), Some((0, 0)));
    assert_eq!(caps.get(1), None);
    assert_eq!(caps.get(2), None);
    assert_eq!(caps.get(3), None);

    let re = Regex::new(r"(?P<outer>(?P<rep>a)+|(?P<left>b)(?P<right>c)){0,0}")
        .expect("named nested captures inside {0,0} must compile");
    assert_eq!(re.num_subexp(), 4);
    assert_eq!(re.subexp_names(), &["", "outer", "rep", "left", "right"]);
    assert_eq!(re.replace_all("bc", "$outer-$rep-$left-$right"), "---b---c---");
}

#[test]
fn ast_concat_node_and_nesting_limits() {
    // Hits Ast::Concat child node-budget check.
    let err = RegexBuilder::new(&"a".repeat(20))
        .limits(Limits {
            ast_nodes: 10,
            ..Limits::default()
        })
        .build()
        .expect_err("concat exceeding ast_nodes must fail");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);

    // Hits Ast::Concat nesting check (Concat of 2 leaves has height 2, exceeding nesting = 1).
    let err = RegexBuilder::new("ab")
        .limits(Limits {
            nesting: 1,
            ..Limits::default()
        })
        .build()
        .expect_err("concat exceeding nesting = 1 must fail");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);
}

#[test]
fn lexer_and_normalization_emitted_byte_limits() {
    // Sink::push_str emitted_bytes limit.
    let err = RegexBuilder::new("abcdef")
        .limits(Limits {
            emitted_bytes: 3,
            ..Limits::default()
        })
        .build()
        .expect_err("push_str exceeding emitted_bytes must fail");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);

    // Sink::wrap_atom_in_non_capturing_group emitted_bytes limit.
    let err = RegexBuilder::new(r"a+\Q\E+")
        .limits(Limits {
            emitted_bytes: 4,
            ..Limits::default()
        })
        .build()
        .expect_err("deferred wrapper exceeding emitted_bytes must fail");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);

    // flush_pending_flags emitted_bytes limit.
    let err = RegexBuilder::new("a(?i)b")
        .limits(Limits {
            emitted_bytes: 3,
            ..Limits::default()
        })
        .build()
        .expect_err("flushing pending flags exceeding emitted_bytes must fail");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);

    // Post-AST normalization emitted_bytes limit: prepared \d is 2 bytes, normalized [0-9] is 5 bytes.
    let err = RegexBuilder::new(r"\d")
        .limits(Limits {
            emitted_bytes: 4,
            ..Limits::default()
        })
        .build()
        .expect_err("post-normalization pattern exceeding emitted_bytes must fail");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);
}

#[test]
fn lexer_escape_quote_and_repeat_edge_cases() {
    // Empty and overflowing braced hex escapes, and non-ASCII escape.
    for bad in [r"\x{}", r"\x{110000}", r"\x{FFFFFFFF}", r"\é"] {
        let err = Regex::new(bad).expect_err(&format!("{bad:?} must fail"));
        assert_eq!(err.kind(), ErrorKind::InvalidSyntax, "got {err} for {bad:?}");
        assert!(!err.message().is_empty());
        let rendered = err.to_string();
        assert!(rendered.contains(err.message()));
    }

    // Trailing \Q with nothing after it compiles to an empty literal (matching Go).
    let re = Regex::new(r"\Q").expect("trailing \\Q must compile");
    assert_eq!(re.find("abc").map(|m| (m.start(), m.end())), Some((0, 0)));
    let re = Regex::new(r"a\Q").expect("a\\Q must compile");
    assert_eq!(re.find("ba").map(|m| m.as_str()), Some("a"));

    // Leading-zero max in {m,n} and malformed closing delimiter are literals in Go.
    let re = Regex::new("a{1,02}").expect("a{1,02} must compile as literal");
    assert!(re.is_match("a{1,02}"));
    assert!(!re.is_match("aa"));

    let re = Regex::new("a{1x}").expect("a{1x} must compile as literal");
    assert!(re.is_match("a{1x}"));
    assert!(!re.is_match("a"));

    let re = Regex::new("a{1,2x}").expect("a{1,2x} must compile as literal");
    assert!(re.is_match("a{1,2x}"));
    assert!(!re.is_match("aa"));

    // Unclosed group at EOF exercises zero-width prepared error span mapping.
    let err = Regex::new("a(").expect_err("unclosed group must fail");
    assert_eq!(err.kind(), ErrorKind::InvalidSyntax);
    assert!(err.span().is_some());
}

#[test]
fn error_display_and_replacement_edge_cases() {
    // Error with span formats with "(at start..end)".
    let spanned = Regex::new("(").expect_err("unclosed paren must fail");
    assert!(spanned.span().is_some());
    assert!(spanned.to_string().contains("(at "));
    assert!(!spanned.message().is_empty());

    // The compiled_bytes limit reports ResourceLimit with the full-pattern span.
    let too_large = RegexBuilder::new("a{100}")
        .limits(Limits {
            compiled_bytes: 16,
            ..Limits::default()
        })
        .build()
        .expect_err("compiled_bytes limit must fail");
    assert_eq!(too_large.kind(), ErrorKind::ResourceLimit);
    assert_eq!(too_large.span(), Some(0..6));
    assert!(too_large.to_string().contains(too_large.message()));

    // Missing names and out-of-range numeric groups expand to empty strings.
    let re = Regex::new("(?P<word>[a-z]+)").expect("valid named capture");
    let missing_out = re.replace_all_with("hello", GoReplacement::new("${word}:${missing}:$10000000:$999999999"));
    assert_eq!(missing_out, "hello:::");
}

#[test]
fn adversarial_go_parity_edge_cases() {
    // Negated and double-negated Surrogate property escapes.
    let re = Regex::new(r"\p{^Cs}").unwrap();
    assert!(re.is_match("a"));
    assert!(re.is_match("😀"));

    let re = Regex::new(r"\P{^Cs}").unwrap();
    assert!(!re.is_match("a"));
    assert!(!re.is_match("😀"));

    let re = Regex::new(r"\p{^Surrogate}").unwrap();
    assert!(re.is_match("a"));

    let re = Regex::new(r"\P{^Surrogate}").unwrap();
    assert!(!re.is_match("a"));

    // Ungreedy flag transitions separated from quantifiers.
    let re = Regex::new("(?U)a(?-U)+").unwrap();
    assert_eq!(re.find("aaa").map(|m| m.as_str()), Some("aaa"));

    let re = Regex::new("(?U)a(?-U)+?").unwrap();
    assert_eq!(re.find("aaa").map(|m| m.as_str()), Some("a"));

    let re = Regex::new("(?U)a(?i)+").unwrap();
    assert_eq!(re.find("aaa").map(|m| m.as_str()), Some("a"));

    let re = Regex::new("(?-U)a(?U)+").unwrap();
    assert_eq!(re.find("aaa").map(|m| m.as_str()), Some("a"));

    // Duplicate/conflicting flag toggles accepted or rejected identically to Go.
    assert!(Regex::new("(?i-i)a").unwrap().is_match("a"));
    assert!(!Regex::new("(?i-i)a").unwrap().is_match("A"));
    assert!(Regex::new("(?ii)a").unwrap().is_match("A"));
    assert_eq!(Regex::new("(?--i)a").unwrap_err().kind(), ErrorKind::InvalidSyntax);

    // In Go, a dash after a Perl/POSIX class is a literal dash, while a class as a range endpoint fails.
    let re = Regex::new(r"[\d-z]").unwrap();
    assert!(re.is_match("5"));
    assert!(re.is_match("-"));
    assert!(re.is_match("z"));
    assert!(!re.is_match("m"));

    let re = Regex::new(r"[[:alpha:]-z]").unwrap();
    assert!(re.is_match("a"));
    assert!(re.is_match("-"));
    assert!(!re.is_match("5"));

    for bad in [r"[a-\d]", r"[a-[:alpha:]]"] {
        assert_eq!(
            Regex::new(bad).unwrap_err().kind(),
            ErrorKind::InvalidSyntax,
            "{bad:?} must fail as InvalidSyntax"
        );
    }

    // Multiline flag combined with anchored literals.
    assert!(Regex::new(r"(?m)^b").unwrap().is_match("a\nb"));
    assert!(!Regex::new(r"(?-m)^b").unwrap().is_match("a\nb"));
    assert!(Regex::new(r"(?m)a$").unwrap().is_match("a\nb"));
    assert!(!Regex::new(r"(?-m)a$").unwrap().is_match("a\nb"));
}

#[test]
fn beginning_of_text_whitespace_matches_only_at_byte_zero() {
    for pattern in [r"^\s", r"\A\s"] {
        let re = Regex::new(pattern).unwrap();
        for (input, end) in [
            ("A", None),
            (" A", Some(1)),
            ("\té", Some(1)),
            ("é ", None),
            ("\u{a0} ", None),
            ("A\n ", None),
            ("", None),
        ] {
            assert_eq!(re.is_match(input), end.is_some(), "{pattern:?} on {input:?}");
            assert_eq!(
                re.find(input).map(|m| (m.start(), m.end())),
                end.map(|end| (0, end)),
                "{pattern:?} on {input:?}"
            );
        }
    }
}

#[test]
fn beginning_of_text_linear_sequence_preserves_other_assertions() {
    for (pattern, input, expected) in [
        (r"\Aé(\pL)\z", "éΩ", Some((0, 4))),
        (r"\Aé(\pL)\z", "éΩ!", None),
        (r"^\b\s", " A", None),
        (r"(?m)^\s", "A\n ", Some((2, 3))),
    ] {
        let re = Regex::new(pattern).unwrap();
        assert_eq!(re.is_match(input), expected.is_some(), "{pattern:?} on {input:?}");
        assert_eq!(
            re.find(input).map(|m| (m.start(), m.end())),
            expected,
            "{pattern:?} on {input:?}"
        );
    }
}

#[test]
fn shrinking_dollar_replacement_reserves_only_the_remaining_output() {
    let input = format!("{}\n9", "a".repeat(157));
    for (pattern, end, expected) in [(r".*(?:(?:([\s\D]))+)|\p{L}+", 158, "$9"), (r"\p{L}+", 157, "$\n9")] {
        let re = Regex::new(pattern).unwrap();
        assert_eq!(
            re.find(&input).map(|m| (m.start(), m.end())),
            Some((0, end)),
            "{pattern}"
        );
        let Cow::Owned(output) = re.replace_all(&input, "$") else {
            panic!("expected a replacement for {pattern}");
        };
        assert_eq!(output, expected, "{pattern}");
        assert!(
            output.capacity() <= expected.len(),
            "{pattern}: capacity {}",
            output.capacity()
        );
    }
}

#[test]
fn capture_expansion_reserves_room_for_the_unmatched_suffix() {
    let input = format!("{}9", "a".repeat(158));
    for (pattern, template) in [("a+", "$0"), ("(?P<word>a+)", "${word}")] {
        let re = Regex::new(pattern).unwrap();
        let Cow::Owned(output) = re.replace_all(&input, template) else {
            panic!("expected a replacement for {pattern}");
        };
        assert_eq!(output, input, "{pattern}");
        assert_eq!(output.capacity(), input.len(), "{pattern}");
    }
}

#[test]
fn unicode_letter_alternation_matches_early_ranges_and_their_gaps() {
    let re = Regex::new(r"d|(((]))|\p{L}+)").unwrap();
    let input = "a".repeat(188);
    assert_eq!(re.find(&input).map(|m| m.as_str()), Some(input.as_str()));
    assert_eq!(re.replace_all(&input, ""), "");

    let input = "A[azª·Ω😀";
    let matches: Vec<_> = re.find_iter(input).map(|m| (m.start(), m.end())).collect();
    assert_eq!(matches, [(0, 1), (2, 6), (8, 10)]);
    assert_eq!(re.replace_all(input, ""), "[·😀");
}

#[test]
fn large_optional_capture_repeat_preserves_empty_match_offsets_and_captures() {
    let re = Regex::new(r"(P){0,1000}").unwrap();
    let input = "σ}L";
    assert!(re.is_match(input));
    let matches: Vec<_> = re.find_iter(input).map(|m| (m.start(), m.end())).collect();
    assert_eq!(matches, [(0, 0), (2, 2), (3, 3), (4, 4)]);
    assert_eq!(re.replace_all(input, ""), input);

    let input = "σPP}P";
    let matches: Vec<_> = re.find_iter(input).map(|m| (m.start(), m.end())).collect();
    assert_eq!(matches, [(0, 0), (2, 4), (5, 6)]);
    let captures: Vec<_> = re
        .captures_iter(input)
        .map(|c| c.get(1).map(|m| (m.start(), m.end())))
        .collect();
    assert_eq!(captures, [None, Some((3, 4)), Some((5, 6))]);
    assert_eq!(re.replace_all(input, ""), "σ}");
    assert_eq!(re.replace_all(input, "$1"), "σP}P");
}

#[test]
fn nullable_named_capture_alternation_preserves_nonempty_matches() {
    let re = Regex::new(r"(?P<me>(((.*(?:()+)|\}+))))").unwrap();
    let input = "a\n}}";
    assert!(re.is_match(input));
    let matches: Vec<_> = re.find_iter(input).map(|m| (m.start(), m.end())).collect();
    assert_eq!(matches, [(0, 1), (2, 4)]);
    assert_eq!(re.replace_all(input, "<$me>"), "<a>\n<}}>");
}
