mod go_regexp;
mod go_syntax;

use crate::normalize::normalize_pattern;
use crate::{ErrorKind, Limits, Regex, RegexBuilder};

#[test]
fn minimal_readable_escaping_keeps_ordinary_characters() {
    let normalized = normalize_pattern(r"\<ERROR\> foo/bar=123 é", Limits::default()).unwrap();
    assert_eq!(normalized.pattern, "<ERROR> foo/bar=123 é");

    let quoted = normalize_pattern(r"\Q[\w]{...}\E", Limits::default()).unwrap();
    assert_eq!(quoted.pattern, r"\[\\w\]\{\.\.\.\}");

    let octal = normalize_pattern(r"\033\[3[0-9]m", Limits::default()).unwrap();
    assert_eq!(octal.pattern, r"\x1B\[3[0-9]m");
}

#[test]
fn direct_ast_rewrite_matches_expected_ascii_forms() {
    assert_eq!(normalize_pattern(r"\d", Limits::default()).unwrap().pattern, "[0-9]");
    assert_eq!(normalize_pattern(r"\D", Limits::default()).unwrap().pattern, "[^0-9]");
    assert_eq!(
        normalize_pattern(r"\w", Limits::default()).unwrap().pattern,
        "[A-Za-z0-9_]"
    );
    assert_eq!(
        normalize_pattern(r"\W", Limits::default()).unwrap().pattern,
        "[^A-Za-z0-9_]"
    );
    assert_eq!(
        normalize_pattern(r"\s", Limits::default()).unwrap().pattern,
        r"[\t\n\f\r ]"
    );
    assert_eq!(
        normalize_pattern(r"\S", Limits::default()).unwrap().pattern,
        r"[^\t\n\f\r ]"
    );
    assert_eq!(
        normalize_pattern(r"\b", Limits::default()).unwrap().pattern,
        r"(?-u:\b)"
    );
    assert_eq!(
        normalize_pattern(r"\B", Limits::default()).unwrap().pattern,
        r"(?-u:\B)"
    );
}

