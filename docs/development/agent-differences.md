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
