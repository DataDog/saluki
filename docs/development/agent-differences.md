# Agent differences

ADP matches the behavior of the Datadog Agent, including the OpenTelemetry Collector code that the Agent embeds. This
page records the places where ADP differs from the Agent on purpose, and where that choice is settled. Read it before
you report or fix a difference between ADP and the Agent: a difference listed here isn't a bug.

Other differences have a different home, so that nothing is recorded twice:

- A difference that a user would notice in configuration goes in the schema overlay as `support: partial`. See
  [Support classifications](./configuration-system.md#support-classifications).
- A difference that we intend to fix is a gap. A panoramic case records it with a `known` or `known_differences` entry
  that names the gap and its issue. See [Known differences](./panoramic.md#known-differences).

Each difference has its own heading below. Its entry says what the Agent does, what ADP does, why ADP differs, where we decided it, and which test pins it. A case
that pins a difference links to its entry.

## OTLP histogram with mismatched bucket arrays

A valid OTLP explicit histogram point has one more bucket count than explicit bounds, or no bucket counts. This entry
covers a point with any other number of bucket counts, in the `counters` and `distributions` histogram modes.

- **Agent:** the mapper returns an error. The Agent fails the export of the whole batch that holds the point, and
  retries it. It sends none of the batch.
- **ADP:** keeps the `.count`, `.sum`, `.min` and `.max` series of the point. It drops only the buckets or the sketch
  of that point, and counts one drop with the reason `histogram_conversion`. It sends every other point.
- **Why:** one malformed point shouldn't lose unrelated data.
- **Decided in:** [#3561](https://github.com/DataDog/saluki/issues/3561).
- **Pinned by:** the `otlp-metrics-histogram-malformed` correctness case.

## Non-finite sketch summaries

The summary of a sketch point is its minimum, maximum, sum and average. This entry covers a sketch point with a summary
field that is NaN or infinite. In the `distributions` histogram mode, the OTLP translator sets the minimum and maximum
of a delta histogram point without a check, and a cumulative histogram whose sum difference overflows gives an infinite
sum and average. The sum of a DogStatsD distribution can also overflow.

- **Agent:** writes the summary as it is, on V2 and on V3. It sends the sketch with the NaN or infinite field.
- **ADP:** the translator builds the same sketch as the Agent. The V2 and V3 encoders then skip the sketch point, and
  send every other point. A metric with no point left is dropped, and the encoder counts the drop.
- **Why:** the wire formats have no way to leave out one summary field, and a zero in its place is a false value. ADP
  skips a non-finite scalar point in the same way.
- **Decided in:** [#1923](https://github.com/DataDog/saluki/pull/1923) and
  [#1970](https://github.com/DataDog/saluki/pull/1970) for scalar points, and
  [#3537](https://github.com/DataDog/saluki/issues/3537) for sketch summaries.
- **Pinned by:** the `otlp-metrics-nonfinite-sketch` correctness case.

## Nesting limit for unknown fields in v0.4 trace payloads

The v0.4 trace decoder skips the span fields and other values that it doesn't know. This entry covers the nesting
depth that it accepts in a skipped value.

- **Agent:** the trace-agent's MessagePack decoder skips a value with a nesting limit of 100,000.
- **ADP:** skips a value with a nesting limit of 64. A deeper value rejects the whole payload with a depth error.
- **Why:** the decoder skips values recursively, and the limit stops a small payload from overflowing the stack. 64 is
  the default OpenTelemetry limit, and tracers don't nest unknown fields that deep.
- **Decided in:** [#3244](https://github.com/DataDog/saluki/pull/3244).
- **Pinned by:** the `unknown_field_nesting_is_bounded` test in
  `lib/saluki-components/src/decoders/datadog/v04/tests.rs`.

The v0.4 decoder follows the trace-agent's v0.4 decoding in every other way. Its module documentation, in
`lib/saluki-components/src/decoders/datadog/v04/mod.rs`, lists how that decoding differs from the trace-agent's other
v0.x conversion, and the trace-agent behaviors that it keeps.

## OTLP cumulative point expiry reads the clock once per point

A cumulative histogram or summary point keeps several series in the delta cache, such as its count, its sum and each
bucket. This entry covers how those series expire after `delta_ttl`.

- **Agent:** reads the clock on each cache lookup, and on each write. The series of one point can expire apart when the
  point arrives `delta_ttl` after the previous one, give or take the time it takes to translate a point. The point then
  mixes deltas and first values, for example a count of 10 and a sketch that holds 5 of them.
- **ADP:** reads the clock once per point, and uses it for every lookup and write of that point. The series of one point
  expire together.
- **Why:** a point shouldn't report a count and buckets that disagree. Outside that short window, ADP and the Agent
  expire the same points.
- **Decided in:** [#3858](https://github.com/DataDog/saluki/pull/3858).
- **Pinned by:** no test. The window is too short for a correctness case to hit.

## Bound on the strings that trace payload references resolve to

The v0.5, v0.7 and v1.0 trace formats send a string once and then refer to it, by index or by the payload fields that
every trace of the payload carries. A reference of a few bytes can stand for a string of any length. This entry covers
the total length of the strings that the references of one payload resolve to.

- **Agent:** keeps string references as indexes, and has no bound on the bytes they resolve to.
- **ADP:** fails the payload with `ResolvedStringsTooLarge`, and answers `400`, once the resolved bytes pass
  `data_plane.experimental.apm.resolved_bytes_per_payload_byte` times the body size, with a floor of 1 MiB. The ratio
  defaults to 512. The payload fields that every trace carries count once for each trace.
- **Why:** each resolved string is hashed into an attribute map and interned again downstream. Without the bound, a
  small payload that references one large string from many spans costs work that follows the resolved bytes, not the
  payload size. Payloads that tracers send stay far below the bound.
- **Decided in:** [#3248](https://github.com/DataDog/saluki/pull/3248).
- **Pinned by:** the `references_that_resolve_to_too_many_bytes_are_rejected` and
  `payload_fields_and_attributes_are_charged_once_per_trace` tests in
  `lib/saluki-components/src/decoders/datadog/tests.rs` for v1.0, the
  `references_that_resolve_to_too_many_bytes_are_rejected_quickly`, `payload_fields_are_charged_once_per_trace` and
  `the_resolved_bytes_bound_follows_the_given_ratio` tests in `lib/saluki-components/src/decoders/datadog/v05/tests.rs`
  for v0.5, and the `strings_every_trace_carries_are_bounded_once_per_trace` test in
  `lib/saluki-components/src/sources/apm/intake.rs` for the intake.

## Metadata on the pieces of a split APM stats flush

The transform splits a client's flush of more than 4,000 stats groups into several pieces. A service sends that many
groups in one 10-second flush when it has many distinct resources, status codes or peer tags. This entry covers the metadata
that each piece carries.

- **Agent:** drops the git commit SHA, the image tag, the process tags, the process tags hash and the bucket time shift
  from each piece. It looks up the container tags again for each piece, so a piece can get different tags, or lose its
  container ID if the lookup fails.
- **ADP:** keeps all of that metadata on every piece, so every flush carries the same metadata, split or not. It keeps
  the container tags that it resolved before the split, and doesn't look them up again.
- **Why:** when a service sets no `version`, the backend infers one from the image tag and the git commit SHA. Without
  them, the hits, errors and latency of a split flush land on `version:N/A`. Version comparisons, deployment tracking
  and version monitors then count too few of the hits of the busiest services. Missing process tags also mean that the
  service naming rules that match on them don't apply to that flush.
- **Decided in:** [#3515](https://github.com/DataDog/saluki/issues/3515).
- **Pinned by:** the `test_split_into_trace_stats_preserves_metadata` test in
  `lib/saluki-components/src/transforms/apm_stats/mod.rs`.
