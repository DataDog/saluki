//! Go `regexp/syntax` Perl-mode test vectors derived from Go's `src/regexp/syntax/parse_test.go` and
//! `src/regexp/syntax/simplify_test.go`.

use go_regex_re2::{ErrorKind, Regex};

/// All Perl-mode patterns from Go's `parseTests` in `src/regexp/syntax/parse_test.go`.
const PARSE_TEST_PATTERNS: &[&str] = &[
    // Base cases
    r"a",
    r"a.",
    r"a.b",
    r"ab",
    r"a.b.c",
    r"abc",
    r"a|^",
    r"a|b",
    r"(a)",
    r"(a)|b",
    r"a*",
    r"a+",
    r"a?",
    r"a{2}",
    r"a{2,3}",
    r"a{2,}",
    r"a*?",
    r"a+?",
    r"a??",
    r"a{2}?",
    r"a{2,3}?",
    r"a{2,}?",
    // Malformed { } are treated as literals.
    r"x{1001",
    r"x{9876543210",
    r"x{9876543210,",
    r"x{2,1",
    r"x{1,9876543210",
    r"",
    r"|",
    r"|x|",
    r".",
    r"^",
    r"$",
    r"\|",
    r"\(",
    r"\)",
    r"\*",
    r"\+",
    r"\?",
    r"{",
    r"}",
    r"\.",
    r"\^",
    r"\$",
    r"\\",
    r"[ace]",
    r"[abc]",
    r"[a-z]",
    r"[a]",
    r"\-",
    r"-",
    r"\_",
    r"abc|def",
    r"abc|def|ghi",
    // Posix and Perl extensions
    r"[[:lower:]]",
    r"[^[:lower:]]",
    r"[[:^lower:]]",
    r"(?i)[[:lower:]]",
    r"(?i)[a-z]",
    r"(?i)[^[:lower:]]",
    r"(?i)[[:^lower:]]",
    r"\d",
    r"\D",
    r"\s",
    r"\S",
    r"\w",
    r"\W",
    r"(?i)\w",
    r"(?i)\W",
    r"[^\\]",
    // Unicode, negatives, and a double negative.
    r"\p{Braille}",
    r"\P{Braille}",
    r"\p{^Braille}",
    r"\P{^Braille}",
    r"\pZ",
    r"[\p{Braille}]",
    r"[\P{Braille}]",
    r"[\p{^Braille}]",
    r"[\P{^Braille}]",
    r"[\pZ]",
    r"\p{Lu}",
    r"\p{Uppercase_Letter}",
    r"\p{upper case-let ter}",
    r"\p{__upper case-let ter}",
    r"\p{Canadian_Aboriginal}",
    r"[\p{Lu}]",
    r"(?i)[\p{Lu}]",
    r"\p{Any}",
    r"\p{^Any}",
    r"(?i)\p{ascii}",
    r"\p{Assigned}",
    r"\p{^Assigned}",
    // Hex, octal.
    r"[\012-\234]\141",
    r"[\x{41}-\x7a]\x61",
    // More interesting regular expressions.
    r"a{,2}",
    r"\.\^\$\\",
    r"[a-zABC]",
    r"[^a]",
    r"[α-ε☺]",
    r"a*{",
    // Precedences
    r"(?:ab)*",
    r"(ab)*",
    r"ab|cd",
    r"a(b|c)d",
    // Flattening
    r"(?:a)",
    r"(?:ab)(?:cd)",
    r"(?:a+b+)(?:c+d+)",
    r"(?:a+|b+)|(?:c+|d+)",
    r"(?:a|b)|(?:c|d)",
    r"a|.",
    r".|a",
    r"(?:[abc]|A|Z|hello|world)",
    r"(?:[abc]|A|Z)",
    // Perl quoted literals
    r"\Q+|*?{[\E",
    r"\Q+\E+",
    r"\Qab\E+",
    r"\Q\\E",
    r"\Q\\\E",
    // Perl \A and \z
    r"(?m)^",
    r"(?m)$",
    r"(?-m)^",
    r"(?-m)$",
    r"(?m)\A",
    r"(?m)\z",
    r"(?-m)\A",
    r"(?-m)\z",
    // Named captures
    r"(?P<name>a)",
    r"(?<name>a)",
    // Case-folded literals
    r"[Aa]",
    r"[\x{100}\x{101}]",
    r"[Δδ]",
    // Strings
    r"abcde",
    r"[Aa][Bb]cd",
    // Factoring
    r"abc|abd|aef|bcx|bcy",
    r"ax+y|ax+z|ay+w",
    // Bug fixes
    r"(?:.)",
    r"(?:x|(?:xa))",
    r"(?:.|(?:.a))",
    r"(?:A(?:A|a))",
    r"(?:A|a)",
    r"A|(?:A|a)",
    r"(?s).",
    r"(?-s).",
    r"(?:(?:^).)",
    r"(?-s)(?:(?:^).)",
    r"[\s\S]a",
    // RE2 prefix tests
    r"abc|abd",
    r"a(?:b)c|abd",
    r"abc|x|abd",
    r"(?i)abc|ABD",
    r"[ab]c|[ab]d",
    r".c|.d",
    r"x{2}|x{2}[0-9]",
    r"x{2}y|x{2}[0-9]y",
    r"a.*?c|a.*?b",
    // Valid repetitions
    r"((((((((((x{2}){2}){2}){2}){2}){2}){2}){2}){2}))",
    r"((((((((((x{1}){2}){2}){2}){2}){2}){2}){2}){2}){2})",
];

