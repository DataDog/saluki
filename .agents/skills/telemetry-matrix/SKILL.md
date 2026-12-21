---
name: telemetry-matrix
description: >
  Keep the trace telemetry matrix current. Read this when adding, changing, renaming, or removing a
  datadog.trace_agent.* metric or an ADP-only trace series, when editing
  lib/datadog-agent/telemetry/telemetry_matrix.yaml, or when changing who emits the telemetry of an endpoint.
disable-model-invocation: false
---
# /telemetry-matrix

The matrix, its statuses, and the rule for keeping it current live in `docs/development/telemetry-matrix.md`.
Read that page in full before making changes, then update `lib/datadog-agent/telemetry/telemetry_matrix.yaml` in
the same pull request.

Paths and field names can move. If the page is out of date, tell the user and update it in the same change.
