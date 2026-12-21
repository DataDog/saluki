---
name: config-schema-update
description: Update the vendored configuration schema
disable-model-invocation: true
user-invocable: true
---
Read `docs/development/configuration-system.md` in the Saluki checkout if you have not already.

# /config-schema-update

Update the vendored Datadog Agent schema, its overlay, and the code that uses them. Review decisions
with the user unless the caller asks for an unattended update.

## Unattended policy

Make the support decisions yourself. Use the upstream code, ADP consumers, and replay results to
explain the effect of each change, including changes to existing settings.

- `ADDED_UNSUPPORTED`: Use `support: none` for new forwarder, metrics, DogStatsD, OTLP, and traces
  keys, and for logs keys that affect ADP's native OTLP logs or check logs. Track the gaps in
  issues. Avoid `severity: high`, which can block startup.
- `ADDED_IGNORED`: Exclude unrelated new keys ADP can safely ignore, with an exclusion note.
- `DELETED`: Remove keys that upstream removed. Check for renames and deliberate Saluki-only
  behavior before removing consumers.
- `PROMOTED`: Move Saluki-only keys upstream adopted to the Datadog path. Keep one consumer.
  Check the default, input handling, and compatibility.

Plan one issue per group of keys or findings that share follow-up work. Read open Saluki issue
bodies, not just titles. Reuse an issue that covers the group and cite related issues in new issues.
Use `Signal(source): description` for new keys and `Config: description` for other config bugs.
Choose `area/config`, `Bits AI`, one of `type/enhancement`, `type/investigation`, or `type/bug`,
and the applicable signal labels. Leave issues unassigned.

Link reused issues by number. For a new issue, use one stable lower-kebab-case slug per group:

- In the overlay, use `issue: "#tbd-<group-slug>"`.
- In a known-bug replay expectation's `Cause`, use `issue: Some(0), // #tbd-<group-slug>`.
  The numeric placeholder lets the first turn run the full replay suite before the issue exists.

Give the caller the issue plan, the files with references, and the local commit. The caller files
issues and sends back the numbers. Replace the overlay markers and each marked `Some(0)` with the
real issue number, removing the replay comments. Check that no placeholders remain and rerun
validation before handing back the final commit for publication.

Use any recorder image overrides the caller supplies. Keep the existing recorder coverage. Add no
hand-written cases, generated groups, or variants. Change recorder cases only when the schema
requires it, such as when a depth representative no longer matches its class. Leave `SIZE_CAP`
and the depth budget unchanged.

In the PR summary, give the before and after corpus bytes and line counts alongside the upstream
keys added and removed. Explain how the schema changes account for any growth. If you can't
account for it, report the update as blocked. If the corpus exceeds 90% of `SIZE_CAP`, plan one
`Config:` issue to shrink it, or link an open issue that already tracks the work. This maintenance
issue doesn't need a marker in the code.

A successful recording and passing tests are required for the handoff.

## Prepare the update

The schema comes from https://github.com/DataDog/datadog-agent, under `pkg/config/schema/yaml/`.
Prefer an existing checkout. For an unattended update, use the caller's resolved Agent `main`
commit. If none is supplied, resolve `main` once and use that commit throughout. For interactive
updates, default to Agent `main` and ask the user if unsure.

Before replacing the vendored copy, identify local edits that upstream hasn't adopted. Ask how to
handle them in interactive mode. In unattended mode, reconcile each edit's intent outside the
vendored snapshot.

## Compare the schemas

Compare the old upstream schema, the previous Saluki copy, and the new upstream schema. Review
setting leaves and their attributes, not only file diffs or key counts.

Separate these cases:

- New Datadog keys that need an ADP support decision.
- Saluki-only keys now defined upstream. These need to move to the Datadog configuration path.
- Local schema additions now adopted upstream. Usually only reporting is needed.
- Removed or renamed keys. Decide whether to retire their consumers or preserve as saluki-only.
- Changed types, defaults, environment bindings, constraints, or documentation. Trace their effects
  on parsing, translation, and runtime behavior, even when the key name is unchanged.

Keep the exact keys, changes, evidence, and decisions for the summary and for later sessions.
In interactive mode, keep proposals separate from approved decisions.

## Update the vendored schema

Resolve the upstream revision to a commit SHA. Replace the snapshot with files from that commit,
not an edited working directory. Record the SHA in the vendored `_version.txt`.

Use valid overlay entries and keep validation and tests intact. In interactive mode, mark
provisional choices with `TODO: review` in hand-edited sources and record them for the user.

## Review support

Group related settings; split them when support differs by pipeline or signal. Compare pinned
upstream code with ADP consumers and tests. Check existing issues and pull requests.

