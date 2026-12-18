#!/usr/bin/env python3
"""Check repository conventions that aren't about Rust code.

The checks enforce rules from `docs/development/style-guide.md` and `docs/development/code-review.md`:

- Documentation lives under `docs/`. A Markdown file elsewhere must be an entrypoint that tooling reads, vendored
  content, or a file on the allowlist of files that existed before this check.
- Each page under `docs/` is in the VitePress navigation, in `docs/.vitepress/config.mts`.
- Each dependency in the root `Cargo.toml` sets `default-features = false`, so that each crate enables only the
  features that it uses.
- Each action in a GitHub workflow is pinned to a full commit SHA, with a trailing comment that names its version, so
  that Renovate can update it.

Usage:
    repo_conventions.py check   # Fail if the repository breaks a convention
"""

from __future__ import annotations

import argparse
import fnmatch
import re
import subprocess
import sys
import tomllib
from pathlib import Path, PurePosixPath

SCRIPT_DIR = Path(__file__).resolve().parent
DEFAULT_REPO_ROOT = SCRIPT_DIR.parent.parent

# Markdown files that tooling expects to find outside `docs/`. See "Entrypoints" in `docs/development/agents.md`.
MARKDOWN_ENTRYPOINTS = (
    "AGENTS.md",
    "**/AGENTS.md",
    "README.md",
    "SECURITY.md",
    ".claude/CLAUDE.md",
    ".agents/skills/*/SKILL.md",
    ".github/PULL_REQUEST_TEMPLATE.md",
    "codereview_guideline.md",
    "**/codereview_guideline.md",
    "ci/ddworkflow/*.ddworkflow.md",
)

# Markdown files that come from upstream projects.
MARKDOWN_VENDORED = (
    "lib/prost/**",
    "lib/protos/*/proto/**",
    ".vale/styles/**",
)

# Markdown files outside `docs/` that existed before this check. Move a file's content into `docs/` and remove its entry;
# don't add entries.
MARKDOWN_ALLOWLIST = frozenset(
    {
        ".devcontainer/datadog/default/README.md",
        "antithesis/scratchbook/deployment-topology.md",
        "antithesis/scratchbook/existing-assertions.md",
        "antithesis/scratchbook/liveness-assertability.md",
        "antithesis/scratchbook/property-catalog.md",
        "antithesis/scratchbook/sut-analysis.md",
        "bin/agent-data-plane/src/components/ottl_filter_processor/README.md",
        "bin/agent-data-plane/src/components/ottl_transform_processor/README.md",
        "bin/correctness/README.md",
        "docker/s6-services-panoramic/README.md",
        "lib/datadog-agent/config-corpus/README.md",
        "lib/datadog-agent/config-recorder/README.md",
        "lib/datadog-agent/config-recorder/docs/case.md",
        "lib/datadog-agent/config-recorder/docs/comparison.md",
        "lib/datadog-agent/config-recorder/docs/getter-map.md",
        "lib/datadog-agent/config-recorder/docs/record.md",
        "lib/datadog-agent/tag-normalization/SPEC.md",
        "lib/ottl/docs/README.md",
        "lib/saluki-io/fuzz/README.md",
        "test/antithesis/README.md",
        "test/antithesis/intake/README.md",
        "test/antithesis/scenarios/differential/README.md",
        "test/integration/README.md",
        "test/smp/README.md",
    }
)

# Pages under `docs/` that need no navigation entry, relative to `docs/`.
DOCS_PAGES_WITHOUT_NAVIGATION = (
    # A placeholder. The published site replaces it with the generated API documentation.
    "api-docs/index.md",
    # Each record is listed on the index page of its section.
    "reference/adrs/records/*.md",
    "reference/proposals/records/*.md",
)

# Root dependencies that keep their default features, with the reason.
DEFAULT_FEATURES_ALLOWLIST = {
    "criterion": "the benchmark harness needs its default reporting and runner features",
    "lading-payload": "a Git dependency that we use only in test tooling",
}

LINK_RE = re.compile(r"""\blink:\s*["']([^"']+)["']""")
SRC_EXCLUDE_RE = re.compile(r"srcExclude:\s*\[(.*?)\]", re.DOTALL)
QUOTED_RE = re.compile(r"""["']([^"']+)["']""")
USES_RE = re.compile(r"^\s*(?:-\s*)?uses:\s*(?P<target>[^\s#]+)\s*(?P<comment>#.*)?$")
FULL_SHA_RE = re.compile(r"@[0-9a-f]{40}$")


def matches_any(path: str, patterns: tuple[str, ...]) -> bool:
    """Returns `True` if `path` matches one of the glob patterns. `**/` also matches no directory."""
    for pattern in patterns:
        if fnmatch.fnmatchcase(path, pattern):
            return True
        if pattern.startswith("**/") and fnmatch.fnmatchcase(path, pattern[3:]):
            return True
    return False


