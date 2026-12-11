//! The replay of Go's RE2 corpora, shared by `go_re2_search.rs` and `go_re2_exhaustive.rs`.
//!
//! Both corpora use the format of RE2's `make log`: a `strings` stanza of inputs, then a `regexps` stanza of patterns,
//! each followed by one result line for each input. The replay runs Perl leftmost-first columns 0 (`full`, compiled as
//! `\A(?:q)\z`) and 1 (`partial`, compiled as `q`), as Go's `src/regexp/exec_test.go` does.

use std::io::BufRead;

use go_regex::Regex;

const MAX_FAILURE_MESSAGES: usize = 50;

/// What a replay tested and skipped. Each test pins these, so silent skips can't creep in.
#[derive(Debug, Default)]
pub struct Counts {
    pub tested_regexps: usize,
    pub tested_cases: usize,
    pub skipped_c_escape_regexps: usize,
    pub skipped_invalid_utf8_regexps: usize,
    pub skipped_invalid_utf8_inputs: usize,
    pub skipped_multibyte_non_word_boundary: usize,
}

/// Replays the corpus `name` from `reader`, and asserts exact `is_match` and `captures` capture-group index parity
/// with Go's `regexp` package.
pub fn replay(name: &str, mut reader: impl BufRead) -> Counts {
    let mut line = String::new();
    let mut lineno = 0usize;
    let mut strings: Vec<Option<String>> = Vec::new();
    let mut input_idx = 0usize;
    let mut in_strings = false;
    let mut current_pat: Option<String> = None;
    let mut current_re: Option<Regex> = None;
    let mut current_full: Option<Regex> = None;
    // Whether the current stanza has had a pattern, whose result rows `input_idx` counts.
    let mut has_pattern = false;

    let mut counts = Counts::default();
    let mut failures: Vec<String> = Vec::new();
    let mut failure_count = 0usize;

    let mut want_buf: Vec<isize> = Vec::new();
    let mut have_buf: Vec<isize> = Vec::new();

    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .unwrap_or_else(|e| panic!("{name}: read line: {e}"));
        if read == 0 {
            break;
        }
        lineno += 1;
        while line.ends_with('\n') || line.ends_with('\r') {
            line.pop();
        }
        assert!(!line.is_empty(), "{name}:{lineno}: unexpected blank line");
        let first = line.as_bytes()[0];

        if first == b'#' || first.is_ascii_uppercase() {
            continue;
        }
        if line == "strings" {
            assert!(
                !has_pattern || input_idx == strings.len(),
                "{name}:{lineno}: out of sync before new strings stanza: consumed {input_idx}/{}",
                strings.len()
            );
            strings.clear();
            current_pat = None;
            current_re = None;
            current_full = None;
            has_pattern = false;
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
            assert!(
                !has_pattern || input_idx == strings.len(),
                "{name}:{lineno}: out of sync: consumed {input_idx}/{}",
                strings.len()
            );
            // A skipped pattern still has a result row for each input, so the rows are counted for every pattern.
            has_pattern = true;
            input_idx = 0;
            current_pat = None;
            current_re = None;
            current_full = None;

            let Ok(unquoted) = String::from_utf8(raw) else {
                counts.skipped_invalid_utf8_regexps += 1;
                continue;
            };

            current_pat = Some(unquoted.clone());
            if unquoted.contains(r"\C") {
                // Go's own exec_test.go skips \C because Go regexp does not support \C.
                counts.skipped_c_escape_regexps += 1;
                continue;
            }

            match Regex::new(&unquoted) {
                Ok(re) => {
                    let full_pat = format!(r"\A(?:{unquoted})\z");
                    let refull = Regex::new(&full_pat).unwrap_or_else(|err| {
                        panic!("{name}:{lineno}: compile full {full_pat:?}: {err}");
                    });
                    counts.tested_regexps += 1;
                    current_re = Some(re);
                    current_full = Some(refull);
                }
                Err(err) => {
                    record_failure(&mut failures, &mut failure_count, || {
                        format!("{name}:{lineno}: compile {unquoted:?}: {err}")
                    });
                }
            }
            continue;
        }

        if first == b'-' || first.is_ascii_digit() {
            assert!(
                has_pattern && input_idx < strings.len(),
                "{name}:{lineno}: out of sync: no input remaining"
            );
            let maybe_text = &strings[input_idx];
            input_idx += 1;
            let (Some(re), Some(refull), Some(pat)) = (&current_re, &current_full, &current_pat) else {
                continue;
            };

            let Some(text) = maybe_text.as_deref() else {
                counts.skipped_invalid_utf8_inputs += 1;
                continue;
            };

            // Matches Go's exec_test.go skip: RE2's \B considers intra-UTF-8 byte offsets,
            // whereas Go and Rust operate on Unicode scalar boundaries.
            if !text.is_ascii() && pat.contains(r"\B") {
                counts.skipped_multibyte_non_word_boundary += 1;
                continue;
            }

            let mut cols = line.split(';');
            let col0 = cols.next().expect("col 0");
            let col1 = cols.next().expect("col 1");
            assert!(
                cols.next().is_some() && cols.next().is_some() && cols.next().is_none(),
                "{name}:{lineno}: expected 4 result columns"
            );

            // Column 0: full match (Perl leftmost-first). Column 1: partial match (Perl leftmost-first).
            // Columns 2 and 3 are POSIX Longest() mode and intentionally excluded.
            for (col, label, compiled) in [(col0, "[full]", refull), (col1, "", re)] {
                counts.tested_cases += 1;
                let want_matched = parse_expected_result(name, col, lineno, &mut want_buf);
                let have_matched = captures_indices_into(compiled, text, &mut have_buf);
                if have_matched != want_matched || (want_matched && have_buf != want_buf) {
                    record_failure(&mut failures, &mut failure_count, || {
                        format!(
                            "{name}:{lineno}: {pat:?}{label}.captures({text:?}) = {:?}, want {:?}",
                            if have_matched { Some(have_buf.as_slice()) } else { None },
                            if want_matched { Some(want_buf.as_slice()) } else { None },
                        )
                    });
                }
                let matched = compiled.is_match(text);
                if matched != want_matched {
                    record_failure(&mut failures, &mut failure_count, || {
                        format!("{name}:{lineno}: {pat:?}{label}.is_match({text:?}) = {matched}, want {want_matched}")
                    });
                }
            }
            continue;
        }

        panic!("{name}:{lineno}: unexpected line {line:?}");
    }

    assert!(
        failure_count == 0,
        "{name}: {failure_count} failures in {} checks ({} regexps), first {}:\n{}",
        counts.tested_cases,
        counts.tested_regexps,
        failures.len(),
        failures.join("\n")
    );
    // Assert EOF sync on the final stanza.
    assert!(
        !has_pattern || input_idx == strings.len(),
        "{name}:EOF: out of sync: consumed {input_idx}/{}",
        strings.len()
    );

    counts
}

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

fn parse_expected_result(name: &str, field: &str, lineno: usize, out: &mut Vec<isize>) -> bool {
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
                .unwrap_or_else(|| panic!("{name}:{lineno}: invalid pair {pair:?}"));
            let lo: isize = lo
                .parse()
                .unwrap_or_else(|e| panic!("{name}:{lineno}: invalid start {lo:?}: {e}"));
            let hi: isize = hi
                .parse()
                .unwrap_or_else(|e| panic!("{name}:{lineno}: invalid end {hi:?}: {e}"));
            out.push(lo);
            out.push(hi);
        }
    }
    true
}

/// Counts a failure, and keeps its message if fewer than [`MAX_FAILURE_MESSAGES`] messages are kept.
fn record_failure(failures: &mut Vec<String>, failure_count: &mut usize, message: impl FnOnce() -> String) {
    *failure_count += 1;
    if failures.len() < MAX_FAILURE_MESSAGES {
        failures.push(message());
    }
}

fn captures_indices_into(re: &Regex, text: &str, out: &mut Vec<isize>) -> bool {
    out.clear();
    let Some(caps) = re.captures(text) else {
        return false;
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
    true
}
