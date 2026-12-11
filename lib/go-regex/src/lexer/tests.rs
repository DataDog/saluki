use crate::{ErrorKind, Limits, Regex, RegexBuilder};

#[test]
fn lexer_emitted_byte_limits() {
    // Sink::push_str emitted_bytes limit.
    let err = RegexBuilder::new("abcdef")
        .limits(Limits {
            emitted_bytes: 3,
            ..Limits::default()
        })
        .build()
        .expect_err("push_str exceeding emitted_bytes must fail");
    assert_eq!(err.kind(), ErrorKind::ResourceLimit);

    // Sink::wrap_non_capturing emitted_bytes limit.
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
}

#[test]
fn lexer_escape_quote_and_repeat_edge_cases() {
    // Empty and overflowing braced hex escapes, and non-ASCII escape.
    for bad in [r"\x{}", r"\x{110000}", r"\x{FFFFFFFF}", r"\é", r"\☃"] {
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

    // An unclosed group at the end of the pattern maps its AST parser error span back to the original pattern.
    let err = Regex::new("a(").expect_err("unclosed group must fail");
    assert_eq!(err.kind(), ErrorKind::InvalidSyntax);
    assert_eq!(err.span(), 1..2);
}

#[test]
fn repeated_posix_class_opens_without_close_lex_in_linear_time() {
    // Each `[:` with no later `:]` is a literal `[` followed by `:`. Searching for `:]` again at each one is
    // quadratic, which makes this pattern take minutes to compile.
    let pattern = format!("[{}a]", "[:".repeat(200_000));
    let re = Regex::new(&pattern).expect("literal `[:` in a class is valid Go");
    assert!(re.is_match("["));
    assert!(re.is_match(":"));
    assert!(re.is_match("a"));
    assert!(!re.is_match("]"));
}
