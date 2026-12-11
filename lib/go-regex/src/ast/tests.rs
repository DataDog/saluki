use crate::{ErrorKind, Limits, Regex, RegexBuilder};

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
fn ast_node_and_nesting_limits() {
    // A concat's children exceed the node budget when they are counted.
    let err = RegexBuilder::new(&"a".repeat(20))
        .limits(Limits {
            ast_nodes: 10,
            ..Limits::default()
        })
        .build()
        .expect_err("concat exceeding ast_nodes must fail");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);

    // A concat's bare flag directives exceed the node budget before its other children are counted.
    let err = RegexBuilder::new("a(?i)b(?m)c(?s)d")
        .limits(Limits {
            ast_nodes: 3,
            ..Limits::default()
        })
        .build()
        .expect_err("concat flag directives exceeding ast_nodes must fail");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);

    // The leaves of a top-level concat of 2 leaves have height 2, which exceeds nesting = 1.
    let err = RegexBuilder::new("ab")
        .limits(Limits {
            nesting: 1,
            ..Limits::default()
        })
        .build()
        .expect_err("concat leaves exceeding nesting = 1 must fail");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);

    // A concat of 2 leaves inside a capture group has height 2, which exceeds nesting = 1.
    let err = RegexBuilder::new("(ab)")
        .limits(Limits {
            nesting: 1,
            ..Limits::default()
        })
        .build()
        .expect_err("concat inside a group exceeding nesting = 1 must fail");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);
}

#[test]
fn zero_count_repetition_preserves_nested_repetition_concat_and_alternation_captures() {
    // Exercises collect_capturing_groups across Ast::Repetition, Ast::Concat, and Ast::Alternation inside {0}.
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
fn nested_zero_count_repetitions_normalize_in_linear_time() {
    // Each capture-free `{0}` becomes an empty match without a rescan of its contents. Rescanning at each nesting
    // level is quadratic in nesting depth times pattern size.
    let depth = 248;
    let pattern = format!("{}{}{}", "(?:".repeat(depth), "a".repeat(500_000), "){0}".repeat(depth));
    let re = Regex::new(&pattern).expect("nested zero-count repetitions are valid Go");
    assert!(re.is_match(""));
    assert_eq!(re.find("aaa").map(|m| m.range()), Some(0..0));

    // A capture-free zero-count repetition matches empty, inside and outside other constructs.
    let re = Regex::new(r"b(?:a\d\b){0}c|x{0,0}y").unwrap();
    assert_eq!(re.find("a1bc").map(|m| m.as_str()), Some("bc"));
    assert_eq!(re.find("xy").map(|m| m.as_str()), Some("y"));
    assert!(!re.is_match("ba1c"));
    assert_eq!(re.num_subexp(), 0);
}

#[test]
fn normalized_nesting_at_the_parser_limit_is_not_an_internal_error() {
    // Normalization can nest rewritten nodes deeper than the source. A source pattern at the parser nesting limit
    // must still compile, and one past it must fail with a resource limit, never an internal error.
    for tail in [
        "a",
        r"\b",
        r"\B",
        r"\d",
        r"[\d]",
        r"[^\W]",
        r"\W",
        r"[\W]",
        r"[^\D\S]",
        r"[^[:alpha:]\W]",
        "(a){0}",
        "(?:(a)){0}",
        "((a)(b)){0}",
        "(a){0,0}",
        r"(\b){0}",
        r"[\d](a){0}\b",
    ] {
        let mut compiled = false;
        for depth in 500..=520 {
            let pattern = format!("{}{tail}{}", "(?:".repeat(depth), ")".repeat(depth));
            match Regex::new(&pattern) {
                Ok(_) => compiled = true,
                Err(err) => assert_eq!(
                    err.kind(),
                    ErrorKind::ResourceLimit,
                    "tail {tail:?} at depth {depth}: {err}"
                ),
            }
        }
        assert!(compiled, "tail {tail:?} must compile at some depth up to the limit");
    }
}

#[test]
fn class_runes_count_two_for_each_range_under_the_active_case_flag() {
    let limits = |class_runes| Limits {
        class_runes,
        ..Limits::default()
    };
    let compiles = |pattern: &str, class_runes| RegexBuilder::new(pattern).limits(limits(class_runes)).build();

    // `[a-c]` is one range, so 2 runes. Two such classes are 4 runes.
    assert!(compiles("[a-c]", 3).is_ok());
    // A class of one character is still one range.
    assert!(compiles("[a]", 2).is_ok());
    assert!(compiles("[a][b]", 3).is_err());
    let err = compiles("[a-c][x-z]", 3).expect_err("4 runes exceed a limit of 3");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);
    assert_eq!(err.message(), "character classes exceed rune limit");

    // Case folding adds `[A-C]`, so `(?i)[a-c]` is 4 runes, as in Go.
    assert!(compiles("(?i)[a-c]", 3).is_err());
    // A flag applies until the end of its group, and a flag group only to its own contents.
    assert!(compiles("(?:(?i)x)[a-c]", 3).is_ok());
    assert!(compiles("(?i:x)[a-c]", 3).is_ok());
    assert!(compiles("(?i)(?-i:[a-c])", 3).is_ok());
    assert!(compiles("((?i)[a-c])", 3).is_err());
}

#[test]
fn many_large_classes_fail_fast_at_the_default_rune_limit() {
    // Go rejects 300,000 `\pL` as "expression too large". Translating every class first would use gigabytes.
    let err = Regex::new(&r"\pL".repeat(300_000)).expect_err("300,000 `\\pL` exceed Go's rune limit");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);
    assert_eq!(err.message(), "character classes exceed rune limit");

    // Distinct classes can't share a count, and still stop at the limit.
    let distinct: String = (0..40_000)
        .map(|i| format!(r"[\pL{}]", char::from(b'0' + (i % 10) as u8)))
        .collect();
    let err = Regex::new(&distinct).expect_err("40,000 large classes exceed Go's rune limit");
    assert_eq!(err.message(), "character classes exceed rune limit");
}
