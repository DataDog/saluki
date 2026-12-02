//! Regression, review, fuzz, and coverage-closure tests ported from `lib/go-regex/tests/regressions.rs`.
//!
//! Test vectors derived directly from Go's standard library live in `go_syntax.rs`, `go_regexp.rs`,
//! `go_re2_search.rs`, and `go_re2_exhaustive.rs`. This file holds the Saluki-authored regression vectors so
//! compatibility with `lib/go-regex` is verified across every edge case.

use go_regex_re2::{ErrorKind, Limits, Regex, RegexBuilder};

#[test]
fn default_nesting_and_bare_flag_concat_height_boundaries() {
    let nest_249_cap = format!("{}{}", "(".repeat(249), ")".repeat(249));
    let re = Regex::new(&nest_249_cap).expect("249 nested captures must compile");
    assert_eq!(re.num_subexp(), 249);
    assert!(re.is_match("").unwrap());

    let nest_249_noncap_star = format!("{}{}", "(?:".repeat(249), ")*".repeat(249));
    let re = Regex::new(&nest_249_noncap_star).expect("249 nested (?:)* must compile");
    assert!(re.is_match("").unwrap());

    for depth in [249usize, 250, 999, 1000] {
        let pat = format!("{}(?i)a{}", "(".repeat(depth), ")".repeat(depth));
        let re = Regex::new(&pat).unwrap_or_else(|err| panic!("{depth} nested captures around (?i)a: {err}"));
        assert!(re.is_match("A").unwrap());
    }
}

#[test]
fn zero_count_repetition_preserves_nested_repetition_concat_and_alternation_captures() {
    let re = Regex::new(r"((a)+|(b)c){0}").expect("nested captures inside {0} must compile");
    assert_eq!(re.num_subexp(), 3);
    let caps = re.captures("a").unwrap().expect("zero-count repetition matches empty");
    assert_eq!(caps.get(0).map(|m| (m.start(), m.end())), Some((0, 0)));
    assert_eq!(caps.get(1), None);
    assert_eq!(caps.get(2), None);
    assert_eq!(caps.get(3), None);

    let re = Regex::new(r"(?P<outer>(?P<rep>a)+|(?P<left>b)(?P<right>c)){0,0}")
        .expect("named nested captures inside {0,0} must compile");
    assert_eq!(re.num_subexp(), 4);
    assert_eq!(re.subexp_names(), &["", "outer", "rep", "left", "right"]);
    assert_eq!(re.replace_all("bc", "$outer-$rep-$left-$right").unwrap(), "---b---c---");
}

#[test]
fn wrapper_only_limit_inputs_compile_cleanly_in_re2() {
    for (knob, pat) in [
        ("ast_nodes (concat)", "a".repeat(20)),
        ("nesting (concat)", "ab".to_owned()),
        ("emitted_bytes (literal)", "abcdef".to_owned()),
        ("emitted_bytes (deferred wrapper)", r"a+\Q\E+".to_owned()),
        ("emitted_bytes (pending flags)", "a(?i)b".to_owned()),
        ("emitted_bytes (post-norm \\d)", r"\d".to_owned()),
    ] {
        Regex::new(&pat).unwrap_or_else(|err| panic!("wrapper-API {knob} input {pat:?} must compile: {err}"));
    }
}

#[test]
fn lexer_escape_quote_and_repeat_edge_cases() {
    for bad in [r"\x{}", r"\x{110000}", r"\x{FFFFFFFF}", r"\é"] {
        let err = Regex::new(bad).expect_err(&format!("{bad:?} must fail"));
        assert_eq!(err.kind(), ErrorKind::InvalidSyntax, "got {err} for {bad:?}");
        assert!(!err.message().is_empty());
        assert!(err.to_string().contains(err.message()));
    }

    // Trailing \Q with nothing after it compiles to an empty literal (matching Go).
    let re = Regex::new(r"\Q").expect("trailing \\Q must compile");
    assert_eq!(re.find("abc").unwrap().map(|m| (m.start(), m.end())), Some((0, 0)));
    let re = Regex::new(r"a\Q").expect("a\\Q must compile");
    assert_eq!(re.find("ba").unwrap().map(|m| m.as_str()), Some("a"));

    // Leading-zero max in {m,n} and malformed closing delimiter are literals in both Go and RE2.
    let re = Regex::new("a{1,02}").expect("a{1,02} must compile as literal");
    assert!(re.is_match("a{1,02}").unwrap());
    assert!(!re.is_match("aa").unwrap());

    let re = Regex::new("a{1x}").expect("a{1x} must compile as literal");
    assert!(re.is_match("a{1x}").unwrap());
    assert!(!re.is_match("a").unwrap());

    let re = Regex::new("a{1,2x}").expect("a{1,2x} must compile as literal");
    assert!(re.is_match("a{1,2x}").unwrap());
    assert!(!re.is_match("aa").unwrap());

    let err = Regex::new("a(").expect_err("unclosed group must fail");
    assert_eq!(err.kind(), ErrorKind::InvalidSyntax);
}

