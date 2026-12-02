//! Replays Go's `testdata/re2-exhaustive.txt.bz2` corpus (losslessly recompressed to
//! `fixtures/re2-exhaustive.txt.zst`, derived from `src/regexp/exec_test.go` and `exec2_test.go`).
//!
//! Runs Perl leftmost-first columns 0 (`full`, compiled as `\A(?:q)\z`) and 1 (`partial`, compiled as `q`) and
//! asserts exact `is_match` and `captures` submatch index parity with Go's `regexp` package.

use std::io::{BufRead, BufReader, Cursor};

use go_regex_re2::{MatchErrorKind, Regex};

const RE2_EXHAUSTIVE_ZST: &[u8] = include_bytes!("fixtures/re2-exhaustive.txt.zst");

fn unquote_go_bytes(line: &str) -> Vec<u8> {
    let inner = line
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or_else(|| panic!("expected double-quoted Go string: {line:?}"));

    let mut out = Vec::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        let esc = chars
            .next()
            .unwrap_or_else(|| panic!("trailing backslash in Go string: {line:?}"));
        match esc {
            'a' => out.push(0x07),
            'b' => out.push(0x08),
            'f' => out.push(0x0c),
            'n' => out.push(b'\n'),
            'r' => out.push(b'\r'),
            't' => out.push(b'\t'),
            'v' => out.push(0x0b),
            '\\' => out.push(b'\\'),
            '"' => out.push(b'"'),
            'x' => {
                let h1 = chars.next().expect("hex digit 1");
                let h2 = chars.next().expect("hex digit 2");
                let byte = (h1.to_digit(16).expect("hex") << 4) | h2.to_digit(16).expect("hex");
                out.push(byte as u8);
            }
            '0'..='7' => {
                let d1 = esc.to_digit(8).expect("octal 1");
                let d2 = chars.next().and_then(|c| c.to_digit(8)).expect("octal 2");
                let d3 = chars.next().and_then(|c| c.to_digit(8)).expect("octal 3");
                out.push(((d1 << 6) | (d2 << 3) | d3) as u8);
            }
            'u' => {
                let mut code = 0u32;
                for _ in 0..4 {
                    code = (code << 4) | chars.next().and_then(|c| c.to_digit(16)).expect("unicode hex");
                }
                let mut buf = [0u8; 4];
                out.extend_from_slice(char::from_u32(code).expect("scalar").encode_utf8(&mut buf).as_bytes());
            }
            'U' => {
                let mut code = 0u32;
                for _ in 0..8 {
                    code = (code << 4) | chars.next().and_then(|c| c.to_digit(16)).expect("unicode hex");
                }
                let mut buf = [0u8; 4];
                out.extend_from_slice(char::from_u32(code).expect("scalar").encode_utf8(&mut buf).as_bytes());
            }
            other => panic!("unsupported Go string escape \\{other} in {line:?}"),
        }
    }
    out
}

fn parse_expected_result(field: &str, lineno: usize, out: &mut Vec<isize>) -> bool {
    out.clear();
    if field == "-" {
        return false;
    }
    for pair in field.split(' ') {
        if pair == "-" {
            out.push(-1);
            out.push(-1);
        } else {
            let (lo, hi) = pair
                .split_once('-')
                .unwrap_or_else(|| panic!("re2-exhaustive.txt:{lineno}: invalid pair {pair:?}"));
            let lo: isize = lo
                .parse()
                .unwrap_or_else(|e| panic!("re2-exhaustive.txt:{lineno}: invalid start {lo:?}: {e}"));
            let hi: isize = hi
                .parse()
                .unwrap_or_else(|e| panic!("re2-exhaustive.txt:{lineno}: invalid end {hi:?}: {e}"));
            out.push(lo);
            out.push(hi);
        }
    }
    true
}

fn captures_indices_into(re: &Regex, text: &str, out: &mut Vec<isize>) -> Result<bool, MatchErrorKind> {
    out.clear();
    let Some(caps) = re.captures(text).map_err(|e| e.kind())? else {
        return Ok(false);
    };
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
    Ok(true)
}

