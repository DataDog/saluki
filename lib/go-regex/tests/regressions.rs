//! Regression, review, fuzz, and coverage-closure tests for `go-regex`.
//!
//! Test vectors derived directly from Go's standard library live in `go_syntax.rs`, `go_regexp.rs`,
//! `go_re2_search.rs`, and `go_re2_exhaustive.rs`. This file holds Saluki-authored regression tests so test
//! provenance stays strictly separated.

use std::borrow::Cow;
use std::collections::HashSet;

use go_regex::{ErrorKind, GoReplacement, Limits, Regex, RegexBuilder};

#[test]
fn custom_nesting_and_bare_flag_concat_height_boundaries() {
    let limits = Limits {
        nesting: 250,
        ..Limits::default()
    };
    let build = |pattern| RegexBuilder::new(pattern).limits(limits).build();
    let nest_249_cap = format!("{}{}", "(".repeat(249), ")".repeat(249));
    let re = build(&nest_249_cap).expect("249 nested captures must compile with nesting = 250");
    assert_eq!(re.num_subexp(), 249);
    assert!(re.is_match(""));

    let nest_249_noncap_star = format!("{}{}", "(?:".repeat(249), ")*".repeat(249));
    let re = build(&nest_249_noncap_star).expect("249 nested (?:)* must compile with nesting = 250");
    assert!(re.is_match(""));

    // Bare flags inside Concat must not add an extra height layer: 249 captures around (?i)a has height 250 (passes),
    // while 250 captures around (?i)a has height 251 (exceeds the configured limit of 250).
    let nest_249_flag = format!("{}(?i)a{}", "(".repeat(249), ")".repeat(249));
    let re = build(&nest_249_flag).expect("249 nested captures around (?i)a must compile with nesting = 250");
    assert!(re.is_match("A"));

    let nest_250_flag = format!("{}(?i)a{}", "(".repeat(250), ")".repeat(250));
    let err = build(&nest_250_flag).expect_err("250 nested captures around (?i)a must exceed nesting = 250");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);
}

#[test]
fn default_admission_at_go_height_boundary() {
    for depth in [251, 999] {
        let pattern = format!("{}(?i)ab{}", "(".repeat(depth), ")".repeat(depth));
        let re = Regex::new(&pattern).expect("Go admits up to 999 captures around a merged literal");
        assert_eq!(re.num_subexp(), depth);
        assert!(re.is_match("AB"));
    }
    let pattern = format!("{}(?i)ab{}", "(".repeat(1000), ")".repeat(1000));
    let err = Regex::new(&pattern).expect_err("1000 captures exceed Go's height limit");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);
}

#[test]
fn default_admission_of_large_go_patterns() {
    let pattern = format!("(?:{}){{1000}}", "a".repeat(617));
    let re = Regex::new(&pattern).expect("617,000 instructions fit below Go's size limit");
    let text = "a".repeat(617_000);
    assert_eq!(re.find(&text).map(|m| m.as_str()), Some(text.as_str()));
    assert!(!re.is_match(&text[..text.len() - 1]));

    let re = Regex::new(&"|".repeat(999_999)).expect("Go collapses adjacent empty alternatives");
    assert_eq!(re.find("anything").map(|m| m.range()), Some(0..0));

    let text = "a".repeat(1_000_000);
    let re = Regex::new(&text).expect("Go admits a million adjacent runes as one literal node");
    assert_eq!(re.find(&text).map(|m| m.as_str()), Some(text.as_str()));
    assert!(!re.is_match(&text[..text.len() - 1]));
}

#[test]
fn large_default_admission_matches_go_1_26_11() {
    let re = Regex::new(&r"\pL".repeat(14_000)).expect("Go accepts 14,000 letter classes");
    assert!(re.is_match(&"λ".repeat(14_000)));
    drop(re);

    let re = Regex::new(&".{0}".repeat(2_200_000)).expect("Go accepts 2,200,000 zero repeats");
    assert_eq!(re.find("x").map(|m| m.range()), Some(0..0));
    drop(re);

    let text = "a".repeat(3_400_000);
    let re = Regex::new(&text).expect("Go admits a merged literal beyond the instruction-size gate");
    assert_eq!(re.find(&text).map(|m| m.range()), Some(0..text.len()));

    // The suffix keeps the Repeat from being re-pushed as the root. Go does not
    // activate size tracking, even when the final program exceeds 64 MiB.
    for n in [3356, 4000] {
        let pattern = format!("(?:{}){{1000}}b", "a".repeat(n));
        let re = Regex::new(&pattern).expect("Go leaves instruction-size tracking inactive");
        let text = "a".repeat(n * 1000) + "b";
        assert!(re.is_match(&text));
        assert!(!re.is_match(&text[..text.len() - 1]));
    }
}