#[test]
fn error_display_and_replacement_edge_cases() {
    let err = Regex::new("(").expect_err("unclosed paren must fail");
    assert!(!err.message().is_empty());
    assert!(err.to_string().contains(err.message()));

    let too_large = RegexBuilder::new("a{100}")
        .limits(Limits {
            max_mem: 16,
            ..Limits::default()
        })
        .build()
        .expect_err("max_mem limit must fail on a{100}");
    assert_eq!(too_large.kind(), ErrorKind::ResourceLimit);
    assert!(too_large.to_string().contains(too_large.message()));

    let re = Regex::new("(?P<word>[a-z]+)").expect("valid named capture");
    let template = "${word}:${missing}:$10000000:$999999999";
    let caps = re.captures("hello").unwrap().expect("must capture word");
    let mut expanded = String::new();
    caps.expand(template, &mut expanded);
    assert_eq!(expanded, "hello:::");
    assert_eq!(re.replace_all("hello", template).unwrap(), "hello:::");
}

#[test]
fn adversarial_go_parity_edge_cases() {
    let re = Regex::new(r"\p{^Cs}").unwrap();
    assert!(re.is_match("a").unwrap());
    assert!(re.is_match("😀").unwrap());

    let re = Regex::new(r"\P{^Cs}").unwrap();
    assert!(!re.is_match("a").unwrap());
    assert!(!re.is_match("😀").unwrap());

    // Upstream delta vs Go: C++ RE2 without ICU omits long Unicode category aliases such as Surrogate
    // (while accepting the short category code Cs tested above).
    for pat in [r"\p{^Surrogate}", r"\P{^Surrogate}"] {
        let err = Regex::new(pat).expect_err(&format!("upstream C++ RE2 rejects long alias {pat:?}"));
        assert_eq!(err.kind(), ErrorKind::InvalidSyntax);
    }

    let re = Regex::new("(?U)a(?-U)+").unwrap();
    assert_eq!(re.find("aaa").unwrap().map(|m| m.as_str()), Some("aaa"));

    let re = Regex::new("(?U)a(?-U)+?").unwrap();
    assert_eq!(re.find("aaa").unwrap().map(|m| m.as_str()), Some("a"));

    let re = Regex::new("(?U)a(?i)+").unwrap();
    assert_eq!(re.find("aaa").unwrap().map(|m| m.as_str()), Some("a"));

    let re = Regex::new("(?-U)a(?U)+").unwrap();
    assert_eq!(re.find("aaa").unwrap().map(|m| m.as_str()), Some("a"));

    assert!(Regex::new("(?i-i)a").unwrap().is_match("a").unwrap());
    assert!(!Regex::new("(?i-i)a").unwrap().is_match("A").unwrap());
    assert!(Regex::new("(?ii)a").unwrap().is_match("A").unwrap());
    assert_eq!(Regex::new("(?--i)a").unwrap_err().kind(), ErrorKind::InvalidSyntax);

    let re = Regex::new(r"[\d-z]").unwrap();
    assert!(re.is_match("5").unwrap());
    assert!(re.is_match("-").unwrap());
    assert!(re.is_match("z").unwrap());
    assert!(!re.is_match("m").unwrap());

    let re = Regex::new(r"[[:alpha:]-z]").unwrap();
    assert!(re.is_match("a").unwrap());
    assert!(re.is_match("-").unwrap());
    assert!(!re.is_match("5").unwrap());

    for bad in [r"[a-\d]", r"[a-[:alpha:]]"] {
        assert_eq!(
            Regex::new(bad).unwrap_err().kind(),
            ErrorKind::InvalidSyntax,
            "{bad:?} must fail as InvalidSyntax"
        );
    }

    assert!(Regex::new(r"(?m)^b").unwrap().is_match("a\nb").unwrap());
    assert!(!Regex::new(r"(?-m)^b").unwrap().is_match("a\nb").unwrap());
    assert!(Regex::new(r"(?m)a$").unwrap().is_match("a\nb").unwrap());
    assert!(!Regex::new(r"(?-m)a$").unwrap().is_match("a\nb").unwrap());
}
