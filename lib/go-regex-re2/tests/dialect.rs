//! Dialect, resource-limit, replacement-template, and multiline validation tests for `go_regex`.

use std::borrow::Cow;

use go_regex_re2::{validate_multiline_pattern, ErrorKind, Limits, Regex, RegexBuilder};

#[test]
fn accepts_all_seven_customer_go_syntax_categories() {
    // 1. ASCII shorthands (\d, \w, \s, \b) and case-folding behavior.
    let re = Regex::new(r"(?i)\W").unwrap();
    assert!(!re.is_match("\u{212a}").unwrap()); // Kelvin sign folds to 'k' in ASCII \w.
    assert!(!re.is_match("\u{017f}").unwrap()); // Long s folds to 's' in ASCII \w.
    assert!(re.is_match("é").unwrap());
    assert!(re.is_match("\u{0661}").unwrap()); // Arabic-Indic digit is non-ASCII.

    let re = Regex::new(r"(?i)[^\w]").unwrap();
    assert!(!re.is_match("\u{212a}").unwrap());
    assert!(!re.is_match("\u{017f}").unwrap());
    assert!(re.is_match("é").unwrap());

    let re = Regex::new(r"\s").unwrap();
    assert!(re.is_match(" ").unwrap());
    assert!(re.is_match("\t").unwrap());
    assert!(re.is_match("\n").unwrap());
    assert!(re.is_match("\r").unwrap());
    assert!(re.is_match("\x0c").unwrap());
    assert!(!re.is_match("\x0b").unwrap()); // Go \s excludes vertical tab \v.
    assert!(!re.is_match("\u{00a0}").unwrap()); // Go \s excludes NBSP.

    let re = Regex::new(r"\d").unwrap();
    assert!(re.is_match("5").unwrap());
    assert!(!re.is_match("\u{0661}").unwrap());

    let re = Regex::new(r"\b中").unwrap();
    assert!(!re.is_match("中").unwrap()); // Non-ASCII word char has no ASCII word boundary.
    let re = Regex::new(r"\bfoo\b").unwrap();
    assert!(re.is_match("bar foo baz").unwrap());
    assert!(re.is_match("éfooé").unwrap()); // 'é' is non-word in ASCII, so boundary exists.

    // 2. Literal '[' inside character classes.
    let re = Regex::new(r"[[]").unwrap();
    assert!(re.is_match("[hello]").unwrap());
    assert!(!re.is_match("hello").unwrap());
    let re = Regex::new(r"[^[]").unwrap();
    assert!(!re.is_match("[").unwrap());
    assert!(re.is_match("a").unwrap());

    // 3. Literal '-' adjacent to \w / \d / POSIX class in character classes.
    let re = Regex::new(r"[\w-\.]").unwrap();
    assert!(re.is_match("a").unwrap());
    assert!(re.is_match("-").unwrap());
    assert!(re.is_match(".").unwrap());
    assert!(!re.is_match("!").unwrap());

    let re = Regex::new(r"[\d-a]").unwrap();
    assert!(re.is_match("0").unwrap());
    assert!(re.is_match("-").unwrap());
    assert!(re.is_match("a").unwrap());
    assert!(!re.is_match("b").unwrap());

    // 4. Literal '{' not forming a valid Go repetition.
    let re = Regex::new(r"^{").unwrap();
    assert!(re.is_match("{json}").unwrap());
    assert!(!re.is_match("a{").unwrap());

    let re = Regex::new(r"a{01}").unwrap();
    assert!(re.is_match("a{01}").unwrap());
    assert!(!re.is_match("a").unwrap());

    let re = Regex::new(r"(?i){literal}").unwrap();
    assert!(re.is_match("{LITERAL}").unwrap());

    // 5. \Q...\E literal quoting (including unterminated \Q).
    let re = Regex::new(r"\Q[\w]{...}\E").unwrap();
    assert!(re.is_match(r"[\w]{...}").unwrap());
    assert!(!re.is_match("a").unwrap());

    let re = Regex::new(r"\Qend[").unwrap();
    assert!(re.is_match("end[").unwrap());
    assert!(!re.is_match("end").unwrap());

    // 6. Octal escapes (\0, \033).
    let re = Regex::new(r"([\0]+)").unwrap();
    assert!(re.is_match("a\0b").unwrap());
    let re = Regex::new(r"\033\[3[0-9]m").unwrap();
    assert!(re.is_match("\x1b[31mred").unwrap());

    // 7. Escaped \< and \>.
    let re = Regex::new(r"\<ERROR\>").unwrap();
    assert!(re.is_match("<ERROR>").unwrap());
    assert!(!re.is_match("ERROR").unwrap());

    // Additional flat-class and flag-deduplication Go syntax.
    for pattern in [
        r"[]a]",
        r"[a&&b]",
        r"[[:space:]]",
        r"(?ii)a",
        r"(?i-i)a",
        r"(?)a",
        r"a\Q\Eb",
        r"\p{Greek}",
        r"\p{^Greek}",
        r"\P{^Greek}",
        r"\pL",
        r"(?<name>a)",
    ] {
        Regex::new(pattern).unwrap_or_else(|err| panic!("pattern {pattern:?} should compile: {err}"));
    }

    // Upstream delta vs Go 1.25+: C++ RE2 without ICU rejects lowercase Unicode script name \p{greek}.
    let err = Regex::new(r"\p{greek}").expect_err(r"upstream C++ RE2 rejects lowercase \p{greek}");
    assert_eq!(err.kind(), ErrorKind::InvalidSyntax);

    // Both Go named capture spellings (?P<name>...) and (?<name>...) capture identically.
    let re = Regex::new(r"(?<word>\w+)").unwrap();
    let caps = re.captures("hello").unwrap().unwrap();
    assert_eq!(caps.name("word").map(|m| m.as_str()), Some("hello"));
    assert_eq!(re.replace_all("hello", "[${word}|$word]").unwrap(), "[hello|hello]");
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
    let caps = re.captures("ac").unwrap().unwrap();
    assert_eq!(caps.get(1).map(|m| m.as_str()), Some("a"));
    assert_eq!(caps.get(2), None);
    assert_eq!(caps.get(3).map(|m| m.as_str()), Some("c"));
    assert_eq!(re.replace_all("xacxacx", ".$1|$3.").unwrap(), "x.a|c.x.a|c.x");

    let re = Regex::new("(?:(a)){0,0}").unwrap();
    assert_eq!(re.num_subexp(), 1);
    let caps = re.captures("").unwrap().unwrap();
    assert_eq!(caps.get(0).map(|m| (m.start(), m.end())), Some((0, 0)));
    assert_eq!(caps.get(1), None);

    // Digit-leading and duplicate capture group names match Go's SubexpNames, SubexpIndex, and ReplaceAll.
    for pattern in ["(?P<1>a)", "(?<1>a)"] {
        let re = Regex::new(pattern).unwrap();
        assert_eq!(re.subexp_names(), &["", "1"]);
        assert_eq!(re.subexp_index("1"), Some(1));
        assert_eq!(re.replace_all("a", "[$1|${1}]").unwrap(), "[a|a]");
    }
    let re = Regex::new("a(?P<1W>x*)b").unwrap();
    assert_eq!(re.replace_all("-ab-axxb-", "$1W").unwrap(), "--xx-");
    assert_eq!(re.replace_all("-ab-axxb-", "${1}W").unwrap(), "-W-xxW-");

    for pattern in ["(?P<x>hi)|(?P<x>bye)", "(?<x>hi)|(?<x>bye)"] {
        let re = Regex::new(pattern).unwrap();
        assert_eq!(re.subexp_names(), &["", "x", "x"]);
        assert_eq!(re.subexp_index("x"), Some(1));
        assert_eq!(re.replace_all("hi", "$x$x").unwrap(), "hihi");
        assert_eq!(re.replace_all("bye", "$x$x").unwrap(), "byebye");
    }

    // Surrogate hex escapes and \p{Cs}/\P{Cs} compile and behave identically to Go on UTF-8 strings.
    assert!(!Regex::new(r"\x{D800}").unwrap().is_match("a").unwrap());
    assert!(!Regex::new(r"[\x{D800}]").unwrap().is_match("a").unwrap());
    assert!(Regex::new(r"[^\x{D800}]").unwrap().is_match("a").unwrap());
    assert!(Regex::new(r"[^\x{D800}-\x{DFFF}]").unwrap().is_match("\n").unwrap());
    let re = Regex::new(r"[\x{D7FF}-\x{E000}]").unwrap();
    assert!(re.is_match("\u{D7FF}").unwrap());
    assert!(re.is_match("\u{E000}").unwrap());
    assert!(!re.is_match("\u{D7FE}").unwrap());
    assert!(!re.is_match("\u{E001}").unwrap());
    assert!(Regex::new(r"\x{000000000061}").unwrap().is_match("a").unwrap());
    assert!(!Regex::new(r"\p{Cs}").unwrap().is_match("a").unwrap());
    assert!(Regex::new(r"\P{Cs}").unwrap().is_match("a").unwrap());

    // Empty \Q\E and bare flag directives before quantifiers match Go's parser semantics.
    assert_eq!(
        Regex::new(r"a\Q\E+").unwrap().find("aaa").unwrap().map(|m| m.as_str()),
        Some("aaa")
    );
    assert_eq!(
        Regex::new("a(?i)+b").unwrap().find("aaaB").unwrap().map(|m| m.as_str()),
        Some("aaaB")
    );
    assert_eq!(
        Regex::new("(?i)a(?-i)+b")
            .unwrap()
            .find("AaAb")
            .unwrap()
            .map(|m| m.as_str()),
        Some("AaAb")
    );
    assert!(!Regex::new("(?i)a(?-i)+b").unwrap().is_match("AaAB").unwrap());
    assert_eq!(
        Regex::new("a(?U)+b").unwrap().find("aaab").unwrap().map(|m| m.as_str()),
        Some("aaab")
    );
    assert_eq!(
        Regex::new("a(?U)+").unwrap().find("aaa").unwrap().map(|m| m.as_str()),
        Some("a")
    );
    assert_eq!(
        Regex::new("a(?U)+?").unwrap().find("aaa").unwrap().map(|m| m.as_str()),
        Some("aaa")
    );
    assert_eq!(
        Regex::new("(?U)a(?-U)+")
            .unwrap()
            .find("aaa")
            .unwrap()
            .map(|m| m.as_str()),
        Some("aaa")
    );
    // Separated nested quantifiers wrap the inner repetition instead of fusing with it.
    let re = Regex::new("a+(?i)?b").unwrap();
    assert_eq!(re.find("b").unwrap().map(|m| m.as_str()), Some("b"));
    assert_eq!(re.find("B").unwrap().map(|m| m.as_str()), Some("B"));
    assert_eq!(re.find("aaB").unwrap().map(|m| m.as_str()), Some("aaB"));
    assert_eq!(re.find("AAB").unwrap().map(|m| m.as_str()), Some("B"));

    let re = Regex::new(r"a+\Q\E?b").unwrap();
    assert_eq!(re.find("b").unwrap().map(|m| m.as_str()), Some("b"));
    assert_eq!(re.find("aab").unwrap().map(|m| m.as_str()), Some("aab"));

    let re = Regex::new("a+?(?i)?b").unwrap();
    assert_eq!(re.find("b").unwrap().map(|m| m.as_str()), Some("b"));
    assert_eq!(re.find("aaB").unwrap().map(|m| m.as_str()), Some("aaB"));

    let re = Regex::new("a+(?i)*b").unwrap();
    assert_eq!(re.find("b").unwrap().map(|m| m.as_str()), Some("b"));
    assert_eq!(re.find("aaB").unwrap().map(|m| m.as_str()), Some("aaB"));

    let re = Regex::new(r"a+\Q\E{0,1}b").unwrap();
    assert_eq!(re.find("b").unwrap().map(|m| m.as_str()), Some("b"));
    assert_eq!(re.find("aab").unwrap().map(|m| m.as_str()), Some("aab"));

    assert_eq!(
        Regex::new("a+(?U)?").unwrap().find("aa").unwrap().map(|m| m.as_str()),
        Some("")
    );
    assert_eq!(
        Regex::new("a+(?U)??").unwrap().find("aa").unwrap().map(|m| m.as_str()),
        Some("aa")
    );
    assert_eq!(
        Regex::new("(?U)a+(?-U)?")
            .unwrap()
            .find("aa")
            .unwrap()
            .map(|m| m.as_str()),
        Some("a")
    );
    let re = Regex::new("a+(?i)?(?m)*b").unwrap();
    assert_eq!(re.find("b").unwrap().map(|m| m.as_str()), Some("b"));
    assert_eq!(re.find("aaB").unwrap().map(|m| m.as_str()), Some("aaB"));

    let re = Regex::new(r"\Qab\E+\Q\E?c").unwrap();
    assert_eq!(re.find("ac").unwrap().map(|m| m.as_str()), Some("ac"));
    assert_eq!(re.find("abbc").unwrap().map(|m| m.as_str()), Some("abbc"));

    assert_eq!(
        Regex::new("a+(?i)*").unwrap().find("aaa").unwrap().map(|m| m.as_str()),
        Some("aaa")
    );
    assert_eq!(
        Regex::new(r"a+\Q\E*").unwrap().find("aaa").unwrap().map(|m| m.as_str()),
        Some("aaa")
    );

    // Grouped separated repetition chains materialize nested deferred wrappers accurately.
    let re = Regex::new("(a+(?i)?)+(?i)?b").unwrap();
    assert_eq!(re.find("b").unwrap().map(|m| m.as_str()), Some("b"));
    assert_eq!(re.find("B").unwrap().map(|m| m.as_str()), Some("B"));
    assert_eq!(re.find("aaB").unwrap().map(|m| m.as_str()), Some("aaB"));

    // Nested repeat product across bare flag separators maps error spans accurately through deferred wrappers.
    let err = Regex::new("a{50}(?i){50}").expect_err("50 * 50 exceeds Go repeat limit");
    assert_eq!(err.kind(), ErrorKind::InvalidSyntax);

    let err = Regex::new("(a{50}(?i)?)+(?i){50}").expect_err("grouped 50 * 50 exceeds Go repeat limit");
    assert_eq!(err.kind(), ErrorKind::InvalidSyntax);
}

