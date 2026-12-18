import importlib.util
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path


MODULE_PATH = Path(__file__).with_name("repo_conventions.py")
spec = importlib.util.spec_from_file_location("repo_conventions", MODULE_PATH)
subject = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = subject
spec.loader.exec_module(subject)


def text(value: str) -> str:
    return textwrap.dedent(value).lstrip("\n")


class MarkdownLocationTest(unittest.TestCase):
    def check(self, paths):
        # Include every allowlisted file, so that only the paths under test can report a problem.
        return subject.check_markdown_locations(sorted(subject.MARKDOWN_ALLOWLIST) + paths)

    def test_accepts_docs_entrypoints_and_vendored_files(self):
        self.assertEqual(
            self.check(
                [
                    "docs/development/agents.md",
                    "AGENTS.md",
                    "test/antithesis/AGENTS.md",
                    "README.md",
                    ".claude/CLAUDE.md",
                    ".agents/skills/panoramic/SKILL.md",
                    "codereview_guideline.md",
                    "lib/saluki-io/codereview_guideline.md",
                    "ci/ddworkflow/stale-docs.ddworkflow.md",
                    "lib/prost/README.md",
                    "lib/protos/datadog/proto/agent-payload/README.md",
                    ".vale/styles/write-good/README.md",
                    "lib/saluki-io/src/lib.rs",
                ]
            ),
            [],
        )

    def test_reports_markdown_next_to_code(self):
        problems = self.check(["lib/saluki-core/README.md", "lib/saluki-io/src/DESIGN.md"])
        self.assertEqual(len(problems), 2)
        self.assertIn("lib/saluki-core/README.md: documentation lives under `docs/`", problems[0])

    def test_reports_allowlist_entry_for_a_removed_file(self):
        paths = sorted(subject.MARKDOWN_ALLOWLIST - {"test/smp/README.md"})
        problems = subject.check_markdown_locations(paths)
        self.assertEqual(problems, ["test/smp/README.md: the file no longer exists. Remove it from MARKDOWN_ALLOWLIST."])


class DocsNavigationTest(unittest.TestCase):
    CONFIG = text(
        """
        export default defineConfig({
            themeConfig: {
                nav: [{ text: "Home", link: "/" }, { text: "Developer Guide", link: "/development" }],
                sidebar: [
                    { text: "Agent Guide", link: "/development/agents" },
                    { text: "Architecture", link: "/reference/architecture/" },
                ],
            },
            srcExclude: ["development/plans/**", "**/codereview_guideline.md"],
        });
        """
    )

    def test_accepts_linked_excluded_and_exempt_pages(self):
        paths = [
            "docs/index.md",
            "docs/development/index.md",
            "docs/development/agents.md",
            "docs/reference/architecture/index.md",
            "docs/development/plans/some-plan.md",
            "docs/development/codereview_guideline.md",
            "docs/api-docs/index.md",
            "docs/reference/adrs/records/001-open-design-docs.md",
            "lib/saluki-io/README.md",
        ]
        self.assertEqual(subject.check_docs_navigation(paths, self.CONFIG), [])

    def test_reports_page_missing_from_navigation(self):
        problems = subject.check_docs_navigation(["docs/agent-data-plane/dogstatsd-top.md"], self.CONFIG)
        self.assertEqual(
            problems,
            ["docs/agent-data-plane/dogstatsd-top.md: add the page to the sidebar in `docs/.vitepress/config.mts`."],
        )

    def test_routes_index_pages_to_their_directory(self):
        self.assertEqual(subject.page_route("index.md"), "/")
        self.assertEqual(subject.page_route("development/index.md"), "/development")
        self.assertEqual(subject.page_route("development/agents.md"), "/development/agents")


class DefaultFeaturesTest(unittest.TestCase):
    def manifest(self, dependencies: str) -> str:
        allowlisted = "\n".join(f'{name} = "1"' for name in subject.DEFAULT_FEATURES_ALLOWLIST)
        return f"[workspace.dependencies]\n{allowlisted}\n{text(dependencies)}"

    def test_accepts_disabled_defaults_paths_and_allowlisted_dependencies(self):
        manifest = self.manifest(
            """
            serde = { version = "1", default-features = false, features = ["derive"] }
            saluki-core = { path = "lib/saluki-core" }
            """
        )
        self.assertEqual(subject.check_default_features(manifest), [])

    def test_reports_dependencies_with_default_features(self):
        manifest = self.manifest(
            """
            mime = "0.3"
            tokio = { version = "1", features = ["rt"] }
            hyper = { version = "1", default-features = true }
            """
        )
        problems = subject.check_default_features(manifest)
        self.assertEqual(len(problems), 3)
        self.assertTrue(all("set `default-features = false`" in problem for problem in problems))

    def test_reports_allowlist_entry_for_a_removed_dependency(self):
        problems = subject.check_default_features("[workspace.dependencies]\ncriterion = \"0.8\"\n")
        self.assertEqual(
            problems,
            ["Cargo.toml: `lading-payload` is no longer a dependency. Remove it from DEFAULT_FEATURES_ALLOWLIST."],
        )


class ActionPinsTest(unittest.TestCase):
    SHA = "3d3c42e5aac5ba805825da76410c181273ba90b1"

    def test_accepts_pinned_actions_with_comments_and_local_actions(self):
        workflow = text(
            f"""
            steps:
              - uses: actions/checkout@{self.SHA} # v7.0.1
              - name: Build
                uses: "DataDog/slapr@{self.SHA}" # master
              - uses: ./.github/actions/setup
              - uses: docker://alpine:3.20
            """
        )
        self.assertEqual(subject.check_action_pins("ci.yml", workflow), [])

    def test_reports_unpinned_action(self):
        problems = subject.check_action_pins("ci.yml", "    - uses: actions/checkout@v4\n")
        self.assertEqual(problems, ["ci.yml:1: pin `actions/checkout@v4` to a full commit SHA."])

    def test_reports_pinned_action_without_a_version_comment(self):
        problems = subject.check_action_pins("ci.yml", f"    - uses: actions/checkout@{self.SHA}\n")
        self.assertEqual(len(problems), 1)
        self.assertIn("add a comment that names the version", problems[0])

    def test_reports_empty_comment(self):
        problems = subject.check_action_pins("ci.yml", f"    - uses: actions/checkout@{self.SHA} #\n")
        self.assertEqual(len(problems), 1)


class RepositoryTest(unittest.TestCase):
    def test_repository_follows_conventions(self):
        self.assertEqual(subject.run_checks(subject.DEFAULT_REPO_ROOT), [])

    def test_check_command_fails_on_a_problem(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "docs/.vitepress").mkdir(parents=True)
            (root / "docs/.vitepress/config.mts").write_text("sidebar: []\n")
            (root / "Cargo.toml").write_text('[workspace.dependencies]\nmime = "0.3"\n')
            (root / "NOTES.md").write_text("# Notes\n")
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            subprocess.run(["git", "add", "."], cwd=root, check=True)
            problems = subject.run_checks(root)
        self.assertTrue(any(problem.startswith("NOTES.md:") for problem in problems))
        self.assertTrue(any("`mime`" in problem for problem in problems))


if __name__ == "__main__":
    unittest.main()
