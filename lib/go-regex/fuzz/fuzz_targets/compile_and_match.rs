//! Standalone coverage-guided fuzz target for `go-regex` (requires no Go toolchain).
//!
//! Exercises `Regex::new`, `is_match`, `find_iter`, `captures_iter`, and `replace_all`,
//! asserting no panics, valid UTF-8 error spans, and bounded execution.
//!
//! Run from `lib/go-regex/fuzz/`:
//!
//! ```text
//! cargo +nightly-2026-04-11 fuzz run compile_and_match
//! ```

#![no_main]

use std::borrow::Cow;

use go_regex::{ErrorKind, Regex};
use go_regex_fuzz::{has_not_word_boundary, FuzzCase};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|case: FuzzCase| {
    match Regex::new(&case.pattern) {
        Ok(re) => {
            let find_count = re.find_iter(&case.input).count();
            if !has_not_word_boundary(&case.pattern) {
                assert_eq!(
                    re.is_match(&case.input),
                    find_count > 0,
                    "is_match/find_iter mismatch for pattern={:?} input={:?}",
                    case.pattern,
                    case.input
                );
            }

            let mut cap_count = 0usize;
            for caps in re.captures_iter(&case.input) {
                assert!(
                    caps.get(0).is_some(),
                    "captures_iter yielded match without group 0 for pattern={:?} input={:?}",
                    case.pattern,
                    case.input
                );
                cap_count += 1;
            }
            assert_eq!(
                find_count, cap_count,
                "find_iter/captures_iter count mismatch for pattern={:?} input={:?}",
                case.pattern, case.input
            );

            let replaced = re.replace_all(&case.input, &case.replacement);
            if find_count == 0 {
                assert!(
                    matches!(replaced, Cow::Borrowed(_)),
                    "replace_all allocated on non-matching input for pattern={:?} input={:?}",
                    case.pattern,
                    case.input
                );
            }
        }
        Err(err) => {
            assert_ne!(
                err.kind(),
                ErrorKind::Internal,
                "internal translation error for pattern {:?}: {err}",
                case.pattern
            );
            let span = err.span();
            assert!(
                span.start <= span.end && span.end <= case.pattern.len(),
                "span {span:?} out of bounds for pattern {:?}",
                case.pattern
            );
            assert!(
                case.pattern.is_char_boundary(span.start) && case.pattern.is_char_boundary(span.end),
                "span {span:?} not on UTF-8 char boundaries for pattern {:?}",
                case.pattern
            );
        }
    }
});
