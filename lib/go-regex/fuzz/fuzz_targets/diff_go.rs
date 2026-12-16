//! Structure-aware, coverage-guided differential fuzz target comparing `go-regex` against Go's standard library `regexp`.
//!
//! Links the Go `cgo` oracle in `../go_oracle/oracle.go` when built with `--features go-oracle`.
//!
//! Run from `lib/go-regex/fuzz/`:
//!
//! ```text
//! GO_BIN=/opt/homebrew/bin/go RUSTFLAGS="-C passes=sancov-module -C llvm-args=-sanitizer-coverage-level=4 \
//!   -C llvm-args=-sanitizer-coverage-inline-8bit-counters -C llvm-args=-sanitizer-coverage-pc-table" \
//!   cargo +nightly-2026-04-11 run --release --target aarch64-apple-darwin --features go-oracle --bin diff_go -- -runs=500000
//! ```

#![no_main]

use std::ffi::c_char;
use std::slice;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Once};

use go_regex::{Error, ErrorKind, Regex};
use go_regex_fuzz::FuzzCase;
use libfuzzer_sys::fuzz_target;

extern "C" {
    fn go_regex_eval(
        pat_ptr: *const c_char, pat_len: i32, input_ptr: *const c_char, input_len: i32, repl_ptr: *const c_char,
        repl_len: i32, out_len: *mut i32,
    ) -> *mut c_char;
    fn go_regex_free(ptr: *mut c_char);
    fn atexit(cb: extern "C" fn()) -> i32;
}

static COMPARED: AtomicU64 = AtomicU64::new(0);
static SKIPPED_UNICODE17_PROP: AtomicU64 = AtomicU64::new(0);
static SKIPPED_UNICODE17_TEXT: AtomicU64 = AtomicU64::new(0);
static SKIPPED_SURROGATE_GAP: AtomicU64 = AtomicU64::new(0);
// Counts the compared cases whose `is_match` comparison was skipped. These cases also count in `COMPARED`.
static SKIPPED_IS_MATCH_NOT_WORD_BOUNDARY: AtomicU64 = AtomicU64::new(0);
static SKIPPED_RESOURCE_LIMIT: AtomicU64 = AtomicU64::new(0);
static REGISTER_STATS: Once = Once::new();

extern "C" fn print_final_stats() {
    print_stats("final");
}

fn print_stats(label: &str) {
    let compared = COMPARED.load(Ordering::Relaxed);
    let skipped_u17 = SKIPPED_UNICODE17_PROP.load(Ordering::Relaxed);
    let skipped_u17_text = SKIPPED_UNICODE17_TEXT.load(Ordering::Relaxed);
    let skipped_gap = SKIPPED_SURROGATE_GAP.load(Ordering::Relaxed);
    let skipped_is_match = SKIPPED_IS_MATCH_NOT_WORD_BOUNDARY.load(Ordering::Relaxed);
    let skipped_limit = SKIPPED_RESOURCE_LIMIT.load(Ordering::Relaxed);
    eprintln!(
        "diff_go [{label}]: compared={compared} skipped_unicode17_prop={skipped_u17} \
         skipped_unicode17_text={skipped_u17_text} skipped_surrogate_gap={skipped_gap} \
         skipped_is_match_not_word_boundary={skipped_is_match} \
         skipped_resource_limit={skipped_limit}"
    );
}

fn record_and_maybe_report(counter: &AtomicU64) {
    REGISTER_STATS.call_once(|| {
        // SAFETY: `print_final_stats` has `'static` lifetime and uses the `"C"` ABI.
        // It reads only static atomics and writes to stderr, so `atexit` invokes it safely at process exit.
        unsafe {
            atexit(print_final_stats);
        }
    });
    counter.fetch_add(1, Ordering::Relaxed);
    let total = COMPARED.load(Ordering::Relaxed)
        + SKIPPED_UNICODE17_PROP.load(Ordering::Relaxed)
        + SKIPPED_UNICODE17_TEXT.load(Ordering::Relaxed)
        + SKIPPED_SURROGATE_GAP.load(Ordering::Relaxed)
        + SKIPPED_RESOURCE_LIMIT.load(Ordering::Relaxed);
    if total.is_multiple_of(100_000) {
        print_stats("progress");
    }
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
    // SAFETY: `pattern`, `input`, and `replacement` are live UTF-8 slices whose byte lengths fit in `i32`.
    // `out_len` points to a valid, writable `i32` on the stack.
    // `go_regex_eval` reads only the supplied byte ranges and copies them before returning.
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
    // SAFETY: `ptr` is non-null and points to a C-heap buffer of `out_len` initialized bytes that `go_regex_eval`
    // allocates for this call. Nothing mutates or frees `ptr` before `go_regex_free` runs.
    let bytes = unsafe { slice::from_raw_parts(ptr.cast::<u8>(), usize::try_from(out_len).expect("out_len >= 0")) };
    let parsed = parse_go_eval(bytes);
    // SAFETY: `go_regex_eval` allocates `ptr` with `C.malloc` and transfers ownership to this caller.
    // `bytes` is no longer live, and this call frees `ptr` exactly once.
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

/// Returns true only when `go_regex` rejected an exact `\p{...}` / `\P{...}` token naming one of the four
/// Unicode 17.0 scripts present in Go 1.27+ but absent from `regex-syntax 0.8.12` (Unicode 16.0).
fn is_unicode_17_property_error(pattern: &str, err: &Error) -> bool {
    if err.kind() != ErrorKind::InvalidSyntax || err.message() != "invalid Go Unicode property" {
        return false;
    }
    let Some(token) = pattern.get(err.span()) else {
        return false;
    };
    let inner = token
        .strip_prefix(r"\p{")
        .or_else(|| token.strip_prefix(r"\P{"))
        .and_then(|rest| rest.strip_suffix('}'));
    let Some(raw) = inner else {
        return false;
    };
    let raw = raw.strip_prefix('^').unwrap_or(raw);
    let mut canonical = [0u8; 32];
    let mut len = 0usize;
    for byte in raw.bytes() {
        match byte {
            b'_' | b'-' | b' ' => continue,
            b if b.is_ascii_alphanumeric() => {
                if len == canonical.len() {
                    return false;
                }
                canonical[len] = b.to_ascii_lowercase();
                len += 1;
            }
            _ => return false,
        }
    }
    matches!(&canonical[..len], b"beriaerfe" | b"sidetic" | b"taiyo" | b"tolongsiki")
}

/// Matches the code points that `regex-syntax 0.8.12` (Unicode 16.0) leaves unassigned.
///
/// Go 1.27+ uses Unicode 17.0, which assigns some of these code points. Classes such as `\pL` and case folding can match
/// them in Go but not in `go_regex`.
static UNICODE_16_UNASSIGNED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Cn}").expect(r"`\p{Cn}` compiles"));