/// All patterns from Go's `simplifyTests` in `src/regexp/syntax/simplify_test.go`.
const SIMPLIFY_TEST_PATTERNS: &[&str] = &[
    r"a",
    r"ab",
    r"a|b",
    r"ab|cd",
    r"(ab)*",
    r"(ab)+",
    r"(ab)?",
    r".",
    r"^",
    r"$",
    r"[ac]",
    r"[^ac]",
    // Posix character classes
    r"[[:alnum:]]",
    r"[[:alpha:]]",
    r"[[:blank:]]",
    r"[[:cntrl:]]",
    r"[[:digit:]]",
    r"[[:graph:]]",
    r"[[:lower:]]",
    r"[[:print:]]",
    r"[[:punct:]]",
    r"[[:space:]]",
    r"[[:upper:]]",
    r"[[:xdigit:]]",
    // Perl character classes
    r"\d",
    r"\s",
    r"\w",
    r"\D",
    r"\S",
    r"\W",
    r"[\d]",
    r"[\s]",
    r"[\w]",
    r"[\D]",
    r"[\S]",
    r"[\W]",
    // Repetitions
    r"a{1}",
    r"a{2}",
    r"a{5}",
    r"a{0,1}",
    r"(a){0,2}",
    r"(a){0,4}",
    r"(a){2,6}",
    r"a{0,2}",
    r"a{0,4}",
    r"a{2,6}",
    r"a{0,}",
    r"a{1,}",
    r"a{2,}",
    r"a{5,}",
    r"(?:a{1,}){1,}",
    r"(a{1,}b{1,})",
    r"a{1,}|b{1,}",
    r"(?:a{1,})*",
    r"(?:a{1,})+",
    r"(?:a{1,})?",
    r"",
    r"a{0}",
    // Character class simplification
    r"[ab]",
    r"[abc]",
    r"[a-za-za-z]",
    r"[A-Za-zA-Za-z]",
    r"[ABCDEFGH]",
    r"[AB-CD-EF-GH]",
    r"[W-ZP-XE-R]",
    r"[a-ee-gg-m]",
    r"[a-ea-ha-m]",
    r"[a-ma-ha-e]",
    r"[a-zA-Z0-9 -~]",
    // Empty and full character classes
    r"[^[:cntrl:][:^cntrl:]]",
    r"[[:cntrl:][:^cntrl:]]",
    // Unicode case folding
    r"(?i)A",
    r"(?i)a",
    r"(?i)[A]",
    r"(?i)[a]",
    r"(?i)K",
    r"(?i)k",
    r"(?i)\x{212a}",
    r"(?i)[K]",
    r"(?i)[k]",
    r"(?i)[\x{212a}]",
    r"(?i)[a-z]",
    r"(?i)[\x00-\x{FFFD}]",
    r"(?i)[\x00-\x{10FFFF}]",
    // Empty subexpressions
    r"(a|b|c|)",
    r"(a|b|)",
    r"(|)",
    r"a()",
    r"(()|())",
    r"(a|)",
    r"ab()cd()",
    r"()",
    r"()*",
    r"()+",
    r"()?",
    r"(){0}",
    r"(){1}",
    r"(){1,}",
    r"(){0,2}",
];

