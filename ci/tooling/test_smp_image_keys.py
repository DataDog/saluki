#!/usr/bin/env python3
"""Tests for the content-addressed SMP image keys and Dockerfile `src` stage invariants."""

from __future__ import annotations

import json
import os
import re
import shlex
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
BUILD_SMP_SCRIPT = REPO_ROOT / "ci/tooling/build-smp-images.sh"
ADP_DOCKERFILE = REPO_ROOT / "docker/Dockerfile.agent-data-plane"
SMP_DOCKERFILE = REPO_ROOT / "docker/Dockerfile.datadog-agent"


def parse_bash_array(script_text: str, name: str) -> list[str]:
    """Extract a simple quoted bash array definition from build-smp-images.sh."""
    pattern = rf"^{re.escape(name)}=\(\n(.*?)\n\)$"
    match = re.search(pattern, script_text, flags=re.MULTILINE | re.DOTALL)
    if match is None:
        raise AssertionError(f"Could not find bash array {name} in {BUILD_SMP_SCRIPT}")
    entries: list[str] = []
    for raw_line in match.group(1).splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        quoted = re.fullmatch(r'"([^"]+)"', line)
        if quoted is None:
            raise AssertionError(f"Expected double-quoted entry in {name}, got: {line!r}")
        entries.append(quoted.group(1))
    return entries


def parse_dockerfile_instructions(dockerfile_text: str) -> list[tuple[str, str]]:
    """Return logical (INSTRUCTION, rest) pairs with line continuations joined."""
    instructions: list[tuple[str, str]] = []
    buf = ""
    for raw_line in dockerfile_text.splitlines():
        stripped = raw_line.strip()
        if not buf and (not stripped or stripped.startswith("#")):
            continue
        if buf and stripped.startswith("#"):
            continue
        if stripped.endswith("\\"):
            buf += stripped[:-1] + " "
            continue
        full = (buf + stripped).strip()
        buf = ""
        if not full:
            continue
        parts = full.split(None, 1)
        instructions.append((parts[0].upper(), parts[1] if len(parts) > 1 else ""))
    if buf.strip():
        parts = buf.strip().split(None, 1)
        instructions.append((parts[0].upper(), parts[1] if len(parts) > 1 else ""))
    return instructions


def parse_stage_name(from_args: str) -> tuple[str, str | None]:
    """Return (base_image, stage_name_or_None) from a FROM instruction's arguments."""
    tokens = shlex.split(from_args)
    non_flags = [t for t in tokens if not t.startswith("--")]
    base = non_flags[0]
    stage: str | None = None
    for i, tok in enumerate(non_flags):
        if tok.lower() == "as" and i + 1 < len(non_flags):
            stage = non_flags[i + 1]
            break
    return base, stage


def is_covered(rel_path: str, input_paths: list[str]) -> bool:
    """Return True if rel_path is equal to or under one of input_paths."""
    normalized = rel_path.strip("/")
    for prefix in input_paths:
        p = prefix.strip("/")
        if normalized == p or normalized.startswith(f"{p}/"):
            return True
    return False


def call_script_function(func: str, *args: str, cwd: Path | None = None) -> subprocess.CompletedProcess[str]:
    """Source build-smp-images.sh in a bash subshell and invoke one helper function."""
    return subprocess.run(
        ["bash", "-c", 'source "$1" && shift && "$1" "${@:2}"', "--", str(BUILD_SMP_SCRIPT), func, *args],
        cwd=cwd or REPO_ROOT,
        text=True,
        capture_output=True,
    )