/// Returns true when `pattern` or `input` contains a code point that Unicode 16.0 leaves unassigned.
fn has_unicode_16_unassigned(pattern: &str, input: &str) -> bool {
    UNICODE_16_UNASSIGNED.is_match(pattern) || UNICODE_16_UNASSIGNED.is_match(input)
}

/// Returns true when `input` contains U+D7FF or U+E000, the code points on either side of the surrogate gap.
///
/// A bug in the `regex` crate makes a negated class that contains both, such as Go's `[^\x{D7FF}-\x{E000}]`, still
/// match them. Go correctly doesn't. Remove this skip when <https://github.com/rust-lang/regex/issues/1397> is fixed.
fn has_surrogate_gap_neighbor(input: &str) -> bool {
    input.contains(['\u{D7FF}', '\u{E000}'])
}

/// Returns true when `pattern` contains Go's `\B`.
///
/// `go_regex` emits Go's `\B` as `(?-u:\B)`. A bug in the `regex` crate makes `is_match` return false when an empty
/// `(?-u:\B)` match splits a multi-byte character before a real match ends, although `find` finds that match. Go
/// correctly reports a match. The bug doesn't affect matches, captures, or replacements, so only the `is_match`
/// comparison skips these patterns. Remove this skip when <https://github.com/rust-lang/regex/issues/1425> is fixed.
fn has_not_word_boundary(pattern: &str) -> bool {
    pattern.contains(r"\B")
}

/// Returns true only when `err` corresponds to a documented `Limits` boundary.
fn is_documented_resource_limit(err: &Error) -> bool {
    if err.kind() != ErrorKind::ResourceLimit {
        return false;
    }
    let msg = err.message();
    matches!(
        msg,
        "input pattern exceeds byte limit"
            | "emitted pattern exceeds byte limit"
            | "normalized pattern exceeds byte limit"
            | "AST node count exceeds limit"
            | "expression nesting depth exceeds limit"
            | "pattern nesting depth exceeds limit"
    ) || msg.contains("exceed the maximum number of nested parentheses/brackets")
        || msg.contains("Compiled regex exceeds size limit")
}

fuzz_target!(|case: FuzzCase| {
    let rust_res = Regex::new(&case.pattern);
    let go_res = eval_go(&case.pattern, &case.input, &case.replacement);

    match (rust_res, go_res) {
        (Err(err), GoEval::Err(_)) => {
            assert_ne!(
                err.kind(),
                ErrorKind::Internal,
                "internal translation error on invalid Go pattern {:?}: {err}",
                case.pattern
            );
            let span = err.span();
            assert!(span.start <= span.end && span.end <= case.pattern.len());
            assert!(case.pattern.is_char_boundary(span.start) && case.pattern.is_char_boundary(span.end));
            record_and_maybe_report(&COMPARED);
        }
        (Err(err), GoEval::Ok { .. }) => {
            if is_unicode_17_property_error(&case.pattern, &err) {
                record_and_maybe_report(&SKIPPED_UNICODE17_PROP);
                return;
            }
            if is_documented_resource_limit(&err) {
                record_and_maybe_report(&SKIPPED_RESOURCE_LIMIT);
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

            if has_unicode_16_unassigned(&case.pattern, &case.input) {
                record_and_maybe_report(&SKIPPED_UNICODE17_TEXT);
                return;
            }
            if has_surrogate_gap_neighbor(&case.input) {
                record_and_maybe_report(&SKIPPED_SURROGATE_GAP);
                return;
            }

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

            if has_not_word_boundary(&case.pattern) {
                SKIPPED_IS_MATCH_NOT_WORD_BOUNDARY.fetch_add(1, Ordering::Relaxed);
            } else {
                assert_eq!(
                    re.is_match(&case.input),
                    !go_matches.is_empty(),
                    "IS_MATCH MISMATCH for pattern={:?} input={:?}",
                    case.pattern,
                    case.input
                );
            }

            let rust_replaced = re.replace_all(&case.input, &case.replacement);
            assert_eq!(
                rust_replaced.as_ref(),
                go_replaced.as_str(),
                "REPLACE MISMATCH for pattern={:?} input={:?} replacement={:?}",
                case.pattern,
                case.input,
                case.replacement
            );

            record_and_maybe_report(&COMPARED);
        }
    }
});
