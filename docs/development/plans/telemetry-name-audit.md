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
- `intake_from` checks presence, exact counts, and absence (`count: 0`) of the selected items, and which sender
  delivered them. An absence needs an earlier step that expects the same items from a sender, so that it cannot pass
  because nothing was sent.
- `intake_has_metric` checks the type, the tags, and the value of one series.
- The gap is selection. `intake_from` selects metrics by one positive `name_prefix`, and `intake_has_metric` by one
  exact name. No step can select by a pattern, by a sender, or by the names that do *not* match a set of prefixes.

## Decisions

- **Extend the intake steps instead of adding a step for this problem.** A general metric selector lets cases check the
  presence, absence, counts, and values of any telemetry, not only telemetry names. The audit is one use of it. The
  expectations stay in the steps that have them: presence, counts, and absence in `intake_from`, and type, tags, and
  value in `intake_has_metric`. This follows the review of
  [#3973](https://github.com/DataDog/saluki/pull/3973#pullrequestreview-6415437429).
- **The approved prefixes are our own policy, not a copy of the billing allowlist.** The billing allowlist lives in
  `ddoghq/dd-analytics`, which another team owns. It is large, and it now holds `datadog.agent_data_plane.*`, which ADP
  must not use again. The approved list starts as `datadog.agent.` only. Each other entry needs a comment that names the
  billing allowlist entry that covers it, and the reason that ADP does not send the name under `datadog.agent.`.
- **One list.** The approved prefixes live in one module of panoramic. The automatic audit reads the module. The idle
  case writes the prefixes in its YAML, and a unit test checks that they are the same as the module's. Cases can allow
  extra names, but cannot remove prefixes.
- **The sender decides what is ADP's.** A name belongs to ADP when it arrives in a request from the `adp` sender. A
  request that has no known `User-Agent` cannot be ruled out, so a selector with `sender` also selects its items.
- **Two strengths of the rule.**
  - *Strict*: every name from ADP must start with an approved prefix. This is only correct when the case sends no
    load, because otherwise ADP also forwards the names of the load.
  - *Namespace*: every name from ADP that starts with `datadog.` must start with an approved prefix. This is correct
    in almost every case, because fixtures seldom send `datadog.*` names. It would have caught IR-64443.
- **The automatic audit is a planned step, not a hidden check.** Panoramic adds it to the procedure at plan time. It
  shows in `panoramic plan`, in `result.json`, and in the terminal like any other assertion.
- **The `compare` filter stays.** The audit covers the names that the filter hides. The filter does not change.

## Design

### A metric selector

The `select` of `intake_from` for `metrics` becomes a selector. All the fields of a selector must hold:

| Field | Selects |
|---|---|
| `name` | The series with this exact name, or with one of the names of a list. |
| `name_prefix` | The series whose name starts with the prefix, or with one of the prefixes of a list. |
| `name_regex` | The series whose name matches the regular expression anywhere. Write `^` and `$` to anchor it. Panoramic already depends on the `regex` crate. |
| `tags` | The series that hold each of these tags, as `intake_has_metric` matches them with `tags_match: subset`. |
| `sender` | The items of the requests from this sender, and of the requests that have no known `User-Agent`. |
| `not` | The series that the selector in it does not select. With a list of selectors, the series that none of them selects. |

`{name_prefix: <prefix>}` keeps its meaning, so the existing cases do not change. A selector with no field selects every
series. Planning rejects a `name_regex` that does not compile.

An exception for one name uses `name`, not `name_prefix`. As a prefix, `datadog.dogstatsd.client.metrics` would also
exempt `datadog.dogstatsd.client.metrics_extra`. The fields of one selector must all hold, so an exception for names and
an exception for prefixes are two selectors in the list of `not`.

Changes to `intake_from` that come with the selector:

- **Sender-scoped absence.** With `select.sender`, a `count: 0` step checks that the sender sent none of the selected
  items. Today an absence covers every sender.
- **The absence rule.** An absence with `select.sender` needs an earlier procedure entry with a step that expects any
  item from that sender at the same intake. This shows that the sender delivered to the intake, so the absence is not
  empty by accident. An absence without `select.sender` keeps today's rule: an earlier step with the same `select`.
- **No top-level `sender` with `select.sender`.** The selector already names the sender.
- **The failure message lists names.** A failed absence of metrics lists each selected name once, with the sequence
  number of the first request that carried it. The step already keeps the requests that carried selected items, with
  the keys redacted.

An absence watches only the selected items. The liveness gauge every 15 seconds does not restart `settle`, because the
gauge has an approved name and the audit does not select it.

Examples:

```yaml
# Presence: ADP sent at least one metric to this intake.
- {step: intake_from, on: intake, telemetry: metrics, select: {sender: adp}, timeout: 2m}
# Absence, strict rule: ADP sent no name outside the approved prefixes.
- step: intake_from
  on: intake
  telemetry: metrics
  select: {sender: adp, not: {name_prefix: ["datadog.agent."]}}
  count: 0
  settle: 20s
  timeout: 1m
# Absence, namespace rule, with a name that the fixture sends.
- step: intake_from
  on: intake
  telemetry: metrics
  select:
    sender: adp
    name_prefix: "datadog."
    not:
      - {name_prefix: ["datadog.agent."]}
      - {name: ["datadog.dogstatsd.client.metrics"]}
  count: 0
  settle: 20s
  timeout: 1m
# Count: exactly 3 points of series that match a pattern and hold a tag.
- {step: intake_from, on: intake, telemetry: metrics, select: {sender: adp, name_regex: '^app\.(count|rate)$', tags: ["env:test"]}, count: 3, timeout: 2m}
```

Later, `intake_has_metric` can take the same selector in place of `name`, so that a value check can select its series
by a pattern or by tags. The audit does not need this, so it is an optional row of the stack.

### The idle case

A new integration case, `test/integration/cases/adp-self-telemetry-names`:

- One `agent-adp` participant and one `datadog-intake`. ADP has the DogStatsD, OTLP, and APM receivers on, so that
  each source that emits telemetry at startup runs.
- No load. A `process_stable_for` step lets several flush intervals pass. The liveness gauge comes every 15 seconds.
- One entry with two presence steps: `select: {sender: adp}` and `select: {sender: agent}`. These pass on a build with
  any liveness name, and they satisfy the absence rule for the next entry.
- One entry with two absences:
  - Strict rule on ADP: `select: {sender: adp, not: {name_prefix: ["datadog.agent."]}}`.
  - The names of ADP that the Core Agent forwards:
    `select: {sender: agent, name_regex: 'data_plane|\.adp\.', not: {name_prefix: "datadog.agent.data_plane."}}`. The
    `\.adp\.` token catches the old `datadog.agent.adp.*` names. A bare `adp` matches unrelated names, such as
    `loadpercent`.
- Last, `intake_has_metric` for `datadog.agent.data_plane.running`. Panoramic does not run the steps after a failed
  step. If this step came first, a build that sends the liveness gauge under a wrong name would fail it, and the name
  check would never run.

### The automatic audit

At plan time, panoramic appends an `intake_from` absence with the namespace rule for each `datadog-intake`
participant that an `agent-adp` participant connects to as `intake`:

```yaml
select:
  sender: adp
  name_prefix: "datadog."
  not:
    - {name_prefix: [<approved prefixes>]}
    - {name: [<allowed names>]}
count: 0
settle: 20s
```

The step runs after the last entry of the procedure, in its own entry, so that it sees everything that the case made
ADP send.

- A case changes the audit with a top-level key:

  ```yaml
  telemetry_name_audit:
    allow: [datadog.example.fixture]  # names that the fixture sends under datadog.*
  ```

  `telemetry_name_audit: {enabled: false, reason: <text>}` turns the audit off. Planning rejects `enabled: false`
  without a `reason`.
- Not every case has a step that shows that ADP delivered metrics, so the audit does not need the absence rule. Its
  report says how many metrics requests from ADP it read, so that an empty pass is visible. The idle case covers the
  audit without that gap.
- The audit has its own time budget, outside the case timeout. This budget works like the observation period after
  the procedure. Without it, a case that uses its whole timeout fails on the audit.
- The audit does not run when the procedure did not pass. Its result is then `not_run`, like any later step.

## Stack

| # | Pull request | Status |
|---|---|---|
| 1 | Add the metric selector to `intake_from`: `name` and `name_prefix` with lists, `name_regex`, `tags`, `sender`, and `not` with a list. Add the sender-scoped absence, its absence rule, and the list of names in its failure message. Add the module of approved prefixes, unit tests, and the selector's section in `panoramic.md`. | Done |
| 2 | Add the idle case. Run it against a build from before [#3725](https://github.com/DataDog/saluki/pull/3725) (`41fdf5524e8^`) to show that it fails on `datadog.agent_data_plane.running`, and against `main` to show that it passes. Record the names that ADP sends when it is idle in this file. | Done |
| 3 | Add the automatic audit to planning, with `telemetry_name_audit`. Run every case. Add `allow` entries, or fix ADP, for each case that fails. | Done |
| 4 | Optional: let `intake_has_metric` take the selector in place of `name`. | To do |
| 5 | Move the lasting guidance into `panoramic.md` and `testing.md`, link the audit from the comment on `is_internal_telemetry_name`, and delete this file. | To do |

### Findings of the idle case

On `main`, with the DogStatsD, OTLP and APM receivers on and no load, ADP sends these names:

- `datadog.agent.data_plane.running`
- `datadog.trace_agent.events.max_eps.current_rate`, `datadog.trace_agent.events.max_eps.max_rate`,
  `datadog.trace_agent.events.max_eps.reached_max`, `datadog.trace_agent.events.max_eps.sample_rate`,
  `datadog.trace_agent.sampler.rare.shrinks` and `datadog.trace_agent.sampler.size`, from the APM pipeline

ADP sends the trace-agent's names directly, so `datadog.trace_agent.` is an approved prefix. Against a build from before
#3725, the strict rule fails on `datadog.agent_data_plane.running`. No check metric of the Core
Agent arrives from the `adp` sender, so the strict rule needs no exception for checks. The Core Agent sends the telemetry
of ADP to the Agent telemetry intake, which the case does not record, so the check of the Core Agent is only a
tripwire.

The case does not check the service check `datadog.agent.data_plane.up`, because `intake_from` does not read service
checks. It also watches only for about two minutes after ADP starts, so it misses a name that ADP sends less often, or
only when it stops.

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
- **How many existing cases fail the namespace rule?** Answered by pull request 3. Seven OTLP cases failed on
  `datadog.otel.gateway.configured`, which ADP sends under the Agent's name, so that one name is approved in
  `APPROVED_NAMES`. About forty DogStatsD and APM cases failed on `datadog.dogstatsd.client.*`, which ADP forwards from
  the DogStatsD clients of the Agent's other processes. On Windows, one case failed on
  `datadog.process.agent`, which the process-agent sends through DogStatsD. The audit skips both groups of names through
  `FORWARDED_PREFIXES`, so a case cannot allow them.
- **Can the Metrics team give us a machine-readable copy of the standard metric allowlist?** With one, a test could
  check that each approved prefix is on the billing allowlist. This is the long-term action item of the postmortem,
  and is not part of this plan.

## Out of scope

- Telemetry that no case makes ADP send, such as names on error paths. A case that triggers the path covers it.
- Service checks. They are not billed. The selector can take service checks later, for name consistency.
- The Datadog Agent's own telemetry. The audit checks only what the `adp` sender sends, plus the names of ADP that the
  Core Agent forwards in the idle case.