#[test]
fn default_admission_beyond_old_input_limit_and_at_go_rune_limit() {
    let pattern = "(?".to_owned() + &"i".repeat(64 << 20) + ")a";
    assert!(Regex::new(&pattern).unwrap().is_match("A"));
    drop(pattern);

    // Go charges a bare literal on the initial pushes, the final concat,
    // and the final alternate. The limit is on rune charges, not instructions.
    let max_runes = (128 << 20) / 4;
    let mut pattern = "a".repeat(max_runes / 3);
    assert!(Regex::new(&pattern).unwrap().is_match(&pattern));
    pattern.push('a');
    assert_eq!(Regex::new(&pattern).unwrap_err().kind(), ErrorKind::ResourceLimit);
}

#[test]
fn counted_repeat_size_gate_matches_go_1_26_11() {
    for atom in ["a", "^", r"\b"] {
        for n in [3354, 3355, 3356] {
            let pattern = format!("(?:{}){{1000}}", atom.repeat(n));
            let result = Regex::new(&pattern);
            if n == 3356 {
                assert_eq!(result.unwrap_err().kind(), ErrorKind::ResourceLimit, "{atom} × {n}");
                if atom != "a" {
                    let pattern = pattern + "b";
                    assert_eq!(Regex::new(&pattern).unwrap_err().kind(), ErrorKind::ResourceLimit);
                }
            } else {
                assert!(result.is_ok(), "Go accepts {atom} × {n}");
            }
        }
    }

    // Once tracking starts, Go's cached size of a literal can stay below its
    // actual length if it grows through incremental merging inside a concat.
    let pattern = format!("a{{1000}}a{{1000}}{}b+", "a".repeat(3_400_000));
    assert!(Regex::new(&pattern).is_ok());
}

#[test]
fn factored_prefix_retains_recycled_go_size_estimate() {
    let prefix = "a".repeat(3_400_000);
    let pattern = |suffix| format!("x{{1000}}x{{1000}}(?:{prefix}z+|{prefix}{suffix})");
    assert_eq!(Regex::new(&pattern("b+")).unwrap_err().kind(), ErrorKind::ResourceLimit);

    // Flattening the two concats gives Go a recycled node for the factored
    // prefix. Its previous size stays cached until directly checked.
    let re = Regex::new(&pattern("(?:b+c+)(?:d+e+)")).expect("Go uses the recycled prefix size");
    assert!(re.is_match(&format!("{}{prefix}zz", "x".repeat(2000))));
}

#[test]
fn compiled_byte_limit_counts_equal_class_ranges_once() {
    let pattern = "[a-cx-z][x-za-c][a-cx-z]";
    let build = |compiled_bytes| {
        RegexBuilder::new(pattern)
            .limits(Limits {
                compiled_bytes,
                ..Limits::default()
            })
            .build()
    };
    // Five 16-byte instructions and four u32 range endpoints.
    let re = build(96).unwrap();
    assert!(re.is_match("abz"));
    assert!(!re.is_match("abd"));
    assert_eq!(build(95).unwrap_err().kind(), ErrorKind::ResourceLimit);
}

#[test]
fn adjacent_empty_branches_keep_leftmost_first_priority() {
    let re = Regex::new("a|||b").unwrap();
    assert_eq!(re.find("a").map(|m| m.as_str()), Some("a"));
    assert_eq!(re.find("b").map(|m| m.as_str()), Some(""));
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

/// One line of `verify/corpus-feedback.jsonl`, the closed-loop corpus that diff-verify, its performance fuzzing harness and
/// symbolic-equiv replay first and extend with every minimized counterexample they find.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FeedbackEntry {
    pattern: String,
    input: String,
    replacement: String,
    kind: String,
    origin: String,
    note: String,
}