#[test]
fn enforces_resource_limits() {
    // Wrapper-API granularity difference (not a Go/RE2 regex-engine delta): go-regex-re2 enforces a pre-parse
    // input_bytes cap and passes RE2::Options::max_mem to RE2's post-parse program compiler / DFA, rather than
    // exposing go-regex's parser-internal emitted_bytes, ast_nodes, nesting, or compiled_bytes fields.
    for (pattern, limits) in [
        (
            "aaaa",
            Limits {
                input_bytes: 3,
                ..Limits::default()
            },
        ),
        (
            "(a|b){500}(c|d){500}",
            Limits {
                max_mem: 64,
                ..Limits::default()
            },
        ),
    ] {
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

    // The 5 inputs used by go-regex to test its wrapper-only emitted_bytes, ast_nodes, nesting, and compiled_bytes
    // knobs are ordinary valid patterns in both Go and RE2; verify RE2 compiles all 5 under default limits.
    for (wrapper_knob, pattern) in [
        ("emitted_bytes", r"\Q[[[[[[[[\E"),
        ("ast_nodes (alt)", "a|b|c|d"),
        ("ast_nodes (class)", "[abcd]"),
        ("nesting", "((((a))))"),
        ("compiled_bytes", "a{100}"),
    ] {
        Regex::new(pattern)
            .unwrap_or_else(|err| panic!("wrapper-API {wrapper_knob} input {pattern:?} must compile in RE2: {err}"));
    }

    // All 4 separated-repeat chains from dialect.rs compile and match identically in both Go and C++ RE2 (go-regex's
    // small_limits.nesting = 4 and default nesting = 250 caps are wrapper-API limits, not Go engine rejections).
    let ok_chain = "a*(?)*(?)*";
    let re = Regex::new(ok_chain).expect("3 separated repetitions must succeed in RE2");
    assert_eq!(re.find("aaa").unwrap().map(|m| m.as_str()), Some("aaa"));

    let too_deep_chain = "a*(?)*(?)*(?)*";
    let re = Regex::new(too_deep_chain).expect("4 separated repetitions must succeed in RE2");
    assert_eq!(re.find("aaa").unwrap().map(|m| m.as_str()), Some("aaa"));

    let moderate_chain = format!("a*{}", "(?)*".repeat(50));
    let re = Regex::new(&moderate_chain).expect("51 separated repetitions must succeed in RE2");
    assert_eq!(re.find("aa").unwrap().map(|m| m.as_str()), Some("aa"));

    let default_ok_chain = format!("a*{}", "(?)*".repeat(248));
    let re = Regex::new(&default_ok_chain).expect("249 separated repetitions must succeed in RE2");
    assert_eq!(re.find("aa").unwrap().map(|m| m.as_str()), Some("aa"));

    let default_too_deep = format!("a*{}", "(?)*".repeat(249));
    let re = Regex::new(&default_too_deep).expect("250 separated repetitions must succeed in RE2");
    assert_eq!(re.find("aa").unwrap().map(|m| m.as_str()), Some("aa"));

    // Upstream delta vs Go/go-regex: C++ RE2 simplifies separated repetition chains iteratively on the heap without a
    // fixed nesting depth cap (Go enforces maxHeight = 1000). Both patterns fit within go-regex-re2's pre-parse 1 MiB
    // input_bytes limit and RE2's post-parse 8 MiB max_mem limit, so RE2 compiles and matches both cleanly.
    let pathological_chain = "a".to_owned() + &"*(?)".repeat(262_143);
    let re = Regex::new(&pathological_chain).expect("RE2 simplifies long separated repetition chain iteratively");
    assert_eq!(re.find("aa").unwrap().map(|m| m.as_str()), Some("aa"));

    let grouped_pathological = format!("{}{}{}", "(".repeat(400), "a".repeat(600_000), ")+(?i)?".repeat(400));
    let re = Regex::new(&grouped_pathological).expect("RE2 compiles deep grouped separated repetition chain");
    assert_eq!(re.find("b").unwrap().map(|m| m.as_str()), Some(""));
}

#[test]
fn malformed_and_multibyte_patterns_error_without_panicking() {
    // Truncated / malformed inputs must never panic (RE2 error messages do not carry byte spans).
    for pattern in [
        "\\", "[", "[\\", r"\x{", "(?", "[[:", "[a-", r"\p{", "é\\", "(?P<abc", r"\x1",
    ] {
        Regex::new(pattern).expect_err(&format!("malformed {pattern:?} must error"));
    }

    for pattern in [
        "é\\x{ZZ}",
        "é[中",
        "é[中-",
        "é\\Q[[\\E(",
        "é|(?i)*\\Q\\E",
        "é|\\Q\\E*",
        "é中a{1001}\\Q\\E",
        "é\\p{White_Space}",
    ] {
        Regex::new(pattern).expect_err(&format!("{pattern:?} must error"));
    }

    // Long unterminated \Q quote succeeds cleanly within default limits.
    let long_quote = format!(r"\Q{}", "[".repeat(10_000));
    let regex = Regex::new(&long_quote).expect("long quote compiles");
    assert!(regex.is_match(&"[".repeat(10_000)).unwrap());
}

#[test]
fn go_replacement_template_semantics() {
    let cases = [
        ("(a)", "[$01]", "a", "[]"),
        ("(a)", "[${01}]", "a", "[]"),
        ("(a)", "[$00]", "a", "[]"),
        ("(a)", "[${00}]", "a", "[]"),
        ("(a)", "[${}]", "a", "[${}]"),
        ("(a)", "[${ 1}]", "a", "[${ 1}]"),
        ("(a)", "[${a-b}]", "a", "[${a-b}]"),
        ("(a)", "[${1]", "a", "[${1]"),
        ("(a)", "[$é]", "a", "[]"),
        ("(a)", "$1²", "a", "a²"),
        ("(a)", "[$1\u{0661}]", "a", "[]"),
        ("(a)", "[${1}\u{0661}]", "a", "[a\u{0661}]"),
        ("(a)", "[$$1]", "a", "[$1]"),
        ("(a)", "[$]", "a", "[$]"),
        ("(a)", "[$-]", "a", "[$-]"),
        ("(a)", "[$1x]", "a", "[]"),
        ("(a)", "[${1}x]", "a", "[ax]"),
        ("(a)", "[$0|${0}]", "a", "[a|a]"),
        ("(a)", "[$1|${1}]", "a", "[a|a]"),
        ("(a)", "[$1-]", "a", "[a-]"),
        ("(a)", "[$10]", "a", "[]"),
        ("(a)", "[$99999999]", "a", "[]"),
        ("(a)", "[$100000000]", "a", "[]"),
        ("(a)(b)?", "[$2]", "a", "[]"),
        ("(?P<n>a)", "[${n}|$n]", "a", "[a|a]"),
        ("(?<n>a)", "[${n}|$n]", "a", "[a|a]"),
        ("(?P<n_1>a)", "[${n_1}|$n_1]", "a", "[a|a]"),
        ("(a)", "plain text", "a", "plain text"),
    ];

    for (pattern, template, input, expected) in cases {
        let regex = Regex::new(pattern).unwrap();
        assert_eq!(
            regex.replace_all(input, template).unwrap(),
            expected,
            "pattern={pattern:?}, template={template:?}, input={input:?}"
        );
    }

    // No-match returns Cow::Borrowed without allocation.
    let regex = Regex::new("secret").unwrap();
    assert!(matches!(
        regex.replace_all("clean message", "***").unwrap(),
        Cow::Borrowed("clean message")
    ));
}

#[test]
fn validate_multiline_pattern_accepts_go_and_rejects_invalid() {
    assert!(validate_multiline_pattern(r"\d{4}-\d{2}-\d{2}").is_ok());
    assert!(validate_multiline_pattern(r"^\Q[INFO]\E").is_ok());
    assert!(validate_multiline_pattern(r"[[]").is_ok());

    assert!(validate_multiline_pattern("(").is_err());
    assert!(validate_multiline_pattern(r"(?x)a").is_err());
    assert!(validate_multiline_pattern("(a){0}").is_ok());
    assert!(validate_multiline_pattern("a{1001}").is_err());
    assert!(validate_multiline_pattern(r"\Q\E*").is_err());
}
