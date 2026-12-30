# Configuration system

This page explains the architecture of the configuration system and inventory, and the workflows for changing them.
Read it before working on `lib/agent-data-plane-config*`, `lib/datadog-agent/config*`, `schema_overlay.yaml`,
`SalukiConfiguration`, `DatadogConfiguration`, or typed configuration migrations.

Saluki configures its runtime through a typed boundary. An alternate method of reading configuration,
`GenericConfiguration`, exists in `saluki-config` for external clients who may want a raw map view, but
`agent-data-plane` doesn't use it. Don't delete it as dead code: it's library code that other projects may depend on.

Paths and type names can move. If you find this page out of date, update it in the same change.

## Why this system exists

`GenericConfiguration` previously leaked source-language details into components, such as serde names, aliases,
parsing, and defaults. The typed system places a translation boundary between configuration sources and runtime code:

```text
 Datadog schema config ──> DatadogConfiguration ──> witness drive ──┐
                                                                    │
 Saluki-only config ───────────────> SalukiOnly ───────> seed ──────┤
                                                                    v
                                                SalukiConfiguration
                                                { control, shared, domains }
                                                                    │
                      binary adapters: component values and Live<T> │
                                                                    v
                                                         runtime components
```

A generated witness trait creates a compile-time obligation to translate every supported Datadog key into
`SalukiConfiguration`.

## Architecture map

| Responsibility | Canonical location |
|---|---|
| Source-agnostic typed model | `lib/agent-data-plane-config/` |
| `Live<T>`, a live view of a shared value, and the channel that publishes it | `lib/saluki-common/src/sync/live.rs` |
| Adapters from the model to component inputs | `bin/agent-data-plane/src/component_inputs/` |
| Loading, translation, authority, updates, compatibility | `lib/agent-data-plane-config-system/` |
| Datadog source model, witness, classifier, environment decoding | `lib/datadog-agent/config/` |
| Hand-edited ADP support inventory for Datadog schema keys | `lib/datadog-agent/config/schema/schema_overlay.yaml` |
| Vendored Datadog JSON schema, written in YAML | `lib/datadog-agent/config/schema/core/` |
| Overlay types, validation, `SALUKI_KEYS` | `lib/datadog-agent/config-overlay-model/` |
| Documentation generation | `lib/datadog-agent/config-docs/` |
| Raw map and loader: a general-purpose library, unused by ADP | `lib/saluki-config/` |
| Hand-written Datadog witness implementation | `lib/agent-data-plane-config-system/src/translators/datadog_translator.rs` |
| Saluki-only source model and `seed` | `lib/agent-data-plane-config-system/src/saluki_only.rs` |
| Saluki-only defaults | `lib/agent-data-plane-config/src/defaults.rs` |
| Runtime loading and authority selection | `lib/agent-data-plane-config-system/src/loaded.rs` |
| Translation gate and update loop | `lib/agent-data-plane-config-system/src/system.rs` |
| Correction of sources that fail translation | `lib/agent-data-plane-config-system/src/recovery.rs` |
| Datadog environment reader | `lib/datadog-agent/config/src/env_reader.rs` |
| Saluki-only environment reader (by convention, with no table) | `lib/agent-data-plane-config-system/src/saluki_env_overlay.rs` |
| Merged sources with per-value provenance | `lib/agent-data-plane-config-system/src/source.rs` |

Use `ConfigValue<T>` in `SalukiConfiguration` when a default must be detectable, as `Provenance::Default` versus
`Provenance::Explicit`. See `dd_url` and `site` for examples.

### Dependency boundaries

- `agent-data-plane-config` is a pure data model that does not depend on any other workspace crates.
- `agent-data-plane-config-system` bridges sources to the model and constructs no components.
- `saluki-components` and `bin/agent-data-plane/src/components/` never depend on `agent-data-plane-config`, not even
  in tests.
- The rest of `bin/agent-data-plane` adapts the model into the inputs each component defines.

### Component inputs

Components define their inputs: concrete values, component-owned types, or a `Live<T>` of a component-owned `T`.
They **MUST NOT** name model types, in production code or tests.

