# Config Translation Recovery

This is the plan for this work. Each pull request checks off its item in the [Plan](#plan) section, and the last one
deletes this file.

## Background

The Agent Data Plane (ADP) reads local configuration before it can connect to the core Agent. In
standalone mode, ADP uses only those local inputs. In connected mode, ADP merges the Agent's first
snapshot with the local inputs. The Agent can then send one setting at a time or replace its entire
contribution with another snapshot, for example after a reconnect.

Each time, `agent-data-plane-config-system` deserializes the inputs and translates them into one
`SalukiConfiguration`. The [translator](../../../lib/agent-data-plane-config-system/src/translators/datadog_translator.rs) can report several bad
settings in one pass. Today, any translation error prevents ADP from accepting the result. This
protects readers from partially initialized fields and keeps bad inputs out of the next update.

### Glossary

- Schema overlay: `schema_overlay.yaml`, the hand-edited list of Datadog settings and how ADP
  supports each one. The build generates the witness from it.
- Witness: The generated interface that visits supported Datadog settings. `DatadogTranslator`
  implements its `consume_*` methods.
- Leaf: The generated description of one supported setting. Today a `Leaf` holds the setting's
  dotted key and a function that reads its value.
- Source layer: A `SourceTree` holding the local inputs or the Agent's contribution. A map or list
  can be a single setting.
- Provenance: Whether a setting is explicit or defaulted. An explicit local value wins over an Agent
  default. An explicit Agent value wins over both.
- Candidate: The tentative sources and the model ADP builds from them before publication.
- Accepted: The inputs and typed model ADP committed together. A running component may still use a
  startup value.

## Problem

Consider an ADP instance with `dogstatsd_workers_count: 4` and `log_level: warn`. The Agent sends a
negative worker count and changes the log level to `error`. Both inputs deserialize. Translation
rejects the worker count because the destination type is unsigned.

| How the changes arrive | Worker count ADP accepts today | Log level ADP accepts today |
| --- | --: | --- |
| Two separate updates | 4 | `error` |
| One replacement snapshot | 4 | `warn` |
| A correction to 6 workers after the rejected snapshot | 6 | `warn` |

The Agent never hears about the rejection. The stream (`comp/core/configstream` in DataDog/datadog-agent) sends
current state on subscription or a sequence gap. Correcting the worker count sends just that key.
ADP can miss the log-level change indefinitely. The same problem affects removals: a stale override
can survive a snapshot that should have cleared it.

At startup ADP cannot fall back to a previous configuration. A schema default may be safe for one
setting but redirect traffic or drop a masking rule for another. Ignoring an error lets the
Rust initializer choose. For example, skipping the assignment of an invalid DogStatsD port leaves
`0`, which disables UDP. The Agent schema default is `8125`.

Today `TranslateError` identifies the setting and can carry text and a cause. It cannot say which
substitution is safe, or tell an operator whether ADP made that substitution.

The translator also spells out the setting's key as a string wherever it creates an error, logs a
warning or looks up provenance. A mistyped key blames the wrong setting in an error. In a provenance
lookup it silently reads as a default.
[DataDog/saluki#2199](https://github.com/DataDog/saluki/issues/2199) and
[DataDog/saluki#2564](https://github.com/DataDog/saluki/issues/2564) describe the two halves of this
problem.

## Solution

Recover individual settings before publishing one complete configuration. Each setting can declare a
recovery policy in the schema overlay, with one action for each of three contexts:

| Context | When it applies | Available actions |
| --- | --- | --- |
| Local | Every local load, in standalone and connected mode | `Reject`, `Defer` or `UseSchemaDefault` |
| Initial | The first Agent snapshot | `Reject` or `UseLocalOrDefault` |
| Update | Later partials and snapshots, including reconnects | `RejectUpdate`, `UseLocalOrDefault` or `KeepPrevious` |

The contexts are separate because ADP has different values to fall back on in each. At Local, only
the schema default is available. At Initial, the local configuration may also supply a value. On an
update, ADP also has the previous accepted Agent setting. The first snapshot after a reconnect is an
update because ADP is already running with an accepted configuration.

`Reject` at Local or Initial stops ADP from starting. `Defer` lets the first Agent snapshot decide
whether a bad local value matters. If the Agent's value wins, ADP starts. If the bad local value
still wins, ADP stops. In standalone mode no snapshot follows, so `Defer` stops ADP immediately. A
setting that ADP needs to reach the Agent, such as `cmd_port`, must not use `Defer` because no
snapshot can correct it in time.

`UseLocalOrDefault` uses the local value if there is one and the schema default otherwise. Suppose
the local configuration sets `dogstatsd_port: 8126` and the first Agent snapshot carries an explicit
`-1`. ADP starts with port 8126. Without the local value, it starts with the schema default, 8125.

The worker count could declare this policy:

```yaml
dogstatsd_workers_count:
  support: partial
  pipelines: [dogstatsd]
  description: "Number of DSD processing workers"
  recovery:
    local: defer
    initial: use_local_or_default
    update: keep_previous
```

The build copies the policy into the setting's leaf. The generated driver passes that leaf to the
setting's `consume_*` method, and any `TranslateError` the method creates carries it. The method
reports what went wrong, and the overlay says what to do about it. Nobody types the key, so a typo
cannot select another setting's policy. A setting without a policy rejects in every context,
as all settings do today.

On an update, this policy keeps the previous worker count. In the mixed snapshot above, ADP would
retain four workers, accept `error` and warn about the worker count. A later correction would yield
six workers and `error`. Either delivery pattern would produce the same accepted configuration.

Recovery never writes a value into `SalukiConfiguration`. It corrects the inputs and translates them
again. Suppose the first Agent snapshot carries `dogstatsd_port: -1` and there is no local value:

1. `consume_dogstatsd_port` records an error and does not write a value.
2. The policy for Initial is `UseLocalOrDefault`, so ADP removes the port from the Agent's settings
   and discards the partly built configuration.
3. ADP translates the corrected inputs. Deserialization supplies the schema default for the missing
   port, and `consume_dogstatsd_port` writes 8125.

The result is the configuration ADP would have built without the bad input. Each `consume_*` method
remains the only code that knows where its setting goes. ADP already translates the whole
configuration again for every Agent update, so a second translation after a failure costs little.

If any failure prevents recovery, ADP discards the entire candidate. Readers continue to receive a
complete `SalukiConfiguration`. They need neither per-field error handling nor knowledge of how ADP
recovered a setting.

## Design

### Declare policies in the schema overlay

Add an optional `recovery` field to the overlay entries for fully and partially supported settings.
A missing field means `Reject` at Local and Initial and `RejectUpdate` on updates. When the field is
present, all three contexts are required. The build fails on a missing context and on an action that
the context does not offer, such as `keep_previous` at Local. Settings that ADP does not support
cannot declare a policy.

The build adds the policy to each generated `Leaf`:

```rust
enum LocalRecovery {
    Reject,
    Defer,
    UseSchemaDefault,
}

enum InitialRecovery {
    Reject,
    UseLocalOrDefault,
}

enum UpdateRecovery {
    RejectUpdate,
    UseLocalOrDefault,
    KeepPrevious,
}

struct RecoveryPolicy {
    local: LocalRecovery,
    initial: InitialRecovery,
    update: UpdateRecovery,
}

struct Leaf {
    key: &'static str,
    get: for<'a> fn(&'a DatadogConfiguration) -> LeafValue<'a>,
    recovery: RecoveryPolicy,
}
```

Today the leaves exist only as entries in the generated `LEAVES` table. Give each one a named
constant as well, such as `DOGSTATSD_WORKERS_COUNT`, so that code can refer to a setting without
spelling out its key.

### Carry the leaf from the driver to the error

The generated `drive` function passes each setting's leaf to its `consume_*` method along with the
value. Every `TranslateError` constructor takes that leaf in place of a string key:

```rust
fn consume_dogstatsd_workers_count(&mut self, leaf: &'static Leaf, value: i64) {
    match usize::try_from(value) {
        Ok(count) => self.config.domains.dogstatsd.listeners.workers_count = count,
        Err(_) => self.record_error(TranslateError::new_with_message(
            leaf,
            "worker count must be greater than or equal to 0",
        )),
    }
}
```

The method supplies an explanation that is safe to log. It does not choose a policy. Shared parsers
such as `parse_port` take the leaf from their caller, so two settings can share a parser without
sharing a recovery decision. Some errors are only logged, such as one for a bad DogStatsD mapper
profile. Those never reach recovery, so the setting's policy does not apply to them.

Warnings and provenance lookups use the leaf too. `SourceTree::provenance` takes a leaf, so a
mistyped setting fails to compile. Code that asks about a different setting names its constant. For
example, `consume_cmd_host` checks whether `IPC_ADDRESS` was set explicitly. The two OTLP TLS checks
ask about a whole section rather than one setting, so they keep a string prefix. ADP-only settings
are not in the overlay and have no leaf. They never produce a `TranslateError`.

Keep diagnostic detail such as a list index separate from the leaf. Preserve the underlying cause
for error inspection. The leaf identifies the setting that recovery can replace. Several errors in
one list can identify different entries while requiring just one replacement of the list.

### Recover the sources, then translate again

The overlay declares what is safe. The configuration system owns the [source layers and
publication](../../../lib/agent-data-plane-config-system/src/system.rs), so it can apply the policy for the current context.
The normal path translates once. The recovery path makes one additional pass:

1. Build the candidate as today. A partial changes one Agent setting. A snapshot replaces the Agent
   layer. Resolve former names, apply precedence and translate. Collect errors before publishing.
2. Read the action for the current context from each error's leaf. Stop if any action is a
   rejection. Several errors from one setting share its policy, so they need just one substitution.
   Reject an ambiguous source rather than guessing which input to replace.
3. Apply all substitutions to the tentative sources. Discard the partially populated model. Rebuild
   the merged view and run the ordinary translation again, including cross-field checks and fixups.
4. If translation still fails, stop. Otherwise, run the existing validation when the configuration
   becomes authoritative. For example, ADP requires a nonblank primary API key at standalone startup
   or on the merged Agent snapshot. Local bootstrap in connected mode can proceed without one.

This bounds the work and catches combinations that become invalid after substitution. For example, a
previous backoff maximum can be too small for a new base. Reject that combination rather than
publishing it or trying successive guesses. Keep dependent settings strict unless a substitution is
safe for the whole setting. Treat a collection as one setting so recovery cannot accidentally
discard one protective rule and publish the rest.

Do not call the failed `consume_*` method again with a substitute value instead. The bad input would
stay in the source tree and fail again on every later update. Methods that check provenance would
also treat the substitute as explicit. For Agent snapshots and updates, keep both passes inside
`evaluate` so that its callers see one result.

### Preserve source semantics

`KeepPrevious` restores the affected setting from the last accepted Agent layer, including its
provenance. If that layer lacked the setting, remove the attempted override so the local value or
schema default wins again. Copying the previous typed field alone would leave the bad input in the
next merge. Copying the merged value into the Agent layer could turn a local value into an Agent
override.

Apply this policy only to a present input that failed translation. Honor omissions and valid returns
to default through normal merge rules. Start with the incoming snapshot so that restoring one bad
setting leaves unrelated removals intact. For a setting with former names, require an unambiguous
restoration of the source inputs that supplied it.

`Defer` keeps the bad value in the local layer with explicit provenance, so normal precedence
decides whether it survives the first merge. ADP still needs a typed local configuration to set up
logging and connect to the Agent. Build that one from a copy of the local layer with the schema
default in place of the deferred value, and never treat it as accepted. The local load finishes
before ADP reads whether it is standalone, so keep the deferred errors with the loaded
configuration. Standalone startup returns them as its failure.

In connected mode, pipelines do not start from that local configuration. ADP waits for the first
snapshot and starts pipelines only after it accepts the merge. It then warns about each deferred
setting. If it rejects the merge, it reports only the rejection.

If a deferred value wins the first merge, translation fails again and ADP stops. The setting's
Initial policy does not apply, because it covers only values that the Agent supplied. The merged
tree does not record which layer supplied a value, so determine that from the two layers.

`UseLocalOrDefault` removes the bad setting from the tentative Agent layer and lets normal
precedence choose. An explicit local value wins if there is one. Otherwise the setting takes its
schema default, which deserialization supplies for an absent key. The second pass rejects a deferred
local value that wins this way, and a bad combination of settings.

`UseSchemaDefault` applies only at Local. It removes the bad setting from the local layer.
Deserialization then supplies the schema default for the absent key, and its provenance reads as
default. Carry the corrected base into subsequent merges.

ADP can read the local configuration in two ways. It first reads the keys as the Agent does. If that
reading does not translate, it tries the keys exactly as written. Apply recovery within the first
reading, before trying the second. Recovery replaces only the bad setting, while the second reading
can change how other keys are understood. Try the second reading only when recovery cannot make the
first one translate. A setting without a policy therefore behaves as it does today.

On success, commit the corrected Agent layer, merged sources and typed model together. A failure
leaves all three untouched. Evaluating the accepted sources again must reproduce the same model.
`/config` continues to show accepted merged inputs and `/config/runtime` the typed model. The
rejected input stays out of both views. The existing publication mechanism still swaps the typed
root once. Components opt into live changes independently.

### Report the outcome

Collect diagnostics during evaluation and report them once the outcome is known. Include the key,
optional entry index, safe reason, context, event kind, provenance and action. For
`UseLocalOrDefault`, also report whether the local value or the schema default took effect. Keep raw
values and arbitrary parser messages out of logs. For the worker-count update in the Solution, a
warning might read:

```text
Configuration update accepted with recovery.
key=dogstatsd_workers_count reason="worker count must be greater than or equal to 0"
event=snapshot context=update action=keep_previous retained_provenance=explicit
```

If another error or validation rejects the candidate, report rejection and the causes. Avoid
claiming that any proposed substitution took effect. Return Local and Initial failures through the
startup error path. Use the existing deferred-warning mechanism before logging starts. Retain
recovery warnings for the selected local reading even when the corrected base makes the next
translation succeed. Discard warnings from abandoned readings and avoid duplicates from the second
pass.

The Agent preflight check (`comp/dataplane/preflightmode` in DataDog/datadog-agent) matches warnings by target and
message. Check how it classifies each new warning separately from whether ADP starts successfully.

### Scope

Recovery begins after successful deserialization. Existing coercions, the unsupported-configuration
compatibility checks and final validation retain their responsibilities. The binary still chooses
and constructs pipelines. The translator stays independent of pipeline selection. A component can
still reject a combination of individually valid settings during construction.

`KeepPrevious` can restore a value that the Agent has since removed, as ADP does today when it
rejects an update. Preventing that would require ADP to track which Agent source supplied each
setting. Further work on this problem is deferred and out of scope for this design.

## Plan

1. [x] Generate a named constant for each leaf and pass the leaf from `drive` to every `consume_*`
   method. Build each `TranslateError`, warning and provenance lookup from a leaf instead of a
   string. All 337 handwritten methods gain the parameter, and 88 of them spell out their own key
   today. This step does not change behavior. It resolves
   [DataDog/saluki#2564](https://github.com/DataDog/saluki/issues/2564), and it resolves
   [DataDog/saluki#2199](https://github.com/DataDog/saluki/issues/2199) for every setting in the
   overlay.
2. [x] Add `recovery` to the overlay and the leaf, along with structured diagnostics. Declare no
   policies yet, so that every translation error still rejects. Test that the build refuses a
   missing context and an action that the context does not offer. Check the [replay
   expectations](../../../lib/agent-data-plane-config-system/src/corpus_replay/expected.rs).
3. [x] Add source recovery and the bounded second pass to local and connected evaluation. Test a
   local load in standalone and connected mode, a first snapshot with and without a local value to
   fall back on, a deferred local value that the Agent overrides and one that it does not, a
   reconnect, an update that falls back to an explicit local value and one that falls back to the
   schema default, an absent previous Agent setting, a removed override and a failed cross-field
   check. Verify that both views keep their prior values and that diagnostics report rejection when
   the candidate fails.
4. [x] Declare policies in the overlay setting by setting, using the settings whose `consume_*`
   method can record an error and how the Agent treats the same bad value to justify each one. Pair
   each change with local, initial and update cases. Keep existing specialized fallbacks where they
   already implement the required behavior. These settings have a policy, and all of them use `keep_previous` for an
   update:

   | Setting | Local | Initial |
   | --- | --- | --- |
   | `dogstatsd_workers_count` | `defer` | `use_local_or_default` |
   | `log_file_max_size` | `use_schema_default` | `use_local_or_default` |
   | `dogstatsd_log_file_max_size` | `use_schema_default` | `use_local_or_default` |
   | `otlp_config.traces.infra_attributes.container_tag_promotion` | `use_schema_default` | `use_local_or_default` |
   | `metric_tag_filterlist` | `reject` | `reject` |

   `metric_tag_filterlist` rejects at startup because ADP rejects some entries that the Agent accepts, such as
   `tags: host`. An empty filter would then send tags that the Agent removes. ADP must decode the entries as the Agent
   does before the setting can use its default. Every other setting rejects in every context until it has its own
   evidence. [Choose a recovery policy](../configuration-system.md#choose-a-recovery-policy) lists the steps.
5. [ ] Exercise the mixed snapshot through the stream and both config APIs. Compare with separate
   updates, then send an unrelated partial and a correction. Check the retained provenance, the
   running log filter and the warning. Include a second unrecoverable error to prove the whole event
   still rolls back. Verify standalone preflight output for startup recovery.