def check_markdown_locations(tracked_paths: list[str]) -> list[str]:
    """Reports Markdown files outside `docs/` that aren't entrypoints, vendored, or allowlisted."""
    problems = []
    markdown = {path for path in tracked_paths if path.endswith(".md")}
    for path in sorted(markdown):
        if path.startswith("docs/") or path in MARKDOWN_ALLOWLIST:
            continue
        if matches_any(path, MARKDOWN_ENTRYPOINTS) or matches_any(path, MARKDOWN_VENDORED):
            continue
        problems.append(
            f"{path}: documentation lives under `docs/`. Move this content into the page that owns the topic."
        )
    for path in sorted(MARKDOWN_ALLOWLIST - markdown):
        problems.append(f"{path}: the file no longer exists. Remove it from MARKDOWN_ALLOWLIST.")
    return problems


def page_route(page: str) -> str:
    """Returns the VitePress route of a page path relative to `docs/`, such as `/development/agents`."""
    route = PurePosixPath(page).with_suffix("")
    if route.name == "index":
        route = route.parent
    text = str(route)
    return "/" if text == "." else f"/{text}"


def check_docs_navigation(tracked_paths: list[str], config_text: str) -> list[str]:
    """Reports pages under `docs/` that the VitePress navigation doesn't link."""
    links = {link.rstrip("/") or "/" for link in LINK_RE.findall(config_text)}
    excluded: tuple[str, ...] = ()
    exclude_match = SRC_EXCLUDE_RE.search(config_text)
    if exclude_match:
        excluded = tuple(QUOTED_RE.findall(exclude_match.group(1)))
    problems = []
    for path in sorted(tracked_paths):
        if not (path.startswith("docs/") and path.endswith(".md")):
            continue
        page = path.removeprefix("docs/")
        if matches_any(page, excluded) or matches_any(page, DOCS_PAGES_WITHOUT_NAVIGATION):
            continue
        if page_route(page) not in links:
            problems.append(f"{path}: add the page to the sidebar in `docs/.vitepress/config.mts`.")
    return problems


def check_default_features(cargo_toml_text: str) -> list[str]:
    """Reports root workspace dependencies that don't set `default-features = false`."""
    dependencies = tomllib.loads(cargo_toml_text).get("workspace", {}).get("dependencies", {})
    problems = []
    for name, spec in sorted(dependencies.items()):
        if name in DEFAULT_FEATURES_ALLOWLIST:
            continue
        if isinstance(spec, dict) and ("path" in spec or spec.get("default-features") is False):
            continue
        problems.append(
            f"Cargo.toml: set `default-features = false` on `{name}`, and enable the features that each crate uses "
            "in that crate."
        )
    for name in sorted(DEFAULT_FEATURES_ALLOWLIST.keys() - dependencies.keys()):
        problems.append(f"Cargo.toml: `{name}` is no longer a dependency. Remove it from DEFAULT_FEATURES_ALLOWLIST.")
    return problems


def check_action_pins(path: str, workflow_text: str) -> list[str]:
    """Reports `uses:` entries that aren't pinned to a full commit SHA with a version comment."""
    problems = []
    for number, line in enumerate(workflow_text.splitlines(), start=1):
        match = USES_RE.match(line)
        if not match:
            continue
        target = match.group("target").strip("\"'")
        if target.startswith("./") or target.startswith("docker://"):
            continue
        if not FULL_SHA_RE.search(target):
            problems.append(f"{path}:{number}: pin `{target}` to a full commit SHA.")
        elif not (match.group("comment") or "").lstrip("#").strip():
            problems.append(f"{path}:{number}: add a comment that names the version of `{target}`, such as `# v1.2.3`.")
    return problems


def tracked_files(repo_root: Path) -> list[str]:
    """Returns the paths that Git tracks, relative to the repository root."""
    output = subprocess.run(
        ["git", "ls-files", "-z"], cwd=repo_root, check=True, capture_output=True, text=True
    ).stdout
    return [path for path in output.split("\0") if path]


def run_checks(repo_root: Path) -> list[str]:
    """Runs every check, and returns the problems that they find."""
    tracked = tracked_files(repo_root)
    problems = check_markdown_locations(tracked)
    problems += check_docs_navigation(tracked, (repo_root / "docs/.vitepress/config.mts").read_text())
    problems += check_default_features((repo_root / "Cargo.toml").read_text())
    for path in tracked:
        if path.startswith(".github/workflows/") and path.endswith((".yml", ".yaml")):
            problems += check_action_pins(path, (repo_root / path).read_text())
    return problems


def check_command(arguments: argparse.Namespace) -> int:
    problems = run_checks(arguments.repo_root)
    for problem in problems:
        print(problem, file=sys.stderr)
    if problems:
        print(f"error: found {len(problems)} repository convention problem(s).", file=sys.stderr)
        return 1
    return 0


def parse_arguments() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--repo-root", type=Path, default=DEFAULT_REPO_ROOT, help=argparse.SUPPRESS)
    subcommands = parser.add_subparsers(dest="command", required=True)
    subcommands.add_parser("check", help="fail if the repository breaks a convention").set_defaults(
        handler=check_command
    )
    return parser.parse_args()


def main() -> int:
    arguments = parse_arguments()
    return arguments.handler(arguments)


if __name__ == "__main__":
    sys.exit(main())