#[test]
fn accepts_all_seven_customer_go_syntax_categories() {
    // 1. ASCII shorthands (\d, \w, \s, \b) and case-folding behavior.
    let re = Regex::new(r"(?i)\W").unwrap();
    assert!(!re.is_match("\u{212a}")); // Kelvin sign folds to 'k' in ASCII \w.
    assert!(!re.is_match("\u{017f}")); // Long s folds to 's' in ASCII \w.
    assert!(re.is_match("é"));
    assert!(re.is_match("\u{0661}")); // Arabic-Indic digit is non-ASCII.

    let re = Regex::new(r"(?i)[^\w]").unwrap();
    assert!(!re.is_match("\u{212a}"));
    assert!(!re.is_match("\u{017f}"));
    assert!(re.is_match("é"));

    let re = Regex::new(r"\s").unwrap();
    assert!(re.is_match(" "));
    assert!(re.is_match("\t"));
    assert!(re.is_match("\n"));
    assert!(re.is_match("\r"));
    assert!(re.is_match("\x0c"));
    assert!(!re.is_match("\x0b")); // Go \s excludes vertical tab \v.
    assert!(!re.is_match("\u{00a0}")); // Go \s excludes NBSP.

    let re = Regex::new(r"\d").unwrap();
    assert!(re.is_match("5"));
    assert!(!re.is_match("\u{0661}"));

    let re = Regex::new(r"\b中").unwrap();
    assert!(!re.is_match("中")); // Non-ASCII word char has no ASCII word boundary.
    let re = Regex::new(r"\bfoo\b").unwrap();
    assert!(re.is_match("bar foo baz"));
    assert!(re.is_match("éfooé")); // 'é' is non-word in ASCII, so boundary exists.

    // 2. Literal '[' inside character classes.
    let re = Regex::new(r"[[]").unwrap();
    assert!(re.is_match("[hello]"));
    assert!(!re.is_match("hello"));
    let re = Regex::new(r"[^[]").unwrap();
    assert!(!re.is_match("["));
    assert!(re.is_match("a"));

    // 3. Literal '-' adjacent to \w / \d / POSIX class in character classes.
    let re = Regex::new(r"[\w-\.]").unwrap();
    assert!(re.is_match("a"));
    assert!(re.is_match("-"));
    assert!(re.is_match("."));
    assert!(!re.is_match("!"));

    let re = Regex::new(r"[\d-a]").unwrap();
    assert!(re.is_match("0"));
    assert!(re.is_match("-"));
    assert!(re.is_match("a"));
    assert!(!re.is_match("b"));

    // 4. Literal '{' not forming a valid Go repetition.
    let re = Regex::new(r"^{").unwrap();
    assert!(re.is_match("{json}"));
    assert!(!re.is_match("a{"));

    let re = Regex::new(r"a{01}").unwrap();
    assert!(re.is_match("a{01}"));
    assert!(!re.is_match("a"));

    let re = Regex::new(r"(?i){literal}").unwrap();
    assert!(re.is_match("{LITERAL}"));

    // 5. \Q...\E literal quoting (including unterminated \Q).
    let re = Regex::new(r"\Q[\w]{...}\E").unwrap();
    assert!(re.is_match(r"[\w]{...}"));
    assert!(!re.is_match("a"));

    let re = Regex::new(r"\Qend[").unwrap();
    assert!(re.is_match("end["));
    assert!(!re.is_match("end"));

    // 6. Octal escapes (\0, \033).
    let re = Regex::new(r"([\0]+)").unwrap();
    assert!(re.is_match("a\0b"));
    let re = Regex::new(r"\033\[3[0-9]m").unwrap();
    assert!(re.is_match("\x1b[31mred"));

    // 7. Escaped \< and \>.
    let re = Regex::new(r"\<ERROR\>").unwrap();
    assert!(re.is_match("<ERROR>"));
    assert!(!re.is_match("ERROR"));

    // Additional flat-class and flag-deduplication Go syntax.
    for pattern in [
        r"[]a]",
        r"[a&&b]",
        r"[[:space:]]",
        r"(?ii)a",
        r"(?i-i)a",
        r"(?)a",
        r"a\Q\Eb",
        r"\p{greek}",
        r"\p{^Greek}",
        r"\P{^Greek}",
        r"\pL",
        r"(?<name>a)",
    ] {
        Regex::new(pattern).unwrap_or_else(|err| panic!("pattern {pattern:?} should compile: {err}"));
    }

    // Both Go named capture spellings (?P<name>...) and (?<name>...) capture identically.
    let re = Regex::new(r"(?<word>\w+)").unwrap();
    let caps = re.captures("hello").unwrap();
    let word = re.subexp_index("word").unwrap();
    assert_eq!(caps.get(word).map(|m| m.as_str()), Some("hello"));
    assert_eq!(re.replace_all("hello", "[${word}|$word]"), "[hello|hello]");
}

#[test]
fn rejects_rust_only_and_invalid_go_syntax() {
    for pattern in [
        r"\1",
        r"(?x)a",
        r"(?R)a",
        r"(?u)a",
        r"(?-)",
        r"(?i-)",
        r"(?-i-m)",
        r"\u0041",
        r"\U00000041",
        r"a**",
        r"a*+",
        r"a{2}*",
        r"a{1,2}??",
        r"a{1001}",
        r"(?:a{100}){100}",
        r"(?:(?:a{50}){50}){0}",
        r"(?:(?:a{50}){0,}){50}",
        r"[[:foo:]]",
        r"\p{White_Space}",
        r"[a-\w]",
        r"[z-a]",
        r"(?P<>a)",
        r"(?P<a-b>a)",
        r"(?<>a)",
        r"(?<a-b>a)",
        r"(?<abc",
        r"[\b]",
        r"\Q\E*",
        r"(?i)*",
        r"[\x{D900}-\x{D800}]",
    ] {
        let err = Regex::new(pattern).expect_err(&format!("must reject {pattern:?}"));
        assert_eq!(
            err.kind(),
            ErrorKind::InvalidSyntax,
            "expected InvalidSyntax for {pattern:?}, got {err}"
        );
    }
}

