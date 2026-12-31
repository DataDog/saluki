# Conventions

This page collects the project-specific rules that aren't mechanical enough for the
[style guide](./style-guide.md) or a lint: design preferences, scope decisions, and matters of taste. Reviewers call
these out in PR reviews when they're missed. A pull request number at the end of a rule points to the fix for a bug
that the rule guards against.

When a review or a design discussion settles a question that's likely to come up again, add it here.

## Code comments

Keep code comments, including rustdoc on private items, short. A comment should do one of two things:

- flag a caveat that a reader could easily miss
- annotate a large block of logic at a high level, so that it's easier to navigate

Don't write comments that restate what the code already says, and don't re-explain the design at every call site.
Explain a design once, in the module documentation, and keep comments at call sites to a sentence or two. Before
keeping a comment, ask whether deleting it would make the reader miss anything.

Comments describe the code as it is now. Don't write comments that describe a change, such as "previously," "now
uses," or "replaces X": Git keeps the history. A regression test can name the failure that it guards against and link
its issue. Outside tests, don't add banner comments such as `// ---- Section ----`. To annotate a large block, write a
full sentence instead. Don't commit proof-of-concept notes or design write-ups as Markdown files, next to the code or
under `docs/`. Move the useful details into code comments, or into the docs page that owns the topic. Plans for work
that spans several pull requests follow [Plans](./agents.md#plans).

Word comments in the [ASD-STE100 style](./style-guide.md#writing-style).

## Generated and vendored files

<!-- review:generated-files -->
Never hand-edit files marked `@generated` or `DO NOT EDIT`. Change their source of truth, and regenerate them.
<!-- /review -->

The vendored Datadog configuration schema under `lib/datadog-agent/config/schema/core/` is a pristine upstream copy,
so never hand-edit it either. [Configuration system](./configuration-system.md) explains how to change what the schema
feeds into.

## Matching the Datadog Agent

<!-- review:agent-parity -->
`agent-data-plane` (ADP) matches what users observe from the Datadog Agent: output, defaults, accepted input, and the
result of bad input. ADP can differ when the Agent's reason for a behavior doesn't apply and the pull request
description or a code comment says so. Don't flag that difference. ADP doesn't copy Agent internals, or Go patterns that
don't fit Tokio, unless the pull request says why. An example is a rendezvous channel on every loop iteration.

- Some changes claim parity, or change a default, a limit, or the accepted input for a setting or protocol that the
  Agent also has. Such a change links to Agent source pinned to a commit, or tests against values from the Agent. If
  it does neither, ask what the Agent does.
- When a change fixes one path, check its sibling paths. Sibling paths include aggregated and timestamped metrics;
  series and sketches; each encoder version; each transport, including Windows named pipes; and each signal. Flag a
  sibling that has the same defect and stays unfixed, or that inherits behavior meant for another path.
- A startup error becomes a crash loop. ADP matches the Agent for input that the Agent documents as valid, such as a
  scalar that a documented conversion turns into a list. It also matches bad input that the Agent logs and skips on
  purpose. Flag a new startup error for such input when the docs, pinned Agent source, or a test shows the behavior,
  and otherwise ask. Input that the Agent accepts only as a side effect, against its docs, doesn't need to match. Also
  flag a startup step that a short outage can make fatal.
<!-- /review -->

## Reuse what exists

Before you add a mechanism, look for an existing one that does the job.

<!-- review:reuse -->
Flag new code, such as a function, type, or task, that does the work of an existing mechanism, and ask what it adds.
The "Standard mechanisms" table in `docs/development/conventions.md` lists the shared mechanisms for common needs.
Read it when a pull request adds a helper, a type, a dependency, or I/O code, and flag code that matches a row's
"Looks like" column. Also flag logic that the standard library or a workspace crate already provides, and a constant
that two crates each define.
<!-- /review -->

### Standard mechanisms

These are the shared mechanisms for common needs. Use them instead of writing your own. The middle column shows what
code that redoes a need looks like. When two components need something that has no entry, add a shared helper to the
crate that fits, and add an entry here.

| Need | Looks like | Use |
|---|---|---|
| Event batching and dispatch | A loop that collects events into a buffer and sends it when full | `BufferedDispatcher` in `lib/saluki-core` |
| Retries and backoff | A loop with a sleep that grows between attempts | `ExponentialBackoff`, the retry policies, and `RetryQueue` in `lib/saluki-io/src/net/util/retry/` |
| Datadog sites, endpoints, and request building | A site or endpoint pattern, URL, or header set built in a component | `lib/saluki-components/src/common/datadog/` |
| Process memory monitoring and limits | A task or thread that reads process memory | `MemoryLimiter` in `lib/saluki-core/src/accounting/`, with its single checker thread |
| Pooled objects | Code that returns an object to its pool by hand | A pooled object goes back to its pool when it drops |
| Environment and container detection | A new function that checks the host, the container, or the cloud environment, such as an `is_*` function | A `Feature` variant, checked through `FeatureDetector`, in `lib/saluki-env/src/features/` |
| File I/O in async code | `std::fs` calls in async code, or `spawn_blocking` around them | `tokio::fs` |
| Compression and decompression | A direct use of a codec crate, such as `flate2`, `zstd`, or `lz4_flex` | `async-compression`, through `saluki_io::compression` |
| Timestamps, coarse time, and time formatting | `SystemTime::now` or `Instant::now` on a per-event path, or time formatting written by hand | `saluki_common::time`, such as `get_coarse_unix_timestamp` and `Timestamp` |
| A clock that tests can control | A clock trait or a manual clock defined in a component | `Clock` and `ManualClock` in `saluki_common::time` |
| Error types, and error chains in messages | A `String` error, or a loop over `Error::source` to build a message | `GenericError`, `generic_error!`, and `ErrorChain` in `lib/saluki-error` |
| JSON encoding and string escaping | Escaping or quoting of strings written by hand | `serde_json` |

## API routes and control plane workers

<!-- review:api-routes -->
Flag a new static handler added with `APIBuilder::with_handler` or `APIBuilder::with_grpc_service`: a worker asserts a
`DynamicRoute` instead. Flag a library builder that assembles a binary's control plane from several workers.
<!-- /review -->

Dynamic routes let any worker in the supervision tree contribute to an endpoint it doesn't own, which keeps workers
composable.

## Hot paths and memory

<!-- review:hot-paths -->
Much of Saluki runs once for each metric, log, or span. In that per-event code, flag:

- a clone, an owned `String`, or a `format!` call where a borrow, a `&'static str`, or a value that the code already
  owns works
- a method that clones large data and doesn't say so in its name
- a fixed string in an event, tag, or context that doesn't use `MetaString::from_static` or string interning
- a builder, resolver, buffer, or metric handle that the code makes for each event, when one instance works
- a temporary `Vec` or map that the code fills only to iterate over once
- a `SystemTime::now` call where one-second precision is enough: use `saluki_common::time::get_coarse_unix_timestamp`

Regressions that only affect tail latency (p95, p99) also count. In production code, outside `bin/correctness/` and
`test/`, flag:

- an unbounded channel or queue, or a very large bound with no reason. A new channel usually holds 64 to 128 items. A
  queue that something else bounds, such as a supervisor's queue of children to spawn, is fine.
- a collection that grows for each connection, key, or context with no size limit, expiration, or removal on every
  exit path. Exit paths include disconnect, flush, capture stop, and delete. Also check an expiry setting of `0`,
  which turns expiry off.
- a per-connection or per-request value in a task name, metric tag, or component ID. Each value makes a new metric
  series.

When code measures memory usage from cgroup v2, flag a value that counts `inactive_file` page cache. Subtract
`inactive_file` from `memory.current` with saturating subtraction to measure the working set, because the kernel
evicts inactive file cache under pressure.
<!-- /review -->

## Concurrency and lifecycle

<!-- review:concurrency -->
Components run concurrently on Tokio, under supervisors, with explicit startup and shutdown. Flag:

- a blocking call in async code, such as `std::fs` I/O
- a caller-registered reclamation or eviction callback that runs synchronously on a hot path or under a lock.
  Reservation and admission are hot paths. Run reclamation in advance on the owner's background thread instead.
- a spawned task that nothing joins or cancels
- a final flush or shutdown path that reuses a steady-state condition, such as an idle timeout, and so leaves buffered
  data unsent. A lifecycle change has a test that stops the component right after input and checks the output.
- a shutdown path that can hang, or that differs between `select!` arms
- a notification sent before readers can see the new state, and a ready signal sent before the listener binds.
- `abort()` as the only way to stop `spawn_blocking` work or a thread. That work checks a
  `saluki_common::sync::shutdown::ShutdownHandle` instead.
- two tasks that can each block on a full bounded channel that the other one drains
- a silent drop where backpressure works, such as a `broadcast` channel whose receivers can lag. An `mpsc` channel
  that replaces a `broadcast` channel has one receiver, so check that no second subscriber exists.
- a `broadcast` receiver that handles `RecvError::Lagged` like `RecvError::Closed`. A receiver that lags can still
  receive.
- a `Notify` used as if `notify_waiters()` stores a permit, as `notify_one()` does. It wakes only the `Notified`
  futures that exist when it runs.
<!-- /review -->

The owner is a supervisor or a scope. If something outside has a shorter limit, it preempts by aborting the subtree.
That's by design.

## Numbers and identity

<!-- review:numbers -->
- Use checked or saturating math on sizes, bounds, and durations from configuration. Tagged releases build with
  `overflow-checks = false`, so integer overflow wraps silently. `Duration` arithmetic panics in every build.
- Flag plain `-` between two snapshots of an unsigned counter. Use `saturating_sub` or `checked_sub`, because a reset
  or a key collision can make the later value smaller.
- Flag division or scaling by an input or configured value that can be `0`, such as a sample rate.
- Flag a feature, a report, or a limit that a setting turns off with its default or with a valid `0`, when the Agent
  doesn't. For example, a rate limit keyed on an interval that defaults to `0` can send no reports at all.
- Flag hashing, serialization, or IDs that depend on `HashMap` iteration order. Sort first, or use a `BTreeMap`.
<!-- /review -->

## Internal telemetry

<!-- review:telemetry -->
- `agent-data-plane` adds the `data_plane.` prefix to internal metric names at bootstrap, through
  `AppBootstrapper::with_metrics_prefix`. Flag a metric that code registers with the prefix in its name. Code that
  finds a metric in the registry, such as a remap rule or a status section, uses the prefixed name, which is correct.
  It makes the name with the `internal_metric_name!` macro. Flag a hand-written `data_plane.` name.
- Metrics and service checks that `agent-data-plane` puts directly into its data pipelines, such as the liveness
  signals, don't get a prefix. Their names start with `datadog.agent.data_plane.`, and code makes them with the
  `data_plane_telemetry_name!` macro. Flag a hand-written full name, in tests too, and flag the retired `adp.` and
  `datadog.agent_data_plane.` prefixes. The tests in `telemetry_names.rs` pin what the macros expand to.
- A metric measures what its name says, in that unit, and its type fits. A counter of events doesn't count payloads.
- Components emit the standard `component_*_total` metrics with a tag for the cause, such as
  `component_events_dropped_total` with `drop_reason`. Flag a component-specific name for the same thing.
- Each path that drops or changes input increments a counter. Count an outcome after it happens, such as bytes sent
  after a successful response.
<!-- /review -->

## Security

<!-- review:security -->
- Each `unsafe` block and `unsafe impl` has a `// SAFETY:` comment that says why its invariants hold.
- A route that changes runtime state, or that returns configuration, workload data, or captured traffic, uses
  `EndpointType::Privileged`. That endpoint requires a client certificate.
- Outside tests, code that builds a TLS config directly with `rustls`, and not with the `saluki-tls` builders, calls
  `ensure_client_config_fips_compliant` or `ensure_server_config_fips_compliant`.
- Flag `danger_accept_invalid_certs` outside tests, unless a setting turns it on and the code logs a warning.
- Flag logs, errors, and `Debug` output that can contain API keys, tokens, or passwords. Flare files that ADP returns
  to the Core Agent are fine, because the Core Agent scrubs each file that it adds to a flare.
- Scrubbing and obfuscation fail closed. Flag an error branch that returns or forwards the input unchanged.
<!-- /review -->

## Build and release plumbing

These rules cover the build and release files at the root of the repository, and code that depends on the platform.
Examples are the `Makefile`, `ci/`, `docker/`, `.gitlab-ci.yml`, and `Cargo.lock`.

<!-- review:build-plumbing -->
- A renamed or new build variable has the same name in every producer and consumer. This covers Make variables,
  Docker build `ARG` values, CI variables, and the `APP_*` variables that `lib/saluki-metadata/build.rs` reads.
- Developers build on macOS. Flag `Makefile` defaults from the host, such as `rustc -vV` or `uname`, that reach
  Linux container builds. Flag scripts that fail on an unknown architecture.
- In `Cargo.lock`, flag a downgrade of a crate that the pull request doesn't target.
- ADP builds for Linux, macOS, Windows, and AIX, which is big-endian. Flag code that assumes little-endian byte order
  at runtime, such as `from_ne_bytes` or `transmute` on bytes from outside the process, a union layout, or a tag at a
  fixed byte index. `make check-aix-cross` only type-checks.
<!-- /review -->

## Core crate

These rules cover the data model, the interconnect, the object pools, and the internal metrics registry in
`lib/saluki-core`, which every other crate uses.

<!-- review:saluki-core -->
Apply these rules to files under `lib/saluki-core`: the data model, the interconnect, the object pools, and the
internal metrics registry.

- The event types under `src/data_model/event/` are Saluki's own model. Flag a field or method on them that takes or
  returns a protocol type, such as an OTLP or protobuf type. Sources and decoders translate input into the model.
  Encoders translate the model into output, so one encoder works for events from every source. `DDSketch` and the
  `serde_json::Value` in log properties are part of the model. Payload types under `src/data_model/payload/` are
  transport-level and can hold types such as `http::Request`.
- `Opaque` events are the exception to the rule above. An `Opaque` holds a type name and encoded bytes, so that
  payloads outside the model can move through the topology. `saluki-common` defines it, and `src/data_model/event/`
  re-exports it. Don't flag its `Bytes` field. Flag an `Opaque` payload that a modeled event type can hold, and code
  that decodes `Opaque` data directly instead of with `try_decode`, which checks the type name first.
- When behavior depends on the input protocol, the event holds it in a typed field that the source sets at
  construction, as `TraceIngestInfo` does. Flag a new event method that gets the protocol from tags or attributes,
  because transforms can change or remove them.
- `Event` is as large as its largest variant, and it moves by value through each component. Each new field costs
  memory, and a field on the largest variant makes every event larger. Flag a new event field that nothing reads,
  even when the Datadog Agent has that field. A field is fine when the description names the stacked pull request
  that reads it. Flag a larger budget in `core_event_types_stay_within_size_budget` that the description doesn't
  explain.
- Each supervised child declares its own shutdown strategy, and its owner enforces exactly that strategy. Flag an owner
  that keeps back part of a child's grace period as a margin, passes its own deadline down to its children, or treats
  a child supervisor differently from a child worker. A child that overruns its grace period has a bug: fix the child
  and its tests, not the deadlines.
<!-- /review -->

## Project scope

- The `standalone` mode of `agent-data-plane` is left over from earlier development and testing. It isn't for
  production use, and supporting it shouldn't block feature development.
- `panoramic` under `bin/correctness/` is our black-box correctness and integration tool. `stele` is a library
  of simplified telemetry data types shared by the correctness tools. Neither replaces unit tests for the branches
  inside a crate, and neither is the Antithesis platform, which lives separately under `test/antithesis/`. See
  [Testing](./testing.md).
