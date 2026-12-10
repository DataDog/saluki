#!/usr/bin/env python3
"""Run matched Hyperfine workloads and same-process-shape zero-op controls."""

import argparse
import json
import math
from pathlib import Path
import random
import shlex
import statistics
import subprocess
import sys
import tempfile


ENGINES = ("candidate", "incumbent")
RUNS = 7
RESAMPLES = 5_000


def command(binary, fixture, engine, iters, flag=None):
    args = [str(binary), "--fixture", fixture, "--engine", engine, "--iters", str(iters)]
    return args if flag is None else [*args, flag]


def calibrate(binary, cpu, fixture, engine, target_seconds):
    multiple = fixture["input_count"]
    count = multiple
    while True:
        timed = command(binary, fixture["name"], engine, count, "--calibrate")
        elapsed = int(subprocess.check_output(["taskset", "-c", str(cpu), *timed])) * 1e-9
        if elapsed >= min(0.01, target_seconds / 5):
            return max(multiple, round(count * target_seconds / elapsed / multiple) * multiple)
        count *= 4


def passes(binary, cpu, name, engines, iters, directory, label):
    measured = []
    for index, roles in enumerate((ENGINES, ENGINES[::-1])):
        export = directory / f"{name}-{label}-{index + 1}.json"
        args = ["taskset", "-c", str(cpu), "hyperfine", "-N", "--warmup", "1", "--runs", str(RUNS),
                "--style", "none", "--export-json", str(export)]
        identifiers = []
        for role in roles:
            arms = [("batch", iters[role], None), ("setup", 0, "--setup-only")]
            if index:
                arms.reverse()
            for arm, count, flag in arms:
                identity = f"{role}-{arm}"
                identifiers.append(identity)
                args.extend(["--command-name", identity,
                             shlex.join(command(binary, name, engines[role], count, flag))])
        subprocess.run(args, check=True)
        results = json.loads(export.read_text())["results"]
        samples = {}
        for identity, result in zip(identifiers, results, strict=True):
            if (result["command"] != identity or len(result["times"]) != RUNS
                    or result["exit_codes"] != [0] * RUNS):
                raise ValueError(f"unexpected Hyperfine result in {export} for {identity}")
            samples[identity] = result["times"]
        measured.append({"command": args, "samples_seconds": samples})
    return measured


def analyze(passes, iters, rng):
    def adjusted(mean):
        return {
            role: statistics.mean(
                (mean(phase["samples_seconds"][f"{role}-batch"])
                 - mean(phase["samples_seconds"][f"{role}-setup"])) * 1e9 / iters[role]
                for phase in passes
            )
            for role in ENGINES
        }

    def ratio(costs):
        if min(costs.values()) <= 0:
            raise ValueError("setup-subtracted sample is nonpositive; increase --target-seconds")
        return costs["candidate"] / costs["incumbent"]

    costs = adjusted(statistics.mean)
    point = ratio(costs)
    # Hyperfine measures command groups consecutively, not pairwise samples.
    # Bootstrap independently within each command/pass and average the two
    # counterbalanced passes before forming the ratio.
    samples = [ratio(adjusted(lambda data: sum(rng.choices(data, k=RUNS)) / RUNS))
               for _ in range(RESAMPLES)]
    lower, upper = statistics.quantiles(samples, n=40, method="inclusive")[0::38]
    return {"ns_per_op": costs, "ratio": point, "ci95": [lower, upper]}


