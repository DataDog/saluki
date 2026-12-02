//! Replays Go's `testdata/re2-search.txt` corpus (derived from `src/regexp/exec_test.go`).
//!
//! Runs Perl leftmost-first columns 0 (`full`, compiled as `\A(?:q)\z`) and 1 (`partial`, compiled as `q`) and
//! asserts exact `is_match` and `captures` submatch index parity with Go's `regexp` package.
//!
//! # Excluded Go `testdata/` corpora
//!
//! - `basic.dat`, `nullsubexpr.dat`, `repetition.dat`: Glenn Fowler POSIX ERE suites that exercise `CompilePOSIX`
//!   and leftmost-longest (`Regexp.Longest`) semantics, which are out of scope for `go-regex`.
//!
//! Go's `re2-exhaustive.txt.bz2` is recompressed losslessly to `fixtures/re2-exhaustive.txt.zst` and exercised by
//! `go_re2_exhaustive.rs`.

use go_regex_re2::{MatchErrorKind, Regex};

const RE2_SEARCH_TXT: &str = include_str!("fixtures/re2-search.txt");

fn unquote_go_string(line: &str) -> String {
    let inner = line
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or_else(|| panic!("expected double-quoted Go string: {line:?}"));

    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let esc = chars
            .next()
            .unwrap_or_else(|| panic!("trailing backslash in Go string: {line:?}"));
        match esc {
            'a' => out.push('\x07'),
            'b' => out.push('\x08'),
            'f' => out.push('\x0c'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'v' => out.push('\x0b'),
            '\\' => out.push('\\'),
            '"' => out.push('"'),
            'x' => {
                let h1 = chars.next().expect("hex digit 1");
                let h2 = chars.next().expect("hex digit 2");
                let byte = u8::from_str_radix(&format!("{h1}{h2}"), 16).expect("valid hex escape");
                out.push(char::from(byte));
            }
            'u' => {
                let hex: String = (0..4).map(|_| chars.next().expect("unicode hex digit")).collect();
                let code = u32::from_str_radix(&hex, 16).expect("valid \\u escape");
                out.push(char::from_u32(code).expect("valid scalar"));
            }
            'U' => {
                let hex: String = (0..8).map(|_| chars.next().expect("unicode hex digit")).collect();
                let code = u32::from_str_radix(&hex, 16).expect("valid \\U escape");
                out.push(char::from_u32(code).expect("valid scalar"));
            }
            other => panic!("unsupported Go string escape \\{other} in {line:?}"),
        }
    }
    out
}

fn parse_expected_result(field: &str, lineno: usize) -> Option<Vec<isize>> {
    if field == "-" {
        return None;
    }
    let mut out = Vec::new();
    for pair in field.split(' ') {
        if pair == "-" {
            out.push(-1);
            out.push(-1);
        } else {
            let (lo, hi) = pair
                .split_once('-')
                .unwrap_or_else(|| panic!("re2-search.txt:{lineno}: invalid pair {pair:?}"));
            let lo: isize = lo
                .parse()
                .unwrap_or_else(|e| panic!("re2-search.txt:{lineno}: invalid start {lo:?}: {e}"));
            let hi: isize = hi
                .parse()
                .unwrap_or_else(|e| panic!("re2-search.txt:{lineno}: invalid end {hi:?}: {e}"));
            out.push(lo);
            out.push(hi);
        }
    }
    Some(out)
}

fn captures_indices(re: &Regex, text: &str) -> Option<Vec<isize>> {
    let caps = re.captures(text).expect("re2-search captures must succeed")?;
    let mut out = Vec::with_capacity(caps.len() * 2);
    for idx in 0..caps.len() {
        match caps.get(idx) {
            Some(m) => {
                out.push(isize::try_from(m.start()).expect("start fits isize"));
                out.push(isize::try_from(m.end()).expect("end fits isize"));
            }
            None => {
                out.push(-1);
                out.push(-1);
            }
        }
    }
    Some(out)
}