The binary converts the model with free functions in `bin/agent-data-plane/src/component_inputs/`, because the orphan
rule forbids `From` implementations between the two crates' types. An adapter copies fields and calls model methods
that resolve provenance, such as `Endpoints::primary_endpoint` and `Compression::effective_zstd_level`, so components
receive effective values and never see `ConfigValue<T>`. Adapters add no defaults, parsing, or validation. Test each
adapter with a distinct value in every field, so that a swapped field fails the test.

## Datadog versus Saluki keys

A key in the Datadog schema is a Datadog key; a key absent from the overlay is Saluki-only. Names are no help:
`data_plane.foo` can belong to either class.

## Datadog inventory and generated code

<!-- review:config-schema -->
The vendored schema and overlay have different jobs:

- `schema/core/*.yaml` defines Datadog keys. It **MUST** stay a pristine upstream copy, never edited by hand. Raise
  any proposed or existing hand edits with the change's author.
- `schema_overlay.yaml` classifies every schema leaf for ADP. ADP defines its shape.
<!-- /review -->

Code generated in-tree from the schema and overlay carries `@generated` and `DO NOT EDIT` warnings. Regenerate it with:

```shell
make build-schema-overlay
```

### Support classifications

Under `inventory`, support is `full`, `partial`, `none`, or `unknown`. `excluded` is a separate section:

- `full`: ADP reads the key and matches the Agent's behavior.
- `partial`: ADP reads the key, but differs in some cases. Describe those differences.
- `none`: ADP doesn't support the key. Choose a severity based on the effect on users, and state whether support is
  planned. Link an issue when work should be tracked.
- `unknown`: compatibility hasn't been established. Record what still needs investigation.
- `excluded`: ADP silently ignores the key and omits it from compatibility documentation. Use this for features ADP
  doesn't currently support, not to hide gaps that need tracking.

An investigation toward intended support is `planned: true`. A documentation-only issue doesn't mean support is
planned.

Date exclusion notes and name the feature: `YYYY-MM-DD: ADP does not currently support <feature>.` Avoid generic
reasons such as "Core Agent-only" or claims that support can never be added.

### Keys set to their default value

At startup, the compatibility check reports a classified key only when an input sets it explicitly to a value other
than its schema default. A key set to its default gets the behavior ADP has when nobody sets it, so the check skips it.
The check reports a value that the default comparison can't match, such as a duration in an unexpected form.

The check trusts the schema default, and assumes that the Agent reads the key's value. When you classify a key as
`none`, check how the Agent reads it:

- When the Agent's behavior depends on whether the key is set, for example through `IsConfigured` or `IsSet`, set
  `presence_matters: true` on the entry. The check then reports the key at its default value too. Keys without a
  schema default are always treated this way, because any value makes them present in the Agent's configuration.
- When the key's effective default depends on the platform or is computed, check that its schema default matches the
  Agent's effective default. Otherwise, the check can skip a value that changes behavior.

## Environment variables and key shape

The Datadog Agent doesn't derive a variable's name from its key path: `DD_PROXY_HTTP` reaches `proxy.http`, while
`DD_DOGSTATSD_PORT` reaches the flat `dogstatsd_port`. No separator convention reproduces this. Datadog keys read the
environment through the generated tables, and Saluki-only keys are derived through a serde workaround. The environment
is read by `apply_datadog_env_vars` and by the Saluki-only reader.

<!-- review:config-env-shape -->
**A modeled key arrives in the Agent's canonical shape.** A source model **MUST** read that shape: don't add a
`#[serde(rename)]` or `#[serde(alias)]`. Unmodeled environment variables aren't read.
<!-- /review -->

## Deprecated key names

A schema setting can list former names under `renamed_from`, each with the Agent version that deprecated it. ADP
reads former names as the Agent does:

- **Environment**: for a setting without explicit `env_vars`, each former name's derived variable is read before the
  current one, oldest deprecation first. `DD_STATSD_METRIC_BLOCKLIST` therefore beats `DD_METRIC_FILTERLIST`, and is
  decoded as `metric_filterlist`.
