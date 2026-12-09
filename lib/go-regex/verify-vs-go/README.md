# Go `regexp` vs. `lib/go-regex` Exhaustive Verification Suite

This self-contained directory targets the unmodified `lib/go-regex` crate (PR #3684, `2671943d`) and compares it directly against the installed Go toolchain's `regexp` package (`go1.27.3`, Unicode 17.0.0) without modifying `lib/go-regex/src/` or the root Cargo workspace.

## Running

```bash
lib/go-regex/verify-vs-go/run.py
```
Requires `cargo`, `go`, `python3`, and `z3` (automatically invoked via `nix shell nixpkgs#z3` if `z3` is not on `PATH`; `llvm-cov`/`llvm-profdata` fall back to `nix shell nixpkgs#llvmPackages_21.llvm`).

## Exhaustive Strategy (Zero Arbitrary `limit=` Caps)

- **Lane A — Pure-ASCII Exhaustive Domains (~79.2M real Go vs. `lib/go-regex` executions + LLVM coverage):**
  - All 128 ASCII bytes (×4) + all 14 POSIX classes (×4) + all 512 octals (×2) + all 256 hex escapes (×2) (**2,104** patterns).
  - Complete `base_flag(5) × atom(5) × q1(7) × sep(5) × q2(5)` Cartesian product (**4,250** patterns).
  - Complete bounded compositions over the 24-atom canonical Go syntax basis (**1,668** patterns).
  - Complete replacement templates of length `1..=3` × 4 capture tables (**5,584** cases).
  - **24-core in-process Rust + Go cgo (`mass-diff`):** 100% of all 1–3 byte ASCII regexes (`128 + 128² + 128³ = 2,113,664`), 100% of all 4-byte 64-char ASCII syntax strings (`64⁴ = 16,777,216`), 100% of all 5-byte 32-char regex-meta strings (`32⁵ = 33,554,432`), 100% of all 6-byte 16-char core-syntax strings (`16⁶ = 16,777,216`), and `10,000,000` deeper pure-ASCII token+replacement patterns against a rich ASCII+UTF-8 haystack.
- **Lane B — Z3 `QF_BV` `replace_all` Scalar Exhaustion:** all **1,112,064** Unicode scalars (`0x00..0x10FFFF`) with 100% native binary replay of all diverging scalars on pure-ASCII `(\d)` / `"7"`.
- **Lane C — 2-Way Symbolic Equivalence:** all **212** Go categories/scripts × all 4 polarity/case-fold forms (`\p`, `\P`, `(?i)\p`, `(?i)\P`) + all **1,482** Go `SimpleFold` orbits (**2,330** patterns) over all infinite UTF-8 strings with native replay.
- **Lane D — Surrogates, Repeated Unicode Properties (`\p{X}{1000}`), & Binary-Searched Compile-Limit Thresholds (<250 nesting):** all **2,048** UTF-16 surrogates × 3 forms (**6,144** real executions), all **212** categories/scripts × `{\p{X}{1000}, \P{X}{1000}}` (**424** real compiles), and exact binary-searched pure-ASCII compile-limit divergence thresholds across 9 families.
- **Lane E — `validate_multiline_pattern`:** compares Go `Compile(pat) + Compile("^" + pat)` (Datadog Agent `multi_line` rule validation) against `lib/go-regex::validate_multiline_pattern(pat)` and anchored `^pat` matching across all 2,048 surrogates (×2), all 212 properties (×4), and pure-ASCII limit boundaries.
- **Lane F — `Regex::subexp_index`:** compares Go `SubexpIndex(name)` against `lib/go-regex::Regex::subexp_index(name)` across all 128 ASCII single-char names, duplicate names, digit-leading names, leading-zero names, and empty/absent names.
- **Lane G — `GoReplacement::new` Public API:** compares Go `ReplaceAllString` against `re.as_regex().replace_all(input, GoReplacement::new(template))` across single-named controls, pure-ASCII duplicate capture names, pure-ASCII digit-leading/leading-zero capture names, and all 4,654 Unicode 17.0 `isNameChar` scalars.
