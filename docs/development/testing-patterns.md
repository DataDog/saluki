# Testing patterns

This page covers how we write unit and property tests inside the Rust codebase itself: naming, structure, fixtures,
mocking, and a handful of anti-patterns we've found repeated across the codebase. It's a companion to
[Testing](./testing.md) and [Style guide](./style-guide.md), not a replacement for either.

## Scope

This page is about the tests that live next to the code they exercise: `#[test]`/`#[tokio::test]` functions in `mod
tests` blocks and `proptest!`/`#[test_strategy::proptest]` property tests, across every crate in `lib/` and `bin/`. It
also covers `tests/` integration-test files within a crate (for example, `saluki-tls`'s per-file integration tests).

It does **not** cover:

- Loom tests, Miri tests, Antithesis tests, correctness tests (panoramic), integration tests (panoramic), or SMP
  benchmark experiments: see [Testing](./testing.md) for the strategy and tooling behind each of those.
- Rustdoc conventions, Markdown formatting, or the `make fmt`/`make check-clippy` mechanical rules: those still apply in
  full to test code, and live in the [Style guide](./style-guide.md).

Everything below assumes you've already read the [Style guide](./style-guide.md)'s requirement-level conventions
(**MUST**/**SHOULD**/**MAY**) and voice guidance; we use the same conventions here.

## Test module and function naming

Follow these high-level conventions when writing basic tests:

- Tests **SHOULD** be declared in a module called `tests`, gated by the `#[cfg(test)]` attribute. For example:
  ```rust
  #[cfg(test)]
  mod tests {
      
  }
  ```
- Prefer a bare, descriptive sentence as the test function name. Do not add the `test_` prefix to the function name. For
  example, `metric_host_tag_disambiguates_contexts_without_remaining_tag`.
- When a source file has a differing convention for test function naming, and you're making changes to that file, you
  **SHOULD** update existing tests to conform to these guidelines.
- When adding a single-purpose integration test file under a crate's `tests/` directory, the file name **SHOULD**
  reflect our "bare, descriptive sentence" test function naming convention, and the name the file's sole test function
  **SHOULD** be the same as the file's stem. For example, `partial_load_succeeds.rs` should have a test function named
  `partial_load_succeeds`.

## Property-based tests

Two decisions govern how you write a proptest in this repository: the prefix, and the authoring style.

> [!IMPORTANT]
> Every property-based test function **must** be named with a `property_test_` prefix, with no exceptions. This
> isn't a style preference: our test-related Make targets pick which tests to run based on including/excluding tests
> with the `property_test_` prefix.

Two authoring styles for the test body coexist in the codebase: the classic `proptest! { ... }` block macro (used in
roughly a dozen files) and the `#[test_strategy::proptest(async = "tokio")]` attribute macro. You **SHOULD** default to
the classic block macro. Reach for the attribute macro style only when the property test itself needs to be `async` (for
example, because it drives a Tokio-based component under test) since that's the concrete problem the attribute style
solves that the block macro doesn't.

Property test **SHOULD** contain at least one `prop_assert!`/`prop_assert_eq!` that encodes a real invariant. A proptest
with no assertion at all can only ever fail via an internal panic, never by catching a genuinely violated property. Some
property tests may have no assertions at all, used in quasi-fuzz test fashion, but this is a legacy exception and not
the norm.

For a complex stateful structure, the strongest form is a differential/model-based test: replay an identical random
operation sequence against both the real implementation and a deliberately naive reference mode.

## Table-driven tests

When you find yourself writing a second (or third, or twentieth) test function that repeats the same setup and assertion
shape and differs only in one input value and its expected output, collapse the group into a single test that iterates
over a small array of cases instead of adding another near-duplicate function.

**Exercise restraint**, though: for only two or three closely related scenarios, a single test with a few named local
variables or sequential assertions against shared setup is simpler and just as clear. Reach for a full blown "array of
test cases" loop once you have four or more near-identical variants, or when the case table itself documents something
worth naming: for example, porting a reference implementation's own test table.

## Assertion density

A test that cannot fail regardless of a real correctness regression provides no protection, and it actively misleads
a reviewer into thinking the behavior is covered. Watch for these shapes when you write or review a test:

- **Zero assertions.** In some cases, we write tests to easily introspect something about the codebase, such as printing
  the size of a particular data structure. These tests **MUST** be marked as ignored (`#[ignore]`) so they don't interfere
  with the test suite's normal execution. This exception covers introspection only: timing code this way is a benchmark,
  so see [Ignore and perf-test policy](#ignore-and-perf-test-policy).
- **Tautologies.** A test that calls a pure function twice with the same input and asserts the two results are equal
  proves only that the function is deterministic, not that it's correct. These are OK if determinism is the intended
  property to test, but the test function should be named to reflect this intent.
- **Silently skipped assertions.** `if let Some(x) = maybe_thing() { assert!(...) }` with no `else`/`expect` branch
  means a regression that makes `maybe_thing()` always return `None` causes the assertion to never execute... and the
  test still passes. Prefer full match blocks (`match maybe_thing() { ... }`, or `if let Some(x) = maybe_thing() { ... }
  else { ... }`) to avoid silent failures.
- **Weak bound-only assertions.** We **SHOULD** prefer assertions that check not only quantitatively but qualitatively.
  For example, checking that a cache implementation properly evicts items when the cache is full can be done just by
  checking that the cache length is less than or equal to the maximum capacity. However, such a check doesn't address
  whether or not the _intended_/_expected_ items were evicted. These two things _can_ be split into separate test
  functions, but it is often more concise/succinct to check them together.
- **Shallow success-only checks.** Asserting `.is_some()`/`.is_ok()` on a value the documentation specifies precisely (a
  percentage, a byte count, a status mapping) throws away the one thing worth testing. If the doc comment gives you an
  exact expected number, assert that number.

### Verify production reachability

Every unit test **MUST** exercise a production behavior or branch. Before accepting a test, identify both the
production contract it protects and a plausible change to production code that would make the test fail. A test that
only executes test-local helpers provides no production coverage, regardless of how realistic its setup appears.

Test helpers **MAY** construct inputs, drive production code, or centralize assertions. A test helper **MUST NOT** be the
sole subject of a test. If a helper itself needs independent behavioral coverage, promote that behavior into production
code with its own public or crate-private contract before testing it directly.

During self-review, apply a counterfactual check: choose the production line or branch the test claims to protect, then
consider deleting it or changing its result. If the test would still pass, strengthen the test to observe that
production behavior or remove the test.

### Match tests to documented behavior

When a function's doc comment enumerates specific branches, error variants, or worked examples, treat that enumeration
as your test checklist, not just a description. The most common coverage gap for highly complex code is only testing the
happy path, not the error cases or edge conditions. A good test module reads as a direct, traceable map of its target's
documented contract

When you write or review a doc comment with an `# Errors` section, a branch list, or a worked example, check off each
item against an actual test before you consider the function covered.

## Shared test fixtures belong behind a Cargo feature, not `#[cfg(test)]`

When you write a constructor, mock, or fixture builder that other test modules (possibly in other crates) will
need, don't gate it with `#[cfg(test)]`. `#[cfg(test)]` only compiles when *that crate itself* is built as a test
target; it's invisible to every downstream crate. The predictable result is that each consumer hand-rolls an
equivalent construction instead of reusing yours, and the duplicates quietly drift apart from each other.

Instead, create a crate feature, `test-util`, which _additionally_ exposes the helper on top of just `cfg(test)`,
like so:

```rust
#[cfg(any(test, feature = "test-util"))]
pub fn some_helper_function(...) {}
```

> [!IMPORTANT]
> Before you write `#[cfg(test)] pub fn make_foo(...)`, ask whether another crate might need the same fixture. If the
> answer is "maybe," gate it behind the non-default `test-util` Cargo feature instead and expose it
> as a plain `pub` item, so downstream crates can pull it in as a `dev-dependency` with that feature enabled.

## Prefer small named helpers over repeated inline setup

When two or more tests in the same file build the same fixture, compare the same shape, or drive the same multi-step
harness, extract a small, well-named helper rather than repeating the code inline. This comes in many forms:

- **Builder helpers** that take only the parameters that vary.
- **Comparison helpers** that hide an equality check's irrelevant details.
- **End-to-end harness helpers** that collapse a multi-step spawn/push/drain sequence into one call.
- **`#[track_caller]` assertion helpers** for consistent, useful panic locations.
- **Loader helpers** that wrap config parsing for a whole test suite.
- **Configurable scenario harnesses** that replace a family of near-duplicate test doubles with one parameterized one.

> [!NOTE]
> When dealing with a large number of near-identical checks, you can reach for a domain-specific assertion macro over
> ad-hoc `assert_eq!` calls.

Don't over-apply this: for a small pure function with only a handful of branches, one plain test walking every branch
inline is clearer than introducing a helper or a table for its own sake.

### Drive a single component

To test a component's `run` loop, use `TestComponentDriver` from `saluki_core::components::test_util` instead of
building the component's context by hand. It builds the component from its builder, connects its input and outputs,
runs it under a test supervisor, and returns a control handle together with the outputs:

```rust
let (control, mut outputs) = TestComponentDriver::transform(builder).await?;
control.send_events(events).await;
control.shutdown().await?;
let dispatched = outputs.default_output().collect_events().await;
```

There is one method for each component type, and one for synchronous transforms. Every wait has a deadline and panics
with a description of what it was waiting for, so a stuck component fails the test instead of hanging it.

- To wait for a change that doesn't arrive on the component's input, such as a live configuration update, poll for its
  effect with `control.wait_until(..)` instead of sleeping.
- To drive a piece of a component with a real context, build only the context, with
  `TestComponentDriver::options().source_context(..)` or the method for the component's type.

For code that isn't a whole component, such as a server that runs as a supervised worker, use `TestSupervisor` from
`saluki_core::runtime::test_util` instead of a bare `Supervisor`. `TestSupervisor::start_with` adds static workers and
returns once the supervisor is running, and its `dataspace()` reads what the workers assert, such as the address a
server bound to.

The module's rustdoc covers draining outputs that can fill up, and what the driver can't reach. These helpers are
behind the `test-util` feature of `saluki-core`, so enable that feature in the testing crate's `dev-dependencies`.

## Mocking philosophy

When your test suite owns both the producer and the consumer of a protocol, wire format, or routing table, prefer
driving the real implementation on both sides over mocking one side or assuming a byte layout. A mock only tests that
your code agrees with your own assumptions about the dependency; a real round-trip tests that your code actually
works. Reserve mocks and test doubles for the specific branch or failure mode that real infrastructure genuinely cannot
trigger deterministically, but not as a default first choice.

## Metrics in tests

`saluki_metrics::test::TestRecorder` records registrations and values, but doesn't see deletions or metric levels. A
test that checks eviction through `delete_counter` can't read the result back from a `TestRecorder`. Assert that the
stored key matches the registered metric instead.

## Allocation tests

Put each allocation test in its own `harness = false` test binary. Run one `libtest-mimic` trial with
`test_threads = Some(1)`. The libtest harness runs the test on a worker thread and allocates on the main thread while
`dhat` profiles. With one test thread, `libtest-mimic` runs the test on the main thread. It also lets `cargo nextest`
list and run the test.

Set `dhat::Alloc` as the test binary's global allocator. Start the profiler with `.testing()` to enable `dhat`
assertions. A failed `dhat` assertion writes a JSON profile with allocation stacks. A passing test writes no profile.

For a test at the root of its own binary:

```rust
let _profiler = dhat::Profiler::builder()
    .testing()
    .file_name(concat!("dhat-heap-", module_path!(), ".json"))
    .trim_backtraces(Some(usize::MAX))
    .build();
```

Run the code under test before the assertion because `dhat` does not count allocations in the assertion condition.
Check the counts with `dhat` assertions while the profiler is active.

Give each test a distinct `dhat-heap-<name>.json` filename in the crate directory to prevent overwrites. GitLab collects
these reports from failed test jobs.

## Flaky tests

A flaky test passes or fails by chance, and people learn to ignore its failures. These patterns caused flaky tests in
Saluki. A pull request number at the end of a rule points to the fix for a flaky test that the rule guards against.

### Process-wide state

Every test in a process sees the same environment variables and other process-wide state. `cargo test` runs the tests
of one binary on threads of one process, so a change in one test reaches every test that runs at the same time.
`make test` runs `cargo nextest`, which runs each test in its own process, so CI doesn't show the race.

- Pass values to the code under test instead of changing the process environment, when the code allows it.
- A test that changes environment variables holds `saluki_config::test_env_lock`, from the `test-util` feature of
  `saluki-config`. All such tests share this one lock. `ConfigurationLoader::for_tests` takes the lock itself, so a
  test that already holds the lock waits forever. Pass variables through its `env_vars` argument instead, and don't
  hold the lock around that call.
- When a test changes other process-wide state, and another test in the same binary reads that state, the two tests
  share one lock. A `static` mutex inside each test function is a different mutex in each function, so the tests still
  run at the same time.
- Setup that every test does the same way needs no lock when a second call does no harm. An example is a call to
  `saluki_tls::initialize_default_crypto_provider()` whose error the test ignores. Each top-level file in a crate's
  `tests/` directory builds a separate binary, so a file that holds one test needs no lock either.
- A test result doesn't depend on variables that the machine already sets. CI runners set their own, such as proxy
  variables.

### Ports

Don't reserve a port by binding port `0` and then releasing it for the code under test. Another test can take the port
in the gap, and then the bind fails. Let the code under test bind port `0` itself and publish the address that it
bound. For example, `HttpServer` asserts its `BoundListenAddress` in the dataspace when you set a server identifier with
`with_server_id`, and the test reads the address through `TestSupervisor::dataspace`.

### Timing

A test that sleeps for a fixed time and then expects background work to finish fails on a slow or busy machine. Wait
for the effect under a deadline instead:

- Poll the condition, for example with `ComponentControl::wait_until`.
- Wait for a signal from the code under test, such as a message on a channel.
- When the code waits only on Tokio timers, use Tokio's paused time, with `#[tokio::test(start_paused = true)]`.

Under paused time, Tokio skips to the next timer when every task waits. Code that waits on real I/O or on a blocking
thread looks idle to Tokio, so a deadline can expire before that code finishes. Code that reads `std::time::Instant`
ignores paused time, so a rate limiter that uses it can refill while the test runs. To test a burst limit, set a
refill rate so low that nothing refills during the test.

Don't assume that a fixed number of short sleeps takes a fixed time. Windows timers round up to about 15.6 ms, so 60
sleeps of 5 ms take about 0.9 s, not 0.3 s. End the loop when the event count reaches its target, or when a deadline
passes.

## Regression tests and ported tests should name their source

When you add a regression test for a bug you just fixed, write a comment that names the exact historical failure mode,
the code path, and the fix... don't _just_ add the assertion. A future reader (including future _you_) needs that context
to know whether a refactor might reintroduce the bug.

When you port a test from an upstream reference implementation (the Go trace agent, a reference DDSketch implementation,
and so on), say so explicitly in a comment, ideally with a pinned link:. This provenance comment is what lets a future
maintainer tell the difference between "this test looks arbitrary" and "this test encodes a specific upstream contract
we must not silently diverge from."

## Ignore and perf-test policy

**Do not** add `#[ignore]`'d `#[test]`/`#[tokio::test]` functions that time production code and only `println!` the
result. An ignored, assertion-free test can never fail regardless of a real performance regression, it doesn't get a
statistical baseline or regression threshold, and it invites duplication.

You **SHOULD** write a proper benchmark, whether through an actual benchmarking crate like `criterion` or through
[SMP](./testing.md#benchmark-tests-single-machine-performance-smp) for full-system throughput/memory regressions.

## Review checklist

Reviewers check the tests in a pull request, and the tests that its production changes need.

<!-- review:review-checklist -->
- Flag a property test whose name doesn't start with `property_test_`. The Make targets select property tests by this
  name, so a property test with another name can run in the unit test job instead.
- Report a new test function whose name starts with `test_` as a nit.
- Flag a test that can't fail when the production behavior that it covers regresses. Examples are a test with no
  assertions, a property test with no `prop_assert!`, an assertion inside an `if let` with no `else`, a test that
  asserts only on values that it built, a test that restates a constant, and a test of a test helper. An `#[ignore]`
  test that only prints a fact about the code, such as the size of a type, needs no assertion.
- Flag a new test that repeats the coverage of an existing test. Also flag four or more near-identical test functions
  that one table-driven test can replace.
- Flag new production behavior that has no unit test, including new input forms such as short-form aliases. Don't ask
  for a direct test of trivial logic, such as a getter or a single comparison.
- Flag a test that drives a component's run loop with a hand-built context instead of `TestComponentDriver`. A
  hand-built context is fine for a branch that the driver can't reach, such as an output with no downstream component.
  For a supervised worker that isn't a whole component, flag a bare `Supervisor` where `TestSupervisor` works.
- Flag setup or assertions copied from a neighboring test that don't apply to the behavior under test.
- Flag a test that changes environment variables without holding `saluki_config::test_env_lock`, or that holds it
  around `ConfigurationLoader::for_tests`, which takes the lock itself. A `static` mutex inside each test function
  serializes nothing. `make test` runs each test in its own process, so CI doesn't show these races.
- Flag a test that binds port `0`, releases it, and passes the port to the code under test. The code under test binds
  port `0` itself and publishes the address.
- Flag a test that sleeps for a fixed time, or counts a fixed number of sleeps, and then expects background work to be
  done. Poll the condition under a deadline, or use Tokio's paused time when the code waits only on Tokio timers.
<!-- /review -->
