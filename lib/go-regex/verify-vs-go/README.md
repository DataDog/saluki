# Go `regexp` vs. `lib/go-regex` Independent Cross-Check

This standalone directory compares the direct rune-bytecode `lib/go-regex` crate (`path = "../.."`) with Go's
`regexp` package. It is ported from the `go-regex-diff-demo` harness and is independent of `verify/diff-verify` and
`verify/symbolic-equiv`: it has its own Go probe, Go program dumper, product-DFA search, and cgo mass differential.
It does not modify `lib/go-regex/src/` or the root Cargo workspace.

## Running

```bash
lib/go-regex/verify-vs-go/run.py           # full suite, including multi-hour mass-diff
lib/go-regex/verify-vs-go/run.py --quick   # every lane except mass-diff execution (alias: --no-mass-diff)
GO_REGEX_GO_VERSION=1.27.3 lib/go-regex/verify-vs-go/run.py --quick
```

Every Go build (`probe/*.go`, `symbolic/go-prog-dump`, and the `mass-diff` cgo archive built by `mass-diff/build.rs`)
uses `GOWORK=off GOTOOLCHAIN="go${GO_REGEX_GO_VERSION:-1.26.11}"`, never the ambient `PATH` toolchain. The default
`1.26.11` matches the Core Agent. The runner exits if the Go oracle reports another version. Quick mode still builds
`mass-diff`; it only skips running it.

Requires `cargo`, `go` (able to download the pinned toolchain), `python3`, and `z3` (`$Z3`, then `z3` on `PATH`, then
`nix shell nixpkgs#z3`). `llvm-cov`/`llvm-profdata` come from the Rust sysroot or fall back to
`nix shell nixpkgs#llvmPackages_21.llvm`.

## Lanes

- **A — pure-ASCII domains:** all 128 ASCII bytes, POSIX classes, octal and hex escapes; a complete flag/atom/quantifier
  product; bounded compositions over a 24-atom basis; replacement templates of length 1..3. Each compares compile
  admission, `is_match`, `find`, `find_iter`, `captures`, `captures_iter`, `subexp_names`, `num_subexp`, and
  `replace_all`, then runs the symbolic product DFA plus bounded capture replay. Without `--quick`, `mass-diff` adds
  all 1..3-byte ASCII regexes, 64⁴, 32⁵, and 16⁶ syntax strings, and 10,000,000 token patterns through an in-process
  cgo Go oracle.
- **B — `$name` scalar exhaustion:** Z3 `QF_BV` over all 1,112,064 scalars. The Rust name ranges are measured through
  the linked public `replace_all_with`, not a mirrored table. Every candidate is replayed natively.
- **C — Unicode properties and SimpleFold:** every Go category and script in four forms plus every fold orbit, proven
  equal over all UTF-8 strings by the product DFA or confirmed by native replay.
- **D — surrogates and limits:** D1 runs 2,048 surrogates × 3 forms; D2 checks `\p{X}{1000}` admission; D3
  binary-searches nine pure-ASCII compile-limit cliffs; D3b checks `(?:^ x N){1000}` and `(?:\b x N){1000}` at
  N = 3354, 3355, and 3356.
- **E — Agent `multi_line` caller pattern:** Go `Compile(pat)` + `Compile("^" + pat)` vs. `Regex::new(pat)` +
  `Regex::new("^" + pat)` and the anchored match.
- **F — `Regex::subexp_index`:** compared against Go `SubexpIndex`.
- **G — `Regex::replace_all_with(GoReplacement::new)`:** compared against Go `ReplaceAllString`.

The symbolic verifier imports the crate's private compiler sources with `#[path]`, as `verify/symbolic-equiv` does.
It projects the native rune program into its own product-DFA model. Native replay confirms every witness;
`MODEL_DRIFT` means the model and native behavior disagree. Patterns are framed as JSON lines, so empty, CR, LF, and
tab patterns are checked too. `MODEL_ERR` and `BUDGET` rows are reported as unresolved, never as proven equal.
