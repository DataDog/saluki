//! Standalone coverage-guided fuzz target for `go-regex` (requires no Go toolchain).
//!
//! Exercises `Regex::new`, `is_match`, `find_iter`, `captures_iter`, `replace_all`, and `GoReplacement`,
//! asserting no panics, valid UTF-8 error spans, and bounded execution.
//!
//! Run from `lib/go-regex/fuzz/`:
//!
//! ```text
//! cargo +nightly-2026-04-11 fuzz run compile_and_match
//! ```

#![no_main]

use go_regex::{GoReplacement, Regex};
use go_regex_fuzz::FuzzCase;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|case: FuzzCase| {
    match Regex::new(&case.pattern) {
        Ok(re) => {
            let _ = re.is_match(&case.input);
            let _ = re.find_iter(&case.input).count();
            for caps in re.captures_iter(&case.input) {
                let _ = caps.get(0);
            }
            let _ = re.replace_all(&case.input, &case.replacement);
            let _ = re
                .as_regex()
                .replace_all(&case.input, GoReplacement::new(&case.replacement));
        }
        Err(err) => {
            if let Some(span) = err.span() {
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
    }
});
