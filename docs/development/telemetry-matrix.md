# Trace telemetry matrix

This page explains the trace telemetry matrix and the rule for keeping it current. Read it before you work on trace
telemetry or add a `datadog.trace_agent.*` metric. The tracking issue is
[#3014](https://github.com/DataDog/saluki/issues/3014).

Paths and field names can move. If you find this page out of date, update it in the same change.

## What the matrix is

The matrix is `lib/datadog-agent/telemetry/telemetry_matrix.yaml`. It's the inventory of trace telemetry for ADP. It
holds:

- `trace_agent_metrics`: one entry for each `datadog.trace_agent.*` metric that the Go trace-agent emits. Each entry
  says what the metric represents, where it applies, and what ADP does about it.
- `adp_only_metrics`: the ADP series that have no Go equivalent.

The file is the source of truth for the state of trace telemetry in ADP. Keep it as current as the code. No test checks
the file yet, so a reviewer is the only check.

The header of the file defines the fields and the statuses. This page repeats them. If the two differ, the header
wins: fix this page.

## Fields

A `trace_agent_metrics` entry has these fields:

| Field | Meaning |
|---|---|
| `name` | The Go metric name |
| `family` | The group that the metric belongs to |
| `description` | What the metric represents |
| `applies_to` | The paths that produce it in the trace-agent: `native_traces` or `otlp`, or both |
| `status` | One of the statuses in the next section |
| `adp_name` | The ADP series that answers the same question, or a candidate. Write registry names as the code registers them. The bootstrapper adds the `data_plane.` prefix. |
| `issue` | The issue that tracks it. Required for `planned`. |
| `reason` | Why ADP doesn't emit it. Required for `ignored` and `not_planned`. |
| `notes` | Anything else worth knowing |
| `verified_by` | The test that compares the metric against the trace-agent |

An `adp_only_metrics` entry has `name`, `description`, `status`, `issue`, and `notes`.

### `applies_to`

- `native_traces` means traces in Datadog's native format that Datadog tracers send, on port 8126.
- `otlp` means OTLP traces.

These values describe the kind of trace. They don't say which process handles it. The trace-agent or ADP can handle
either kind.

## Statuses

| Status | Meaning | Requires |
|---|---|---|
| `emitted` | ADP emits it under the Go name | |
| `mapped` | ADP has a similar series under another name. It is a separate metric, not the Go metric, and `adp_name` names it. | `adp_name` |
| `planned` | ADP plans to emit it | `issue` |
| `forwarded` | The trace-agent emits it while ADP only forwards the endpoint. ADP emits nothing. | |
| `not_planned` | ADP could emit it, but no one plans to | `reason` |
| `ignored` | A Go-only concept that ADP deliberately doesn't reproduce | `reason` |
| `unknown` | Not investigated yet, or the answer depends on a decision in `issue` | |

Use `emitted` only when the ADP series is the same metric. A series that differs in unit, scope, counting point or tags is
a separate metric.

### Choose a status

Pick the first line that fits:

1. ADP emits the metric under the Go name: `emitted`.
2. ADP emits a similar series under another name: `mapped`. It is a separate metric. Write that name in `adp_name`, and
   say in `notes` how it differs.
3. The trace-agent still emits the metric, because ADP only forwards the endpoint: `forwarded`.
4. The metric reports a Go-only concept, such as a feature flag that ADP doesn't have: `ignored`. Write the reason.
5. Someone plans to emit it: `planned`. Link the issue. Don't use `planned` without one.
6. ADP could emit it and no one plans to: `not_planned`. Write the reason.
7. No line fits, or the answer waits on a decision: `unknown`. Link the issue when there is one.

Prefer `unknown` to a guess. A wrong status misleads the next reader more than an honest `unknown`.

When a test compares a metric against the trace-agent, write the test in `verified_by`.

## Keep it current

<!-- review:telemetry-matrix -->
Ensure that `lib/datadog-agent/telemetry/telemetry_matrix.yaml` is updated accordingly when a PR takes any of these
actions:

- adds, renames, or removes a `datadog.trace_agent.*` metric
- changes what a `datadog.trace_agent.*` metric measures
- adds an ADP-only trace series
- changes who emits a metric, such as when ADP takes over an endpoint that it only forwarded before

Flag a pull request that does one of these and leaves the matrix unchanged, because the matrix records which trace
metrics ADP covers. Flag an entry that breaks the field rules: `planned` needs `issue`, `ignored` and
`not_planned` need `reason`, and `mapped` needs `adp_name`.
<!-- /review -->

When you change the matrix, also check that:

- the `status` still matches the code
- the `applies_to` values still match the paths that produce the metric
- a new `planned` entry links to an issue
