# Forwarder shutdown grace plan

This document tracks how Agent Data Plane delivers its final flush when it stops. When a forwarder endpoint's input
closed, the endpoint stopped sending, so the final metrics flush was dropped, or persisted if disk storage was
enabled. Each pull request in the stack marks its own row as done. The last one moves the lasting guidance into the
relevant pages and deletes this file.

## Goal

- Send the final flush within a cooperative delivery grace, then persist what is left.
- Keep each component's shutdown bounded by its own named timeout, with the topology timeout only as a backstop.

## Decisions

- **Delivery grace:** `forwarder_stop_timeout` is the delivery grace of each endpoint, from when its input closes.
  During the grace, the endpoint sends only transactions that wait for a first attempt. It does not retry, and it does not
  wait for a backoff. When the grace elapses, it cancels every request in flight, requeues their transactions, and
  flushes its retry queue. A zero grace cancels at once. This follows datadog-agent #59670.
- **In-flight requests:** `forwarder_stop_wait_for_inflight` decides only whether requests in flight at close share the
  grace. Unless the key is set, ADP uses `true`, as datadog-agent #59666 proposes: with `false`, closing cancels a final
  flush that is already in flight.
- **Strategies:** the forwarder's internal tasks keep `Graceful(Duration::MAX)`. An owner that halts them first is
  accepted.
- **Topology backstop:** the topology timeout becomes `max(data_plane.stop_timeout, aggregator_stop_timeout +
  forwarder_stop_timeout)`, with `data_plane.stop_timeout` defaulting to 15 seconds when unset.
- **Aggregator:** `aggregator_stop_timeout` is not enforced by the aggregator yet. A TODO records what the Agent bounds
  with it.

## Stack

| PR | Scope | Status |
|---|---|---|
| 1 | Endpoint delivery grace, circuit breaker controls, encoder flush at end of input, `forwarder_stop_timeout` plumbing | In review |
| 2 | Topology backstop, derived replay, aggregator TODO, topology-level test, Panoramic cases | Not started |
