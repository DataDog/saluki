# Contract: comparison rules

This contract fixes how a typed agent-data-plane configuration leaf is compared with a getter result
the corpus recorded (record.md §5.3, getter-map.md §3). The rules are per (leaf kind, getter), never
per key. `JsonMapList` takes its rule from the only consumer of that kind (decision 15). The implementation is `lib/agent-data-plane-config-system/src/corpus_replay/compare.rs`.

## 1. Scope

- Compared: one `LeafValue` read from `DatadogConfiguration` through `LEAVES` against one recorded
  `GetterRead` of the same key, at one checkpoint (`reads.snapshot` or `reads.final`), for a key of
  the recorded surface (§10).
- Not compared here: values agent-data-plane computes from settings, such as a byte size parsed from
  a string. The derived tier (`derived.rs`) compares each one against the Agent getter that computes
  the same value, such as `GetSizeInBytes` on a byte-size key. A leaf that matches as a string can
  still differ as the value ADP uses. `NOT_REPLAYED` in `derived.rs` lists the computed values that
  have no matching getter, such as the topology stop timeout.
- Not compared: validation of the translated configuration. A validation failure is an observed
  step result the replay checks like any other, not an early return. The shape comparisons fold
  every event into the typed configuration independently of whether validation accepts it, while
  a connected stream adopts an update only when every stage, validation included, succeeds. The
  corpus baseline streams `api_key` as `""`, so its startup is rejected under the connected rule;
  the `valid-stream-updates` case loads a real-shaped `api_key` from YAML so its runtime updates
  reach validated state.

## 2. Leaf kinds

| Kind            | Rust type borrowed                  |
|-----------------|-------------------------------------|
| `Bool`          | `bool`                              |
| `Duration`      | `std::time::Duration`               |
| `F64`           | `f64`                               |
| `F64Map`        | `&HashMap<String, f64>`              |
| `I64`           | `i64`                               |
| `Json`          | `&serde_json::Value`                |
| `JsonList`      | `&[serde_json::Value]`              |
| `JsonMap`       | `&serde_json::Map<String, serde_json::Value>` |
| `JsonMapList`   | `&[serde_json::Map<String, serde_json::Value>]` |
| `OptionI64`     | `Option<i64>`                       |
| `OptionStr`     | `Option<&str>`                      |
| `Str`           | `&str`                              |
| `StringList`    | `&[String]`                         |
| `StringListMap` | `&HashMap<String, Vec<String>>`     |
| `StringMap`     | `&HashMap<String, String>`          |
| `StringMapList` | `&[HashMap<String, String>]`        |

A supported key whose Rust type no kind covers reads as `LeafValue::Uncompared`, which carries no
value and has no kind. Every getter read of it is `NotCompared` (§5), so it produces no check.
While the key is outside the recorded surface, no value check reads it. Once a recording brings it
into the surface, the replay coverage test fails until the type gets a kind and its rules (§9).

## 3. Emulation

Each kind stands for the getter an Agent consumer of that type calls. A key may record several
getters (getter-map.md §4 rows 4, 6, 9, 12, and every §1.1 key, which records `Get` first); only the
emulated getter is compared, and each other getter must give `NotCompared`.

| Kind            | Emulated getter            | Why (getter-map.md §4)                                         |
|-----------------|----------------------------|----------------------------------------------------------------|
| `Bool`          | `GetBool`                  | row 1                                                          |
| `Duration`      | `GetDuration`              | row 8; for row 9 the `GetString` read is not compared          |
| `F64`           | `GetFloat64`               | row 5; for row 6 the `GetDuration` read is not compared        |
| `F64Map`        | `GetStringMap`             | row 19                                                        |
| `I64`           | `GetInt`, `GetInt64`       | rows 2 and 3; for row 4 the `GetDuration` read is not compared |
| `Json`          | `Get`                      | the configured value before consumer decoding                 |
| `JsonList`      | `Get`                      | rows 14 and 15: `Get` is the only getter                       |
| `JsonMap`       | `GetStringMap`             | row 16                                                        |
| `JsonMapList`   | `Get`                      | row 15: `Get` is the only getter; compared as decoded (decision 15) |
| `OptionI64`     | `GetInt`                   | row 2 and §1.1 `integer`: the typed read                       |
| `OptionStr`     | `GetString`                | row 7 and §1.1 `string`: the typed read                        |
| `Str`           | `GetString`                | row 7                                                          |
| `StringList`    | `GetStringSlice`           | row 11; for row 12 the `Get` read is not compared              |
| `StringListMap` | `GetStringMapStringSlice`  | row 18                                                         |
| `StringMap`     | `GetStringMapString`       | row 17                                                         |
| `StringMapList` | `Get`                      | row 15: `Get` is the only getter                               |

