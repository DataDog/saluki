# go-regex

`go-regex` is a native Rust implementation of Go **1.26.11** `regexp` in Perl mode. It uses leftmost-first matching,
a UTF-8 `&str` API, and **Unicode 15.0.0** tables. Agent Data Plane uses it wherever a pattern or replacement template
comes from Datadog Agent configuration, so the pattern must behave exactly as it does in the Go Agent. The only
runtime dependency is `memchr`.

```rust
use go_regex::{Limits, Regex, RegexBuilder};

let re = Regex::new(r"(?P<key>\w+)=(\d+)")?;
assert_eq!(re.subexp_names(), ["", "key", ""]);
assert_eq!(re.replace_all("a=1 b=2", "${key}:$2"), "a:1 b:2");

// Go reads `$2x` as the group named `2x`; it does not exist, so it expands to "".
assert_eq!(re.replace_all("a=1", "[$2x]"), "[]");

// Bound compile cost for untrusted patterns.
let re = RegexBuilder::new(r"\pL+").limits(Limits { compiled_bytes: 1 << 16, ..Limits::default() }).build()?;
```

## Scope

Matches Go on compile admission, `NumSubexp`, `SubexpNames`, `SubexpIndex`, capture-group byte offsets
(`FindAllStringSubmatchIndex`), `ReplaceAllString`, and `ExpandString` output for valid UTF-8 inputs. POSIX syntax,
`Longest`, invalid-UTF-8 byte slices, and rune readers are out of scope. Every permitted departure from Go is listed
in [`lean/source-departures.md`](lean/source-departures.md).

## Layout

| Path | Contents |
| --- | --- |
| `src/` | Parser (`syntax.rs`), compiler (`compile.rs`), packed program (`prog.rs`), execution tiers (`exec.rs`), templates (`replace.rs`), generated Unicode tables (`unicode_tables.rs`) |
| `tools/gen_unicode_tables.go` | Generates `src/unicode_tables.rs` from the pinned Go toolchain |
| `tests/` | Go `regexp` and RE2 suites, dialect tests, oracle fixtures, feedback-corpus regressions |
| `fuzz/` | `compile_and_match` and `diff_go` (differential against Go) fuzz targets |
| `lean/` | Layer A executable Lean 4 spec and proofs; Layer B Rust MIR (Charon/Aeneas) and Go standard-library extraction |
| `verify/` | Layer C `symbolic-equiv`, Layer D `diff-verify`, `go-oracle`, `perf-analysis`, `corpus-feedback.jsonl` |

## Documentation

- [`docs/architecture.md`](docs/architecture.md): how the engine works, from parser to execution tiers.
- [`docs/methodology.md`](docs/methodology.md): how the engine was built and how the four verification layers check it.
- [`AGENTS.md`](AGENTS.md): invariants, the change-to-check matrix, and the defect workflow for contributors.

## Checks

The Go comparison and extraction default to Go 1.26.11. Set `GO_REGEX_GO_VERSION` to select a different reference
toolchain; the checked-in Unicode 15.0.0 tables and proof inputs correspond to the default. The Rust MIR check
extracts 34 entry points; see [the extraction boundary](lean/source-departures.md) for what the proofs cover.

Run from the repository root:

```sh
cargo test -p go-regex --release
RUSTDOCFLAGS="-D warnings" cargo doc -p go-regex --no-deps
make verify-go-regex-loop      # diff + SmallCheck -> symbolic -> perf fuzz -> cargo test
make verify-go-regex-perf      # stage breakdown and VmRSS/VmHWM at 1 and 8 workers
make verify-go-regex-lean      # Lean model + frozen Challenge/Solution
make verify-go-regex-aeneas    # MIR extraction check + refinement proofs
```

`AGENTS.md` §4 says which of these a given change must pass.