- **`datadog.yaml`**: a former name resolves like any other leaf, including its case and dotted spellings. Once the
  file is read, its value replaces the current name's and the former name is dropped, so the former name wins when
  both are written. A null former name clears the current one. `datadog_yaml.rs` documents the details.
- **Configuration stream**: an Agent older than the rename streams the former name as a separate setting.
  `overlay_agent_layer` in `system.rs` resolves it as that Agent does. A test fails if a renamed setting
  has no rule there.

Precedence between sources applies across names: a current name in the environment beats a former name in the file.
Former names never reach the sources that the compatibility check, `/config`, and the flare read. Once logging starts,
ADP logs a warning for each former name the file or environment used. A `no-env` setting has no former names, because
the Agent's codegen declares it with `SetDefault`.

Code generation emits the derived variables into `DATADOG_ENV_KEYS` and the former paths into
`datadog_renamed_keys`. It fails the build if a former name overlaps a schema path or another former name, or if a
modeled setting has both explicit `env_vars` and former names. `env_var_names` and `former_names` in the overlay model's
`schema_gen` hold these rules.

A new rename needs config recorder cases: `renamed_settings_have_recorder_cases` in `datadog-agent-config-corpus`
fails until `renamed-key-*` cases record the setting and its former names, by env and by YAML.

## Scalar leaf coercion

`DatadogConfiguration` scalar leaves accept what the Agent's permissive casting accepts. Code generation attaches a
`cast_de.rs` coercion to each schema type. For example, `dogstatsd_port: "8125.0"` is valid and coerced to the integer
`8125`, and `1` or `"T"` is coerced to a `bool`.

An integer that doesn't fit in an `i64` is an error. For a key whose translator already handles an out-of-range value,
set `saturate_integer: true` on its overlay entry. The key then reads such a value as `i64::MAX` or `i64::MIN`, in the
file and in the environment. The build rejects the option on a key that isn't an `integer`.

### Invalid boolean strings

A Datadog boolean setting that holds a string outside Go's `strconv.ParseBool` grammar reads as `false`, with a warning,
as in the Agent. `yes`, `no`, `on`, and `off` are outside that grammar, but they are only strings in some sources:

| Source | Value | Result |
|---|---|---|
| YAML, unquoted | `logs_enabled: yes` | `true`: YAML 1.1 types the plain word as a boolean |
| YAML, quoted | `logs_enabled: "yes"` | `false`, with a warning |
| Environment | `DD_LOGS_ENABLED=yes` | `false`, with a warning: an environment value is always a string |

The fallback is `false` even when the setting's schema default is `true`. It applies to Datadog settings only: a
Saluki-only boolean setting rejects an invalid string, in the file and in the environment.