`I64` stands for two getters because both return the same Go integer, encoded the same way, and §1
gives a key at most one of them.

## 4. Rules

Each rule reads the result as getter-map.md §3 encodes it and compares exactly. A rule must not
round, trim, fold case, reorder a list, or coerce between integer and float.

| Kind            | Getter                    | Rule                                                                                    |
|-----------------|---------------------------|-----------------------------------------------------------------------------------------|
| `Bool`          | `GetBool`                 | equal booleans                                                                          |
| `Duration`      | `GetDuration`             | the leaf's whole nanoseconds equal the integer; a negative result never matches         |
| `F64`           | `GetFloat64`              | finite: equal bits, so `-0.0` differs from `0.0`; NaN matches NaN; each infinity itself |
| `F64Map`        | `GetStringMap`            | equal key sets, each value a Go float equal under the `F64` rule; `null` matches `{}` |
| `I64`           | `GetInt`, `GetInt64`      | equal integers                                                                          |
| `Json`          | `Get`                     | the generic rule below, including the top-level value; a JSON string does not match the list it encodes |
| `JsonList`      | `Get`                     | a list of equal length, elements equal in order by the generic rule below; top-level empty collection inputs match `[]` (decision 16) |
| `JsonMap`       | `GetStringMap`            | equal key sets, values equal by the generic rule below; `null` matches `{}` (decision 6) |
| `JsonMapList`   | `Get`                     | the prefix rules each side runs with are equal in order (decision 15): ADP's are the rules its translator stores; the Agent's are the result decoded as its consumer does, or none when that decode fails |
| `OptionI64`     | `GetInt`                  | `Some(n)` matches `n`; `None` matches `0` (decision 5)                                  |
| `OptionStr`     | `GetString`               | `Some(s)` matches `s`; `None` matches `""` (decision 5)                                 |
| `Str`           | `GetString`               | equal strings, byte for byte                                                            |
| `StringList`    | `GetStringSlice`          | equal lists in order; `null` (nil slice) matches `[]` (decision 6)                      |
| `StringListMap` | `GetStringMapStringSlice` | equal key sets, each value an equal list; a `null` value matches `[]` (decision 6)      |
| `StringMap`     | `GetStringMapString`      | equal key sets and values; `null` (nil map) matches `{}` (decision 6)                   |
| `StringMapList` | `Get`                     | a list of equal length, each element a map of equal keys whose values are Go strings; top-level empty collection inputs match `[]` (decision 16) |

The generic rule, for a `serde_json::Value` against a `Get` value:

- `null`, booleans and strings match their own kind with an equal value.
- A JSON integer matches only a Go integer with the same value; a JSON float matches only a finite
  Go float with the same bits. So `1` and `1.0` differ at any depth.
- A non-finite Go float matches nothing, because a JSON value cannot hold one.
- Lists compare in order; maps compare as key sets, and key order never matters.

## 5. Verdicts

| Verdict       | Meaning                                                                                   |
|---------------|-------------------------------------------------------------------------------------------|
| `Match`       | The rule holds.                                                                           |
| `Differs`     | The rule fails. Both sides must be rendered exactly: every digit of a float, every element of a list, maps in key order. |
| `AdpRejects`  | `DatadogConfiguration` failed to deserialize, so there is no leaf. The replay produces it, not a rule. |
| `NotCompared` | No rule applies: the getter is not the emulated one, the getter is explicit-only (§6), the leaf's type has no kind (§2), or the result shape is not the getter's. |

`NotCompared` carries its reason. A getter with no corresponding ADP value produces no assertion;
coverage tests check the recorded getter pairs against the emulation table. It is not a match.
A result whose shape disagrees with its getter is a failing corpus check.

## 6. Explicit-only reads

`ReadConfigSection` and `IsConfigured` (getter-map.md §2.1) must give `NotCompared`.

- `ReadConfigSection` returns only the leaves a user configured. agent-data-plane reads the OTLP
  receiver leaves one by one through typed readers that fill schema defaults
  (`datadog_translator.rs`), so no single leaf holds what the section map holds. Comparing the
  section needs the source tree's provenance, which is not part of a `LeafValue`. Some supported
  receiver leaves, such as the gRPC keepalive and TLS file settings, are not keys of the baseline
  case, so no case compares them with a leaf.
- `IsConfigured` is a property of the key's sources, not of its value. agent-data-plane keeps it
  as provenance in its source tree, not in the typed leaf.

