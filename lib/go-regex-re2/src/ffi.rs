//! Safe Rust wrapper around the C++17 RE2 shim.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::slice;

use crate::{Error, ErrorKind, MatchError, MatchErrorKind};

const STATUS_OK: i32 = 0;
const STATUS_INVALID_SYNTAX: i32 = 1;
const STATUS_RESOURCE_LIMIT: i32 = 2;

const MATCH_NO: i32 = 0;
const MATCH_YES: i32 = 1;

/// Sentinel offset returned by the C++ shim for unmatched optional capture groups.
pub(crate) const UNMATCHED_OFFSET: usize = usize::MAX;

#[repr(C)]
struct SalukiRe2 {
    _private: [u8; 0],
}

type CaptureNameCallback = extern "C" fn(ctx: *mut c_void, index: i32, name: *const u8, name_len: usize);

extern "C" {
    fn saluki_re2_compile(
        pattern: *const u8, pattern_len: usize, max_mem: i64, out_handle: *mut *mut SalukiRe2, out_error: *mut *mut u8,
        out_error_len: *mut usize,
    ) -> i32;
    fn saluki_re2_free(handle: *mut SalukiRe2);
    fn saluki_re2_string_free(ptr: *mut u8);
    fn saluki_re2_num_captures(handle: *const SalukiRe2) -> i32;
    fn saluki_re2_capture_names(handle: *const SalukiRe2, ctx: *mut c_void, callback: CaptureNameCallback);
    fn saluki_re2_is_match(handle: *const SalukiRe2, text: *const u8, text_len: usize) -> i32;
    fn saluki_re2_match_offsets(
        handle: *const SalukiRe2, text: *const u8, text_len: usize, start_pos: usize, starts: *mut usize,
        ends: *mut usize, nsubmatch: usize,
    ) -> i32;
}

/// Owned handle to a compiled `re2::RE2` instance.
pub(crate) struct Re2Handle {
    ptr: NonNull<SalukiRe2>,
}

// SAFETY: `re2::RE2` is thread-safe and logically immutable after construction.
unsafe impl Send for Re2Handle {}
// SAFETY: `re2::RE2` supports concurrent read-only matching calls from multiple threads.
unsafe impl Sync for Re2Handle {}

impl Drop for Re2Handle {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was allocated by `saluki_re2_compile` and is uniquely owned by this handle.
        unsafe {
            saluki_re2_free(self.ptr.as_ptr());
        }
    }
}

struct ErrorStringGuard(*mut u8);

impl Drop for ErrorStringGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: The pointer was allocated by `std::malloc` inside `saluki_re2_compile`.
            unsafe {
                saluki_re2_string_free(self.0);
            }
        }
    }
}

impl Re2Handle {
    /// Compiles `pattern` with Go-compatible RE2 options and the given `max_mem` budget.
    pub(crate) fn compile(pattern: &str, max_mem: usize) -> Result<Self, Error> {
        let max_mem = i64::try_from(max_mem).unwrap_or(i64::MAX);
        let mut raw_handle: *mut SalukiRe2 = ptr::null_mut();
        let mut raw_error: *mut u8 = ptr::null_mut();
        let mut raw_error_len: usize = 0;

        // SAFETY: `pattern` provides a valid pointer/length pair, and all out-pointers are valid stack addresses.
        let status = unsafe {
            saluki_re2_compile(
                pattern.as_ptr(),
                pattern.len(),
                max_mem,
                &mut raw_handle,
                &mut raw_error,
                &mut raw_error_len,
            )
        };
        let _error_guard = ErrorStringGuard(raw_error);

        if status == STATUS_OK {
            if let Some(ptr) = NonNull::new(raw_handle) {
                return Ok(Self { ptr });
            }
            return Err(Error::new(
                ErrorKind::Internal,
                "RE2 compile returned success with a null handle",
            ));
        }

        let message = if !raw_error.is_null() && raw_error_len > 0 {
            // SAFETY: `raw_error` points to `raw_error_len` initialized bytes until `_error_guard` drops.
            let bytes = unsafe { slice::from_raw_parts(raw_error, raw_error_len) };
            String::from_utf8_lossy(bytes).into_owned()
        } else {
            "RE2 failed to compile pattern".to_string()
        };

        let kind = match status {
            STATUS_INVALID_SYNTAX => ErrorKind::InvalidSyntax,
            STATUS_RESOURCE_LIMIT => ErrorKind::ResourceLimit,
            _ => ErrorKind::Internal,
        };

        Err(Error::new(kind, message))
    }

    /// Returns the number of parenthesized capture groups, excluding group 0.
    pub(crate) fn num_captures(&self) -> usize {
        // SAFETY: `self.ptr` is a live compiled `SalukiRe2` handle.
        let count = unsafe { saluki_re2_num_captures(self.ptr.as_ptr()) };
        usize::try_from(count).unwrap_or(0)
    }

