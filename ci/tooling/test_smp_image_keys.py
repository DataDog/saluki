#!/usr/bin/env python3
"""Tests for the content-addressed SMP image key input lists in build-smp-images.sh."""

from __future__ import annotations

import json
import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
BUILD_SMP_SCRIPT = REPO_ROOT / "ci/tooling/build-smp-images.sh"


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


def is_covered(rel_path: str, input_paths: list[str]) -> bool:
    """Return True if rel_path is equal to or under one of input_paths."""
    normalized = rel_path.strip("/")
    for prefix in input_paths:
        p = prefix.strip("/")
        if normalized == p or normalized.startswith(f"{p}/"):
            return True
    return False


class TestSmpImageKeys(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.script_text = BUILD_SMP_SCRIPT.read_text(encoding="utf-8")
        cls.adp_inputs = parse_bash_array(cls.script_text, "ADP_INPUT_PATHS")
        cls.smp_inputs = parse_bash_array(cls.script_text, "SMP_INPUT_PATHS")
        cls.bench_config = parse_bash_array(cls.script_text, "BENCH_CONFIG_PATHS")
        cls.binary_size_tool = parse_bash_array(cls.script_text, "BINARY_SIZE_TOOL_PATHS")

    def test_all_declared_paths_exist_and_are_sorted(self) -> None:
        for name, paths in (
            ("ADP_INPUT_PATHS", self.adp_inputs),
            ("SMP_INPUT_PATHS", self.smp_inputs),
            ("BENCH_CONFIG_PATHS", self.bench_config),
            ("BINARY_SIZE_TOOL_PATHS", self.binary_size_tool),
        ):
            self.assertTrue(paths, f"{name} must not be empty")
            self.assertEqual(paths, sorted(set(paths)), f"{name} must be sorted and unique")
            for rel in paths:
                self.assertFalse(rel.startswith("./"), f"{name} entry {rel!r} must not start with ./")
                self.assertFalse(rel.endswith("/"), f"{name} entry {rel!r} must not end with /")
                self.assertTrue(
                    (REPO_ROOT / rel).exists(),
                    f"{name} entry {rel!r} does not exist in the repository",
                )

    def test_all_adp_workspace_dependencies_are_covered(self) -> None:
        """Every transitive non-dev workspace dependency of agent-data-plane must be in ADP_INPUT_PATHS."""
        raw = subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--offline", "--format-version", "1"],
            cwd=REPO_ROOT,
            text=True,
        )
        metadata = json.loads(raw)
        by_name = {pkg["name"]: pkg for pkg in metadata["packages"]}
        self.assertIn("agent-data-plane", by_name)

        visited: set[str] = set()
        stack = [by_name["agent-data-plane"]]
        while stack:
            pkg = stack.pop()
            if pkg["name"] in visited:
                continue
            visited.add(pkg["name"])
            for dep in pkg["dependencies"]:
                # Include normal (None) and build ("build") dependencies; dev-dependencies are not
                # compiled by `cargo build --package agent-data-plane`.
                if dep.get("kind") in (None, "build") and dep["name"] in by_name:
                    stack.append(by_name[dep["name"]])

        uncovered: list[str] = []
        for pkg_name in sorted(visited):
            manifest_dir = Path(by_name[pkg_name]["manifest_path"]).parent
            rel_dir = manifest_dir.relative_to(REPO_ROOT).as_posix()
            if not is_covered(rel_dir, self.adp_inputs):
                uncovered.append(f"{pkg_name} ({rel_dir})")

        self.assertEqual(
            uncovered,
            [],
            "Workspace crates in agent-data-plane's build graph are missing from ADP_INPUT_PATHS: "
            + ", ".join(uncovered),
        )

    def test_dockerfile_sources_are_covered(self) -> None:
        """Verify key files copied or bind-mounted by the Dockerfiles are covered."""
        adp_expected = [
            "docker/Dockerfile.agent-data-plane",
            "docker/entrypoint.sh",
            "docker/scripts/run-stage.sh",
            "rust-toolchain.toml",
            "Cargo.toml",
            "Cargo.lock",
            ".cargo/config.toml",
            ".dockerignore",
            "NOTICE",
            "LICENSE",
            "LICENSE-3rdparty.csv",
            "ci/tooling/collect-third-party-licenses.sh",
            "ci/tooling/fetch-spdx-licenses.sh",
        ]
        for rel in adp_expected:
            self.assertTrue(
                is_covered(rel, self.adp_inputs),
                f"{rel!r} must be covered by ADP_INPUT_PATHS",
            )

        smp_expected = [
            "docker/Dockerfile.datadog-agent",
            "docker/cont-init.d/99-agent-data-plane.sh",
            "docker/s6-services/data-plane/run",
            "docker/entrypoint.sh",
            ".dockerignore",
        ]
        for rel in smp_expected:
            self.assertTrue(
                is_covered(rel, self.smp_inputs),
                f"{rel!r} must be covered by SMP_INPUT_PATHS",
            )

    def test_git_ls_tree_non_empty_for_all_groups(self) -> None:
        for name, paths in (
            ("ADP_INPUT_PATHS", self.adp_inputs),
            ("SMP_INPUT_PATHS", self.smp_inputs),
            ("BENCH_CONFIG_PATHS", self.bench_config),
            ("BINARY_SIZE_TOOL_PATHS", self.binary_size_tool),
        ):
            out = subprocess.check_output(
                ["git", "ls-tree", "--full-tree", "-r", "HEAD", "--", *paths],
                cwd=REPO_ROOT,
                text=True,
            )
            self.assertTrue(out.strip(), f"git ls-tree returned no entries for {name}")

    def test_tree_hash_ignores_unrelated_changes_and_detects_input_changes(self) -> None:
        """Exercise git ls-tree hashing across commits that change docs vs ADP vs quality gates."""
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
                return subprocess.check_output(
                    ["git", *args], cwd=repo, text=True, env=env
                ).strip()

            git("init", "--quiet")
            (repo / "bin/agent-data-plane").mkdir(parents=True)
            (repo / "bin/agent-data-plane/main.rs").write_text("fn main() {}\n", encoding="utf-8")
            (repo / "docs").mkdir(parents=True)
            (repo / "docs/note.md").write_text("v1\n", encoding="utf-8")
            (repo / "test/smp/regression/adp/quality-gates").mkdir(parents=True)
            (repo / "test/smp/regression/adp/quality-gates/config.yaml").write_text("a: 1\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "base", "--quiet")
            base_sha = git("rev-parse", "HEAD")

            # Commit 2: docs-only change must keep both ADP and bench-config trees identical.
            (repo / "docs/note.md").write_text("v2\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "docs", "--quiet")
            docs_sha = git("rev-parse", "HEAD")

            # Commit 3: quality-gates config change keeps ADP tree identical, changes bench config.
            (repo / "test/smp/regression/adp/quality-gates/config.yaml").write_text("a: 2\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "qg", "--quiet")
            qg_sha = git("rev-parse", "HEAD")

            # Commit 4: ADP source change changes ADP tree.
            (repo / "bin/agent-data-plane/main.rs").write_text("fn main() { println!(\"hi\"); }\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "adp", "--quiet")
            adp_sha = git("rev-parse", "HEAD")

            def ls_tree(sha: str, paths: list[str]) -> str:
                return git("ls-tree", "--full-tree", "-r", sha, "--", *paths)

            self.assertEqual(ls_tree(base_sha, self.adp_inputs), ls_tree(docs_sha, self.adp_inputs))
            self.assertEqual(ls_tree(base_sha, self.bench_config), ls_tree(docs_sha, self.bench_config))

            self.assertEqual(ls_tree(base_sha, self.adp_inputs), ls_tree(qg_sha, self.adp_inputs))
            self.assertNotEqual(ls_tree(base_sha, self.bench_config), ls_tree(qg_sha, self.bench_config))

            self.assertNotEqual(ls_tree(base_sha, self.adp_inputs), ls_tree(adp_sha, self.adp_inputs))


if __name__ == "__main__":
    unittest.main()