/// Session-discovered counterexamples the corpus was seeded with; none may leave it.
const FEEDBACK_SESSION_SEEDS: usize = 31;

#[test]
fn feedback_corpus_patterns_compile_and_execute() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/verify/corpus-feedback.jsonl");
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => panic!("read {path}: {err}"),
    };
    let entries: Vec<FeedbackEntry> = text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| serde_json::from_str(line).unwrap_or_else(|err| panic!("{path}:{}: {err}", index + 1)))
        .collect();
    let mut keys = HashSet::new();
    for entry in &entries {
        assert!(
            matches!(entry.kind.as_str(), "semantic" | "perf"),
            "unknown kind {:?}",
            entry.kind
        );
        assert!(
            matches!(
                entry.origin.as_str(),
                "diff-verify" | "smallcheck" | "perf-fuzz" | "symbolic-equiv" | "session-seed"
            ),
            "unknown origin {:?}",
            entry.origin
        );
        assert!(
            !entry.note.is_empty(),
            "{:?}: every entry explains its counterexample",
            entry.pattern
        );
        assert!(
            keys.insert((&entry.pattern, &entry.input, &entry.replacement)),
            "duplicate feedback entry {:?} on {:?} / {:?}",
            entry.pattern,
            entry.input,
            entry.replacement
        );
    }
    let seeds = entries.iter().filter(|entry| entry.origin == "session-seed").count();
    assert!(
        seeds >= FEEDBACK_SESSION_SEEDS,
        "the feedback floor lost session seeds: {seeds} < {FEEDBACK_SESSION_SEEDS}"
    );

    // Go-depth nesting (the differential's limit) needs a deep stack.
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            let name_char = Regex::new(r"\A[\p{L}\p{Nd}_]\z").unwrap();
            let limits = Limits {
                nesting: 1000,
                ..Limits::default()
            };
            for entry in &entries {
                let compiled = RegexBuilder::new(&entry.pattern).limits(limits).build();
                let again = RegexBuilder::new(&entry.pattern).limits(limits).build();
                assert_eq!(
                    compiled.as_ref().map(|_| ()).map_err(|err| err.kind()),
                    again.as_ref().map(|_| ()).map_err(|err| err.kind()),
                    "{:?}: compile verdict is not deterministic",
                    entry.pattern
                );
                match compiled {
                    Ok(re) => check_feedback_entry(&re, entry, &name_char),
                    // Compile-verdict counterexamples may be Go-invalid; diff-verify checks those against Go.
                    Err(err) => assert_ne!(
                        entry.origin, "session-seed",
                        "session seed {:?} must compile: {err}",
                        entry.pattern
                    ),
                }
            }
        })
        .expect("spawn 16 MiB stack thread")
        .join()
        .expect("feedback corpus check panicked");
}

type Spans = Vec<Option<(usize, usize)>>;

