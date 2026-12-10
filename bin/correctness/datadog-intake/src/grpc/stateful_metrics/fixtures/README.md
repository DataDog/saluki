# Fixtures of the stateful metrics protocol

These are streams that the real Foldspace client wrote. The tests of the protocol send them over gRPC to the real
listener of the mock intake, so that what they check is that the intake reads what the client writes.

## Why they are files

The client is `StatefulMetricsClient` of `foldspace-core`, which is in the private repository `DataDog/foldspace`. A git
dependency on a private repository stops every CI job that builds the workspace, because cargo fetches each dependency
before it builds anything. So the client cannot be a dependency of the intake, and its output is kept here instead.

This is temporary. Once `DataDog/foldspace` is public, delete the `proto/` and `fixtures/` folders of the protocol,
depend on `foldspace-core`, and let the tests make their batches with the client again.

## What is in a fixture

A fixture is a pair of files with the name of a scenario:

- `<name>.batches` has the `StatefulBatch` messages that the client made, in the order that it sent them. Each is a
  protobuf message with its length in front of it, so it is read with `decode_length_delimited`.
- `<name>.json` says how a call sends them, and what the intake has to read. `encoding` is what the call says in
  `dd-content-encoding`, and `null` means that it names none. `batches` lists the id of each batch and how many series it
  was made from. `series` lists what the intake has to hold once it has read the stream: the name, the tags (with the
  host as `host:<name>`), the kind, the interval of a rate, and the timestamp and value of each point.

What the intake has to read is worked out by the generator from the series that it gave the client. It is never read from
what the intake does, so a fixture cannot agree with a mistake of the decoder.

`every_fixture_is_what_its_manifest_says`, in `../tests.rs`, checks that each pair belongs together: the batch ids, the
compression, and that every batch holds one batch of series. A stale fixture fails there, and not in a test of the decoder.

## Writing them again

`generator/` is a small program that gives the series of each scenario to the client, and writes the files. It is its own
cargo workspace, and it is not a member of the Saluki workspace, because it depends on `foldspace-core`. Run it by hand,
from a machine that can fetch the private repository:

```sh
cd bin/correctness/datadog-intake/src/grpc/stateful_metrics/fixtures/generator
PROTOC=/path/to/protoc cargo run            # writes the files, next to this one
PROTOC=/path/to/protoc cargo run -- --check # writes nothing, and fails if a file is not what the client writes now
```

The client writes the same bytes for the same series, and `Cargo.lock` here pins the compressors, so a run that changes no
scenario changes no file. Run it again, and review the diff, when the Foldspace revision changes: the revision is in
`generator/Cargo.toml`, and it has to be the one that `../proto/` is copied from.

To add a scenario, add it to `scenarios()` in the generator, run it, add `fixture!("<name>")` to `all_fixtures()` in
`../tests.rs`, and write the test that uses it.
