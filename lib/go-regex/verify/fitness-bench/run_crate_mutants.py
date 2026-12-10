#!/usr/bin/env python3
"""Inventory all go-regex mutants and optionally triage them in a scratch copy.

Buckets are routing hints, not claims that a particular mutant is detectable:
proof-root covers extraction entrypoints and their extracted implementations;
proof-invisible covers optimized search/tier code outside that closure; symbolic
covers parser and bytecode semantics; differential-only covers the remaining API.

Triage stops at the first failing stage of each mutant. Timeout is a survivor,
not a kill. Exit 0: all selected mutants killed or unviable; 1: survivors;
2: experiment error. Per-stage logs and the verdicts are retained in --artifacts.
"""

import argparse
from collections import Counter
import itertools
import json
import os
from pathlib import Path
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[4]
REGEX = Path("lib/go-regex")
BUCKETS = ("proof-root", "proof-invisible", "symbolic", "differential-only")
GO_ENV = {**os.environ, "GOWORK": "off", "GOTOOLCHAIN": "go1.26.11", "GO_REGEX_GO_VERSION": "1.26.11"}


def extracted_symbols():
    roots = (ROOT / REGEX / "lean/aeneas-proofs/extract.sh").read_text()
    mir = (ROOT / REGEX / "lean/GoRegexSpec/Aeneas/GoRegex.lean").read_text()
    symbols = re.findall(r"--start-from crate::([\w:]+)", roots)
    symbols += [name.replace(".impl.", ".").replace(".", "::")
                for name in re.findall(r"^(?:def|opaque) ([\w.]+)[ (:\n]", mir, re.M)]
    if not symbols or not roots or not mir:
        raise ValueError("missing extraction inventory")
    return set(symbols)


def bucket(mutant, extracted):
    module = Path(mutant["file"]).stem
    function = (mutant["function"] or {}).get("function_name", "")
    if f"{module}::{function}" in extracted:
        return "proof-root"
    if (module in {"dfa", "exec", "prefilter"} or function.startswith(("OnePassAnalysis<", "OnePassProg::"))
            or module == "compile" and function in {"compile_one_pass", "next_dfa_id"}):
        return "proof-invisible"
    if module in {"syntax", "compile", "prog", "unicode_tables"} and function != "is_unicode_letter_or_digit":
        return "symbolic"
    return "differential-only"


def sample(inventory, n, seed):
    rng = random.Random(seed)
    pools = [[m for m in inventory if m["bucket"] == b] for b in BUCKETS]
    for pool in pools:
        rng.shuffle(pool)
    interleaved = itertools.chain.from_iterable(itertools.zip_longest(*pools))
    return list(itertools.islice((m for m in interleaved if m is not None), n))


def copy_checkout(dest):
    tracked = subprocess.check_output(["git", "ls-files", "-z"], cwd=ROOT).split(b"\0")
    for entry in filter(None, tracked):
        relative = Path(os.fsdecode(entry))
        source = ROOT / relative
        if source.exists() or source.is_symlink():
            target = dest / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(source, target, follow_symlinks=False)


def run_stage(command, cwd, log, timeout, env):
    with log.open("wb") as output:
        proc = subprocess.Popen(command, cwd=cwd, env=env, stdout=output,
                                stderr=subprocess.STDOUT, start_new_session=True)
        try:
            return proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            return None
        finally:
            if proc.returncode is None:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                proc.wait()


def triage(stages, logs, timeout, env, mutant=None):
    for name, command, cwd in stages:
        log = logs / f"{name}.log"
        rc = run_stage(command, cwd, log, timeout, env)
        if rc == 0:
            continue
        if rc is None:
            return ("timeout-survivor" if mutant else "error", name)
        if not mutant:
            return "error", name
        text = log.read_text(errors="replace")
        if re.search(r"^test result: FAILED\b", text, re.M):
            return "killed", name
        if name == "check-tiers" and (
                "=== OVERALL SUMMARY (--check-tiers) ===" in text or "Feedback floor regressed:" in text):
            return "killed", name
        source = mutant["file"].removeprefix(str(REGEX) + "/")
        if re.search(r"^error(?:\[E\d+\])?:", text, re.M) and re.search(
                rf"^\s*--> (?:\S*/)?{re.escape(source)}:\d+:\d+", text, re.M):
            return "unviable", name
        return "error", name
    return ("survived" if mutant else "passed", "all")