The environment reader and the retained sources keep the original string, and the typed deserializer reads it as `false`.
Translation logs the warning, which names the setting but omits its value. See
[Warnings during translation](#warnings-during-translation).

## Recovery policies

A value can deserialize and still fail translation, such as a negative worker count. An overlay entry with `full` or
`partial` support can declare what ADP does about it in a `recovery` field:

```yaml
dogstatsd_workers_count:
  recovery:
    local: defer
    initial: use_local_or_default
    update: keep_previous
```

The field names one action for each context, because ADP has different values to use instead in each one. A local load
has only the schema default. The first snapshot can also use the local value, and an update can also use the last
value that ADP accepted from the Agent.

| Context | When it applies | Actions |
|---|---|---|
| `local` | A load of the local configuration | `reject`, `defer`, `use_schema_default` |
| `initial` | The first snapshot from the Agent | `reject`, `use_local_or_default` |
| `update` | Each later update, including a snapshot after a reconnect | `reject_update`, `use_local_or_default`, `keep_previous` |

- `reject` stops ADP from starting, and `reject_update` drops the whole update.
- `defer` lets the first snapshot decide whether the bad local value matters.
- `use_schema_default` uses the schema default.
- `use_local_or_default` uses the local value if there is one, and the schema default otherwise.
- `keep_previous` keeps the last value that ADP accepted from the Agent.

An entry without `recovery` rejects in every context. The build fails if a context is missing, if a context names an
action that it doesn't offer, or if an entry with `none` or `unknown` support has the field.

Code generation copies the policy to `Leaf::recovery`. To find the settings that have a policy, search the overlay for
`recovery:`.

### How recovery works

Recovery corrects the sources and translates them again. It never writes to `SalukiConfiguration`, so the result is the
configuration that ADP builds without the bad value. If recovery changed only the model, the bad value would stay in
the sources. It would then fail again on every later update, and its explicit provenance would still hide the local value.

Recovery handles only the errors that the translator records for a setting. It doesn't change what happens when the
sources fail to deserialize, when validation or the check for incompatible settings fails, or when a component can't be
built. It also doesn't apply when the translator only logs a problem, such as a bad DogStatsD mapper profile.

There are at most two passes, and one recorded error that can't be corrected rejects everything:

1. ADP translates the sources. If any setting that fails has a policy that rejects, ADP stops here.
2. ADP replaces every bad setting in the sources at once, and translates them again.
3. If the second pass or validation fails, ADP rejects the candidate. Otherwise, it commits the corrected sources and the
   model together.

A list or a map is one setting, so ADP replaces all of it even if only one entry is bad.

The merged sources don't record which layer supplied a value, so ADP finds it from the two layers. The `initial` and
`update` actions apply only to a value that the Agent supplied. If the bad value is local, or if neither layer holds the
setting, ADP rejects. A schema default that doesn't fit another setting is an example of the second case.
`metric_filterlist` and `metric_filterlist_match_prefix` always reject an Agent value that fails, because an older Agent
can supply them under two names.

`keep_previous` restores the value and the provenance from the last accepted Agent layer. If the Agent had not supplied
the setting, `keep_previous` does the same as `use_local_or_default`.

The Agent layer doesn't record which of the Agent's own sources supplied a value. So `keep_previous` can restore a value
that the Agent has since removed. For example, Remote Config stops setting a valid value, and the Agent then sends a bad
value from its file. ADP keeps the value from Remote Config until the Agent sends a valid one, or a snapshot without
the setting.

For the local sources, recovery applies to the reading that resolves keys as the Agent does. If it fails, ADP reads the
file with every key as written, without recovery.

- `use_schema_default` removes the bad value from the local sources for good.
- `defer` leaves the bad value in the local sources. `LoadedConfiguration::local` shows the schema default instead.
  Standalone mode fails with the deferred errors. With an Agent, startup fails unless the Agent overrides the value. If a
  later snapshot drops that override, ADP rejects the snapshot.

### Choose a recovery policy

Decide from evidence about one setting at a time. An entry needs a reason for each action, and a test for each context.

1. Find where the Agent reads the setting, and record what the Agent does with each value that ADP rejects. Check the
   decoder too: it can accept values that ADP rejects. For example, the Agent reads `tags: host` in
   `metric_tag_filterlist` as a list of one tag, but ADP rejects it.
2. Ask what happens if ADP uses the value that each action falls back to. That is the schema default, or a local value
   that the Agent tried to override. If it redirects data, listens on a new address, drops a masking rule, or changes
   what is billed, keep `reject` for `local` and `initial`. Recovery can still be right in two cases, and the entry's
   `documentation` must then describe any difference from the Agent:
   - The fallback does what the Agent does with every value that ADP rejects.
   - The bad value would stop unrelated pipelines, and the fallback leaves the data unchanged. For example, an unknown
     `container_tag_promotion` stops only the OTLP pipeline of the Agent, but it would stop all of ADP.
3. For `local`, use `use_schema_default` if ADP can start with the default. Use `defer` if only a value from the Agent
   makes it safe to start. Never use `defer` for a setting that ADP needs to reach the Agent, such as `cmd_port`.
4. For `update`, prefer `keep_previous`. ADP already runs with the previous value, so this is often safe even if
   `local` and `initial` reject. Check that the previous value is also safe with the other changes that an update can
   bring, such as the removal of a related setting.
5. Keep `reject` and `reject_update` for a setting that ADP checks against another one, such as `forwarder_backoff_base`
   and `forwarder_backoff_max`. The exception is a replacement that is safe with any value of the other setting.
6. Add the setting to `declared_settings` in the tests of `loaded.rs`, which cover a bad local value, first snapshot, and
   update. Then update the replay expectations that change.

ADP and the Agent usually read the same `datadog.yaml`, so a bad value usually arrives twice: in the local configuration
and in the first snapshot. `defer` doesn't help then. ADP removes the Agent's bad value, so the bad local value applies
and ADP doesn't start. `defer` helps only if the Agent sends a different value, for example from Remote Config. To start
with a bad value in the shared file, a setting needs `use_schema_default` for `local` and `use_local_or_default` for
`initial`.

### Translation errors

A misplaced credential can end up in any setting, so a `TranslateError` never prints the value that failed. It holds:

- the setting's `Leaf`
- a fixed reason, which is a `&'static str` so that a value can't be formatted into it
- the index of the bad entry, for a list: set it with `with_entry`
- the underlying error as its cause, which can contain the value

`Display` prints the key, the entry, and the reason. Only `source()` and the `Debug` form expose the cause, so don't log
either. Say in the reason what the setting accepts, because the log doesn't show the cause.

## Documented enum settings

A `string` setting whose schema documentation names a closed set of values becomes an enum in `agent-data-plane-config`
with `#[default]` and `FromStr`. Match the Agent's behavior: warn and fall back, or record a `TranslateError`. A recorded
error needs a fixed reason that lists the accepted values, such as ``expected `tcp` or `unix` ``. Serialize using the
`FromStr` spelling.

## Warnings during translation

ADP reads and translates the local file and environment before it initializes logging. `LoadedConfiguration::load`
keeps the warnings and errors that these steps emit, and logs them again later with their original target and fields:

- `LoadedConfiguration::standalone` logs the warnings from reading and from translating the local sources.
- `LoadedConfiguration::run` logs only the warnings from reading the local sources, such as for an environment variable
  that can't be decoded. The merged sources reuse what was read, so nothing reads it again. Translating the merged
  sources runs after logging starts and logs its own warnings, so the kept translation warnings are dropped.

If a recovery translates the sources twice, ADP logs the warnings of the second pass only, and only if it accepts the
result.

### Recovery warnings

ADP logs one warning for each recovered setting, after it accepts the configuration. If it rejects the configuration, it
reports only the rejection. The message ends with `accepted with recovery.`, and starts with `Local configuration`,
`Initial configuration`, or `Configuration update`. The warning never contains the bad value. Its fields are:

| Field | Value |
|---|---|
| `key` | The setting |
| `reason`, `entry` | The reason of the setting's first error, and the index of the bad entry for a list |
| `errors` | How many errors the setting had |
| `event` | `load`, `snapshot`, or `partial` |
| `context` | `local`, `initial`, or `update` |
| `action` | The action from the policy |
| `provenance` | The provenance of the bad value: `explicit` or `default` |
| `effective_source` | Where the value now comes from: `previous`, `local`, or `schema_default`. Absent for `defer` |
| `retained_provenance` | The provenance of the restored value, if `effective_source` is `previous` |

`run` and `standalone` both log the recoveries of the local load, because the corrected sources no longer show them.

The Agent's preflight check runs ADP in standalone mode and reports each warning that it doesn't expect. It identifies a
warning by its target and part of its message. For a recovery warning, the target is
`agent_data_plane_config_system::recovery`.

Don't warn about a value that an input didn't set explicitly, such as a schema default: in standalone mode, the warning
appears at every startup.

## Saluki-only values

Values absent from the Datadog schema reach `SalukiConfiguration` through the `SalukiOnly` source model. Its field
hierarchy matches the source path exactly: don't add serde aliases.

A `SalukiOnly` field and a `DatadogConfiguration` field that map to the same destination is a bug. Keep the
authoritative Datadog path and delete the duplicate Saluki-only path.

## Defaults

Defaults belong in the configuration layer, and exactly one layer owns each default:

| Source class | Model type | Default owner | Translation behavior |
|---|---|---|---|
| Saluki-only | `Option<T>` | No default | `seed` preserves `None` |
| Saluki-only | `T` | `agent-data-plane-config/src/defaults.rs` | `seed` assigns the resolved value |
| Witnessed | `T` | Generated Datadog schema default | `drive` always writes it |
| Witnessed | `Option<T>` | No default | `drive` preserves `None` |

Define each Saluki-only default once in `lib/agent-data-plane-config/src/defaults.rs`. Source and model defaults must
reference that definition, rather than restating its value. If the component requires a value, model it as `T`: use
`Option<T>` only when absence is meaningful, not to defer a default.

Push source parsing, defaults, and input validation to the configuration boundary. Components keep only validation that
is business logic.

## Merged sources and the raw view

`SourceTree` is the merged configuration: every value an input supplied, each with the provenance of the input that
supplied it. `ConfigurationSystem` retains the tree it translated from, which is what the startup compatibility gate,
the privileged `/config` route, and the `runtime_config_dump.yaml` flare artifact read. Those readers need the keys
that the typed model doesn't carry, so they read the sources rather than the model.

### Runtime updates

The first snapshot and each live update are translated against tentative state. If translation fails and each bad
setting's [recovery policy](#recovery-policies) allows it, `evaluate` corrects the Agent layer and translates once more.
A first snapshot that still fails stops ADP.

For a live update that succeeds, the update task replaces the retained sources and publishes the typed model before
releasing the sources lock. Separate reads of the model and the sources can still observe different versions; they don't
form a combined snapshot. On failure, the task keeps the last-known-good model and leaves the sources as they were. It
logs one warning for the rejected update, with its `context`, its `event` (`snapshot` or `partial`), and the `error`.

`ConfigurationSystem` holds the read-only `LiveSource` of a `live::channel`, and the update task owns its only
`LivePublisher`. Tests that need a changing value create their own channel and publish replacements through it.

## Workflows

For changes to the configuration system, read `docs/development/configuration-system.md` and
`.agents/skills/config-system/SKILL.md` as reference, and apply the "Review checklist" in that page.

### Add or change a witnessed key

1. Confirm its `schema_overlay.yaml` classification. If support becomes `full` or `partial`, provide the required
   metadata, and expect a new witness method after generation.
2. Add or refine its destination in `control`, `shared`, or `domains`, based on who consumes it.
3. Run `make build-schema-overlay`.
4. Implement the generated `consume_<key>` in `DatadogTranslator`, and find the right home for it in
   `SalukiConfiguration`. The method receives the setting's generated `Leaf`. Pass that leaf to every `TranslateError`
   and provenance lookup, and take the key in a warning from `leaf.key`. To refer to another setting, use its constant
   in `datadog_agent_config::leaves`. Don't write a key as a string.

A support change needs only these steps. Do not record the corpus or add replay bookkeeping for
it: the corpus decides which replay checks exist, and a newly supported key gets value comparisons
once a later recording includes it. A replay check that fails after a support change means a
recorded outcome changed: fix ADP, or edit the matching expectation deliberately. Removing support
from a key the baseline case recorded fails coverage and may leave value-check expectations
unused; handle that as deliberate corpus maintenance.

An inventory key marked `none` or `unknown`, or a key under `excluded`, is absent from the witnessed model.

### Add or change a Saluki-only key

1. Verify that the key is absent from `schema_overlay.yaml`.
2. Add its destination to the correct `SalukiConfiguration` slice.
3. If it has a default, define it once in `agent-data-plane-config/src/defaults.rs`, and reference it from the model
   and source defaults.
4. Add the exact source hierarchy and a reliable parsing type to `SalukiOnly`. A **nested** key requires this: the
   Saluki-only environment reader discovers paths from `SalukiOnly`, so without a field, the key is unreachable from
   the environment.
5. Add one `seed` assignment to the destination.
6. Keep `SALUKI_KEYS` consistent with the source key and default.

### Migrate a raw consumer

1. List every key the consumer reads, including serde fields, flattened structs, aliases, direct accessors, watches,
   and stored raw maps.
2. Record current parsing, validation, fallback, normalization, default, and update behavior before deleting source
   code.
3. Classify each key by schema membership, and check for a duplicate between witnessed and Saluki-only paths.
4. Search all consumers. Put a value in `domains` when one domain owns it, and in `shared` when multiple domains consume
   it. Components don't read `control`.
5. Add any missing model, witness, or seed path with the workflows above.
6. Delete `from_configuration`, and pick its replacement by the shape of the `*Configuration` struct:
   - Count every value the caller supplies, including runtime wiring the caller can't read out of configuration.
   - Fewer than four values: `new(...)` taking concrete values, with private fields. Existing `with_*` wiring methods
     stay.
   - Four or more values: make the fields `pub` and let the caller build the struct by field, with no constructor.
     Wiring becomes a `pub` field too: see `aggregate_context_snapshot_channel` and
     `AggregateConfiguration::context_snapshot_receiver`. Avoid introducing a new arguments or settings struct, and
     don't implement `Default` or `Deserialize` on the configuration struct.
   - With `pub` fields, compute derived values and run input handling in `build()` or a private accessor, once per
     build. Keep a `with_*` method only when it does more than set one field.
   - Keep a constructor, whatever the count, when it does more than assign fields: it builds private types,
     compiles or validates input, or decides which endpoints apply. Name it for what it builds.
   - Values that change at runtime: pass a `Live<T>` of a component-owned `T`, and rebuild the reactive state after
     `changed()`. Use `project` when the model value already has the right type, `map` when it must convert, and
     `into_stream` for a stream of changed values without an initial value. Values that must change together belong
     in one `Live<T>`: separate views advance independently.
7. Remove source serde, Datadog key names, raw-map access, key watches, parsing, configuration defaults, and code made
   unused by the cutover. `#[allow(dead_code)]` isn't an acceptable way to keep migration residue.
8. Update topology call sites and tests. Preserve behavior tests by using typed inputs, and remove tests only when they
   tested legacy deserialization and nothing else.
9. Test higher-risk cutovers with correctness or integration tests that exercise the affected configurations.

A cutover should be behaviorally transparent. If the old behavior conflicts with the source schema or the typed
system's invariants, surface the conflict rather than silently choosing one. Don't leave deserialization artifacts
behind after a cutover: for example, drop `derive(Deserialize)`, and collapse a held `Option<SomeType>` to a held
`SomeType` where possible.

### Update the vendored schema

Use the `config-schema-update` skill, which walks through comparing, vendoring, and classifying a new upstream schema.

## Review checklist

<!-- review:config-review-checklist -->
For any configuration change, check the risks:

- **Reachability**: every formerly configurable value still has a path from source to model to consumer.
- **Defaults**: the effective default is unchanged, and is stated once in the configuration layer.
- **Input handling**: parsing, coercion, normalization, and validation moved to the configuration layer.
- **Model boundary**: components receive component-owned values, never model slices.
- **Dynamic behavior**: startup and update paths construct the same reactive state from typed input.
- **Test preservation**: deleting legacy deserialization coverage didn't delete behavioral coverage.
- **Replay coverage:** a change to a deserializer, the environment reader, translation, or a key's support runs the
  replay tests, `cargo nextest run --lib -p agent-data-plane-config-system corpus_replay`. A failing check means a
  recorded outcome changed. Update production code, or the matching typed expectation in
  `lib/agent-data-plane-config-system/src/corpus_replay/` deliberately, in the same change; never regenerate the corpus
  to make an agent-data-plane change pass.
<!-- /review -->

## Check your work

The `Makefile` is authoritative:

```shell
make build-schema-overlay       # regenerate code
make fmt                        # use this, not cargo fmt
cargo check --workspace --tests # quick compilation check
make check-all                  # required to pass CI
```
