# C++ RE2 (`lib/go-regex-re2`) vs. Pure-Rust (`lib/go-regex`) Comparison Notes

This document records the build, packaging, licensing, cross-platform, binary-size, and Go-parity findings from implementing `lib/go-regex-re2` and wiring it into `agent-data-plane`'s `logs_processing_rules` transform and config-time validation.

## Packaging options

Three options exist for linking C++ `google/re2` into Rust:

1. **Crates.io `re2` (`0.0.11`) / `re2-sys` (`0.0.9`) — rejected.** `re2-sys` pulls `spack-rs`, `tokio 1.33`, and `bindgen 0.71` in `build.rs` to bootstrap Spack at build time. That breaks offline and hermetic builds and does not work with Saluki's Linux crosstool-NG, Windows, or AIX toolchains.
2. **Vendoring `google/re2` and `abseil-cpp` in git — rejected for this comparison branch.** Modern RE2 (post-`2023-06-01`, currently `2025-11-05`) requires C++17 and Abseil (~25 MB across >1,000 source files) plus a CMake superbuild. Vendoring the last pre-Abseil release (`2023-03-01`) would test an unmaintained snapshot rather than current RE2.
3. **Thin C++17 `extern "C"` shim (`cc::Build`) linked to system `re2` via `pkg-config` — selected.**
   - Reuses `cc` and `pkg-config` already in `Cargo.lock` (zero new third-party crates added).
   - Supports `RE2_INCLUDE_DIR`, `RE2_LIB_DIR`, `RE2_LIBS`, and `RE2_STATIC` overrides.
   - Declares `links = "re2"` in `lib/go-regex-re2/Cargo.toml` so Cargo enforces single linkage and `ci/tooling/check-aix-cross.sh` overrides the build script for AIX `cargo check`.
   - **CI/Docker gap**: Saluki's Docker and CI build images do not currently install `libre2-dev` or `abseil-cpp`. Adopting `lib/go-regex-re2` in production requires provisioning C++17 RE2 and Abseil across every build image and target.

## Licensing

- `google/re2`: BSD-3-Clause (allowed by `deny.toml`).
- `abseil-cpp`: Apache-2.0 (allowed by `deny.toml`).
- Go `regexp.Regexp.Expand` semantics in `src/replace.rs`: BSD-3-Clause.
- `lib/go-regex-re2/NOTICE` carries full license attributions. Bundling or statically linking RE2 and Abseil in shipped release artifacts also requires updating root `NOTICE` and `LICENSE-3rdparty.csv`.

## Cross-platform and static-build impact

- **First C++17 dependency in `agent-data-plane`**: Adds a C++ standard library dependency (`libc++` on macOS, `libstdc++` on Linux/AIX, MSVC C++ runtime on Windows).
- **Linux glibc floor**: `docker/scripts/agent-data-plane/build/20-check-glibc-floor.sh` enforces glibc `2.17` on `x86_64` and `2.23` on `aarch64`. Production Linux builds must compile RE2 and Abseil with the crosstool-NG `g++` toolchain and link `libstdc++` without introducing newer glibc symbols.
- **Static musl, Windows MSVC, and AIX**: Every target requires per-target C++17 builds of both RE2 and Abseil. `ci/tooling/check-aix-cross.sh` overrides `links = "re2"` so host `cargo check --target powerpc64-ibm-aix` does not probe host `pkg-config`, but downstream native AIX builds still require AIX-built `libre2` and Abseil.
- **macOS Homebrew**: Homebrew `abseil` installs shared libraries only (zero `.a` static archives; 192 `.dylib` files, 8.2 MB), so static linking on macOS requires building Abseil from source.

## Measured macOS release footprint

Measured on commit `2dab64c5f4` (`lib/go-regex-re2`):