def run(inventory, args, artifacts):
    lean = args.lean_oracle.resolve()
    if not lean.is_file() or not os.access(lean, os.X_OK):
        raise ValueError(f"Lean oracle is not executable: {lean}; supply --lean-oracle")
    with tempfile.TemporaryDirectory(prefix="go-regex-mutants-") as tmp:
        dest = Path(tmp)
        copy_checkout(dest)
        # One private build tree for the baseline and every mutation; never use a user's shared target.
        env = {**GO_ENV, "CARGO_TARGET_DIR": str(dest / "target"), "CARGO_TERM_COLOR": "never"}
        verify = dest / REGEX / "verify"
        go = dest / "go-oracle"
        rc = run_stage(["go", "build", "-o", str(go), "."], verify / "go-oracle", artifacts / "go-build.log", args.timeout, env)
        if rc != 0:
            raise ValueError(f"Go oracle build failed (exit {rc!r}); see {artifacts / 'go-build.log'}")
        check = ["cargo", "test", "--locked", "-p", "go-regex"]
        stages = [
            ("debug", check, dest),
            ("release", check + ["--release"], dest),
            ("check-tiers", ["cargo", "run", "--locked", "--release", "--features", "verify-tiers", "--", str(go),
                             "--check-tiers", "--lean-oracle", str(lean)], verify / "diff-verify"),
        ]
        baseline = artifacts / "baseline"
        baseline.mkdir()
        verdict, stage = triage(stages, baseline, args.timeout, env)
        print(f"baseline: {verdict} ({stage})", flush=True)
        if verdict != "passed":
            raise ValueError(f"baseline did not pass {stage}; see {baseline}")
        feedback = verify / "corpus-feedback.jsonl"
        original_feedback = feedback.read_bytes()
        results = []
        for i, mutant in enumerate(inventory, 1):
            logs = artifacts / f"{i:05d}"
            logs.mkdir()
            source = dest / mutant["file"]
            original = source.read_bytes()
            diff = logs / "mutation.diff"
            diff.write_text(mutant["diff"])
            try:
                rc = run_stage(["patch", "--batch", "--forward", "--fuzz=0", "-p0", "-i", str(diff)],
                               dest, logs / "apply.log", args.timeout, env)
                verdict, stage = triage(stages, logs, args.timeout, env, mutant) if rc == 0 else ("error", "apply")
            finally:
                source.write_bytes(original)
                # Never promote a deliberately planted mutant into the next mutant's baseline.
                if feedback.read_bytes() != original_feedback:
                    feedback.write_bytes(original_feedback)
            result = {"name": mutant["name"], "bucket": mutant["bucket"], "verdict": verdict, "stage": stage}
            (logs / "verdict.json").write_text(json.dumps(result, indent=2) + "\n")
            results.append(result)
            print(f"{i}/{len(inventory)} {verdict} ({stage}, {mutant['bucket']}): {mutant['name']}", flush=True)
        counts = Counter(r["verdict"] for r in results)
        survivors = counts["survived"] + counts["timeout-survivor"]
        summary = {"selected": len(results), "killed": counts["killed"], "unviable": counts["unviable"],
                   "survivors": survivors, "timeouts": counts["timeout-survivor"], "errors": counts["error"]}
        (artifacts / "results.json").write_text(json.dumps({"summary": summary, "results": results}, indent=2) + "\n")
        print(json.dumps(summary, sort_keys=True))
        return 2 if counts["error"] else int(survivors != 0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--list-summary", action="store_true")
    mode.add_argument("--sample", type=int, metavar="N", help="deterministic, bucket-stratified sample")
    mode.add_argument("--full", action="store_true")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--timeout", type=float, default=180, help="seconds per stage")
    parser.add_argument("--lean-oracle", type=Path, default=ROOT / REGEX / "lean/.lake/build/bin/go_regex_oracle")
    parser.add_argument("--artifacts", type=Path, help="new directory for results and per-stage logs")
    args = parser.parse_args()
    if not (0 < args.timeout < float("inf")) or args.sample is not None and args.sample < 1:
        parser.error("--timeout and --sample must be positive and finite")
    cmd = ["cargo", "mutants", "-p", "go-regex", "--list", "--json"]
    if not args.list_summary:
        cmd.append("--diff")
    inventory = json.loads(subprocess.check_output(cmd, cwd=ROOT, env=GO_ENV))
    if not inventory:
        raise ValueError("cargo-mutants returned an empty inventory")
    extracted = extracted_symbols()
    for mutant in inventory:
        mutant["bucket"] = bucket(mutant, extracted)
    counts = Counter(m["bucket"] for m in inventory)
    print(f"go-regex: {len(inventory)} mutants", flush=True)
    for b in BUCKETS:
        print(f"  {b}: {counts[b]}", flush=True)
    if args.list_summary:
        return 0
    if args.sample is not None:
        if args.sample > len(inventory):
            parser.error(f"--sample exceeds the {len(inventory)} listed mutants")
        inventory = sample(inventory, args.sample, args.seed)
    if args.artifacts is None:
        artifacts = Path(tempfile.mkdtemp(prefix="go-regex-mutant-results-"))
    else:
        artifacts = args.artifacts.resolve()
        artifacts.mkdir(parents=True)
    print(f"Artifacts: {artifacts}", flush=True)
    return run(inventory, args, artifacts)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"triage error: {error}", file=sys.stderr)
        sys.exit(2)
