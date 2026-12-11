//! Structure-aware, coverage-guided differential fuzz target comparing `go-regex` against Go's standard library `regexp`.
//!
//! Links the Go `cgo` oracle in `../go_oracle/oracle.go` when built with `--features go-oracle`.
//!
//! Run from `lib/go-regex/fuzz/` with a Go launcher that can select Go 1.26.11:
//!
//! ```text
//! GO_BIN=/opt/homebrew/bin/go RUSTFLAGS="-C passes=sancov-module -C llvm-args=-sanitizer-coverage-level=4 \
//!   -C llvm-args=-sanitizer-coverage-inline-8bit-counters -C llvm-args=-sanitizer-coverage-pc-table" \
//!   cargo +nightly-2026-04-11 run --release --target aarch64-apple-darwin --features go-oracle --bin diff_go -- -runs=500000
//! ```

#![no_main]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Once;

use go_regex::Regex;
use go_regex_fuzz::{oracle::{eval_go, GoEval}, FuzzCase};
use libfuzzer_sys::fuzz_target;

extern "C" {
    fn atexit(cb: extern "C" fn()) -> i32;
}

static COMPARED: AtomicU64 = AtomicU64::new(0);
static REGISTER_STATS: Once = Once::new();

extern "C" fn print_final_stats() {
    print_stats("final");
}

fn print_stats(label: &str) {
    let compared = COMPARED.load(Ordering::Relaxed);
    eprintln!("diff_go [{label}]: compared={compared}");
}

fn record_and_maybe_report() {
    REGISTER_STATS.call_once(|| {
        // SAFETY: `print_final_stats` has `'static` lifetime and uses the `"C"` ABI.
        // It reads only static atomics and writes to stderr, so `atexit` invokes it safely at process exit.
        unsafe {
            atexit(print_final_stats);
        }
    });
    let total = COMPARED.fetch_add(1, Ordering::Relaxed) + 1;
    if total.is_multiple_of(100_000) {
        print_stats("progress");
    }
}

fuzz_target!(|case: FuzzCase| {
    let rust_res = Regex::new(&case.pattern);
    let go_res = eval_go(&case.pattern, &case.input, &case.replacement);

    match (rust_res, go_res) {
        (Err(err), GoEval::Err(_)) => {
            if let Some(span) = err.span() {
                assert!(span.start <= span.end && span.end <= case.pattern.len());
                assert!(case.pattern.is_char_boundary(span.start) && case.pattern.is_char_boundary(span.end));
            }
            record_and_maybe_report();
        }
        (Err(err), GoEval::Ok { .. }) => {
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
                is_match,
                first,
                matches: go_matches,
                replaced: go_replaced,
            },
        ) => {
            assert_eq!(re.is_match(&case.input), is_match, "MatchString: {case:?}");
            assert_eq!(re.find(&case.input).map(|m| (m.start() as i32, m.end() as i32)), first, "FindStringIndex: {case:?}");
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

            record_and_maybe_report();
        }
    }
});