- **Target**: `aarch64-apple-darwin`
- **Profile**: `release` (`cargo build --release -p agent-data-plane`)
- **System libraries**: Homebrew `re2` `2025-11-05_2` (`pkg-config` `11.0.0`) and `abseil` `20260817.0`
- **Unstripped binary** (`stat -f '%z' target/release/agent-data-plane`): `41,351,184` bytes (39.44 MiB)
- **Stripped binary** (`strip -o /tmp/adp-re2-stripped target/release/agent-data-plane`): `29,212,704` bytes (27.86 MiB)
- **Mach-O sections** (`size target/release/agent-data-plane`): `__TEXT` `27,099,136` bytes (25.84 MiB), `__DATA` `81,920` bytes
- **C++ shim archive** (`libsaluki_re2_shim.a`, release): `185,272` bytes (180.9 KiB)
- **Dynamic linkage** (`otool -L target/release/agent-data-plane`): `71` shared libraries total:
  - `libre2.11.0.0.dylib`: `496,192` bytes (484.6 KiB); static `libre2.a` is `650,184` bytes (634.9 KiB)
  - `65` `libabsl_*.2608.0.0.dylib` libraries totaling `4,041,664` bytes (3.85 MiB)
  - `/usr/lib/libc++.1.dylib` plus 4 baseline macOS system libraries (`Security`, `CoreFoundation`, `libiconv.2`, `libSystem.B`)

**Caveat**: No same-profile baseline (`main`) or pure-Rust `lib/go-regex` release binary was built or measured in this worktree. These numbers measure the `go-regex-re2` release artifact and RE2/Abseil library footprint directly rather than a before/after size delta.

## Empirical Go `regexp` parity

Running all six Go and regression test suites ported from `lib/go-regex` alongside the 26 Go-recorded oracle fixtures (`cargo test -p go-regex-re2`: **35 tests total** — 11 unit tests, 7 `dialect`, 1 `go_re2_exhaustive`, 2 `go_re2_search`, 4 `go_regexp`, 2 `go_syntax`, 2 `oracle`, 6 `regressions`) produced **zero wrapper bugs** and surfaced the exact upstream C++ RE2 (`2025-11-05` without ICU) vs. Go `regexp` divergences below:

- **Suite coverage summary**:
  - `tests/go_re2_exhaustive.rs` (`fixtures/re2-exhaustive.txt.zst`): **95,912** regexps and **10,411,328** full + partial Perl leftmost-first checks run in ~7s in debug mode (**10,405,936** Go-equivalent checks pass bit-for-bit with zero failures; across the **2,696** non-ASCII `\B` rows / **5,392** checks skipped by Go's `exec_test.go`, **5,055** match bit-for-bit and **337** return `MatchErrorKind::NonCharBoundary` on intra-UTF-8 RE2 byte offsets verified against the fixture spans; **11,100** `\C` regexps are skipped to match Go's harness, with **0** invalid UTF-8 regexps/inputs).
  - `tests/go_re2_search.rs` (`fixtures/re2-search.txt`): all **1,808** non-`\C` rows (**3,616** Perl leftmost-first full and partial `is_match` / `captures` checks, including the 4 non-ASCII `\B` rows 2314, 2317, 2320, 2323) pass; **80** `\C` rows are excluded to match Go's `exec_test.go` harness. A dedicated test pins the real `\B` divergence on `"aé"` noted below.
  - `tests/go_regexp.rs`: all 4 tests pass identically to Go (`goodRe`/`badRe`, `findTests`, `replaceTests`, `example_test.go`, `subexpCases`, `TestParseAndCompile`, `TestProgramTooLongForBacktrack`).
  - `tests/dialect.rs` & `tests/regressions.rs`: all 7 customer-corpus categories, all 30 rejected Rust-only/invalid patterns, all 28 Go replacement-template cases, advanced dialect constructs (zero-count capture slots including nested repetition/concat/alternation captures, digit/duplicate names, surrogate escapes, separated quantifiers, ungreedy flag transitions, trailing `\Q`, leading-zero repeat `a{1,02}`), all separated-repeat chains, malformed inputs, and `validate_multiline_pattern` pass (except the upstream deltas noted below).
  - `tests/oracle.rs`: **25/26** Go-recorded oracle fixtures (`fixture-0` through `fixture-24`) match Go bit-for-bit on `subexp_names`, `is_match`, `captures_iter`, and `replace_all`.
