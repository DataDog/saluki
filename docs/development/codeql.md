# CodeQL performance queries

`tools/codeql/` finds performance candidates through resolved Rust calls, types, and data flow.
The queries complement Clippy. Their results require review and measurement before you change production code.

The pack adapts 26 performance queries from
[`ddoghq/hyp` at `6797f7ac`](https://github.com/ddoghq/hyp/tree/6797f7acdac8bb04c6aeb6e4dc310d675c86d12b/tools/codeql/perf).
It omits the security and correctness queries, `OwnerBypass`, and models of internal Hyp components.
Three diagnostic queries from the same revision measure database quality.

These commands are opt-in. They do not run in `make check-all` or gate pull requests.
CodeQL has a separate [license](https://github.com/github/codeql-cli-binaries/blob/main/LICENSE.md).
The query pack does not include the CodeQL executable.

## Prepare the tools

Use Linux or macOS with Saluki's build dependencies, including a C/C++ compiler, CMake, and `protoc`.
Install `curl` and `zstd` for the bundle download. The commands also need `flock` on Linux or `lockf` on macOS.

From the repository root, install the toolchain and its standard-library sources:

```sh
rustup toolchain install
rustup component add rust-src
```

A toolchain without `rustup` can set `RUST_SRC_PATH` to its matching `library` directory, which contains `core` and `std`.
The extractor needs access to Cargo dependencies, build scripts, and proc macros.
It runs build scripts and compiles proc macros even though it does not build the complete application.
Build scripts can also regenerate tracked source files. Review these changes after extraction.

## Build the database

```sh
make codeql-db
```

The command installs CodeQL **2.27.4**, verifies the archive's pinned SHA-256 checksum, and retains the Rust packs.
The bundle supports Linux x86_64, Linux arm64, and macOS.
Set `SALUKI_CODEQL_BIN` to an existing executable of that version to skip the download.
All commands honor this override.
The query packs pin `codeql/rust-all` to **0.2.25**, which this bundle supplies.
No separate pack download is needed.

The database lives at `target/codeql/db/saluki-rust`.
Extraction uses Rust's `build-mode=none`, targets `x86_64-unknown-linux-gnu`, and enables default Cargo features.
It selects `bin/agent-data-plane` and `lib`, excluding separate tests, benchmarks, examples, fuzz targets, and fixtures.
This configuration does not cover Windows, macOS, AIX, or features outside the default feature set.

Rebuild the database after changes to source, dependencies, or the toolchain.
`make codeql-perf` uses the existing database; it does not refresh it.
To change the extraction scope, supply a CodeQL configuration:

```sh
tools/codeql/create-db --config /path/to/config.yml
```

Database creation replaces the previous database.
All commands take the same exclusive lock, so extraction cannot replace a database while another command reads it.
The database, download, Cargo build output, logs, and results stay under the ignored `target/codeql/` directory.
CodeQL also keeps its shared compilation cache in its standard user cache directory.
Allow several gigabytes of disk space and memory for extraction and analysis.

Queries default to four threads and an 8192 MB RAM budget.
Use `SALUKI_CODEQL_THREADS` and `SALUKI_CODEQL_RAM_MB` to adjust CodeQL's resource limits.
The RAM budget does not limit Cargo or rust-analyzer during extraction.
The evaluation cache has a 6000 MB limit.

## Review performance results

```sh
make codeql-perf
```

The command evaluates only `tools/codeql/perf/perf.qls` and writes:

- `target/codeql/perf-results/perf.sarif`, with source snippets and paths for queries that report call or data flow
- `target/codeql/perf-results/perf.csv`, for a table of findings

Findings do not make the command fail. Download, extraction, and query errors do.
Messages start with `[production]` or `[test]`.
The latter includes test files, functions with a test attribute, and modules named `test` or `tests`.
The label describes the reported location. A path can start in a test and end in a production helper.
Build scripts also use the production label.
Inspect the source when a result comes from a macro or another test helper.

Run one query to inspect its raw result table:

```sh
tools/codeql/run-query tools/codeql/perf/RepeatedComputation.ql
```

An optional second argument selects the output CSV file.
For path queries, use the suite's SARIF output to inspect the full path.

| Queries | Candidates |
|---|---|
| `RepeatedComputation`, `LoopInvariantComputation` | Expensive work repeated on unchanged inputs. |
| `SerdeRoundTrip`, `EncodeThenWrite` | Encoding and decoding the same data, or allocating an intermediate write buffer. |
| `ReSort`, `SortForExtremum`, `ExpensiveSortKey` | Redundant sorting or expensive work per comparison. |
| `CopyOnlyBorrowed`, `BufferAllocInLoop`, `StringConcatInLoop` | Copies and allocations that might be avoidable. |
| `RepeatedCollectionScan`, `DoubleMapLookup`, `KeysThenLookup` | Repeated scans or lookups of the same collection. |
| `ComponentRebuild` | Connection pools, runtimes, or other reusable components rebuilt per operation. |
| `IoInLoop`, `SequentialAwaitInLoop` | I/O or independent awaits repeated for each item. |
| `UnbufferedWrites`, `UnbufferedFieldWrites` | Repeated small writes to a raw file or socket. |
| `BlockingInAsync`, `BlockingUnderLock`, `AsyncLockAcrossAwait` | Blocking work or awaits that hold up other tasks. |
| `BusyPollYield`, `ThreadPerOperation` | Polling without a wait condition, or a thread created and immediately joined. |
| `LiteralRegex`, `RegexInLoop` | Regular expressions that can use string matching, or repeated regex compilation. |
| `MissingEarlyExit` | Loops that keep running after finding their result. |

`IoInLoop`, `SequentialAwaitInLoop`, and `BlockingInAsync` especially need workload-specific review.
A loop can require sequential execution, and startup code can perform blocking I/O without affecting throughput.
The CI precision claims from Hyp do not establish these queries' precision on Saluki.

## Check database quality

```sh
make codeql-probes
tools/codeql/run-query tools/codeql/probes/ResolvedTargets.ql
tools/codeql/run-query tools/codeql/probes/UnresolvedLocations.ql
```

`CallResolution.ql` counts resolved calls and inferred expression types, split by handwritten code and macro expansions.
`ResolvedTargets.ql` lists canonical library paths that query authors can match.
`UnresolvedLocations.ql` lists handwritten method calls without resolved targets.

Review the extraction logs and these probes before treating an empty report as useful evidence.
Missing dependencies, failed build scripts, unresolved types, and macro expansion failures can hide findings.
Dependency bodies are represented by signatures and CodeQL models, so cross-dependency flow has limits.
Repeated extractions can resolve calls differently; a raw result-count difference does not establish a regression.

## Maintain the port

Keep the bundle version, archive checksums, and Rust library version aligned when you update CodeQL.
Review the queries against the recorded Hyp revision before importing updates.
Keep repository-specific models out of shared queries unless Saluki has an equivalent API.

Compile the pack and probes after an update:

```sh
target/codeql/codeql/codeql query compile --threads=4 --ram=8192 \
  tools/codeql/perf/perf.qls tools/codeql/probes
```

When `SALUKI_CODEQL_BIN` is set, use that executable for this command too.

With Python 3 installed, run the query regression tests:

```sh
make test-codeql
```

These fixtures cover redundant sorting and map lookups, mutation barriers, custom methods, and test-code classification.
The test builds a separate Cargo database under `target/codeql/` and requires three findings at the annotated locations.
It uses real standard-library signatures, which the Rust extractor omits in its default `qltest` mode.