/// Checks one feedback entry against Go's documented match, capture and expansion semantics, which are independent of
/// the Go oracle: `find_iter`/`captures_iter`/`is_match` agree, matches never overlap or abut an empty match, captures
/// stay inside their match, `replace_all` equals an independent Go `Expand` of every match, a match-free haystack
/// is returned borrowed, and a shrinking first replacement never over-allocates the output.
fn check_feedback_entry(re: &Regex, entry: &FeedbackEntry, name_char: &Regex) {
    let input = entry.input.as_str();
    let ctx = format!("{:?} on {:?}", entry.pattern, input);
    let spans: Vec<(usize, usize)> = re.find_iter(input).map(|m| (m.start(), m.end())).collect();
    assert_eq!(re.is_match(input), !spans.is_empty(), "{ctx}: is_match vs find_iter");
    assert_eq!(
        re.find(input).map(|m| (m.start(), m.end())),
        spans.first().copied(),
        "{ctx}: find"
    );
    let mut prev_end = None;
    for &(start, end) in &spans {
        assert!(
            start <= end && end <= input.len() && input.is_char_boundary(start) && input.is_char_boundary(end),
            "{ctx}: invalid span {start}..{end}"
        );
        if let Some(prev) = prev_end {
            assert!(start >= prev, "{ctx}: overlapping matches");
            assert!(
                start != end || start != prev,
                "{ctx}: empty match abutting the previous match"
            );
        }
        prev_end = Some(end);
    }
    assert_eq!(re.subexp_names().len(), re.num_subexp() + 1, "{ctx}: subexp names");
    let groups: Vec<Spans> = re
        .captures_iter(input)
        .map(|caps| {
            assert_eq!(caps.len(), re.num_subexp() + 1, "{ctx}: capture count");
            caps.iter().map(|m| m.map(|m| (m.start(), m.end()))).collect()
        })
        .collect();
    let whole: Vec<(usize, usize)> = groups.iter().map(|g| g[0].expect("group 0 participates")).collect();
    assert_eq!(whole, spans, "{ctx}: captures_iter vs find_iter");
    for group in &groups {
        let (start, end) = group[0].unwrap();
        for &(lo, hi) in group.iter().flatten() {
            assert!(
                start <= lo && lo <= hi && hi <= end && input.is_char_boundary(lo) && input.is_char_boundary(hi),
                "{ctx}: capture {lo}..{hi} outside match {start}..{end}"
            );
        }
    }

    for template in [entry.replacement.as_str(), "$0", "#"] {
        let mut expected = String::new();
        let mut last = 0;
        for group in &groups {
            let (start, end) = group[0].unwrap();
            expected.push_str(&input[last..start]);
            go_expand(&mut expected, input, group, re.subexp_names(), template, name_char);
            last = end;
        }
        expected.push_str(&input[last..]);
        let output = re.replace_all(input, template);
        assert_eq!(output, expected, "{ctx}: replace_all({template:?})");
        match &output {
            Cow::Borrowed(_) => {}
            Cow::Owned(out) => {
                assert!(
                    !spans.is_empty(),
                    "{ctx}: replace_all({template:?}) allocated without a match"
                );
                // A first replacement shorter than its match reserves at most the output it can prove (the literal
                // prefix, or the whole output for a single match); doubling growth then bounds the final capacity.
                let (start, end) = spans[0];
                if end - start > template.len() && (!template.contains('$') || spans.len() == 1) {
                    assert!(
                        out.capacity() <= (2 * out.len()).max(8),
                        "{ctx}: replace_all({template:?}) over-allocated {} bytes for a {}-byte output",
                        out.capacity(),
                        out.len()
                    );
                }
            }
        }
    }
}

/// Go's `Regexp.Expand` for one match: `$$`, `$name` and `${name}`, where a name is a maximal run of letters, digits
/// and `_`; a decimal name without a leading zero is a group number; a named reference expands the leftmost
/// participating group of that name; an invalid reference is a literal `$`.
fn go_expand(out: &mut String, input: &str, group: &Spans, names: &[String], template: &str, name_char: &Regex) {
    let mut rest = template;
    while let Some(dollar) = rest.find('$') {
        out.push_str(&rest[..dollar]);
        rest = &rest[dollar + 1..];
        if let Some(after) = rest.strip_prefix('$') {
            out.push('$');
            rest = after;
            continue;
        }
        let (braced, body) = match rest.strip_prefix('{') {
            Some(body) => (true, body),
            None => (false, rest),
        };
        let len: usize = body
            .chars()
            .take_while(|c| name_char.is_match(c.encode_utf8(&mut [0; 4])))
            .map(char::len_utf8)
            .sum();
        let name = &body[..len];
        if name.is_empty() || (braced && !body[len..].starts_with('}')) {
            out.push('$');
            continue;
        }
        rest = &body[len + usize::from(braced)..];
        let number =
            (name.len() <= 9 && name.bytes().all(|b| b.is_ascii_digit()) && (name == "0" || !name.starts_with('0')))
                .then(|| name.parse::<usize>().unwrap());
        let span = match number {
            Some(index) => group.get(index).copied().flatten(),
            None => names
                .iter()
                .zip(group)
                .find_map(|(candidate, span)| span.filter(|_| candidate == name)),
        };
        if let Some((lo, hi)) = span {
            out.push_str(&input[lo..hi]);
        }
    }
    out.push_str(rest);
}
