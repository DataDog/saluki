//! Structure-aware, coverage-guided differential fuzz target comparing `go-regex` against Go's stdlib `regexp`.
//!
//! Links the Go cgo oracle in `../go_oracle/oracle.go` when built with `--features go-oracle`.
//!
//! Run from `lib/go-regex/fuzz/`:
//!   GO_BIN=/opt/homebrew/bin/go RUSTFLAGS="-C passes=sancov-module -C llvm-args=-sanitizer-coverage-level=4 \
//!     -C llvm-args=-sanitizer-coverage-inline-8bit-counters -C llvm-args=-sanitizer-coverage-pc-table" \
//!     cargo +nightly-2026-04-11 run --release --features go-oracle --bin diff_go -- -runs=500000

#![no_main]

use std::ffi::c_char;
use std::slice;

use go_regex::{ErrorKind, Regex};
use go_regex_fuzz::FuzzCase;
use libfuzzer_sys::fuzz_target;

extern "C" {
    fn go_regex_eval(
        pat_ptr: *const c_char, pat_len: i32, input_ptr: *const c_char, input_len: i32, repl_ptr: *const c_char,
        repl_len: i32, out_len: *mut i32,
    ) -> *mut c_char;
    fn go_regex_free(ptr: *mut c_char);
}

enum GoEval {
    Err(String),
    Ok {
        num_subexp: usize,
        subexp_names: Vec<String>,
        matches: Vec<Vec<i32>>,
        replaced: String,
    },
}

fn eval_go(pattern: &str, input: &str, replacement: &str) -> GoEval {
    let mut out_len: i32 = 0;
    let ptr = unsafe {
        go_regex_eval(
            pattern.as_ptr().cast::<c_char>(),
            i32::try_from(pattern.len()).expect("pattern len fits i32"),
            input.as_ptr().cast::<c_char>(),
            i32::try_from(input.len()).expect("input len fits i32"),
            replacement.as_ptr().cast::<c_char>(),
            i32::try_from(replacement.len()).expect("replacement len fits i32"),
            &mut out_len,
        )
    };
    assert!(!ptr.is_null(), "go_regex_eval returned null");
    let bytes = unsafe { slice::from_raw_parts(ptr.cast::<u8>(), usize::try_from(out_len).expect("out_len >= 0")) };
    let parsed = parse_go_eval(bytes);
    unsafe { go_regex_free(ptr) };
    parsed
}

fn read_u32(bytes: &[u8], pos: &mut usize) -> u32 {
    let val = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().expect("u32 slice"));
    *pos += 4;
    val
}

#[allow(clippy::disallowed_methods)]
fn read_string(bytes: &[u8], pos: &mut usize) -> String {
    let len = read_u32(bytes, pos) as usize;
    let s = std::str::from_utf8(&bytes[*pos..*pos + len])
        .expect("Go oracle returns valid UTF-8")
        .to_string();
    *pos += len;
    s
}

fn parse_go_eval(bytes: &[u8]) -> GoEval {
    let status = bytes[0];
    let mut pos = 1;
    if status == 0 {
        return GoEval::Err(read_string(bytes, &mut pos));
    }
    let num_subexp = read_u32(bytes, &mut pos) as usize;
    let name_count = read_u32(bytes, &mut pos) as usize;
    let mut subexp_names = Vec::with_capacity(name_count);
    for _ in 0..name_count {
        subexp_names.push(read_string(bytes, &mut pos));
    }
    let match_count = read_u32(bytes, &mut pos) as usize;
    let mut matches = Vec::with_capacity(match_count);
    for _ in 0..match_count {
        let pair_count = read_u32(bytes, &mut pos) as usize;
        let mut indices = Vec::with_capacity(pair_count);
        for _ in 0..pair_count {
            indices.push(read_u32(bytes, &mut pos) as i32);
        }
        matches.push(indices);
    }
    let replaced = read_string(bytes, &mut pos);
    GoEval::Ok {
        num_subexp,
        subexp_names,
        matches,
        replaced,
    }
}

/// Filters only documented Unicode 16 (Rust regex-syntax 0.8.12) vs Unicode 17 (Go 1.26+) script names.
fn is_unicode_17_script(pattern: &str) -> bool {
    let lower = pattern.to_ascii_lowercase();
    lower.contains("beria") || lower.contains("sidetic") || lower.contains("tai_yo") || lower.contains("tolong")
}

fuzz_target!(|case: FuzzCase| {
    if is_unicode_17_script(&case.pattern) {
        return;
    }

    let rust_res = Regex::new(&case.pattern);
    let go_res = eval_go(&case.pattern, &case.input, &case.replacement);

    match (rust_res, go_res) {
        (Err(err), GoEval::Err(_)) => {
            if let Some(span) = err.span() {
                assert!(span.start <= span.end && span.end <= case.pattern.len());
                assert!(case.pattern.is_char_boundary(span.start) && case.pattern.is_char_boundary(span.end));
            }
        }
        (Err(err), GoEval::Ok { .. }) => {
            if err.kind() == ErrorKind::ResourceLimit {
                return;
            }
            panic!(
                "COMPILE MISMATCH: go_regex rejected valid Go pattern {:?} with {err}",
                case.pattern
            );
        }
        (Ok(_), GoEval::Err(go_err)) => {
            panic!(
                "COMPILE MISMATCH: go_regex accepted invalid Go pattern {:?} (Go error: {go_err})",
                case.pattern
            );
        }
        (
            Ok(re),
            GoEval::Ok {
                num_subexp,
                subexp_names,
                matches: go_matches,
                replaced: go_replaced,
            },
        ) => {
            assert_eq!(
                re.num_subexp(),
                num_subexp,
                "num_subexp mismatch for pattern {:?}",
                case.pattern
            );
            assert_eq!(
                re.subexp_names(),
                subexp_names.as_slice(),
                "subexp_names mismatch for pattern {:?}",
                case.pattern
            );

            let rust_matches: Vec<Vec<i32>> = re
                .captures_iter(&case.input)
                .map(|caps| {
                    let mut out = Vec::with_capacity(caps.len() * 2);
                    for i in 0..caps.len() {
                        match caps.get(i) {
                            Some(m) => {
                                out.push(i32::try_from(m.start()).expect("start fits i32"));
                                out.push(i32::try_from(m.end()).expect("end fits i32"));
                            }
                            None => {
                                out.push(-1);
                                out.push(-1);
                            }
                        }
                    }
                    out
                })
                .collect();

            assert_eq!(
                rust_matches, go_matches,
                "MATCH MISMATCH for pattern={:?} input={:?}",
                case.pattern, case.input
            );

            let rust_replaced = re.replace_all(&case.input, &case.replacement);
            assert_eq!(
                rust_replaced.as_ref(),
                go_replaced.as_str(),
                "REPLACE MISMATCH for pattern={:?} input={:?} replacement={:?}",
                case.pattern,
                case.input,
                case.replacement
            );
        }
    }
});