#[test]
fn go_re2_exhaustive_perl_leftmost_first_matches() {
    let decoder = zstd::stream::read::Decoder::new(Cursor::new(RE2_EXHAUSTIVE_ZST))
        .expect("zstd decoder for re2-exhaustive.txt.zst");
    let mut reader = BufReader::with_capacity(64 * 1024, decoder);

    let mut line = String::new();
    let mut lineno = 0usize;
    let mut strings: Vec<Option<String>> = Vec::new();
    let mut input_idx = 0usize;
    let mut in_strings = false;
    let mut current_pat: Option<String> = None;
    let mut current_re: Option<Regex> = None;
    let mut current_full: Option<Regex> = None;
    let mut skipped_pattern = false;

    let mut tested_regexps = 0usize;
    let mut tested_cases = 0usize;
    let mut skipped_c_escape_regexps = 0usize;
    let mut skipped_invalid_utf8_regexps = 0usize;
    let mut skipped_invalid_utf8_inputs = 0usize;
    let mut non_ascii_b_rows = 0usize;
    let mut non_char_boundary_checks = 0usize;
    let mut failures: Vec<String> = Vec::new();

    let mut want_buf: Vec<isize> = Vec::new();
    let mut have_buf: Vec<isize> = Vec::new();

    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .expect("read line from re2-exhaustive.txt.zst");
        if read == 0 {
            break;
        }
        lineno += 1;
        while line.ends_with('\n') || line.ends_with('\r') {
            line.pop();
        }
        assert!(!line.is_empty(), "re2-exhaustive.txt:{lineno}: unexpected blank line");
        let first = line.as_bytes()[0];

        if first == b'#' || first.is_ascii_uppercase() {
            continue;
        }
        if line == "strings" {
            if !skipped_pattern {
                assert!(
                    current_re.is_none() || input_idx == strings.len(),
                    "re2-exhaustive.txt:{lineno}: out of sync before new strings stanza: consumed {input_idx}/{}",
                    strings.len()
                );
            }
            strings.clear();
            current_pat = None;
            current_re = None;
            current_full = None;
            skipped_pattern = false;
            input_idx = 0;
            in_strings = true;
            continue;
        }
        if line == "regexps" {
            in_strings = false;
            continue;
        }
        if first == b'"' {
            let raw = unquote_go_bytes(&line);
            if in_strings {
                strings.push(String::from_utf8(raw).ok());
                continue;
            }
            if !skipped_pattern {
                assert!(
                    current_re.is_none() || input_idx == strings.len(),
                    "re2-exhaustive.txt:{lineno}: out of sync: consumed {input_idx}/{}",
                    strings.len()
                );
            }

            let Ok(unquoted) = String::from_utf8(raw) else {
                skipped_invalid_utf8_regexps += 1;
                current_pat = None;
                current_re = None;
                current_full = None;
                skipped_pattern = true;
                continue;
            };

            current_pat = Some(unquoted.clone());
            skipped_pattern = false;
            if unquoted.contains(r"\C") {
                // Go's own exec_test.go skips \C because Go regexp does not support \C.
                skipped_c_escape_regexps += 1;
                current_re = None;
                current_full = None;
                skipped_pattern = true;
                continue;
            }

            match Regex::new(&unquoted) {
                Ok(re) => {
                    let full_pat = format!(r"\A(?:{unquoted})\z");
                    let refull = Regex::new(&full_pat).unwrap_or_else(|err| {
                        panic!("re2-exhaustive.txt:{lineno}: compile full {full_pat:?}: {err}");
                    });
                    tested_regexps += 1;
                    current_re = Some(re);
                    current_full = Some(refull);
                    input_idx = 0;
                }
                Err(err) => {
                    if failures.len() < 50 {
                        failures.push(format!("re2-exhaustive.txt:{lineno}: compile {unquoted:?}: {err}"));
                    }
                    current_re = None;
                    current_full = None;
                    skipped_pattern = true;
                }
            }
            continue;
        }

        if first == b'-' || first.is_ascii_digit() {
            let (Some(re), Some(refull), Some(pat)) = (&current_re, &current_full, &current_pat) else {
                continue;
            };
            assert!(
                input_idx < strings.len(),
                "re2-exhaustive.txt:{lineno}: out of sync: no input remaining"
            );
            let maybe_text = &strings[input_idx];
            input_idx += 1;

            let Some(text) = maybe_text.as_deref() else {
                skipped_invalid_utf8_inputs += 1;
                continue;
            };

            let is_non_ascii_b = !text.is_ascii() && pat.contains(r"\B");
            if is_non_ascii_b {
                non_ascii_b_rows += 1;
            }

            let mut cols = line.split(';');
            let col0 = cols.next().expect("col 0");
            let col1 = cols.next().expect("col 1");
            assert!(
                cols.next().is_some() && cols.next().is_some() && cols.next().is_none(),
                "re2-exhaustive.txt:{lineno}: expected 4 result columns"
            );

            // Column 0: full match (Perl leftmost-first). Column 1: partial match (Perl leftmost-first).
            // Columns 2 and 3 are POSIX Longest() mode and intentionally excluded.
            for (col, label, compiled) in [(col0, "[full]", refull), (col1, "", re)] {
                tested_cases += 1;
                let want_matched = parse_expected_result(col, lineno, &mut want_buf);
                match captures_indices_into(compiled, text, &mut have_buf) {
                    Ok(have_matched) => {
                        if (have_matched != want_matched || (want_matched && have_buf != want_buf))
                            && failures.len() < 50
                        {
                            failures.push(format!(
                                "re2-exhaustive.txt:{lineno}: {pat:?}{label}.captures({text:?}) = {:?}, want {:?}",
                                if have_matched { Some(have_buf.as_slice()) } else { None },
                                if want_matched { Some(want_buf.as_slice()) } else { None },
                            ));
                        }
                    }
                    Err(MatchErrorKind::NonCharBoundary) => {
                        non_char_boundary_checks += 1;
                        let expected_splits_utf8 = want_matched
                            && want_buf.iter().any(|&off| {
                                usize::try_from(off).is_ok_and(|idx| idx < text.len() && !text.is_char_boundary(idx))
                            });
                        if (!is_non_ascii_b || !expected_splits_utf8) && failures.len() < 50 {
                            failures.push(format!(
                                "re2-exhaustive.txt:{lineno}: unexpected NonCharBoundary for {pat:?}{label} on {text:?}, want {:?}",
                                if want_matched { Some(want_buf.as_slice()) } else { None },
                            ));
                        }
                    }
                    Err(other) => {
                        if failures.len() < 50 {
                            failures.push(format!(
                                "re2-exhaustive.txt:{lineno}: unexpected MatchError {other:?} for {pat:?}{label} on {text:?}"
                            ));
                        }
                    }
                }
                let matched = compiled.is_match(text).expect("re2-exhaustive is_match must succeed");
                if matched != want_matched && failures.len() < 50 {
                    failures.push(format!(
                        "re2-exhaustive.txt:{lineno}: {pat:?}{label}.is_match({text:?}) = {matched}, want {want_matched}"
                    ));
                }
            }
            continue;
        }

        panic!("re2-exhaustive.txt:{lineno}: unexpected line {line:?}");
    }

    assert!(
        failures.is_empty(),
        "{} failures out of {tested_cases} checks ({tested_regexps} regexps):\n{}",
        failures.len(),
        failures.join("\n")
    );
    // Assert EOF sync on the final stanza.
    if !skipped_pattern {
        assert!(
            current_re.is_none() || input_idx == strings.len(),
            "re2-exhaustive.txt:EOF: out of sync: consumed {input_idx}/{}",
            strings.len()
        );
    }

    // Pin exact corpus coverage and counts so silent skips cannot creep in.
    // Every non-\C row is executed, including the 2,696 non-ASCII \B rows (5,392 checks) skipped by Go's exec_test.go:
    // 5,055 of those checks match bit-for-bit and 337 hit intra-UTF-8 \B byte offsets (verified above to match RE2's
    // own intra-UTF-8 fixture spans and fail closed with MatchErrorKind::NonCharBoundary).
    assert_eq!(tested_regexps, 95_912, "tested regexp count");
    assert_eq!(
        tested_cases, 10_411_328,
        "tested full+partial Perl-mode check count (10,405,936 Go checks + 5,392 non-ASCII \\B checks)"
    );
    assert_eq!(skipped_c_escape_regexps, 11_100, "skipped \\C regexps (matches Go)");
    assert_eq!(skipped_invalid_utf8_regexps, 0, "skipped invalid UTF-8 regexps");
    assert_eq!(skipped_invalid_utf8_inputs, 0, "skipped invalid UTF-8 inputs");
    assert_eq!(non_ascii_b_rows, 2_696, "executed non-ASCII \\B rows");
    assert_eq!(
        non_char_boundary_checks, 337,
        "non-ASCII \\B checks returning NonCharBoundary on intra-UTF-8 RE2 byte offsets"
    );
}