- **Unrewritten upstream C++ RE2 (without ICU) vs. Go `regexp` deltas**:
  - **Unicode property names & synthetic Go properties** (`oracle.rs`, `dialect.rs`, `go_syntax.rs`, `regressions.rs`): RE2 without ICU does exact case-sensitive lookup over short category codes and TitleCase script names only. It rejects:
    - Go 1.25+ lowercase/loose Unicode property names: `\p{greek}` (`fixture-25`, `dialect.rs`), `\p{upper case-let ter}`, `\p{__upper case-let ter}`, `(?i)\p{ascii}` (RE2 accepts `\p{Greek}`, `\p{Lu}`, and POSIX `[[:ascii:]]`).
    - Long Unicode category aliases: `\p{Uppercase_Letter}`, `\p{^Surrogate}`, `\P{^Surrogate}` (RE2 accepts short codes `\p{Lu}`, `\p{^Cs}`, `\P{^Cs}`).
    - Go's synthetic `\p{ASCII}` and `\p{Assigned}` / `\p{^Assigned}` properties (RE2 accepts POSIX `[[:ascii:]]` and `\p{Any}` / `\p{^Any}`, and also omits `\p{Cn}`).
  - **Overflowing repetition bounds** (`oracle.rs`, `go_syntax.rs`): RE2's `ParseInteger` stops at `1_000_000_000` (9 digits max) — `a{999999999}` parses as an integer and fails RE2's repeat bound with `InvalidSyntax`, whereas counts `>= 1_000_000_000` (such as `a{1000000000}`, `a{99999999999}`, `x{9876543210}`, `x{1,9876543210}`) overflow `ParseInteger` and `ParseRepeat` falls back to matching the clause as literal text. Go rejects all of them with `InvalidSyntax`. Valid in-range counts `> 1000` (`x{1001}`, `a{100000}`, `a{100000,}`, nested `((...x{2}...){2})`) are rejected by RE2 with `InvalidSyntax`, matching Go.
  - **No fixed AST nesting depth cap** (`go_syntax.rs`, `dialect.rs`): Go enforces `maxHeight = 1000` (`ErrNestingDepth`), whereas C++ RE2 parses iteratively on the heap without a fixed nesting depth limit. In `go-regex-re2`, `Limits::input_bytes` (default 1 MiB) is a wrapper pre-parse check, while RE2's `max_mem` (default 8 MiB) is applied during program compilation and DFA execution after parsing. As a result, RE2 compiles `1000` nested `(...)`, `1000` nested `(?:...)*`, `1000` nested `(...(?i)a...)`, and long separated repetition chains cleanly without rejecting on nesting depth, while still rejecting memory-heavy patterns (`((xx?){1000}){1000}`, `(xx?){1000}` x 1000, `\pL` x 27000) with `ResourceLimit`.
  - **`\B` on non-ASCII UTF-8 strings** (`go_re2_search.rs`): C++ RE2 evaluates `\B` at byte offsets inside multibyte UTF-8 sequences, whereas Go evaluates `\B` only on Unicode scalar boundaries. On `"aé"` (`a` at byte 0, `é` at bytes `1..3`), Go's `\B` matches `[3, 3)`, whereas native RE2 matches `[2, 2)` mid-character, causing `go-regex-re2` offset-returning APIs (`find`, `captures`, `replace_all`) to return `MatchErrorKind::NonCharBoundary` (and `logs_processing_rules` to fail closed by dropping the log).
  - **`\C` single-byte escape** (`oracle.rs`, `src/lib.rs`): RE2 accepts `\C` whereas Go rejects it. `lib/go-regex-re2` validates UTF-8 character boundaries on returned offsets and returns `MatchErrorKind::NonCharBoundary` on offset-returning APIs; `logs_processing_rules` fails closed by dropping the affected log.
  - **Wrapper API differences vs. `lib/go-regex`** (`dialect.rs`): RE2 returns string error messages without byte spans and exposes post-parse `max_mem` (paired with the wrapper's pre-parse `input_bytes` limit) rather than `lib/go-regex`'s parser-internal `emitted_bytes` / `ast_nodes` / `nesting` / `compiled_bytes` caps.
  - **`GlobalReplace` templates**: RE2 uses `\1` backreferences rather than Go's `$name`/`$1`/`${name}`/`$$`, so `lib/go-regex-re2` implements Go's `Regexp.Expand` in `src/replace.rs` over RE2 submatch byte offsets.