Review the Agent's configuration loading and reading code in the same pass: diff
`pkg/config/setup/`, `comp/core/config/setup.go`, and the model, getter and environment code the
corpus lists name, between the old pin and the new one. A new or changed load-time write, getter
result, or environment binding is an upstream behavior change that no re-recording can reveal
unless a case triggers it, so bring it into the same discussion and name the case that will
trigger it. Splitting a batch checks sources, not values: a generated batch that sets both a
write's trigger and its target from the same source can record the derived value as the target's
own, so give that target its own case.

Use the overlay's existing meanings and exclusion-note format, described under "Support
classifications" in `docs/development/configuration-system.md`.

In interactive mode, present the keys, changes, effect on users, evidence, and proposal. Ask one
question per group. Get approval before finalizing a classification or filing an issue. Verify
any issue you file and link it from the overlay.

## Apply the decisions

In interactive mode, replace provisional choices and remove review markers one approved group at a
time. Run `make build-schema-overlay` and check the build and relevant tests before the next group.
In unattended mode, apply and check all decisions before recording. You can make a diagnostic
recording during interactive review to investigate a suspected behavior change.

- Update `schema_overlay.yaml`.
  Follow the workflows in `docs/development/configuration-system.md` for model and translation
  changes.
- Reconcile changed schema types with deserialization, translation, and consumers. Do not weaken the
  schema to make old code compile.
- Check that new schema defaults do not replace runtime-derived values with placeholders.

## Record the corpus

Record once, after the decisions are applied and the generated code has settled. Recording between
classification steps goes stale when a key moves between modeled, unsupported, and excluded. See
`lib/datadog-agent/config-recorder/README.md` for the recorder, cases, and checks in full; these
are the steps and what to look for.

1. Follow the README's pin-bump steps: update the reader's lists of sources, getters and groups
   against `pkg/config/model/types.go` at the new pin, and bump `REVIEWED_AT_AGENT_COMMIT`, once
   per pin. A new pin downloads Go modules the cache lacks; if the host's `GOPROXY` is unreachable,
   set a reachable one for the run (for example `GOPROXY=https://proxy.golang.org,direct`).
2. Run `make build-agent-config-corpus`. A pin bump can break the recorder's compilation or a
   getter API it calls; repair it and show the repair in the summary. Do not add compatibility
   layers for breakage that has not happened.
3. Review the corpus diff. A changed record usually means changed Agent behavior; summarize the
   changes for the user by key and by behavior. Not behavior changes:
   - A section crossing the batch size threshold renames its batches and redistributes its keys; every
     check's origin is stable across those renames and splits.
   - A depth row changes only when the pinned representative's class is actually affected by the
     schema change, not because a new key sorts earlier. A pin that no longer matches the schema
     fails generation with what to update.
4. Check coverage. A new modeled or unsupported key needs a breadth record; new upstream behavior
   found in the support review needs the triggering case named there (the README's "Adding a
   case"). A changed `startup-failed` case line, or a changed startup error message, means the
   Agent now fails differently at startup; report it. The pin-match and inputs-digest checks must
   pass.
5. Run the replay tests: `cargo nextest run --lib -p agent-data-plane-config-system
   corpus_replay`. A failing check is a difference between ADP and the recorded Agent result.
   Keys that became supported since the last recording are now in the baseline case, so their
   value checks run for the first time; triage their differences here.
   Expectations name checks by their stable origin, not by batch name or update position, so
   inserting an update of another key leaves existing identities unchanged. Updates of the same
   key are distinguished by their occurrence. Decide each difference:
   - Intentional ADP behavior: state the exact expected value and the reason in the typed
     expectation beside the replay code.
   - Known bug: record the precise current result, the desired result (normally the recorded
     Agent result), and the reason. A fix changes the current result, so the expectation is
     edited in the same change that fixes the production code.

   Classify replay differences without a separate approval round. Use the current review mode for
   open support decisions. Keep the recorded Agent behavior intact when fixing ADP.

## Verify the update

- Check that the generated model, classifier, and documentation agree.
- Account for each changed setting and local edit. Verify that removals are deliberate and no
  `TODO: review` markers remain. For interactive updates, confirm the user approved the decisions.
- Confirm that the corpus pin matches `_version.txt` and that the corpus checks and replay tests pass.
- Report the upstream compare link, key counts, decisions by group, and follow-up issues. Include
  the exact test commands and results, expectation edits, and behavior differences. In interactive
  mode, give this summary before committing. For unattended updates, explain the final decisions
  in the summary rather than listing uncertainties for the reviewer.