class TestSmpImageKeys(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.script_text = BUILD_SMP_SCRIPT.read_text(encoding="utf-8")
        cls.bench_config = parse_bash_array(cls.script_text, "BENCH_CONFIG_PATHS")
        cls.binary_size_tool = parse_bash_array(cls.script_text, "BINARY_SIZE_TOOL_PATHS")

    def test_no_stage_after_src_reads_raw_build_context(self) -> None:
        """Every Dockerfile must define `FROM scratch AS src` and read only from named stages afterwards."""
        for dockerfile in (ADP_DOCKERFILE, SMP_DOCKERFILE):
            with self.subTest(dockerfile=dockerfile.name):
                instructions = parse_dockerfile_instructions(dockerfile.read_text(encoding="utf-8"))
                current_stage: str | None = None
                src_stages = 0

                for keyword, args in instructions:
                    if keyword == "FROM":
                        base, stage = parse_stage_name(args)
                        current_stage = stage
                        if stage == "src":
                            src_stages += 1
                            self.assertEqual(
                                base,
                                "scratch",
                                f"{dockerfile.name}: `src` stage must use `FROM scratch`",
                            )
                        continue

                    if current_stage is None or current_stage == "src":
                        continue

                    if keyword in ("COPY", "ADD"):
                        tokens = shlex.split(args)
                        has_from = any(t.startswith("--from=") for t in tokens)
                        self.assertTrue(
                            has_from,
                            f"{dockerfile.name} stage {current_stage!r}: `{keyword} {args}` reads "
                            f"from raw build context instead of `--from=src` (or another stage)",
                        )
                    elif keyword == "RUN":
                        for mount_match in re.finditer(r"--mount=([^\s]+)", args):
                            mount_opts = dict(
                                part.split("=", 1)
                                for part in mount_match.group(1).split(",")
                                if "=" in part
                            )
                            mount_type = mount_opts.get("type", "bind")
                            if mount_type == "bind":
                                self.assertIn(
                                    "from",
                                    mount_opts,
                                    f"{dockerfile.name} stage {current_stage!r}: bind mount "
                                    f"`--mount={mount_match.group(1)}` reads from raw build context "
                                    f"instead of `from=src` (or another stage)",
                                )

                self.assertEqual(
                    src_stages,
                    1,
                    f"{dockerfile.name} must define exactly one `FROM scratch AS src` stage",
                )

                check = call_script_function("dockerfile_has_src_stage", str(dockerfile))
                self.assertEqual(check.returncode, 0, f"dockerfile_has_src_stage failed on {dockerfile.name}")

    def test_dockerfile_has_src_stage_rejects_missing_src(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            df = Path(tmp) / "Dockerfile"
            df.write_text("FROM ubuntu:26.04 AS builder\nCOPY . /app\n", encoding="utf-8")
            check = call_script_function("dockerfile_has_src_stage", str(df))
            self.assertNotEqual(check.returncode, 0)

    def test_adp_src_stage_covers_workspace_members_and_narrows_ci_tooling(self) -> None:
        """ADP's `src` stage must include all Cargo workspace members and only the needed ci/tooling scripts."""
        instructions = parse_dockerfile_instructions(ADP_DOCKERFILE.read_text(encoding="utf-8"))
        current_stage: str | None = None
        src_copies: list[str] = []
        for keyword, args in instructions:
            if keyword == "FROM":
                _, current_stage = parse_stage_name(args)
            elif current_stage == "src" and keyword == "COPY":
                tokens = [t for t in shlex.split(args) if not t.startswith("--")]
                # All tokens except the final destination are source paths.
                src_copies.extend(tokens[:-1])

        self.assertTrue(src_copies, "ADP `src` stage must copy source inputs")
        for rel in src_copies:
            self.assertTrue((REPO_ROOT / rel).exists(), f"ADP `src` COPY source {rel!r} does not exist")

        # Narrow ci/tooling so unrelated CI script changes don't bust the ADP image key.
        self.assertNotIn("ci", src_copies)
        self.assertNotIn("ci/tooling", src_copies)
        self.assertTrue(is_covered("ci/tooling/collect-third-party-licenses.sh", src_copies))
        self.assertTrue(is_covered("ci/tooling/fetch-spdx-licenses.sh", src_copies))
        self.assertFalse(is_covered("ci/tooling/build-smp-images.sh", src_copies))

        # Cargo validates every member in root `[workspace].members`, so all member dirs must be in `src`.
        raw = subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--offline", "--format-version", "1"],
            cwd=REPO_ROOT,
            text=True,
        )
        metadata = json.loads(raw)
        uncovered: list[str] = []
        for pkg in metadata["packages"]:
            rel_dir = Path(pkg["manifest_path"]).parent.relative_to(REPO_ROOT).as_posix()
            if not is_covered(rel_dir, src_copies):
                uncovered.append(f"{pkg['name']} ({rel_dir})")
        self.assertEqual(
            uncovered,
            [],
            "Cargo workspace members missing from `Dockerfile.agent-data-plane` `src` stage: "
            + ", ".join(sorted(uncovered)),
        )

    def test_declared_config_paths_exist_and_are_sorted(self) -> None:
        self.assertIn(
            "ci/tooling/build-smp-images.sh",
            self.bench_config,
            "BENCH_CONFIG_PATHS must include build-smp-images.sh so recipe changes run quality gates",
        )
        for name, paths in (
            ("BENCH_CONFIG_PATHS", self.bench_config),
            ("BINARY_SIZE_TOOL_PATHS", self.binary_size_tool),
        ):
            self.assertTrue(paths, f"{name} must not be empty")
            self.assertIn(
                ".gitlab/benchmark.yml",
                paths,
                f"{name} must include .gitlab/benchmark.yml so SMP version and job changes run the job",
            )
            self.assertEqual(paths, sorted(set(paths)), f"{name} must be sorted and unique")
            for rel in paths:
                self.assertFalse(rel.startswith("./"), f"{name} entry {rel!r} must not start with ./")
                self.assertFalse(rel.endswith("/"), f"{name} entry {rel!r} must not end with /")
                self.assertTrue(
                    (REPO_ROOT / rel).exists(),
                    f"{name} entry {rel!r} does not exist in the repository",
                )
            out = subprocess.check_output(
                ["git", "ls-tree", "--full-tree", "-r", "HEAD", "--", *paths],
                cwd=REPO_ROOT,
                text=True,
            )
            self.assertTrue(out.strip(), f"git ls-tree returned no entries for {name}")

    def test_hash_directory_is_deterministic_and_ignores_mtimes_and_umask(self) -> None:
        """hash_directory must ignore mtimes and umask differences, and detect content/mode/link/dir changes."""
        def run_hash(path: Path) -> str:
            res = call_script_function("hash_directory", str(path))
            self.assertEqual(res.returncode, 0, f"hash_directory failed: {res.stderr}")
            digest = res.stdout.strip()
            self.assertRegex(digest, r"^[0-9a-f]{64}$")
            return digest

        with tempfile.TemporaryDirectory() as tmp:
            root_a = Path(tmp) / "a"
            root_b = Path(tmp) / "b"
            for root, mtime, file_mode, exec_mode in (
                (root_a, 1_600_000_000, 0o644, 0o755),
                (root_b, 1_800_000_000, 0o664, 0o775),
            ):
                (root / "sub").mkdir(parents=True)
                (root / "empty-dir").mkdir()
                f1 = root / "sub/file.txt"
                f1.write_text("hello world\n", encoding="utf-8")
                os.chmod(f1, file_mode)
                os.utime(f1, (mtime, mtime))

                f2 = root / "run.sh"
                f2.write_text("#!/bin/sh\necho hi\n", encoding="utf-8")
                os.chmod(f2, exec_mode)
                os.utime(f2, (mtime, mtime))

                os.symlink("sub/file.txt", root / "link-file")
                os.symlink("sub", root / "link-dir")

            hash_a = run_hash(root_a)
            hash_b = run_hash(root_b)
            self.assertEqual(hash_a, hash_b, "Different mtimes or group-write umask bits must not change hash")

            # Executable bit change must change hash.
            os.chmod(root_b / "sub/file.txt", 0o755)
            self.assertNotEqual(hash_a, run_hash(root_b))
            os.chmod(root_b / "sub/file.txt", 0o644)
            self.assertEqual(hash_a, run_hash(root_b))

            # Content change must change hash.
            (root_b / "sub/file.txt").write_text("hello world!\n", encoding="utf-8")
            self.assertNotEqual(hash_a, run_hash(root_b))
            (root_b / "sub/file.txt").write_text("hello world\n", encoding="utf-8")

            # Symlink target change must change hash.
            (root_b / "link-file").unlink()
            os.symlink("run.sh", root_b / "link-file")
            self.assertNotEqual(hash_a, run_hash(root_b))
            (root_b / "link-file").unlink()
            os.symlink("sub/file.txt", root_b / "link-file")

            # Empty directory removal must change hash.
            (root_b / "empty-dir").rmdir()
            self.assertNotEqual(hash_a, run_hash(root_b))

            # Empty root directory must fail loudly.
            empty_root = Path(tmp) / "empty"
            empty_root.mkdir()
            failed = call_script_function("hash_directory", str(empty_root))
            self.assertNotEqual(failed.returncode, 0)

    def test_tree_hash_detects_bench_config_and_binary_size_tool_changes(self) -> None:
        """Exercise tree_hash across commits touching docs vs quality gates vs build script vs binary-size tool."""
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            env = {
                **os.environ,
                "GIT_AUTHOR_NAME": "Test",
                "GIT_AUTHOR_EMAIL": "test@example.com",
                "GIT_COMMITTER_NAME": "Test",
                "GIT_COMMITTER_EMAIL": "test@example.com",
            }

            def git(*args: str) -> str:
                return subprocess.check_output(["git", *args], cwd=repo, text=True, env=env).strip()

            git("init", "--quiet")
            (repo / "docs").mkdir()
            (repo / "docs/note.md").write_text("v1\n", encoding="utf-8")
            (repo / "ci/tooling").mkdir(parents=True)
            (repo / "ci/tooling/build-smp-images.sh").write_text("#!/bin/bash\n# v1\n", encoding="utf-8")
            (repo / "ci/tooling/analyze-binary-size.py").write_text("# v1\n", encoding="utf-8")
            (repo / "test/smp/regression/adp/quality-gates").mkdir(parents=True)
            (repo / "test/smp/regression/adp/quality-gates/config.yaml").write_text("a: 1\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "base", "--quiet")
            base_sha = git("rev-parse", "HEAD")

            (repo / "docs/note.md").write_text("v2\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "docs", "--quiet")
            docs_sha = git("rev-parse", "HEAD")

            (repo / "test/smp/regression/adp/quality-gates/config.yaml").write_text("a: 2\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "qg", "--quiet")
            qg_sha = git("rev-parse", "HEAD")

            (repo / "ci/tooling/build-smp-images.sh").write_text("#!/bin/bash\n# v2\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "recipe", "--quiet")
            recipe_sha = git("rev-parse", "HEAD")

            (repo / "ci/tooling/analyze-binary-size.py").write_text("# v2\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "size-tool", "--quiet")
            tool_sha = git("rev-parse", "HEAD")

            (repo / ".gitlab").mkdir()
            (repo / ".gitlab/benchmark.yml").write_text("# v1\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "jobs", "--quiet")
            jobs_sha = git("rev-parse", "HEAD")

            def run_tree_hash(sha: str, paths: list[str]) -> str:
                res = call_script_function("tree_hash", sha, *paths, cwd=repo)
                self.assertEqual(res.returncode, 0, f"tree_hash failed: {res.stderr}")
                return res.stdout.strip()

            self.assertEqual(
                run_tree_hash(base_sha, self.bench_config),
                run_tree_hash(docs_sha, self.bench_config),
            )
            self.assertEqual(
                run_tree_hash(base_sha, self.binary_size_tool),
                run_tree_hash(docs_sha, self.binary_size_tool),
            )
            self.assertNotEqual(
                run_tree_hash(base_sha, self.bench_config),
                run_tree_hash(qg_sha, self.bench_config),
            )
            self.assertNotEqual(
                run_tree_hash(qg_sha, self.bench_config),
                run_tree_hash(recipe_sha, self.bench_config),
            )
            self.assertEqual(
                run_tree_hash(base_sha, self.binary_size_tool),
                run_tree_hash(recipe_sha, self.binary_size_tool),
            )
            self.assertNotEqual(
                run_tree_hash(base_sha, self.binary_size_tool),
                run_tree_hash(tool_sha, self.binary_size_tool),
            )
            for paths in (self.bench_config, self.binary_size_tool):
                self.assertNotEqual(run_tree_hash(tool_sha, paths), run_tree_hash(jobs_sha, paths))

    def test_dockerfile_inputs_hash_propagates_failures_in_command_substitution(self) -> None:
        """dockerfile_inputs_hash must fail loudly inside `$(...)` when export or hashing fails."""
        with tempfile.TemporaryDirectory() as tmp:
            work_root = Path(tmp) / "work"
            src_dir = work_root / "adp-src"
            (src_dir / "docker").mkdir(parents=True)
            (src_dir / "docker/Dockerfile.test").write_text("FROM scratch AS src\n", encoding="utf-8")

            def invoke_in_cmdsub(override_fn: str) -> subprocess.CompletedProcess[str]:
                script = (
                    'set -euo pipefail\n'
                    'source "$1"\n'
                    'work_root="$2"\n'
                    'src_dir="$3"\n'
                    f'{override_fn}\n'
                    'out="$(dockerfile_inputs_hash Dockerfile.test)"\n'
                    'printf "%s" "${out}"\n'
                )
                return subprocess.run(
                    ["bash", "-c", script, "--", str(BUILD_SMP_SCRIPT), str(work_root), str(src_dir)],
                    cwd=REPO_ROOT,
                    text=True,
                    capture_output=True,
                )

            # 1) Failing export_src_stage must abort command substitution and clean up export_dir.
            export_fail = invoke_in_cmdsub("export_src_stage() { return 1; }")
            self.assertNotEqual(export_fail.returncode, 0)
            self.assertEqual(export_fail.stdout, "")
            self.assertEqual(list(work_root.glob("src-export.*")), [])

            # 2) Empty export (causing hash_directory to fail) must also fail and clean up export_dir.
            hash_fail = invoke_in_cmdsub("export_src_stage() { return 0; }")
            self.assertNotEqual(hash_fail.returncode, 0)
            self.assertEqual(hash_fail.stdout, "")
            self.assertEqual(list(work_root.glob("src-export.*")), [])

            # 3) Successful export returns a 64-hex digest and cleans up export_dir.
            ok = invoke_in_cmdsub('export_src_stage() { printf "hello\\n" > "$2/file.txt"; }')
            self.assertEqual(ok.returncode, 0, ok.stderr)
            self.assertRegex(ok.stdout.strip(), r"^[0-9a-f]{64}$")
            self.assertEqual(list(work_root.glob("src-export.*")), [])


if __name__ == "__main__":
    unittest.main()
