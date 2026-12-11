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

The compatibility target covers compile admission, `NumSubexp`, `SubexpNames`, `SubexpIndex`, capture-group byte
offsets (`FindAllStringSubmatchIndex`), `ReplaceAllString`, and `ExpandString` for valid UTF-8 inputs. POSIX mode,
`Longest`, invalid-UTF-8 byte slices, and rune readers are out of scope. The [scope and departures
catalog](lean/source-departures.md) explains the parser-limit boundary and other exclusions.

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
toolchain; the checked-in Go extraction and Unicode 15.0.0 tables correspond to the default. Lean proves model
properties, including program validity for the oracle's `compileGoString` path. The
[48 Rust MIR roots](docs/methodology.md#layer-b-symmetric-mechanized-extraction) support local proofs such as
Go ↔ Rust rune matching and the DFA boundary step. Compound lowering, the general Pike loop, and the full
prefilter walk are extracted but have only local or witness proofs; the full Rust parser is not extracted.
Symbolic and live differential checks compare behavior beyond those proofs. See the
[extraction boundary](lean/source-departures.md#rust-extraction-coverage) for what each result covers.

Run from the repository root:

```sh
cargo test -p go-regex --release
RUSTDOCFLAGS="-D warnings" cargo doc -p go-regex --no-deps
make verify-go-regex-loop      # diff + SmallCheck -> symbolic -> perf fuzz -> cargo test
make verify-go-regex-perf      # stage breakdown and VmRSS/VmHWM at 1 and 8 workers
make verify-go-regex-go-artifacts # check all three generated Go/Unicode artifacts
make verify-go-regex-lean         # artifact freshness + Lean model and solution proofs
make verify-go-regex-aeneas       # Go and MIR artifact freshness + proof build and axiom audit
(cd lib/go-regex/lean && lake comparator) # frozen statements and allowed axioms
```

`AGENTS.md` §4 says which of these a given change must pass.
