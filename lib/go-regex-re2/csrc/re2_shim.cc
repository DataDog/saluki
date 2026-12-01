#include <climits>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <exception>
#include <limits>
#include <map>
#include <memory>
#include <new>
#include <string>
#include <vector>

#include "absl/strings/string_view.h"
#include "re2/re2.h"

namespace {

constexpr int32_t kStatusOk = 0;
constexpr int32_t kStatusInvalidSyntax = 1;
constexpr int32_t kStatusResourceLimit = 2;
constexpr int32_t kStatusInternal = 3;

constexpr int32_t kMatchError = -1;
constexpr int32_t kMatchNo = 0;
constexpr int32_t kMatchYes = 1;

constexpr size_t kUnmatchedOffset = std::numeric_limits<size_t>::max();

// Allocates a NUL-terminated copy without constructing std::string so catch blocks inside noexcept functions cannot
// throw and call std::terminate.
char* duplicate_cstr(const char* data, size_t len, size_t* out_len) noexcept {
  if (out_len != nullptr) {
    *out_len = 0;
  }
  if (data == nullptr) {
    return nullptr;
  }
  char* buf = static_cast<char*>(std::malloc(len + 1));
  if (buf == nullptr) {
    return nullptr;
  }
  if (len > 0) {
    std::memcpy(buf, data, len);
  }
  buf[len] = '\0';
  if (out_len != nullptr) {
    *out_len = len;
  }
  return buf;
}

int32_t classify_error_code(re2::RE2::ErrorCode code) noexcept {
  switch (code) {
    case re2::RE2::NoError:
      return kStatusOk;
    case re2::RE2::ErrorPatternTooLarge:
      return kStatusResourceLimit;
    case re2::RE2::ErrorInternal:
      return kStatusInternal;
    case re2::RE2::ErrorBadEscape:
    case re2::RE2::ErrorBadCharClass:
    case re2::RE2::ErrorBadCharRange:
    case re2::RE2::ErrorMissingBracket:
    case re2::RE2::ErrorMissingParen:
    case re2::RE2::ErrorUnexpectedParen:
    case re2::RE2::ErrorTrailingBackslash:
    case re2::RE2::ErrorRepeatArgument:
    case re2::RE2::ErrorRepeatSize:
    case re2::RE2::ErrorRepeatOp:
    case re2::RE2::ErrorBadPerlOp:
    case re2::RE2::ErrorBadUTF8:
    case re2::RE2::ErrorBadNamedCapture:
      return kStatusInvalidSyntax;
  }
  return kStatusInternal;
}

}  // namespace

struct SalukiRe2 {
  re2::RE2 re;

  SalukiRe2(absl::string_view pattern, const re2::RE2::Options& options)
      : re(pattern, options) {}
};