/// All patterns from Go's `onlyPerl` in `src/regexp/syntax/parse_test.go`.
const ONLY_PERL_PATTERNS: &[&str] = &[
    r"[a-b-c]",
    r"\Qabc\E",
    r"\Q*+?{[\E",
    r"\Q\\E",
    r"\Q\\\E",
    r"\Q\\\\E",
    r"\Q\\\\\E",
    r"(?:a)",
    r"(?P<name>a)",
];

/// All patterns from Go's `onlyPOSIX` in `src/regexp/syntax/parse_test.go`.
/// Every pattern here must be rejected in Perl mode with `ErrorKind::InvalidSyntax`.
const ONLY_POSIX_PATTERNS: &[&str] = &["a++", "a**", "a?*", "a+*", "a{1}*", ".{1}{2}.{3}"];

/// All patterns from Go's `stringTests` in `src/regexp/syntax/parse_test.go`.
const STRING_TEST_PATTERNS: &[&str] = &[
    r"x(?i:ab*c|d?e)1",
    r"x(?i:ab*cd?e)1",
    r"0(?i:ab*c|d?e)1",
    r"0(?i:ab*cd?e)1",
    r"x(?i:ab*c|d?e)",
    r"x(?i:ab*cd?e)",
    r"0(?i:ab*c|d?e)",
    r"0(?i:ab*cd?e)",
    r"(?i:ab*c|d?e)1",
    r"(?i:ab*cd?e)1",
    r"(?i:ab)[123](?i:cd)",
    r"(?i:ab*c|d?e)",
    r"[Aa][Bb]",
    r"[Aa][Bb]*[Cc]",
    r"A(?:[Bb][Cc]|[Dd])[Zz]",
    r"[Aa](?:[Bb][Cc]|[Dd])Z",
    r"[Aa][Bb][Kk]",
    r"[Aa][Bb][KkK]",
    r"[Aa][Bb][O-u]",
    r"(?i)[0-24-6A]",
];

