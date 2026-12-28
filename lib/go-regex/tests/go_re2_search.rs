//! Replays Go's `re2-search.txt` corpus, as Go's `src/regexp/exec_test.go` does.
//!
//! `fixtures/re2-search.txt` is a verbatim copy of Go 1.27.4's `src/regexp/testdata/re2-search.txt` (git blob
//! `8c4098a4f185be5e7ae5406dacb53abd6bd8e0cb`). RE2's `make log` generates it.
//!
//! `common::replay` runs the corpus and asserts parity with Go's `regexp` package.
//!
//! # Excluded Go `testdata/` corpora
//!
//! - `basic.dat`, `nullsubexpr.dat`, `repetition.dat`: Glenn Fowler POSIX ERE suites that exercise `CompilePOSIX`
//!   and leftmost-longest (`Regexp.Longest`) semantics, which are out of scope for `go-regex`.
//!
//! `go_re2_exhaustive.rs` replays Go's `re2-exhaustive.txt.bz2`.

mod common;

const RE2_SEARCH_TXT: &str = include_str!("fixtures/re2-search.txt");

#[test]
fn go_re2_search_perl_leftmost_first_matches() {
    let counts = common::replay("re2-search.txt", RE2_SEARCH_TXT.as_bytes());

    // Pin exact corpus coverage and Go-matching skip counts so silent skips cannot creep in.
    assert_eq!(counts.tested_regexps, 904, "tested regexp count");
    assert_eq!(counts.tested_cases, 3_608, "tested full+partial Perl-mode check count");
    assert_eq!(counts.skipped_c_escape_regexps, 40, "skipped \\C regexps (matches Go)");
    assert_eq!(counts.skipped_invalid_utf8_regexps, 0, "skipped invalid UTF-8 regexps");
    assert_eq!(counts.skipped_invalid_utf8_inputs, 0, "skipped invalid UTF-8 inputs");
    assert_eq!(
        counts.skipped_multibyte_non_word_boundary, 4,
        "skipped non-ASCII \\B checks (matches Go)"
    );
}