extern "C" {

int32_t saluki_re2_compile(
    const char* pattern,
    size_t pattern_len,
    int64_t max_mem,
    SalukiRe2** out_handle,
    char** out_error,
    size_t* out_error_len) noexcept {
  if (out_handle != nullptr) {
    *out_handle = nullptr;
  }
  if (out_error != nullptr) {
    *out_error = nullptr;
  }
  if (out_error_len != nullptr) {
    *out_error_len = 0;
  }

  if (out_handle == nullptr) {
    return kStatusInternal;
  }

  try {
    re2::RE2::Options options;
    options.set_encoding(re2::RE2::Options::EncodingUTF8);
    options.set_posix_syntax(false);
    options.set_longest_match(false);
    options.set_perl_classes(true);
    options.set_word_boundary(true);
    options.set_one_line(false);
    options.set_log_errors(false);
    if (max_mem >= 0) {
      options.set_max_mem(max_mem);
    }

    const char* base = (pattern != nullptr && pattern_len > 0) ? pattern : "";
    auto handle = std::make_unique<SalukiRe2>(absl::string_view(base, pattern_len), options);
    if (!handle->re.ok()) {
      const int32_t status = classify_error_code(handle->re.error_code());
      if (out_error != nullptr) {
        const std::string& err = handle->re.error();
        *out_error = duplicate_cstr(err.data(), err.size(), out_error_len);
      }
      return status;
    }

    *out_handle = handle.release();
    return kStatusOk;
  } catch (const std::exception& ex) {
    if (out_error != nullptr) {
      const char* msg = ex.what();
      if (msg == nullptr) {
        static constexpr char kFallback[] = "C++ std::exception in RE2 compile";
        *out_error = duplicate_cstr(kFallback, sizeof(kFallback) - 1, out_error_len);
      } else {
        *out_error = duplicate_cstr(msg, std::strlen(msg), out_error_len);
      }
    }
    return kStatusInternal;
  } catch (...) {
    if (out_error != nullptr) {
      static constexpr char kFallback[] = "unknown C++ exception in RE2 compile";
      *out_error = duplicate_cstr(kFallback, sizeof(kFallback) - 1, out_error_len);
    }
    return kStatusInternal;
  }
}

void saluki_re2_free(SalukiRe2* handle) noexcept {
  delete handle;
}

void saluki_re2_string_free(char* ptr) noexcept {
  std::free(ptr);
}

int32_t saluki_re2_num_captures(const SalukiRe2* handle) noexcept {
  if (handle == nullptr) {
    return -1;
  }
  return handle->re.NumberOfCapturingGroups();
}

void saluki_re2_capture_names(
    const SalukiRe2* handle,
    void* ctx,
    void (*callback)(void* ctx, int32_t index, const char* name, size_t name_len)) noexcept {
  if (handle == nullptr || callback == nullptr) {
    return;
  }
  try {
    // Use CapturingGroupNames (index -> name) instead of NamedCapturingGroups (name -> index) so duplicate capture
    // group names stay intact for Go's first-participating-group expansion rule.
    const std::map<int, std::string>& names = handle->re.CapturingGroupNames();
    for (const auto& entry : names) {
      callback(ctx, static_cast<int32_t>(entry.first), entry.second.data(), entry.second.size());
    }
  } catch (...) {
    // Do not unwind across the FFI boundary.
  }
}

int32_t saluki_re2_is_match(
    const SalukiRe2* handle,
    const char* text,
    size_t text_len) noexcept {
  if (handle == nullptr) {
    return kMatchError;
  }
  try {
    const char* base = (text != nullptr && text_len > 0) ? text : "";
    const bool matched = handle->re.Match(
        absl::string_view(base, text_len),
        0,
        text_len,
        re2::RE2::UNANCHORED,
        nullptr,
        0);
    return matched ? kMatchYes : kMatchNo;
  } catch (...) {
    return kMatchError;
  }
}

int32_t saluki_re2_match_offsets(
    const SalukiRe2* handle,
    const char* text,
    size_t text_len,
    size_t start_pos,
    size_t* starts,
    size_t* ends,
    size_t nsubmatch) noexcept {
  if (handle == nullptr || start_pos > text_len) {
    return kMatchError;
  }
  if (nsubmatch > static_cast<size_t>(INT_MAX)) {
    return kMatchError;
  }
  if (nsubmatch > 0 && (starts == nullptr || ends == nullptr)) {
    return kMatchError;
  }

  try {
    // Always point at a real non-null buffer even for empty haystacks so RE2 distinguishes a matched empty submatch
    // (data() == base) from an unmatched optional group (data() == nullptr), and avoids pointer arithmetic on a
    // dangling Rust empty-slice pointer.
    const char* base = (text != nullptr && text_len > 0) ? text : "";
    const absl::string_view input(base, text_len);

    if (nsubmatch == 0) {
      return handle->re.Match(input, start_pos, text_len, re2::RE2::UNANCHORED, nullptr, 0)
                 ? kMatchYes
                 : kMatchNo;
    }

    constexpr size_t kStackSlots = 16;
    absl::string_view stack_slots[kStackSlots];
    std::vector<absl::string_view> heap_slots;
    absl::string_view* slots = stack_slots;
    if (nsubmatch > kStackSlots) {
      heap_slots.resize(nsubmatch);
      slots = heap_slots.data();
    }

    const bool matched = handle->re.Match(
        input,
        start_pos,
        text_len,
        re2::RE2::UNANCHORED,
        slots,
        static_cast<int>(nsubmatch));
    if (!matched) {
      return kMatchNo;
    }

    for (size_t i = 0; i < nsubmatch; ++i) {
      if (slots[i].data() == nullptr) {
        starts[i] = kUnmatchedOffset;
        ends[i] = kUnmatchedOffset;
      } else {
        const size_t start = static_cast<size_t>(slots[i].data() - base);
        starts[i] = start;
        ends[i] = start + slots[i].size();
      }
    }
    return kMatchYes;
  } catch (...) {
    return kMatchError;
  }
}

}  // extern "C"