#[test]
fn go_parse_and_simplify_patterns_compile_and_match() {
    // Upstream C++ RE2 (without ICU) lacks Go's long Unicode category names, Go 1.25+ loose/case-insensitive property
    // lookup, \p{ASCII}/\p{ascii}, and Go's synthetic \p{Assigned} property. Assert RE2's exact InvalidSyntax rejection
    // on those 6 patterns while verifying every remaining pattern compiles identically to Go.
    const RE2_UNSUPPORTED_GO_UNICODE_PROPS: &[&str] = &[
        r"\p{Uppercase_Letter}",
        r"\p{upper case-let ter}",
        r"\p{__upper case-let ter}",
        r"(?i)\p{ascii}",
        r"\p{Assigned}",
        r"\p{^Assigned}",
    ];

    for &pat in PARSE_TEST_PATTERNS
        .iter()
        .chain(SIMPLIFY_TEST_PATTERNS)
        .chain(ONLY_PERL_PATTERNS)
        .chain(STRING_TEST_PATTERNS)
    {
        if RE2_UNSUPPORTED_GO_UNICODE_PROPS.contains(&pat) {
            let err = Regex::new(pat).expect_err(&format!(
                "upstream C++ RE2 without ICU rejects Go-only Unicode property {pat:?}"
            ));
            assert_eq!(err.kind(), ErrorKind::InvalidSyntax, "{pat:?}: {err}");
        } else {
            Regex::new(pat).unwrap_or_else(|err| panic!("pattern {pat:?} should compile: {err}"));
        }
    }

    // Default nesting limit (250) safely accepts 249 nested captures and 249 nested (?:)* on a 2 MiB stack.
    let nest_249_cap = format!("{}{}", "(".repeat(249), ")".repeat(249));
    let re = Regex::new(&nest_249_cap).expect("249 nested captures must compile under default limits");
    assert_eq!(re.num_subexp(), 249);
    assert!(re.is_match("").unwrap());

    let nest_249_noncap_star = format!("{}{}", "(?:".repeat(249), ")*".repeat(249));
    let re = Regex::new(&nest_249_noncap_star).expect("249 nested (?:)* must compile under default limits");
    assert!(re.is_match("").unwrap());

    // Bare flags inside Concat must not add an extra height layer: 249 captures around (?i)a has height 250 (passes),
    // while 250 captures around (?i)a has height 251 (exceeds default limit 250).
    let nest_249_flag = format!("{}(?i)a{}", "(".repeat(249), ")".repeat(249));
    let re = Regex::new(&nest_249_flag).expect("249 nested captures around (?i)a must compile under default limits");
    assert!(re.is_match("A").unwrap());

    // Upstream C++ RE2 uses an explicit heap stack bounded by max_mem rather than Go's fixed maxHeight = 1000 (or
    // go-regex's default nesting = 250). Assert that RE2 compiles and matches both 999 and 1000 nested groups cleanly.
    let nest_250_flag = format!("{}(?i)a{}", "(".repeat(250), ")".repeat(250));
    let re = Regex::new(&nest_250_flag).expect("RE2 compiles 250 nested captures around (?i)a");
    assert!(re.is_match("A").unwrap());

    let nest_999_cap = format!("{}{}", "(".repeat(999), ")".repeat(999));
    let re = Regex::new(&nest_999_cap).expect("RE2 compiles 999 nested captures");
    assert_eq!(re.num_subexp(), 999);
    assert!(re.is_match("").unwrap());

    let nest_999_noncap_star = format!("{}{}", "(?:".repeat(999), ")*".repeat(999));
    let re = Regex::new(&nest_999_noncap_star).expect("RE2 compiles 999 nested (?:)*");
    assert!(re.is_match("").unwrap());

    let nest_999_flag = format!("{}(?i)a{}", "(".repeat(999), ")".repeat(999));
    let re = Regex::new(&nest_999_flag).expect("RE2 compiles 999 nested captures around (?i)a");
    assert!(re.is_match("A").unwrap());

    // Upstream delta vs Go: RE2 accepts 1000 nested groups (Go rejects at maxHeight = 1000).
    for (pat, sample) in [
        (format!("{}{}", "(".repeat(1000), ")".repeat(1000)), ""),
        (format!("{}{}", "(?:".repeat(1000), ")*".repeat(1000)), ""),
        (format!("{}(?i)a{}", "(".repeat(1000), ")".repeat(1000)), "A"),
    ] {
        let re = Regex::new(&pat).expect("RE2 accepts 1000 nested groups without a fixed nesting depth cap");
        assert!(re.is_match(sample).unwrap());
    }

    let wide_alt = format!("({})", "|".repeat(12345));
    let re = Regex::new(&wide_alt).expect("wide alternation must compile");
    assert!(re.is_match("").unwrap());

    // Matching equivalence checks on subtle Go parseTests / simplifyTests cases.
    let re = Regex::new(r"(?i)[[:^lower:]]").unwrap();
    assert!(!re.is_match("a").unwrap());
    assert!(!re.is_match("A").unwrap());
    assert!(!re.is_match("\u{017f}").unwrap()); // long s folds to s
    assert!(!re.is_match("\u{212a}").unwrap()); // Kelvin sign folds to k
    assert!(re.is_match("0").unwrap());
    assert!(re.is_match("é").unwrap());

    let re = Regex::new(r"(?i)[^[:lower:]]").unwrap();
    assert!(!re.is_match("a").unwrap());
    assert!(!re.is_match("A").unwrap());
    assert!(!re.is_match("\u{017f}").unwrap());
    assert!(!re.is_match("\u{212a}").unwrap());
    assert!(re.is_match("0").unwrap());

    // Upstream delta vs Go: C++ RE2 without ICU rejects \p{ASCII}, loose \p{__upper case-let ter}, and \p{Assigned}
    // (as well as \p{Cn}). Verify RE2 rejects those spellings while supporting POSIX [[:ascii:]] and \p{Lu}.
    for pat in [
        r"(?i)\p{ASCII}",
        r"\p{__upper case-let ter}",
        r"\p{Assigned}",
        r"\P{Cn}",
    ] {
        let err = Regex::new(pat).expect_err(&format!("upstream C++ RE2 rejects {pat:?}"));
        assert_eq!(err.kind(), ErrorKind::InvalidSyntax);
    }
    let re = Regex::new(r"(?i)[[:ascii:]]").unwrap();
    assert!(re.is_match("a").unwrap());
    assert!(re.is_match("\u{017f}").unwrap());
    assert!(re.is_match("\u{212a}").unwrap());
    assert!(!re.is_match("é").unwrap());

    let re = Regex::new(r"\p{Lu}").unwrap();
    assert!(re.is_match("A").unwrap());
    assert!(!re.is_match("a").unwrap());

    let re = Regex::new(r"\p{^Any}").unwrap();
    assert!(!re.is_match("a").unwrap());
    assert!(!re.is_match("\n").unwrap());

    let re = Regex::new(r"[\012-\234]\141").unwrap();
    assert!(re.is_match("\na").unwrap());
    assert!(re.is_match("\u{009c}a").unwrap());
    assert!(!re.is_match("\u{0009}a").unwrap());
    assert!(!re.is_match("\u{009d}a").unwrap());

    let re = Regex::new(r"\Q\\E").unwrap();
    assert!(re.is_match(r"\").unwrap());
    assert_eq!(re.find(r"\\").unwrap().map(|m| m.as_str()), Some(r"\"));

    let re = Regex::new(r"[a-b-c]").unwrap();
    assert!(re.is_match("a").unwrap());
    assert!(re.is_match("b").unwrap());
    assert!(re.is_match("-").unwrap());
    assert!(re.is_match("c").unwrap());
    assert!(!re.is_match("d").unwrap());

    let match_offsets = |pat: &str, text: &str| -> Vec<(usize, usize)> {
        Regex::new(pat)
            .unwrap()
            .find_iter(text)
            .map(|m| {
                let m = m.unwrap();
                (m.start(), m.end())
            })
            .collect()
    };
    assert_eq!(match_offsets(r"(?m)^", "a\nb"), vec![(0, 0), (2, 2)]);
    assert_eq!(match_offsets(r"(?-m)^", "a\nb"), vec![(0, 0)]);
    assert_eq!(match_offsets(r"(?m)$", "a\nb"), vec![(1, 1), (3, 3)]);
    assert_eq!(match_offsets(r"(?-m)$", "a\nb"), vec![(3, 3)]);
    assert!(Regex::new(r"(?m)^b").unwrap().is_match("a\nb").unwrap());
    assert!(!Regex::new(r"(?-m)^b").unwrap().is_match("a\nb").unwrap());
    assert!(Regex::new(r"(?m)a$").unwrap().is_match("a\nb").unwrap());
    assert!(!Regex::new(r"(?-m)a$").unwrap().is_match("a\nb").unwrap());
    assert!(Regex::new(r"(?s).").unwrap().is_match("\n").unwrap());
    assert!(!Regex::new(r"(?-s).").unwrap().is_match("\n").unwrap());

    // Empty and full classes from simplify_test.go.
    assert!(!Regex::new(r"[^[:cntrl:][:^cntrl:]]").unwrap().is_match("a").unwrap());
    assert!(!Regex::new(r"[^[:cntrl:][:^cntrl:]]").unwrap().is_match("\n").unwrap());
    assert!(Regex::new(r"[[:cntrl:][:^cntrl:]]").unwrap().is_match("a").unwrap());
    assert!(Regex::new(r"[[:cntrl:][:^cntrl:]]").unwrap().is_match("\n").unwrap());
    assert!(Regex::new(r"(?i)[\x00-\x{10FFFF}]").unwrap().is_match("\n").unwrap());

    // Empty capture under zero-count repetition preserves capture slot without matching it.
    let re = Regex::new(r"(){0}").unwrap();
    assert_eq!(re.num_subexp(), 1);
    let caps = re.captures("").unwrap().unwrap();
    assert_eq!(caps.get(0).map(|m| (m.start(), m.end())), Some((0, 0)));
    assert_eq!(caps.get(1), None);
}

#[test]
fn go_invalid_regexps_and_only_posix_are_rejected() {
    // Ported from Go's invalidRegexps in src/regexp/syntax/parse_test.go.
    // The 4 invalid-UTF-8 \xff byte-string literals cannot exist in Rust &str and are omitted.
    let static_invalid = [
        "(",
        ")",
        "(a",
        "a)",
        "(a))",
        "(a|b|",
        "a|b|)",
        "(a|b|))",
        "(a|b",
        "a|b)",
        "(a|b))",
        "[a-z",
        "([a-z)",
        "[a-z)",
        "([a-z]))",
        "x{1001}",
        "x{9876543210}",
        "x{2,1}",
        "x{1,9876543210}",
        "(?P<name>a",
        "(?P<name>",
        "(?P<name",
        "(?P<x y>a)",
        "(?P<>a)",
        "(?<name>a",
        "(?<name>",
        "(?<name",
        "(?<x y>a)",
        "(?<>a)",
        "[a-Z]",
        "(?i)[a-Z]",
        r"\Q\E*",
        "a{100000}",
        "a{100000,}",
        "((((((((((x{2}){2}){2}){2}){2}){2}){2}){2}){2}){2})",
    ];

    // Upstream delta vs Go: C++ RE2's ParseInteger stops at 1_000_000_000 (9 digits max, so counts >= 1_000_000_000
    // overflow and ParseRepeat falls back to literal text), whereas Go rejects overflowing repeat counts as
    // InvalidSyntax.
    const RE2_OVERFLOW_LITERAL_REPEATS: &[&str] = &["x{9876543210}", "x{1,9876543210}"];

    for pat in static_invalid {
        if RE2_OVERFLOW_LITERAL_REPEATS.contains(&pat) {
            let re = Regex::new(pat).expect("upstream C++ RE2 parses overflowing repeat count as literal");
            assert_eq!(
                re.find(pat).unwrap().map(|m| (m.start(), m.end())),
                Some((0, pat.len())),
                "{pat:?} should match its full literal text in RE2"
            );
            assert!(!re.is_match("x").unwrap(), "{pat:?} must not match bare 'x'");
        } else {
            let err = Regex::new(pat).expect_err(&format!("invalid Go pattern {pat:?} must fail"));
            assert_eq!(
                err.kind(),
                ErrorKind::InvalidSyntax,
                "expected InvalidSyntax for {pat:?}, got {err}"
            );
        }
    }

    // Resource-limit invalid cases from Go's invalidRegexps.
    // Upstream delta vs Go: RE2 compiles 1000 nested (...) and 1000 nested (?:...)* cleanly (no fixed maxHeight = 1000),
    // while still rejecting the 3 memory-heavy patterns with ResourceLimit via max_mem.
    for pat in [
        format!("{}{}", "(".repeat(1000), ")".repeat(1000)),
        format!("{}{}", "(?:".repeat(1000), ")*".repeat(1000)),
    ] {
        let re = Regex::new(&pat).expect("upstream C++ RE2 compiles 1000 nested groups without maxHeight cap");
        assert!(re.is_match("").unwrap());
    }

    let dynamic_resource_limit = [
        format!("({}){{1000}}", "(xx?)".repeat(1000)),
        "(xx?){1000}".repeat(1000),
        r"\pL".repeat(27000),
    ];

    for pat in &dynamic_resource_limit {
        let err = Regex::new(pat).expect_err(&format!("oversized Go pattern (len={}) must fail", pat.len()));
        assert_eq!(
            err.kind(),
            ErrorKind::ResourceLimit,
            "expected ResourceLimit for oversized pattern (len={}), got {err}",
            pat.len()
        );
    }

    // Pin RE2's exact ParseInteger cutoff: 999_999_999 parses as an integer and fails RE2's repeat bound (<= 1000)
    // with InvalidSyntax, while 1_000_000_000 overflows ParseInteger and is parsed as literal text.
    let err = Regex::new("a{999999999}").expect_err("a{999999999} must fail RE2 repeat limit");
    assert_eq!(err.kind(), ErrorKind::InvalidSyntax);

    let re = Regex::new("a{1000000000}").expect("a{1000000000} overflows RE2 ParseInteger and parses literally");
    assert_eq!(
        re.find("a{1000000000}").unwrap().map(|m| (m.start(), m.end())),
        Some((0, "a{1000000000}".len()))
    );
    assert!(!re.is_match("a").unwrap());

    // POSIX-only repetition stacking must fail as InvalidSyntax in Perl mode.
    for pat in ONLY_POSIX_PATTERNS {
        let err = Regex::new(pat).expect_err(&format!("POSIX-only pattern {pat:?} must fail in Perl mode"));
        assert_eq!(
            err.kind(),
            ErrorKind::InvalidSyntax,
            "expected InvalidSyntax for POSIX-only {pat:?}, got {err}"
        );
    }
}