    /// Returns the subexpression name table indexed by group number (index 0 is always `""`).
    pub(crate) fn subexp_names(&self) -> Box<[String]> {
        let mut names = vec![String::new(); self.num_captures() + 1].into_boxed_slice();

        extern "C" fn collect_name(ctx: *mut c_void, index: i32, name: *const u8, name_len: usize) {
            if ctx.is_null() || name.is_null() || index <= 0 {
                return;
            }
            // SAFETY: `ctx` points to `names` for the duration of `saluki_re2_capture_names`, and `name` points to
            // `name_len` valid bytes from RE2's `CapturingGroupNames` map.
            let names = unsafe { &mut *(ctx as *mut Box<[String]>) };
            let bytes = unsafe { slice::from_raw_parts(name, name_len) };
            if let Ok(idx) = usize::try_from(index) {
                if let Some(slot) = names.get_mut(idx) {
                    if let Ok(text) = simdutf8::basic::from_utf8(bytes) {
                        *slot = text.to_string();
                    }
                }
            }
        }

        // SAFETY: `self.ptr` is valid and `names` outlives the synchronous callback invocation.
        unsafe {
            saluki_re2_capture_names(
                self.ptr.as_ptr(),
                ptr::from_mut(&mut names).cast::<c_void>(),
                collect_name,
            );
        }

        names
    }

    /// Returns `Ok(true)` if `haystack` matches anywhere, `Ok(false)` on no match, or `Err` on a native FFI error.
    pub(crate) fn is_match(&self, haystack: &str) -> Result<bool, MatchError> {
        // SAFETY: `self.ptr` is valid and `haystack` provides a valid pointer/length pair.
        match unsafe { saluki_re2_is_match(self.ptr.as_ptr(), haystack.as_ptr(), haystack.len()) } {
            MATCH_YES => Ok(true),
            MATCH_NO => Ok(false),
            _ => Err(MatchError::new(MatchErrorKind::NativeError)),
        }
    }

    /// Finds the leftmost-first match starting at or after `start_pos`, writing UTF-8-validated byte offsets into
    /// `starts` and `ends`.
    ///
    /// Both slices must have the same length. Unmatched optional groups receive [`UNMATCHED_OFFSET`]. Returns
    /// `Err(`[`MatchErrorKind::NonCharBoundary`]`)` if RE2 (for example via `\C`) produces offsets that split a
    /// multibyte UTF-8 scalar value.
    pub(crate) fn match_offsets(
        &self, haystack: &str, start_pos: usize, starts: &mut [usize], ends: &mut [usize],
    ) -> Result<bool, MatchError> {
        debug_assert_eq!(starts.len(), ends.len());
        let nsubmatch = starts.len().min(ends.len());
        // SAFETY: `self.ptr` is valid, `haystack` is valid for `haystack.len()` bytes, and `starts`/`ends` each hold
        // at least `nsubmatch` writable elements.
        let status = unsafe {
            saluki_re2_match_offsets(
                self.ptr.as_ptr(),
                haystack.as_ptr(),
                haystack.len(),
                start_pos,
                starts.as_mut_ptr(),
                ends.as_mut_ptr(),
                nsubmatch,
            )
        };

        match status {
            MATCH_NO => Ok(false),
            MATCH_YES => {
                for (&start, &end) in starts[..nsubmatch].iter().zip(ends[..nsubmatch].iter()) {
                    if start == UNMATCHED_OFFSET && end == UNMATCHED_OFFSET {
                        continue;
                    }
                    if start > end
                        || end > haystack.len()
                        || !haystack.is_char_boundary(start)
                        || !haystack.is_char_boundary(end)
                    {
                        return Err(MatchError::new(MatchErrorKind::NonCharBoundary));
                    }
                }
                Ok(true)
            }
            _ => Err(MatchError::new(MatchErrorKind::NativeError)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_error_status_is_distinguished_from_no_match() {
        let handle = Re2Handle::compile("a", 8 << 20).expect("pattern should compile");

        // Passing start_pos past haystack.len() exercises the C++ shim's kMatchError (-1) return path.
        let mut starts = [UNMATCHED_OFFSET; 1];
        let mut ends = [UNMATCHED_OFFSET; 1];
        let err = handle
            .match_offsets("abc", 10, &mut starts, &mut ends)
            .expect_err("out-of-bounds start_pos must return NativeError, not Ok(false)");
        assert_eq!(err.kind(), MatchErrorKind::NativeError);

        // Passing a null handle to saluki_re2_is_match returns kMatchError (-1).
        // SAFETY: saluki_re2_is_match explicitly checks for null handles before dereferencing.
        let status = unsafe { saluki_re2_is_match(ptr::null(), b"abc".as_ptr(), 3) };
        assert_eq!(status, -1);
    }
}