#[test]
fn go_re2_search_perl_leftmost_first_matches() {
    let mut strings: Vec<String> = Vec::new();
    let mut input_idx = 0usize;
    let mut in_strings = false;
    let mut current_pat: Option<String> = None;
    let mut current_re: Option<Regex> = None;
    let mut current_full: Option<Regex> = None;
    let mut skipped_c_escape = false;
    let mut skipped_c_rows = 0usize;
    let mut tested_rows = 0usize;
    let mut tested_cases = 0usize;
    let mut failures: Vec<String> = Vec::new();

    for (idx, line) in RE2_SEARCH_TXT.lines().enumerate() {
        let lineno = idx + 1;
        assert!(!line.is_empty(), "re2-search.txt:{lineno}: unexpected blank line");
        let first = line.as_bytes()[0];

        if first == b'#' || first.is_ascii_uppercase() {
            continue;
        }
        if line == "strings" {
            strings.clear();
            in_strings = true;
            continue;
        }
        if line == "regexps" {
            in_strings = false;
            continue;
        }
        if first == b'"' {
            let unquoted = unquote_go_string(line);
            if in_strings {
                strings.push(unquoted);
                continue;
            }
            if !skipped_c_escape {
                assert!(
                    current_re.is_none() || input_idx == strings.len(),
                    "re2-search.txt:{lineno}: out of sync before {unquoted:?}"
                );
            }

            current_pat = Some(unquoted.clone());
            skipped_c_escape = false;
            if unquoted.contains(r"\C") {
                // Go's own exec_test.go skips \C because Go regexp does not support \C.
                current_re = None;
                current_full = None;
                skipped_c_escape = true;
                continue;
            }

            match Regex::new(&unquoted) {
                Ok(re) => {
                    let full_pat = format!(r"\A(?:{unquoted})\z");
                    let refull = Regex::new(&full_pat).unwrap_or_else(|err| {
                        panic!("re2-search.txt:{lineno}: compile full {full_pat:?}: {err}");
                    });
                    current_re = Some(re);
                    current_full = Some(refull);
                    input_idx = 0;
                }
                Err(err) => {
                    failures.push(format!("re2-search.txt:{lineno}: compile {unquoted:?}: {err}"));
                    current_re = None;
                    current_full = None;
                }
            }
            continue;
        }

        if first == b'-' || first.is_ascii_digit() {
            let (Some(re), Some(refull), Some(pat)) = (&current_re, &current_full, &current_pat) else {
                if skipped_c_escape {
                    skipped_c_rows += 1;
                }
                continue;
            };
            assert!(
                input_idx < strings.len(),
                "re2-search.txt:{lineno}: out of sync: no input remaining"
            );
            let text = &strings[input_idx];
            input_idx += 1;
            tested_rows += 1;

            let columns: Vec<&str> = line.split(';').collect();
            assert_eq!(
                columns.len(),
                4,
                "re2-search.txt:{lineno}: expected 4 result columns, got {}",
                columns.len()
            );

            // Column 0: full match (Perl leftmost-first). Column 1: partial match (Perl leftmost-first).
            // Columns 2 and 3 are POSIX Longest() mode and intentionally excluded.
            for (col_idx, (label, compiled)) in [("[full]", refull), ("", re)].into_iter().enumerate() {
                tested_cases += 1;
                let want = parse_expected_result(columns[col_idx], lineno);
                let have = captures_indices(compiled, text);
                if have != want {
                    failures.push(format!(
                        "re2-search.txt:{lineno}: {pat:?}{label}.captures({text:?}) = {have:?}, want {want:?}"
                    ));
                }
                let matched = compiled.is_match(text).expect("re2-search is_match must succeed");
                if matched != want.is_some() {
                    failures.push(format!(
                        "re2-search.txt:{lineno}: {pat:?}{label}.is_match({text:?}) = {matched}, want {}",
                        want.is_some()
                    ));
                }
            }
            continue;
        }

        panic!("re2-search.txt:{lineno}: unexpected line {line:?}");
    }

    assert!(
        failures.is_empty(),
        "{} failures out of {tested_cases} checks (first 20):\n{}",
        failures.len(),
        failures.iter().take(20).cloned().collect::<Vec<_>>().join("\n")
    );
    assert_eq!(
        tested_rows, 1808,
        "expected all 1808 non-\\C rows from re2-search.txt (including the 4 non-ASCII \\B rows)"
    );
    assert_eq!(
        skipped_c_rows, 80,
        "expected 80 \\C rows skipped to match Go's exec_test.go harness"
    );
    assert_eq!(
        tested_cases, 3616,
        "expected 3616 Perl-mode checks (full + partial for all 1808 rows)"
    );
}

#[test]
fn non_ascii_word_non_boundary_splits_utf8_in_re2() {
    // Upstream delta vs Go: C++ RE2 evaluates \B at byte offsets inside UTF-8 multibyte sequences, so on "aé"
    // (bytes: 'a' at 0, 0xC3 at 1, 0xA9 at 2) native RE2 matches [2, 2) mid-character, whereas Go evaluates \B on
    // Unicode scalar boundaries and returns [3, 3).
    // go-regex-re2 rejects mid-UTF-8 offsets with MatchErrorKind::NonCharBoundary on offset-returning APIs while
    // boolean is_match still reports native RE2's true result.
    let re = Regex::new(r"\B").unwrap();
    assert!(re.is_match("aé").unwrap());

    let find_err = re
        .find("aé")
        .expect_err("RE2 \\B match at byte 2 of 'aé' must return NonCharBoundary");
    assert_eq!(find_err.kind(), MatchErrorKind::NonCharBoundary);

    let caps_err = re
        .captures("aé")
        .expect_err("RE2 \\B captures at byte 2 of 'aé' must return NonCharBoundary");
    assert_eq!(caps_err.kind(), MatchErrorKind::NonCharBoundary);

    let replace_err = re
        .replace_all("aé", "X")
        .expect_err("RE2 \\B replace_all on 'aé' must return NonCharBoundary");
    assert_eq!(replace_err.kind(), MatchErrorKind::NonCharBoundary);
}
