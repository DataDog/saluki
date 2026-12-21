---
name: config-schema-update
description: Update the vendored configuration schema
disable-model-invocation: true
user-invocable: true
---
Read `docs/development/configuration-system.md` in the Saluki checkout if you have not already.

# /config-schema-update

Update the Datadog Agent schema in `lib/datadog-agent/config/schema/core/`, the overlay, and
downstream code. Adapt to the user's environment and preferences. Use the interactive review steps
unless the caller explicitly requests an unattended run. In that case, follow the unattended policy
below instead of asking for approval or leaving provisional decisions.

## Unattended policy

Resolve datadog-agent `main` to a full commit SHA and use that commit throughout. Account for every
changed setting, including how attribute changes affect existing support. Decide each group from the
upstream code, ADP consumers, and replay evidence:

- `ADDED_UNSUPPORTED`: Classify new forwarder, metrics, DogStatsD, OTLP, and traces keys as
  `support: none`. Track gaps in an issue. Avoid `severity: severe`, which can block startup.
- `ADDED_IGNORED`: Exclude unrelated new keys that ADP can safely ignore. Write an exclusion note.
- `DELETED`: Remove a setting that upstream removed. Check for renames and deliberate Saluki-only
  behavior before removing consumers.
- `PROMOTED`: Move a Saluki-only key that upstream adopted to the Datadog path. Keep one consumer
  and check its default, input handling, and compatibility.

Group related keys that share follow-up work. Read open Saluki issue bodies before proposing new
issues. Reuse an issue when it covers the group, and cite related issues in the body of a new one.
Use `Signal(source): description` for new-key issues and `Config: description` for other config
bugs. Select `area/config`, `Bits AI automated`, one type (`type/enhancement`,
`type/investigation`, or `type/bug`), and the applicable signal labels. Leave issues unassigned.

Use `issue: "#tbd-<group-slug>"` on overlay entries that need a new issue number. Use one stable,
lower-kebab-case slug per issue group. When an open issue already covers the group, link it by
number. Return the issue plan to the caller; do not file issues or publish the branch yourself.

Run the recorder with the caller's image overrides, if supplied. Keep the corpus within its existing
size and replay workload. Replace or consolidate less useful cases when new coverage is necessary.
Do not drop required coverage, bypass validation, or report success if recording or tests failed.
Report the upstream compare, counts, final dispositions by group, exact test commands and results,
and follow-up issues. Do not leave `TODO: review` markers or put an uncertainty list in the summary.

## Prepare the update

The schema comes from https://github.com/DataDog/datadog-agent, under `pkg/config/schema/yaml/`.
Prefer an existing checkout.

Before replacing the vendored copy, record keys changed by hand since the last update.
In interactive mode, ask the user how to handle local changes that upstream has not adopted. In
unattended mode, reconcile their intent outside the vendored snapshot and account for each change.

## Compare the schemas

Default to the latest schema from datadog-agent `main`. In interactive mode, check with the user if
unsure.

Compare the old upstream schema, the previous Saluki copy, and the new upstream schema. Review
setting leaves and their attributes, not only file diffs or key counts.

Separate these cases:

- New Datadog keys that need an ADP support decision.
- Saluki-only keys now defined upstream. These need to move to the Datadog configuration path.
- Local schema additions now adopted upstream. Usually only reporting is needed.
- Removed or renamed keys. Decide whether to retire their consumers or preserve as saluki-only.
- Changed types, defaults, environment bindings, constraints, or documentation. Trace their effects
  on parsing, translation, and runtime behavior, even when the key name is unchanged.

Record exact keys, changes, evidence, proposals, and decisions for review across sessions.
Proposals are not approvals.

## Update the vendored schema

Resolve the upstream revision to a commit SHA. Replace the snapshot with files from that commit,
not an edited working directory. Record the SHA in the vendored `_version.txt`.

Use your judgement to get the build and relevant tests passing. Use valid overlay entries, not a
placeholder classification. In interactive mode, mark provisional choices with `TODO: review`
comments in hand-edited sources and record them for user review. Do not weaken validation or tests.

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
question per group and wait for approval before finalizing the classification or filing an issue.
Verify the issue and link it from the overlay. In unattended mode, apply the policy above.

## Apply the decisions

In interactive mode, apply one approved decision at a time. Replace its provisional choices and
remove its review markers. Run `make build-schema-overlay` and check the build and relevant tests
before reviewing the next group. In unattended mode, apply all groups and verify the result before
recording. An optional diagnostic corpus recording can investigate a suspected behavior
change mid-review; the recorded corpus is refreshed once, below, after the groups are applied.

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

   Classifying a difference does not need a second approval round. Use the support review or the
   unattended policy for open support questions. Never regenerate the corpus to make an ADP-only
   fix pass.

## Verify the update

- Check that the generated model, classifier, and documentation agree.
- Account for every changed setting and local edit. Confirm removals were deliberate and no review
  markers remain. In interactive mode, confirm all decisions have approval.
- Confirm the corpus pin matches `_version.txt`, the corpus checks and replay tests pass, and
  every expectation edit and behavior difference is in the summary for the user.
- Summarize the revision, decisions, issues, and validation. In interactive mode, present this to
  the user before committing. In unattended mode, leave the tested commit unpublished for the
  caller.
