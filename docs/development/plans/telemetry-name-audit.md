# Telemetry name audit plan

This document tracks new checks for the panoramic suites. A check fails when Agent Data Plane (ADP) sends its own
telemetry under a name that billing does not classify as a standard metric. Each pull request in the [stack](#stack)
marks its own row as done. The last one moves the lasting guidance into
[Panoramic cases](../panoramic.md) and [Testing](../testing.md), and deletes this file.

## Background

From Sep 3 to Dec 7, 2026, ADP sent its liveness gauge as `datadog.agent_data_plane.running`. The standard metric
allowlist covers `datadog.agent.*`, but not `datadog.agent_data_plane.*`, so customers paid for the gauge as a custom
metric. See the [postmortem of IR-64443](https://app.datadoghq.com/notebook/16711291).

[saluki#3779](https://github.com/DataDog/saluki/pull/3779) attacks the problem from the inside. All ADP telemetry
names come from macros in `bin/agent-data-plane/src/telemetry_names.rs`, and a test flags string literals that use a
known current or retired prefix. That test has limits:

- It scans `bin/agent-data-plane` only. Libraries also make names that go to the intake, such as the OTLP usage
  beacons in `lib/saluki-components/src/sources/otlp/metrics/translator/usage_beacons.rs` and the `datadog.trace_agent.*`
  names in `lib/saluki-components/src/sources/apm/`.
- It does not catch a prefix that it does not know about.
- It reads source code, not what ADP sends.

The panoramic suites did not catch the problem either:

- The `compare` step removes each metric whose name starts with `datadog.` from both sides before it compares them
  (`is_internal_telemetry_name` in `bin/correctness/panoramic/src/steps/analysis/metrics/mod.rs`). The Agent and ADP
  send different internal telemetry, so the filter is necessary for the comparison, but it also hides every
  `datadog.*` name that ADP sends.
- The cases that check the liveness gauge look for it by its exact name. No step asks which other names ADP sent.

This plan adds the check from the outside: the harness looks at what reaches the mock intake.

## Goal

- A case fails when ADP sends a metric of its own whose name does not start with an approved prefix.
- The check covers names that ADP makes in any crate, and prefixes that nobody has seen before.
- The check runs in as many cases as possible, so that telemetry that only some configurations emit is covered too.

## What the harness already has

- The mock intake keeps a record of each metrics request, with its headers and its series, on
  `/metrics/dump_requests`.
- `bin/correctness/panoramic/src/steps/intake/sender.rs` maps the `User-Agent` header of a request to a sender:
  `agent-data-plane/` is `adp`, `datadog-agent/` is `agent`, and `Datadog Trace Agent/` is `trace-agent`.
- `intake_from` selects items by a positive `name_prefix`. No step can select the names that do *not* match a set of
  prefixes.

## Decisions

- **The approved prefixes are our own policy, not a copy of the billing allowlist.** The billing allowlist lives in
  `ddoghq/dd-analytics`, which another team owns. It is large, and it now holds `datadog.agent_data_plane.*`, which ADP
  must not use again. The approved list starts as `datadog.agent.` only. Each other entry needs a comment that names the
  billing allowlist entry that covers it, and the reason that ADP does not send the name under `datadog.agent.`.
- **One list.** The step, the idle case, and the automatic audit read the approved prefixes from one module of
  panoramic. Cases can add names, but cannot remove prefixes.
- **The sender decides what is ADP's.** A name belongs to ADP when it arrives in a request from the `adp` sender. A
  request that has no known `User-Agent` fails the check: the check cannot tell who sent it.
- **Two strengths of the rule.**
  - *Strict*: every name from ADP must start with an approved prefix. This is only correct when the case sends no
    load, because otherwise ADP also forwards the names of the load.
  - *Namespace*: every name from ADP that starts with `datadog.` must start with an approved prefix. This is correct
    in almost every case, because fixtures seldom send `datadog.*` names. It would have caught IR-64443.
- **The automatic audit is a planned step, not a hidden check.** Panoramic adds it to the procedure at plan time. It
  shows in `panoramic plan`, in `result.json`, and in the terminal like any other assertion.
- **The `compare` filter stays.** The audit covers the names that the filter hides. The filter does not change.

## Design

### The `intake_metric_names` step

A new assertion in `bin/correctness/panoramic/src/steps/intake/`:

```yaml
- step: intake_metric_names
  on: intake-adp
  sender: adp
  rule: strict              # or: namespace
  allow: [app.legacy_name]  # optional: extra full names that the case accepts
  min_names: 1              # optional: fail when fewer names than this arrived from the sender
  select: {name_contains: [data_plane]}  # optional: check only the names that hold one of these substrings
  observe: 20s
  timeout: 2m
```

- The step reads `/metrics/dump_requests` and keeps the requests from `sender`.
- It observes the intake for a fixed `observe` window, and then reads the requests once. A new request does not start
  the window again. ADP sends the liveness gauge every 15 seconds, so a wait for a quiet period would never end while
  ADP runs. The default window, 20 seconds, holds at least one liveness interval and one flush. `intake_settled` uses a
  quiet window for a different purpose and keeps every window shorter than 15 seconds for the same reason.
- With `select`, the step checks only the names that hold one of the substrings. Use substrings that do not occur in
  unrelated names: `data_plane`, or a delimited token such as `.adp.`, not a bare `adp`.
- It fails on each name that the rule rejects. The message lists each rejected name once, with the sequence number of
  the first request that carried it. A failure keeps the requests that carried rejected names as a file of the intake,
  with the same header redaction as `intake_from`.
- It fails on each metrics request that has no known `User-Agent`.
- `min_names` keeps the step from passing on an empty intake.
- The unit tests use the scripted intake that `settled.rs` and `sender.rs` already use.

### The idle case

A new integration case, `test/integration/cases/adp-self-telemetry-names`:

- One `agent-adp` participant and one `datadog-intake`. ADP has the DogStatsD, OTLP, and APM receivers on, so that
  each source that emits telemetry at startup runs.
- No load. A `process_stable_for` step lets several flush intervals pass. The liveness gauge comes every 15 seconds.
- `intake_metric_names` with `sender: adp`, `rule: strict`, and `min_names: 1`, so that the case cannot pass when ADP
  sends nothing.
- `intake_has_metric` for `datadog.agent.data_plane.running`, after the name check. Panoramic does not run the steps
  after a failed step. If this step came first, a build that sends the liveness gauge under a wrong name would fail it,
  and the name check would never run.
- The telemetry that the Core Agent forwards for ADP arrives from the `agent` sender. A second `intake_metric_names`
  step on the `agent` sender has `select: {name_contains: [data_plane, .adp.]}`. Each name that it selects must start
  with `datadog.agent.data_plane.`. The `.adp.` token catches the old `datadog.agent.adp.*` names.

### The automatic audit

At plan time, panoramic appends one `intake_metric_names` step with `rule: namespace` for each `datadog-intake`
participant that an `agent-adp` participant connects to as `intake`. The step runs after the last entry of the
procedure, in its own entry, so that it sees everything that the case made ADP send.

- A case changes the audit with a top-level key:

  ```yaml
  telemetry_name_audit:
    allow: [datadog.dogstatsd.client.metrics]  # names that the fixture sends under datadog.*
  ```

  `telemetry_name_audit: {enabled: false, reason: <text>}` turns the audit off. Planning rejects `enabled: false`
  without a `reason`.
- The audit has its own time budget, outside the case timeout. This budget works like the observation period after
  the procedure. Without it, a case that uses its whole timeout fails on the audit.
- The audit does not run when the procedure did not pass. Its result is then `not_run`, like any later step.

## Stack

| # | Pull request | Status |
|---|---|---|
| 1 | Add the `intake_metric_names` step with `rule`, `allow`, `min_names`, `select`, and `observe`, the module of approved prefixes, unit tests, and the step's section in `panoramic.md`. | To do |
| 2 | Add the idle case. Run it against a build from before [#3725](https://github.com/DataDog/saluki/pull/3725) (`41fdf5524e8^`) to show that it fails on `datadog.agent_data_plane.running`, and against `main` to show that it passes. Record the names that ADP sends when it is idle in this file. | To do |
| 3 | Add the automatic audit to planning, with `telemetry_name_audit`. Run every case. Add `allow` entries, or fix ADP, for each case that fails. | To do |
| 4 | Move the lasting guidance into `panoramic.md` and `testing.md`, link the audit from the comment on `is_internal_telemetry_name`, and delete this file. | To do |

To run a case against the old build, build the integration image with `ADP_IMAGE` set to an ADP image from that
commit, and pass the image to panoramic with `--set`.

## Open questions

- **Does the Core Agent send its own check metrics through ADP in these cases?** The `compare` filter also removes
  `system.*`, `docker.*`, `container.*`, and `n_o_i_n_d_e_x*`, which suggests that the ADP intake receives them. If they
  arrive from the `adp` sender, the strict rule rejects them. Then the idle case either turns the Agent's checks off,
  or the strict rule skips names that come from checks. Pull request 2 answers this from the first run.
- **Which names does ADP send directly today?** The liveness gauge, the OTLP usage beacons (`datadog.agent.otlp.*`),
  and maybe the `datadog.trace_agent.*` names of the APM source. If ADP sends `datadog.trace_agent.*` directly, it
  needs an entry in the approved list. Pull requests 2 and 3 answer this.
- **How many existing cases fail the namespace rule?** Cases that forward DogStatsD client telemetry
  (`datadog.dogstatsd.client.*`) may send `datadog.*` names from the fixture. Pull request 3 finds them.
- **Can the Metrics team give us a machine-readable copy of the standard metric allowlist?** With one, a test could
  check that each approved prefix is on the billing allowlist. This is the long-term action item of the postmortem,
  and is not part of this plan.

## Out of scope

- Telemetry that no case makes ADP send, such as names on error paths. A case that triggers the path covers it.
- Service checks. They are not billed. The step can take service checks later, for name consistency.
- The Datadog Agent's own telemetry. The audit checks only what the `adp` sender sends, plus the names of ADP that the
  Core Agent forwards in the idle case.
