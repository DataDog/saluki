# Mechanized style lints plan

This document tracks the work to enforce rules from the [style guide](../style-guide.md),
[conventions](../conventions.md), and [testing patterns](../testing-patterns.md) with Clippy, `clippy.toml`, `ast-grep`,
architecture tests, and one repository script, instead of in review. Each pull request in the stack marks its own row as
done. The last one moves the lasting guidance into the relevant pages and deletes this file.

## Goal

- Move each review rule that a lint can check with high precision into CI.
- Land each rule at error level, with the fixes for its current violations in the same pull request.
- Record which rules we measured and left out, so that we don't measure them again.

## How we chose the rules

We ran `cargo clippy --all-targets --workspace` once with every candidate lint and `clippy.toml` entry turned on, and
ran a prototype `ast-grep` rule for each syntactic candidate. We read sampled hits to estimate precision. The counts in
this plan come from that survey, on `main` at `e45ba4afd57`. Code that builds only on AIX, Windows, or macOS isn't in
the counts.

## Decisions

- **Scope:** rules with few or no current violations, and rules that need one cleanup each. Noisy rules stay in
  review. [Out of scope](#out-of-scope) lists them with their counts.
- **Severity:** every rule is an error. An `ast-grep` warning doesn't fail CI, so we don't use warnings. A Clippy lint
  is `warn` in `[workspace.lints]`, and the `-D warnings` flag of `make check-clippy` makes it fail.
- **Suppressions:** use `#[expect(lint, reason = "...")]`, not `#[allow]`, so that a stale suppression fails.
  `disallowed-methods`, `disallowed-types`, and `disallowed-macros` have no test exemption, so test modules use a
  module-level `#[expect]` or `#[allow]`.
- **Builders and setters:** a builder method `with_foo` takes `self` and returns `Self`. A setter `set_foo` takes
  `&mut self` and returns `&mut Self`.
  - A `set_foo(&self)` setter on a shared handle, which uses interior mutability, is an exception.
  - A consuming combinator, such as `with_error_context(self)` or `with_task_instrumentation(self)`, returns a wrapper
    and is an exception.
  - An associated constructor without a receiver, such as `with_limit(n) -> Self`, is outside the rule.
  - A `with_foo(&self, f)` method that gives a closure scoped access gets a new name.
- **Test names:** no test function name starts with `test_`. Every property test name starts with `property_test_`.
- **Log messages:** a log message starts with a capital letter.
- **Repository checks:** checks that aren't about Rust code go in one Python script, `ci/tooling/repo_conventions.py`,
  which `make check-lints` runs.

## Stack

| PR | Scope | Status |
|---|---|---|
| 1 | This plan | In review |
| 2 | Zero-cost guards: Clippy lints, `clippy.toml` bans, architecture tests | In review |
| 3 | `ast-grep` rules and the repository convention script | In review |
| 4 | Builder, setter, and test naming | In review |
| 5 | Rustdoc, `unsafe`, and code-shape backfills; move guidance into the guide; delete this plan | Not started |

## PR 2: zero-cost guards

- [x] Add `[lints] workspace = true` to `lib/datadog-agent/metrics-v3`. `test/antithesis/harness` keeps its own, stricter
  lint table, and Cargo doesn't let a crate combine both.
- [x] Add these Clippy lints to `[workspace.lints.clippy]`:

  | Lint | Rule | Hits fixed or marked |
  |---|---|---|
  | `todo`, `unimplemented`, `dbg_macro` | No work-in-progress placeholders | 0 |
  | `mutex_atomic`, `mutex_integer`, `rc_mutex` | No `Mutex` where an atomic works | 0 |
  | `unchecked_time_subtraction` | `Duration` arithmetic panics in every build | 1 production (`accounting/limiter.rs`), 7 in tests |
  | `host_endian_bytes` | Don't assume little-endian byte order | 3 native-endian uses, marked |

- [x] Add these `clippy.toml` bans, each with a reason that says what to use instead:

  | Entry | Rule | Production sites marked |
  |---|---|---|
  | `rustls::ClientConfig::builder*`, `rustls::ServerConfig::builder*` | Use the `saluki-tls` builders, or call the FIPS checks | 6 |
  | `rustls::ConfigBuilder::dangerous`, `ClientTLSConfigBuilder::danger_accept_invalid_certs` | Only behind a setting that logs a warning | 3 |
  | `APIBuilder::with_handler`, `with_grpc_service`, `with_optional_handler` | Publish routes with a `DynamicRoute` | 1, inside `saluki-app` |
  | `tokio::sync::mpsc::unbounded_channel` | Use a bounded channel | 2 supervisor queues, 3 in `panoramic` |
  | `tokio::sync::Notify::notify_waiters` | It stores no permit | 6 |

  We left out `std::sync::mpsc::channel`, which only tests use, and `futures::channel::mpsc::unbounded`, which no
  crate uses and which Clippy can't resolve in most crates.
- [x] Add architecture tests to `test/architecture`. A dependency guard replaces a `clippy.toml` ban where a crate-level
  rule is enough, because it needs no suppressions in the test harnesses:
  - Only `saluki-error` depends directly on `anyhow`, outside `test/`. The `saluki-config` tests now use
    `GenericError`.
  - No workspace crate depends directly on `once_cell` or `lazy_static`.
  - The `lib/saluki-*` crates don't depend directly on `agent-data-plane*` or `datadog-agent-*` crates.
    `saluki-components` and `saluki-transform-kernels` are on the allowlist.
  - `lib/saluki-components` doesn't name `GenericConfiguration`. `bin_names_no_raw_configuration_map_type` already
    covers `bin/agent-data-plane`.

## PR 3: `ast-grep` rules and repository checks

Each rule gets a file in `.lints/rules/`, a test file in `.lints/tests/`, and snapshots, as
[Custom lints](../style-guide.md#custom-lints) describes. Each rule ignores `lib/prost/` and `lib/byteorder/`. In the
tree-sitter grammar, the `line_comment` node also matches `///` and `//!` comments, so a rule about plain comments must
exclude doc comments.

- [x] Add these rules and fix their current hits:

  | Rule | Hits fixed |
  |---|---|
  | `where-clause-on-types-and-traits`: bounds on a struct, enum, union, or trait type parameter go in a `where` clause | 36 |
  | `tracing-error-field-debug`: don't log an error with `?e` | 2 |
  | `doc-comment-above-attributes` | 1 |
  | `spawning-constructor-named-new`: a `new*` function doesn't spawn a task | 3, renamed to `spawn` |
  | `expect-message-phrasing`: an `expect` message says what the code expects, not what failed | 5 |
  | `todo-needs-description` | 0 |
  | `bool-field-doc-whether`: the doc of a `bool` field starts with "Whether". Command-line flags are exempt, because their doc is help text | 11 |
  | `log-message-starts-capital` | 40 |

  We dropped `no-string-error-type`. It found 80 hits: 63 in the configuration crates, and most of the rest in test
  code or in signatures that a trait sets, such as `argh::FromArgValue`. [Out of scope](#out-of-scope) lists it.
- [x] Add `ci/tooling/repo_conventions.py` and its unit tests. `make check-lints` runs the script, and the `check-lints`
  CI job runs `make test-repo-conventions` first. The CI build image has Python 3.12. The script checks that:
  - no Markdown file is outside `docs/`, except entrypoints, vendored files, and an allowlist of the 24 files that exist
    now
  - each page under `docs/` is in the VitePress navigation. `dogstatsd-top` and `declarative-routing` weren't, and are
    now.
  - each `[workspace.dependencies]` entry in the root `Cargo.toml` sets `default-features = false`. Five entries now do.
    `criterion` and `lading-payload` are on the allowlist.
  - each `uses:` in `.github/workflows` pins a full commit SHA and has a version comment. The `slapr` pin now has
    `# master`.

## PR 4: builder, setter, and test naming

- [x] Add a `builder-with-takes-self` rule: a `with_*` method doesn't take `&self` or `&mut self`.
- [x] Add a `setter-returns-mut-self` rule: a `set_*` method that takes `&mut self` returns `&mut Self` or
  `Result<&mut Self, E>`, and no `set_*` method takes `self`. Both rules skip trait implementations, because the rule
  checks the trait definition. The setter rule also skips `async fn`, which sends a command, such as
  `set_log_level` in the CLI client. `saluki-io`'s `set_len` keeps the shape of `Vec::set_len` and has an
  `ast-grep-ignore` comment.
- [x] Change the current violations (51 `with_*` and 53 `set_*`):
  - `TopologyBlueprint`, `RequestBuilder`: `with_*(&mut self)` becomes `set_*`. The two worker pool methods become
    `use_ambient_worker_pool` and `use_explicit_worker_pool`.
  - The test helpers on `Graph`: `with_source` and the others become `add_test_source` and so on.
  - `MemoryBoundsBuilder::with_subcomponent` becomes `add_subcomponent`. The `BoundsBuilder` methods take `self`.
  - `Context`, `Dimensions`, and panoramic's `MetricCriteria`: the `with_*(&self) -> Self` methods take `self`.
    Callers that keep the original value clone it first; that clone is a reference count increment, next to the new
    allocation that the method makes.
  - Closure methods: `with_resolved` becomes `read_resolved`, `with_latest_snapshot` becomes `for_each_mapping`,
    `with_tag_sets_mut` becomes `mutate_tag_sets`, `with_current` becomes `run_as_current`, and two panoramic and
    Antithesis helpers get names that say what they return.
  - 52 setters return `&mut Self`.
- [x] Add a `test-fn-no-test-prefix` rule and rename the 135 tests that it finds. 20 tests whose bare name is the name
  of the function under test get a descriptive name instead, so that the test doesn't shadow that function.
- [x] Add a `proptest-name-prefix` rule and rename the 5 property tests in `lib/ddsketch/src/agent/sketch.rs`.
- [x] Update the API design rules in the style guide and the naming rule in testing patterns. Run
  `make generate-review-guidelines`.

## PR 5: rustdoc, `unsafe`, and code-shape backfills

- [ ] Set `missing_docs` in `[workspace.lints.rust]`, and remove the `#![deny(missing_docs)]` attribute from each crate.
  Document the 123 items that it finds. Most are in `saluki-io`, `datadog-agent-config-overlay-model`, and
  `agent-data-plane-config`. Generated modules get an `#[expect]`.
- [ ] Add these Clippy lints and fix their current hits:

  | Lint | Current production hits | Notes |
  |---|---|---|
  | `undocumented_unsafe_blocks` | 53 | Most are in `stringtheory` and `saluki-io` |
  | `missing_errors_doc` | 37 | |
  | `too_long_first_doc_paragraph` | 3 | |
  | `unused_async` | 26 | Axum and tonic handlers get an `#[expect]` |
  | `print_stdout`, `print_stderr` | About 6 outside CLI code | Set `allow-print-in-tests`. CLI code in `bin/agent-data-plane/src/cli/` and `bin/correctness/` gets an `#[expect]` |
  | `allow_attributes_without_reason` | 62 | Change each to `#[expect(..., reason = "...")]` |
  | `tests_outside_test_module` | 11 | Integration test files under `tests/` get an `#[expect]` |

- [ ] List the enforced rules in [Custom lints](../style-guide.md#custom-lints). Remove each rule that a lint now checks
  from the review lists, and run `make generate-review-guidelines`.
- [ ] Move [Out of scope](#out-of-scope) into the style guide, so that the next survey can start from it.
- [ ] Delete this plan.

## Out of scope

These rules stay in review. The counts are production hits, unless the row says otherwise.

| Rule | Mechanism | Hits | Why not now |
|---|---|---|---|
| No `unwrap()` whose assumption can break | `unwrap_used` | 263 | Can't tell a static invariant from input; needs a ratchet |
| No `panic!` or `unreachable!` whose assumption can break | `panic`, `unreachable` | 160 in total | Most are deliberate invariants or build scripts |
| Don't format the source into a new error | `ast-grep` on `generic_error!` | 103 in total | Can't see whether a caller logs the error |
| Values go in structured log fields | `ast-grep` on format arguments | 208 in total | A large cleanup for a nit |
| Document panics | `missing_panics_doc` | 77 | The guide asks for `# Panics` only where it applies |
| Hashing doesn't depend on `HashMap` order | `iter_over_hash_type` | 75 | Useful only in hashing and serialization modules |
| No banner comments outside tests | `ast-grep` | About 140 | Follow-up |
| No "i.e." or "e.g." in `//` comments | `ast-grep` | 25 | Follow-up; Vale covers doc comments |
| No `String` error type | `ast-grep` on `Result<_, String>` | 80 in total | 63 are in the configuration crates; trait signatures and test code make up most of the rest |

We measured these and rejected them, because most hits are correct code: `expect_used` (275), `indexing_slicing`
(412), `let_underscore_must_use` (105), `map_err_ignore` (56), `arithmetic_side_effects` (896),
`module_name_repetitions` (160), `absolute_paths` (36 production, 245 in total), `doc_markdown` (336), a ban on
`SystemTime::now` (16), constants at the top of the file (323), `mod` declarations below imports (191), comments that
describe a change (277), and `bool` method docs that start with "Returns `true` if" (237).

No syntactic check can enforce these rules: allocation on hot paths, the choice of log level, scrubbers that fail
closed, retry loops written by hand, and shutdown behavior.

Default Clippy lints already enforce these rules: `wrong_self_convention`, `missing_safety_doc`, the placement of doc
comments, and `needless_collect`.
