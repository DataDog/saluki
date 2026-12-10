#!/usr/bin/env python3
"""Run fresh-process regex memory measurements with explicit workload dimensions."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from typing import Any

RULE_COUNTS = (1, 100, 1000)
WORKER_COUNTS = (1, 8)
ENGINES = ("candidate", "incumbent")


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=(
            "Build separate counting-System and production-Jemalloc binaries, then run each measurement in a fresh "
            "process. With no dimension flags this runs the full profile: both engines, 1/100/1000 rules, and "
            "1/8 workers. Repeated --rules/--workers selections narrow only the requested dimensions."
        ),
        epilog=(
            "Worker model: rules are compiled once on the parent thread and borrowed immutably by workers. The "
            "candidate's matcher scratch is thread-local per worker; the incumbent regex engine manages concurrent "
            "search caches internally. Workers exercise the selected rules, starting at miss_long_diverse32 then "
            "cycling through the fixtures; workers remain alive at the sample barrier."
        ),
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument(
        "--rules",
        type=int,
        nargs="+",
        choices=RULE_COUNTS,
        help="select rule-count dimensions (default: all of 1, 100, 1000)",
    )
    parser.add_argument(
        "--workers",
        type=int,
        nargs="+",
        choices=WORKER_COUNTS,
        help="select worker-count dimensions (default: both 1 and 8)",
    )
    parser.add_argument(
        "--engines",
        nargs="+",
        choices=ENGINES,
        help="select engines (default: candidate and incumbent)",
    )
    parser.add_argument(
        "--cargo",
        default=os.environ.get("CARGO", "cargo"),
        help="Cargo executable (default: $CARGO or cargo)",
    )
    return parser.parse_args()


def build_binary(
    cargo: str,
    package_dir: Path,
    manifest: Path,
    target_dir: Path,
    destination: Path,
    production_allocator: bool,
) -> None:
    command = [
        cargo,
        "build",
        "--manifest-path",
        str(manifest),
        "--release",
        "--locked",
        "--bin",
        "mem_bench",
        "--target-dir",
        str(target_dir),
    ]
    if production_allocator:
        command.extend(("--features", "production-allocator"))
    subprocess.run(command, cwd=package_dir, check=True)
    built = target_dir / "release" / "mem_bench"
    shutil.copy2(built, destination)


def run_child(binary: Path, package_dir: Path, arguments: list[str]) -> dict[str, Any]:
    completed = subprocess.run(
        [str(binary), *arguments],
        cwd=package_dir,
        check=False,
        capture_output=True,
        text=True,
    )
    if completed.returncode:
        if completed.stdout:
            sys.stderr.write(completed.stdout)
        if completed.stderr:
            sys.stderr.write(completed.stderr)
        raise RuntimeError(f"benchmark child failed ({completed.returncode}): {binary.name} {' '.join(arguments)}")
    lines = [line for line in completed.stdout.splitlines() if line.strip()]
    if not lines:
        raise RuntimeError(f"benchmark child emitted no JSON row: {binary.name} {' '.join(arguments)}")
    try:
        row = json.loads(lines[-1])
    except json.JSONDecodeError as error:
        raise RuntimeError(f"benchmark child did not end with a JSON row: {completed.stdout!r}") from error
    if not isinstance(row, dict):
        raise RuntimeError(f"benchmark child JSON row is not an object: {row!r}")
    return row


def source_revision(package_dir: Path) -> str | None:
    result = subprocess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=package_dir,
        check=False,
        capture_output=True,
        text=True,
    )
    if result.returncode:
        return None
    return result.stdout.strip()


def emit(row: dict[str, Any], revision: str | None) -> None:
    if revision is not None:
        row["revision"] = revision
    print(json.dumps(row, sort_keys=True), flush=True)


def compare(
    rows: dict[str, dict[str, dict[str, Any]]],
    rules: int,
    workers: int,
    revision: str | None,
) -> bool:
    candidate = rows.get("candidate")
    incumbent = rows.get("incumbent")
    if candidate is None or incumbent is None:
        for metric in ("cold_compile_first_match_ns", "vmhwm_kib"):
            emit(
                {
                    "type": "comparison",
                    "metric": metric,
                    "rules": rules,
                    "workers": workers,
                    "status": "not_evaluated_engine_not_selected",
                },
                revision,
            )
        return True

    cold_candidate = candidate["cold"]["cold_compile_first_match_ns"]
    cold_incumbent = incumbent["cold"]["cold_compile_first_match_ns"]
    cold_pass = cold_candidate <= cold_incumbent
    emit(
        {
            "type": "comparison",
            "metric": "cold_compile_first_match_ns",
            "rules": rules,
            "workers": workers,
            "candidate": cold_candidate,
            "incumbent": cold_incumbent,
            "ratio_candidate_over_incumbent": cold_candidate / cold_incumbent if cold_incumbent else None,
            "candidate_le_incumbent": cold_pass,
            "status": "pass" if cold_pass else "fail",
        },
        revision,
    )

    hwm_candidate = candidate["warm"]["vmhwm_kib"]
    hwm_incumbent = incumbent["warm"]["vmhwm_kib"]
    hwm_pass = hwm_candidate <= hwm_incumbent
    emit(
        {
            "type": "comparison",
            "metric": "production_vmhwm_kib",
            "rules": rules,
            "workers": workers,
            "candidate": hwm_candidate,
            "incumbent": hwm_incumbent,
            "ratio_candidate_over_incumbent": hwm_candidate / hwm_incumbent if hwm_incumbent else None,
            "candidate_le_incumbent": hwm_pass,
            "status": "pass" if hwm_pass else "fail",
        },
        revision,
    )
    return cold_pass and hwm_pass


def main() -> int:
    args = parse_args()
    rules = list(dict.fromkeys(args.rules if args.rules is not None else RULE_COUNTS))
    workers = list(dict.fromkeys(args.workers if args.workers is not None else WORKER_COUNTS))
    engines = list(dict.fromkeys(args.engines if args.engines is not None else ENGINES))
    package_dir = Path(__file__).resolve().parent
    manifest = package_dir / "Cargo.toml"
    if not manifest.is_file():
        raise FileNotFoundError(f"standalone benchmark manifest not found: {manifest}")
    revision = source_revision(package_dir)
    failed = False

    with tempfile.TemporaryDirectory(prefix="fitness-bench-memory-") as temporary:
        temporary_dir = Path(temporary)
        target_dir = package_dir / "target"
        counting_binary = temporary_dir / "mem_bench-counting"
        production_binary = temporary_dir / "mem_bench-production"
        build_binary(args.cargo, package_dir, manifest, target_dir, counting_binary, production_allocator=False)
        build_binary(args.cargo, package_dir, manifest, target_dir, production_binary, production_allocator=True)

        emit(
            {
                "type": "profile",
                "rules": rules,
                "workers": workers,
                "engines": engines,
                "revision": revision,
                "counting_allocator": "System-wrapper",
                "production_allocator": "unwrapped-tikv-jemallocator",
            },
            None,
        )

        preflight = run_child(counting_binary, package_dir, ["--mode", "preflight", "--rules", str(rules[0])])
        emit(preflight, revision)
        for rule_count in rules:
            for worker_count in workers:
                measurements: dict[str, dict[str, dict[str, Any]]] = {}
                for engine in engines:
                    engine_rows: dict[str, dict[str, Any]] = {}
                    shared = ["--engine", engine, "--rules", str(rule_count), "--workers", str(worker_count)]
                    for mode, binary in (
                        ("heap", counting_binary),
                        ("cold", production_binary),
                        ("drop", production_binary),
                        ("warm", production_binary),
                    ):
                        row = run_child(binary, package_dir, ["--mode", mode, *shared])
                        emit(row, revision)
                        engine_rows[mode] = row
                    measurements[engine] = engine_rows
                failed = not compare(measurements, rule_count, worker_count, revision) or failed

    return 1 if failed else 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (FileNotFoundError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f"run_memory.py: {error}", file=sys.stderr)
        raise SystemExit(2) from error
