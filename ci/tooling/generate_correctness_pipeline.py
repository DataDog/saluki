#!/usr/bin/env python3
"""Generate a sharded GitLab child-pipeline YAML for correctness tests.

Reads the JSON output of `panoramic list -d test/correctness/cases --json` from
stdin or a file, partitions cases by runtime with deterministic round-robin
sharding, and writes the child-pipeline YAML to stdout.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import json
import os
from pathlib import Path
import sys
from typing import Mapping, TextIO


DEFAULT_LINUX_SHARDS = 10
DEFAULT_KIND_SHARDS = 2


@dataclass(frozen=True)
class RuntimeSpec:
    """Pipeline settings for one Panoramic runtime."""

    prefix: str
    mixin: str
    default_shards: int
    env_var: str


RUNTIMES: dict[str, RuntimeSpec] = {
    "linux": RuntimeSpec(
        prefix="linux",
        mixin=".test-correctness-definition",
        default_shards=DEFAULT_LINUX_SHARDS,
        env_var="CORRECTNESS_LINUX_SHARDS",
    ),
    "kubernetes_in_docker": RuntimeSpec(
        prefix="kind",
        mixin=".test-correctness-kind-definition",
        default_shards=DEFAULT_KIND_SHARDS,
        env_var="CORRECTNESS_KIND_SHARDS",
    ),
}

RUNTIME_ORDER = ("linux", "kubernetes_in_docker")

PIPELINE_HEADER = """\
include:
  - local: .gitlab/correctness-mixins.yml

stages:
  - test
"""


def parse_shard_count(raw: str, label: str) -> int:
    """Parses a positive integer shard count."""
    try:
        value = int(raw)
    except ValueError as error:
        raise ValueError(f"{label} must be a positive integer, got {raw!r}.") from error
    if value < 1:
        raise ValueError(f"{label} must be at least 1, got {value}.")
    return value


def parse_cases(payload: str) -> dict[str, list[str]]:
    """Parses `panoramic list --json` output and groups sorted case names by runtime."""
    try:
        data = json.loads(payload)
    except ValueError as error:
        raise ValueError(f"Cannot parse panoramic list JSON: {error}") from error

    if not isinstance(data, dict):
        raise ValueError("Expected panoramic list JSON to be an object mapping case names to metadata.")
    if not data:
        raise ValueError("No correctness test cases discovered.")

    grouped: dict[str, list[str]] = {runtime: [] for runtime in RUNTIME_ORDER}
    for case_name, metadata in data.items():
        if not isinstance(case_name, str) or not case_name:
            raise ValueError(f"Invalid test case name: {case_name!r}.")
        if case_name != case_name.strip() or any(ch in case_name for ch in ",\n\r"):
            raise ValueError(f"Case name {case_name!r} contains characters that break comma-separated selection.")
        if not isinstance(metadata, dict):
            raise ValueError(f"Case {case_name!r} metadata must be a JSON object.")
        runtime = metadata.get("runtime")
        if not isinstance(runtime, str):
            raise ValueError(f"Case {case_name!r} has a missing or non-string runtime.")
        if runtime not in RUNTIMES:
            raise ValueError(f"Case {case_name!r} has runtime {runtime!r}, which no correctness job runs.")
        grouped[runtime].append(case_name)

    return {runtime: sorted(names) for runtime, names in grouped.items()}


def shard_cases(cases: list[str], max_shards: int) -> list[list[str]]:
    """Distributes sorted case names across up to `max_shards` shards using round-robin assignment."""
    if max_shards < 1:
        raise ValueError(f"Shard count must be at least 1, got {max_shards}.")
    if not cases:
        return []

    ordered = sorted(cases)
    shard_count = min(max_shards, len(ordered))
    shards: list[list[str]] = [[] for _ in range(shard_count)]
    for index, case_name in enumerate(ordered):
        shards[index % shard_count].append(case_name)
    return shards


def render_pipeline(cases_by_runtime: Mapping[str, list[str]], shard_counts: Mapping[str, int]) -> str:
    """Renders the GitLab child-pipeline YAML for the grouped test cases."""
    unknown = sorted(set(cases_by_runtime) - set(RUNTIMES))
    if unknown:
        raise ValueError(f"Unknown runtime(s): {', '.join(unknown)}.")

    total_cases = sum(len(cases_by_runtime.get(runtime, ())) for runtime in RUNTIME_ORDER)
    if total_cases == 0:
        raise ValueError("No correctness test cases discovered.")

    chunks = [PIPELINE_HEADER]
    for runtime in RUNTIME_ORDER:
        cases = list(cases_by_runtime.get(runtime, ()))
        if not cases:
            continue
        spec = RUNTIMES[runtime]
        shards = shard_cases(cases, shard_counts[runtime])
        width = max(2, len(str(len(shards))))
        for index, shard in enumerate(shards, start=1):
            shard_name = f"{spec.prefix}-{index:0{width}d}"
            job_name = f"test-correctness-{shard_name}"
            cases_csv = ",".join(shard)
            chunks.append(
                f"\n{job_name}:\n"
                f"  extends: {spec.mixin}\n"
                f"  variables:\n"
                f"    CORRECTNESS_SHARD_NAME: {json.dumps(shard_name)}\n"
                f"    CORRECTNESS_TEST_CASES: {json.dumps(cases_csv)}\n"
            )

    return "".join(chunks)


def resolve_shard_counts(
    linux_shards: str | None,
    kind_shards: str | None,
    env: Mapping[str, str],
) -> dict[str, int]:
    """Resolves per-runtime shard counts from CLI flags, environment variables, and defaults."""
    overrides = {
        "linux": linux_shards,
        "kubernetes_in_docker": kind_shards,
    }
    resolved: dict[str, int] = {}
    for runtime, spec in RUNTIMES.items():
        cli_value = overrides[runtime]
        if cli_value is not None:
            resolved[runtime] = parse_shard_count(cli_value, f"--{spec.prefix}-shards")
        elif spec.env_var in env and env[spec.env_var] != "":
            resolved[runtime] = parse_shard_count(env[spec.env_var], spec.env_var)
        else:
            resolved[runtime] = spec.default_shards
    return resolved


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument(
        "input",
        nargs="?",
        default="-",
        help="Path to `panoramic list --json` output, or '-' to read from stdin.",
    )
    parser.add_argument(
        "--linux-shards",
        help=f"Maximum Linux shards (defaults to CORRECTNESS_LINUX_SHARDS or {DEFAULT_LINUX_SHARDS}).",
    )
    parser.add_argument(
        "--kind-shards",
        help=f"Maximum kind shards (defaults to CORRECTNESS_KIND_SHARDS or {DEFAULT_KIND_SHARDS}).",
    )
    return parser


def main(
    argv: list[str] | None = None,
    stdin: TextIO | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
    env: Mapping[str, str] | None = None,
) -> int:
    args = build_parser().parse_args(argv)
    in_stream = sys.stdin if stdin is None else stdin
    out_stream = sys.stdout if stdout is None else stdout
    err_stream = sys.stderr if stderr is None else stderr
    environment = os.environ if env is None else env

    try:
        shard_counts = resolve_shard_counts(args.linux_shards, args.kind_shards, environment)
        payload = in_stream.read() if args.input == "-" else Path(args.input).read_text(encoding="utf-8")
        grouped = parse_cases(payload)
        yaml_text = render_pipeline(grouped, shard_counts)
    except (OSError, ValueError) as error:
        print(f"ERROR: {error}", file=err_stream)
        return 1

    out_stream.write(yaml_text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
