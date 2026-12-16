//! Replays Go's `re2-exhaustive.txt.bz2` corpus, as Go's `src/regexp/exec_test.go` and `exec2_test.go` do.
//!
//! `fixtures/re2-exhaustive.txt.bz2` is a verbatim copy of Go 1.27.4's `src/regexp/testdata/re2-exhaustive.txt.bz2`
//! (git blob `6638476dec0ae8eb102fff1d339d99b1a3e9f412`, last changed in Go 1.17). RE2's `make log` generates it.
//!
//! `common::replay` runs the corpus and asserts parity with Go's `regexp` package.
//!
//! The replay takes minutes in a debug build, so it has the `property_test_` prefix: `make test` skips it, and
//! `make test-property` runs it in a release build.

mod common;

use std::io::BufReader;

const RE2_EXHAUSTIVE_BZ2: &[u8] = include_bytes!("fixtures/re2-exhaustive.txt.bz2");

#[test]
fn property_test_go_re2_exhaustive_perl_leftmost_first_matches() {
    let decoder = bzip2::read::BzDecoder::new(RE2_EXHAUSTIVE_BZ2);
    let counts = common::replay("re2-exhaustive.txt", BufReader::with_capacity(64 * 1024, decoder));

    // Pin exact corpus coverage and Go-matching skip counts so silent skips cannot creep in.
    assert_eq!(counts.tested_regexps, 95_912, "tested regexp count");
    assert_eq!(
        counts.tested_cases, 10_405_936,
        "tested full+partial Perl-mode check count"
    );
    assert_eq!(
        counts.skipped_c_escape_regexps, 11_100,
        "skipped \\C regexps (matches Go)"
    );
    assert_eq!(counts.skipped_invalid_utf8_regexps, 0, "skipped invalid UTF-8 regexps");
    assert_eq!(counts.skipped_invalid_utf8_inputs, 0, "skipped invalid UTF-8 inputs");
    assert_eq!(
        counts.skipped_multibyte_non_word_boundary, 2_696,
        "skipped non-ASCII \\B checks (matches Go)"
    );
}