#[test]
fn supports_advanced_go_dialect_constructs() {
    // Zero-count repetitions containing capturing groups preserve capture slots and never match them.
    let re = Regex::new("(a)(b){0}(c)").unwrap();
    assert_eq!(re.num_subexp(), 3);
    let caps = re.captures("ac").unwrap();
    assert_eq!(caps.get(1).map(|m| m.as_str()), Some("a"));
    assert_eq!(caps.get(2), None);
    assert_eq!(caps.get(3).map(|m| m.as_str()), Some("c"));
    assert_eq!(re.replace_all("xacxacx", ".$1|$3."), "x.a|c.x.a|c.x");

    let re = Regex::new("(?:(a)){0,0}").unwrap();
    assert_eq!(re.num_subexp(), 1);
    let caps = re.captures("").unwrap();
    assert_eq!(caps.get(0).map(|m| (m.start(), m.end())), Some((0, 0)));
    assert_eq!(caps.get(1), None);

    // Digit-leading and duplicate capture group names match Go's SubexpNames, SubexpIndex, and ReplaceAll.
    for pattern in ["(?P<1>a)", "(?<1>a)"] {
        let re = Regex::new(pattern).unwrap();
        assert_eq!(re.subexp_names(), &["", "1"]);
        assert_eq!(re.subexp_index("1"), Some(1));
        assert_eq!(re.replace_all("a", "[$1|${1}]"), "[a|a]");
    }
    let re = Regex::new("a(?P<1W>x*)b").unwrap();
    assert_eq!(re.replace_all("-ab-axxb-", "$1W"), "--xx-");
    assert_eq!(re.replace_all("-ab-axxb-", "${1}W"), "-W-xxW-");

    for pattern in ["(?P<x>hi)|(?P<x>bye)", "(?<x>hi)|(?<x>bye)"] {
        let re = Regex::new(pattern).unwrap();
        assert_eq!(re.subexp_names(), &["", "x", "x"]);
        assert_eq!(re.subexp_index("x"), Some(1));
        assert_eq!(re.replace_all("hi", "$x$x"), "hihi");
        assert_eq!(re.replace_all("bye", "$x$x"), "byebye");
    }

    // Surrogate hex escapes and \p{Cs}/\P{Cs} compile and behave identically to Go on UTF-8 strings.
    assert!(!Regex::new(r"\x{D800}").unwrap().is_match("a"));
    assert!(!Regex::new(r"[\x{D800}]").unwrap().is_match("a"));
    assert!(Regex::new(r"[^\x{D800}]").unwrap().is_match("a"));
    assert!(Regex::new(r"[^\x{D800}-\x{DFFF}]").unwrap().is_match("\n"));
    let re = Regex::new(r"[\x{D7FF}-\x{E000}]").unwrap();
    assert!(re.is_match("\u{D7FF}"));
    assert!(re.is_match("\u{E000}"));
    assert!(!re.is_match("\u{D7FE}"));
    assert!(!re.is_match("\u{E001}"));
    assert!(Regex::new(r"\x{000000000061}").unwrap().is_match("a"));
    assert!(!Regex::new(r"\p{Cs}").unwrap().is_match("a"));
    assert!(Regex::new(r"\P{Cs}").unwrap().is_match("a"));

    // Empty \Q\E and bare flag directives before quantifiers match Go's parser semantics.
    assert_eq!(
        Regex::new(r"a\Q\E+").unwrap().find("aaa").map(|m| m.as_str()),
        Some("aaa")
    );
    assert_eq!(
        Regex::new("a(?i)+b").unwrap().find("aaaB").map(|m| m.as_str()),
        Some("aaaB")
    );
    assert_eq!(
        Regex::new("(?i)a(?-i)+b").unwrap().find("AaAb").map(|m| m.as_str()),
        Some("AaAb")
    );
    assert!(!Regex::new("(?i)a(?-i)+b").unwrap().is_match("AaAB"));
    assert_eq!(
        Regex::new("a(?U)+b").unwrap().find("aaab").map(|m| m.as_str()),
        Some("aaab")
    );
    assert_eq!(Regex::new("a(?U)+").unwrap().find("aaa").map(|m| m.as_str()), Some("a"));
    assert_eq!(
        Regex::new("a(?U)+?").unwrap().find("aaa").map(|m| m.as_str()),
        Some("aaa")
    );
    assert_eq!(
        Regex::new("(?U)a(?-U)+").unwrap().find("aaa").map(|m| m.as_str()),
        Some("aaa")
    );
    // Separated nested quantifiers wrap the inner repetition instead of fusing with it.
    let re = Regex::new("a+(?i)?b").unwrap();
    assert_eq!(re.find("b").map(|m| m.as_str()), Some("b"));
    assert_eq!(re.find("B").map(|m| m.as_str()), Some("B"));
    assert_eq!(re.find("aaB").map(|m| m.as_str()), Some("aaB"));
    assert_eq!(re.find("AAB").map(|m| m.as_str()), Some("B"));

    let re = Regex::new(r"a+\Q\E?b").unwrap();
    assert_eq!(re.find("b").map(|m| m.as_str()), Some("b"));
    assert_eq!(re.find("aab").map(|m| m.as_str()), Some("aab"));

    let re = Regex::new("a+?(?i)?b").unwrap();
    assert_eq!(re.find("b").map(|m| m.as_str()), Some("b"));
    assert_eq!(re.find("aaB").map(|m| m.as_str()), Some("aaB"));

    let re = Regex::new("a+(?i)*b").unwrap();
    assert_eq!(re.find("b").map(|m| m.as_str()), Some("b"));
    assert_eq!(re.find("aaB").map(|m| m.as_str()), Some("aaB"));

    let re = Regex::new(r"a+\Q\E{0,1}b").unwrap();
    assert_eq!(re.find("b").map(|m| m.as_str()), Some("b"));
    assert_eq!(re.find("aab").map(|m| m.as_str()), Some("aab"));

    assert_eq!(Regex::new("a+(?U)?").unwrap().find("aa").map(|m| m.as_str()), Some(""));
    assert_eq!(
        Regex::new("a+(?U)??").unwrap().find("aa").map(|m| m.as_str()),
        Some("aa")
    );
    assert_eq!(
        Regex::new("(?U)a+(?-U)?").unwrap().find("aa").map(|m| m.as_str()),
        Some("a")
    );
    let re = Regex::new("a+(?i)?(?m)*b").unwrap();
    assert_eq!(re.find("b").map(|m| m.as_str()), Some("b"));
    assert_eq!(re.find("aaB").map(|m| m.as_str()), Some("aaB"));

    let re = Regex::new(r"\Qab\E+\Q\E?c").unwrap();
    assert_eq!(re.find("ac").map(|m| m.as_str()), Some("ac"));
    assert_eq!(re.find("abbc").map(|m| m.as_str()), Some("abbc"));

    assert_eq!(
        Regex::new("a+(?i)*").unwrap().find("aaa").map(|m| m.as_str()),
        Some("aaa")
    );
    assert_eq!(
        Regex::new(r"a+\Q\E*").unwrap().find("aaa").map(|m| m.as_str()),
        Some("aaa")
    );

    // Grouped separated repetition chains materialize nested deferred wrappers accurately.
    let re = Regex::new("(a+(?i)?)+(?i)?b").unwrap();
    assert_eq!(re.find("b").map(|m| m.as_str()), Some("b"));
    assert_eq!(re.find("B").map(|m| m.as_str()), Some("B"));
    assert_eq!(re.find("aaB").map(|m| m.as_str()), Some("aaB"));

    // Nested repeat product across bare flag separators maps error spans accurately through deferred wrappers.
    let err = Regex::new("a{50}(?i){50}").expect_err("50 * 50 exceeds Go repeat limit");
    assert_eq!(err.kind(), ErrorKind::InvalidSyntax);
    assert_eq!(err.span(), 1..5);

    let err = Regex::new("(a{50}(?i)?)+(?i){50}").expect_err("grouped 50 * 50 exceeds Go repeat limit");
    assert_eq!(err.kind(), ErrorKind::InvalidSyntax);
    assert_eq!(err.span(), 2..6);
}