def run(args):
    binary = args.binary.resolve()
    available = json.loads(subprocess.check_output([binary, "--list"]))
    by_name = {fixture["name"]: fixture for fixture in available}
    names = list(dict.fromkeys(args.fixture)) if args.fixture else list(by_name)
    if unknown := set(names) - by_name.keys():
        raise ValueError(f"unknown fixtures: {', '.join(sorted(unknown))}; use {binary} --list")

    # Preflight every selected input before launching any timed process.
    if args.fixture:
        for name in names:
            subprocess.run([binary, "--verify", "--fixture", name], check=True)
    else:
        subprocess.run([binary, "--verify"], check=True)

    args.output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="hyperfine-", dir=args.output.resolve()) as temporary:
        all_rows = []
        rng = random.Random(args.seed)
        alloc_ok = True
        print(f"{'fixture':33s} {'cand ns/op':>12s} {'inc ns/op':>12s} {'ratio [95% CI]':>27s} {'AA ratio [95% CI]':>27s}", flush=True)
        for name in names:
            fixture = by_name[name]
            zero_alloc = {}
            if fixture["operation"] == "is_match":
                for engine in ENGINES:
                    probe = command(binary, name, engine, 4 * fixture["input_count"], "--check-zero-alloc")
                    check = subprocess.run(probe, capture_output=True, text=True)
                    if not check.stdout or check.returncode not in (0, 1):
                        raise RuntimeError(f"allocation probe failed: {check.stderr or check.returncode}")
                    result = json.loads(check.stdout)
                    zero_alloc[engine] = result
                    alloc_ok &= check.returncode == 0 and result["allocations"] == 0
                    if check.returncode:
                        print(check.stderr.rstrip(), file=sys.stderr)
            iters = {engine: calibrate(binary, args.cpu, fixture, engine, args.target_seconds)
                     for engine in ENGINES}
            timings = passes(binary, args.cpu, name, dict(zip(ENGINES, ENGINES)), iters, Path(temporary), "ab")
            aa_iters = dict.fromkeys(ENGINES, iters["incumbent"])
            aa = passes(binary, args.cpu, name, dict.fromkeys(ENGINES, "incumbent"), aa_iters, Path(temporary), "aa")
            estimate = analyze(timings, iters, rng)
            null = analyze(aa, aa_iters, rng)
            null["ci_contains_one"] = null["ci95"][0] <= 1 <= null["ci95"][1]
            all_rows.append({**fixture, **estimate, "iters": iters, "passes": timings,
                             "a_a": {**null, "engine": "incumbent", "iters": aa_iters, "passes": aa},
                             "allocation_check": zero_alloc})
            print(f"{name:33s} {estimate['ns_per_op']['candidate']:12.2f} {estimate['ns_per_op']['incumbent']:12.2f} "
                  f"{estimate['ratio']:8.3f} [{estimate['ci95'][0]:.3f}, {estimate['ci95'][1]:.3f}] "
                  f"{null['ratio']:8.3f} [{null['ci95'][0]:.3f}, {null['ci95'][1]:.3f}]", flush=True)
        geometric_mean = math.exp(statistics.mean(math.log(row["ratio"]) for row in all_rows))
        latency_ok = all(row["ci95"][1] <= 1.25 for row in all_rows) and geometric_mean <= 1.10
        report = {"rows": all_rows, "geomean_ratio": geometric_mean, "zero_alloc": alloc_ok,
                  "latency_pass": latency_ok, "complete_suite": len(names) == len(available),
                  "cpu": args.cpu, "target_seconds": args.target_seconds,
                  "warmups": 1, "runs_per_pass": RUNS, "bootstrap_resamples": RESAMPLES, "seed": args.seed}
        result = args.output / "hyperfine-summary.json"
        with result.open("x") as output:
            json.dump(report, output, indent=2)
            output.write("\n")
        print(f"Geomean {geometric_mean:.3f}x; latency {'PASS' if latency_ok else 'FAIL'}; "
              f"warmed is_match zero alloc {'PASS' if alloc_ok else 'FAIL'}; {result}")
    return 0 if (latency_ok and alloc_ok) or args.report_only else 1


def main():
    root = Path(__file__).resolve().parent
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=root / "target/release/bench_driver")
    parser.add_argument("--fixture", action="append", default=[], help="repeat to restrict fixtures; default: all")
    parser.add_argument("--cpu", type=int, default=0, help="Linux affinity CPU; default: 0")
    parser.add_argument("--target-seconds", type=float, default=0.25, help="calibration target per timed batch")
    parser.add_argument("--seed", type=int, default=0, help="bootstrap RNG seed")
    parser.add_argument("--output", type=Path, required=True, help="directory for hyperfine-summary.json")
    parser.add_argument("--report-only", action="store_true", help="report threshold failures without exit 1")
    args = parser.parse_args()
    if not math.isfinite(args.target_seconds) or args.target_seconds <= 0:
        parser.error("--target-seconds must be positive and finite")
    if (args.output / "hyperfine-summary.json").exists():
        parser.error("output already contains hyperfine-summary.json; pick a fresh directory")
    try:
        return run(args)
    except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError) as err:
        print(f"run_hyperfine: {err}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