Both belong to a provenance tier, not to this one. This work is tracked in
[Saluki #2760](https://github.com/DataDog/saluki/issues/2760).

For `logs_config.processing_rules`, `Get` records the input to the logs rule decoder, not its output.
The leaf comparison checks that input. It does not claim that both logs pipelines accept or run the same rules.

### 6.1 Recorded getters with no leaf rule

| Getter            | Where it is recorded                         | What compares it                                                    |
|-------------------|----------------------------------------------|---------------------------------------------------------------------|
| `GetSizeInBytes`  | byte-size keys such as `log_file_max_size`   | the derived tier, against the byte count ADP translates             |
| `GetFloat64Slice` | `histogram_percentiles`                      | no comparison yet: ADP parses the string list later; [#2759](https://github.com/DataDog/saluki/issues/2759) tracks the consumer comparison |
| `GetStringMap`    | string-valued map keys, with `GetStringMapString` | not compared for `StringMap`, which emulates `GetStringMapString` (decision 2); compared for `F64Map` and `JsonMap` |
| `ReadConfigSection`, `IsConfigured` | section and source probes  | nothing: explicit-only (§6)                                          |

A case that records only these getters has no leaf comparison. These are coverage limitations,
not evidence that ADP matches those getters. The corpus retains the reads for future comparisons.

### 6.2 Consumer and provenance follow-ups

| Cases | Missing comparison | Tracking issue |
|-------|--------------------|----------------|
| `mapper-profiles-wrong-field-type` | The Agent's structured decoder, not only raw `Get`; a numeric field surviving `Get` does not prove the consumer accepts it | [#2758](https://github.com/DataDog/saluki/issues/2758) |
| `float64-slice-bad-element` | Effective histogram percentile parsing and consumer behavior | [#2759](https://github.com/DataDog/saluki/issues/2759) |
| `is-configured-default-null-section`, `otlp-receiver-section`, `otlp-receiver-nil-grpc` | Source provenance and configured sections, including the information absent from the stream | [#2760](https://github.com/DataDog/saluki/issues/2760) |

These gaps are not passing comparisons or expected failures. Existing differences link their issues
through `Cause::issue` in `corpus_replay/expected.rs`; replay failures print that link. Every known-bug
expectation must have a tracking issue. A tracking issue may request an investigation rather than
prescribe a behavior change.

## 7. Not observable from the stream

A section set to `null` in YAML, for example `otlp_config.receiver.protocols.grpc: null`, streams
nothing, because the stream sends leaves only (record.md §5.3). agent-data-plane therefore receives
no setting under that section, and its typed leaves under it hold their schema defaults, exactly as
if the section were absent. The Agent's `ReadConfigSection` keeps the declared section. The corpus
can't show this difference, so these rules can't catch it.

## 8. Decisions

| # | Choice point               | Options                                                  | Choice                          | Reason |
|---|----------------------------|----------------------------------------------------------|---------------------------------|--------|
| 1 | Rule granularity           | per key; per (kind, getter)                              | per (kind, getter)              | Fixes are made per type. |
| 2 | Several recorded getters   | compare all; compare the emulated one                    | emulated one, others `NotCompared` | A kind has one Rust type, which one consumer type reads. |
| 3 | `I64` getters              | `GetInt` only; `GetInt` and `GetInt64`                   | both                            | Same Go integer and encoding; otherwise row 3 keys are never compared. |
| 4 | Option kinds               | emulate `Get`; emulate the typed getter                  | typed getter                    | `Get` holds the stored value, which may be a string from an environment variable; the typed getter is what consumers read. |
| 5 | `None` against `0` or `""` | match; differ                                            | match                           | The typed getter cannot say "unset": Agent code sees `0` or `""` whether the key is unset or set to it, so no difference Agent code can observe is hidden. Whether ADP code treats `None` as the Agent treats the zero value is a question for the translation tier, not the leaf. |
| 6 | nil against empty list or map, at the top level of a result or of a map value | match; differ | match | Go code sees no difference through `len`, `range` or indexing. It can test `== nil`, but ADP's `Vec` and `HashMap` cannot hold nil, so no ADP value could match a nil result; whether a consumer branches on nil is a question for that consumer, not for the leaf. When ADP rejects a streamed `null`, the verdict is `AdpRejects`, so that failure stays visible. A `null` element inside a generic value stays strict. getter-map.md §3 keeps nil and empty distinct in the record so this rule is a choice made here, not in the corpus. |
| 7 | Float equality             | numeric `==`; bit equality                               | bit equality                    | Exact, and `-0.0` against `0.0` is a real difference. |
| 8 | NaN and infinities         | never match; match by name                               | match by name                   | The corpus encodes them without a payload. |
| 9 | Durations                  | seconds; nanoseconds                                     | whole nanoseconds               | `GetDuration` is nanoseconds; 1 ns off must differ. |
| 10 | Integer against float in generic values | numeric value; kind and value              | kind and value                  | getter-map.md §3 keeps them distinct at every depth. |
| 11 | Map key order             | significant; ignored                                     | ignored                         | Go maps are unordered; the corpus sorts keys. |
| 12 | List order                | significant; ignored                                     | significant                     | Slices are ordered in Go and in Rust. |
| 13 | Explicit-only reads       | compare against a leaf; `NotCompared`                    | `NotCompared`                   | Their results describe sources, not a leaf's value (§6). |
| 14 | Byte sizes                | compare the string leaf only; also compare the parsed size | both: the leaf here, the size in the derived tier | ADP parses the string itself, so equal strings can give different byte counts. |
| 15 | Lists of objects (`JsonMapList`) | compare the raw lists by the generic rule; compare what each side's consumer decodes | what each consumer decodes | No Agent consumer uses the raw `Get` value. `metric_filterlist_prefix`, the only key of this kind, is read by `loadMetricFilterListConfig` (comp/filterlist/impl/filterlist.go) through `structure.UnmarshalKey`, which decodes weakly into prefix entries and runs with no rules when that fails. Raw values that this decode treats alike, such as a `null` entry and `{}`, or a comma-separated `except_prefix` string and a list, run the same rules. The rule is therefore specific to that key: a unit test fails when another supported key has this Rust type, which then needs its own rule. |
| 16 | Empty collection inputs (`JsonList`, `StringMapList`) | compare raw `Get` shapes only; compare the empty collection boundary | `null`, an empty map, or a malformed JSON string matches an empty typed list | The Agent's structured consumers treat an empty map as an empty slice and cannot decode a malformed string into entries. ADP warns and reads no entries instead of rejecting the configuration. This rule covers only that collection boundary, not successful entry decoding: valid JSON strings, non-empty maps, scalar values, and list elements keep their exact comparisons. In particular, nil-map elements remain intentional differences. |

No normalization is allowed beyond decisions 5, 6, 8, 11, 15 and 16.

ADP rejects malformed `experimental.metrics_endpoint_routing` allowlists at bootstrap instead of
matching an empty Agent getter result. Clearing these policies removes endpoint restrictions and can
forward the full metric stream. The replay table records this safety difference as
`routing-policy-rejects-value`; it does not normalize the result.

## 9. Adding a leaf kind or a getter

1. A new leaf kind: add it to the generator's table of known types
   (`lib/datadog-agent/config/build/witness_gen.rs`), which writes `LEAVES` and `LeafValue`, and to
   the tables in §2, §3 and §4. Until then, a key of that type reads as `LeafValue::Uncompared` (§2).
2. A new rule: implement it in `compare.rs` for the (kind, getter) pair, with unit tests that
   cover a match, a difference, and a result shape the getter cannot return.
3. A new derived value: add a row to `DERIVATIONS` in `derived.rs`, or give the reason it is not
   replayed in `NOT_REPLAYED`.
4. Record the getter: add a case that names it (case.md), and regenerate the corpus.
5. Run the replay tests, `cargo nextest run --lib -p agent-data-plane-config-system
   corpus_replay`. A new difference fails its check. Decide whether it is intentional
   agent-data-plane behavior or a known bug, and record the exact expected value, the desired
   value, and the reason in the typed expectation beside the replay code. Link known bugs to their
   Saluki issue through the expectation's cause. A fix changes production code and that expectation
   together, never the recorded corpus.

## 10. Which checks exist

The corpus alone decides which replay checks exist. ADP's current support decides only their
results.

The **recorded surface** is the set of keys of the `baseline-default` case: every key ADP modeled
when the corpus was recorded (case.md §3.2). The replay reads it from the corpus, so it changes only
when the corpus is re-recorded, never for an edit to a key's support.

| Check kind                                         | Which checks exist                                                                  | ADP's support decides |
|----------------------------------------------------|-------------------------------------------------------------------------------------|-----------------------|
| Value checks: leaf and bootstrap getter reads      | each key line whose key is in the recorded surface, per recorded getter and checkpoint | results only    |
| Operation checks: deserialize, translate, validate | every operation a case records, whether or not ADP models its key                   | results only    |
| Failure markers: `<whole tree>`, `<boot>`, a translate rejection of a key that is not an operation | only when a stage fails in a way no operation check carries | —   |
| Panics and case faults                             | whenever one happens                                                                | —               |
| Derived checks                                     | the fixed `DERIVATIONS` table (`derived.rs`)                                        | results only    |

A support edit that preserves recorded behavior adds or removes no checks:

- A newly supported key that a case records gets no value comparison until a re-recording brings it
  into the recorded surface. The case's operation checks, its value checks for keys of the surface,
  its bootstrap checks and its derived checks stay as they were.
- If the edit changes a recorded outcome, either an existing check gets a new result or a failure
  marker appears. Both fail until ADP is fixed or the expectation is deliberately edited.
- A panic or case fault always fails. Its report lists the expectations of its case, in the tiers it
  abandoned, whose checks did not run.