#[test]
fn alternation_capture_priority_matches_go() {
    // Regression test for upstream rust-lang/regex#1400 (fixed in regex >= 1.13.2).
    let regex = Regex::new(".*a(b).*|.*b.*").expect("pattern compiles");
    let caps = regex.captures("ab").expect("pattern matches");
    assert_eq!(caps.get(0).map(|m| m.as_str()), Some("ab"));
    assert_eq!(caps.get(1).map(|m| m.as_str()), Some("b"));
    assert_eq!(regex.replace_all("ab", "${1}X/$0/$$"), "bX/ab/$");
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
fn enforces_resource_limits() {
    let cases = [
        (
            "aaaa",
            Limits {
                input_bytes: 3,
                ..Limits::default()
            },
        ),
        (
            r"\Q[[[[[[[[\E",
            Limits {
                emitted_bytes: 8,
                ..Limits::default()
            },
        ),
        (
            "a|b|c|d",
            Limits {
                ast_nodes: 3,
                ..Limits::default()
            },
        ),
        (
            "[abcd]",
            Limits {
                ast_nodes: 3,
                ..Limits::default()
            },
        ),
        (
            "((((a))))",
            Limits {
                nesting: 3,
                ..Limits::default()
            },
        ),
        (
            "a{100}",
            Limits {
                compiled_bytes: 64,
                ..Limits::default()
            },
        ),
    ];

    for (pattern, limits) in cases {
        let err = RegexBuilder::new(pattern)
            .limits(limits)
            .build()
            .expect_err(&format!("limit should reject {pattern:?}"));
        assert_eq!(
            err.kind(),
            ErrorKind::ResourceLimit,
            "expected ResourceLimit for {pattern:?}, got {err}"
        );
    }

    // Separated repetition chains enforce Limits::nesting before they record another deferred wrapper:
    // a chain of `nesting - 1` repetitions on a single-height atom (height == nesting) succeeds, while `nesting`
    // repetitions (height == nesting + 1) and a ~1 MiB pathological chain return ResourceLimit immediately.
    let small_limits = Limits {
        nesting: 4,
        ..Limits::default()
    };
    let ok_chain = "a*(?)*(?)*"; // 3 repetitions + leaf = height 4
    let re = RegexBuilder::new(ok_chain)
        .limits(small_limits)
        .build()
        .expect("separated repetition chain at exact nesting boundary must succeed");
    assert_eq!(re.find("aaa").map(|m| m.as_str()), Some("aaa"));

    let too_deep_chain = "a*(?)*(?)*(?)*"; // 4 repetitions + leaf = height 5
    let err = RegexBuilder::new(too_deep_chain)
        .limits(small_limits)
        .build()
        .expect_err("separated repetition chain above nesting boundary must fail");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);

    let moderate_chain = format!("a*{}", "(?)*".repeat(50));
    let re = Regex::new(&moderate_chain).expect("51 separated repetitions must succeed under default limits");
    assert_eq!(re.find("aa").map(|m| m.as_str()), Some("aa"));

    let pathological_chain = "a".to_owned() + &"*(?)".repeat(262_143);
    let err = Regex::new(&pathological_chain).expect_err("long separated repetition chain must fail fast");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);

    // Grouped separated repetition chain surrounding a large literal body (~600 KiB) must run in O(N + W log W)
    // via deferred wrapper materialization (no quadratic buffer shifting) and reject cleanly under default nesting limits.
    let grouped_pathological = format!("{}{}{}", "(".repeat(400), "a".repeat(600_000), ")+(?i)?".repeat(400));
    let err = Regex::new(&grouped_pathological).expect_err("deep grouped separated repetition chain must fail fast");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);

    // Exact default nesting = 250 boundary (249 repetitions + leaf = height 250), run on an 8 MiB stack because
    // regex-automata's recursive Thompson repetition compiler uses larger frames in unoptimized debug builds.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let default_ok_chain = format!("a*{}", "(?)*".repeat(248));
            let re =
                Regex::new(&default_ok_chain).expect("249 separated repetitions must succeed under default limits");
            assert_eq!(re.find("aa").map(|m| m.as_str()), Some("aa"));

            let default_too_deep = format!("a*{}", "(?)*".repeat(249));
            let err = Regex::new(&default_too_deep).expect_err("250 separated repetitions must exceed default limit");
            assert_eq!(err.kind(), ErrorKind::ResourceLimit);
        })
        .expect("spawn 8 MiB stack thread")
        .join()
        .expect("8 MiB stack thread panicked");
}

#[test]
fn normalized_pattern_exceeding_emitted_bytes_is_rejected() {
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
fn error_display_and_compiled_bytes_limit() {
    // Error with span formats with "(at start..end)".
    let spanned = Regex::new("(").expect_err("unclosed paren must fail");
    assert_eq!(spanned.span(), 0..1);
    assert!(spanned.to_string().contains("(at "));
    assert!(!spanned.message().is_empty());

    // compiled_bytes limit from regex::RegexBuilder reports ResourceLimit with full-pattern span.
    let too_large = RegexBuilder::new("a{100}")
        .limits(Limits {
            compiled_bytes: 16,
            ..Limits::default()
        })
        .build()
        .expect_err("compiled_bytes limit must fail");
    assert_eq!(too_large.kind(), ErrorKind::ResourceLimit);
    assert_eq!(too_large.span(), 0..6);
    assert!(too_large.to_string().contains(too_large.message()));
}

#[test]
fn malformed_and_multibyte_errors_have_valid_original_utf8_spans() {
    // Truncated / malformed inputs must never panic.
    for pattern in [
        "\\", "[", "[\\", r"\x{", "(?", "[[:", "[a-", r"\p{", "é\\", "(?P<abc", r"\x1",
    ] {
        let err = Regex::new(pattern).expect_err(&format!("malformed {pattern:?} must error"));
        let span = err.span();
        assert!(
            span.start <= span.end && span.end <= pattern.len(),
            "{pattern:?}: {err}"
        );
        assert!(
            pattern.is_char_boundary(span.start) && pattern.is_char_boundary(span.end),
            "{pattern:?}: {err}"
        );
    }

    // Multibyte and zero-width-trailing patterns must map errors to exact original UTF-8 byte ranges.
    for (pattern, expected_span) in [
        ("é\\x{ZZ}", 2..8),
        ("é[中", 2..6),
        ("é[中-", 7..7),
        ("é\\Q[[\\E(", 8..9),
        ("é|(?i)*\\Q\\E", 7..8),
        ("é|\\Q\\E*", 7..8),
        ("é中a{1001}\\Q\\E", 6..12),
        ("é\\p{White_Space}", 2..17),
        ("é\\p", 2..4),
        ("é\\P", 2..4),
        ("é[\\p", 3..5),
    ] {
        let err = Regex::new(pattern).expect_err(&format!("{pattern:?} must error"));
        let span = err.span();
        assert!(
            span.start <= span.end && span.end <= pattern.len(),
            "{pattern:?}: {err}"
        );
        assert!(
            pattern.is_char_boundary(span.start) && pattern.is_char_boundary(span.end),
            "{pattern:?}: {err}"
        );
        assert_eq!(span, expected_span, "{pattern:?}: {err}");
    }

    // Long unterminated \Q quote succeeds cleanly within default limits.
    let long_quote = format!(r"\Q{}", "[".repeat(10_000));
    let regex = Regex::new(&long_quote).expect("long quote compiles");
    assert!(regex.is_match(&"[".repeat(10_000)));
}

#[test]
fn error_source_keeps_the_rejecting_crates_error() {
    use std::error::Error as _;

    let parse = Regex::new("a(").expect_err("unclosed group must fail");
    assert!(parse
        .source()
        .is_some_and(|source| source.is::<regex_syntax::ast::Error>()));

    let engine = RegexBuilder::new("a{100}")
        .limits(Limits {
            compiled_bytes: 16,
            ..Limits::default()
        })
        .build()
        .expect_err("compiled_bytes limit must fail");
    assert!(engine.source().is_some_and(|source| source.is::<regex::Error>()));

    let lexer = Regex::new(r"\x{}").expect_err("empty hex escape must fail");
    assert!(lexer.source().is_none());
}

#[test]
fn named_captures_are_emitted_unnamed() {
    // `regex-syntax` keeps capture names in a sorted vector, so many names in descending order make its parser
    // quadratic. The emitted pattern leaves every group unnamed, and `subexp_names` resolves the names.
    let count = 10_000;
    let pattern: String = (0..count).rev().map(|i| format!("(?P<n{i:05}>x)")).collect();
    let re = Regex::new(&pattern).expect("distinct named captures must compile");
    assert!(re.inner.capture_names().all(|name| name.is_none()));
    assert_eq!(re.num_subexp(), count);
    assert_eq!(re.subexp_index("n09999"), Some(1));
    assert_eq!(re.subexp_index("n00000"), Some(count));
}
