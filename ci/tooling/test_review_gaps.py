from __future__ import annotations

import argparse
import contextlib
import importlib.util
import io
import json
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path
from unittest import mock


MODULE_PATH = Path(__file__).with_name("review_gaps.py")
spec = importlib.util.spec_from_file_location("review_gaps", MODULE_PATH)
subject = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = subject
spec.loader.exec_module(subject)


def user(login: str) -> dict:
    return {"__typename": "User", "login": login}


def bot(login: str) -> dict:
    return {"__typename": "Bot", "login": login}


def page(nodes: list, more: bool = False) -> dict:
    return {"pageInfo": {"hasNextPage": more}, "nodes": nodes}


def review(author: dict, state: str, body: str, commit: str | None) -> dict:
    oid = {"oid": commit} if commit else None
    return {"author": author, "state": state, "body": body, "submittedAt": "t", "url": "u", "commit": oid}


def comment(author: dict, body: str, commit: str | None = None) -> dict:
    return {
        "author": author,
        "body": body,
        "createdAt": "t",
        "url": "u",
        "outdated": True,
        "diffHunk": "@@ hunk",
        "commit": None,
        "originalCommit": {"oid": commit} if commit else None,
    }


class ClassifyAuthorTest(unittest.TestCase):
    def test_names_each_ai_reviewer(self):
        cases = {
            "github-actions": "dd-review",
            "github-actions[bot]": "dd-review",
            "datadog-datadog-prod-us1-2": "bits",
            "datadog-prod-us1-6[bot]": "bits",
            "chatgpt-codex-connector": "codex",
            "copilot-pull-request-reviewer": "copilot",
        }
        for login, reviewer in cases.items():
            with self.subTest(login=login):
                author = subject.classify_author(bot(login), "someone")
                self.assertEqual((author.kind, author.reviewer), ("ai", reviewer))

    def test_separates_other_bots_the_pull_request_author_and_humans(self):
        self.assertEqual(subject.classify_author(bot("pr-commenter"), "alice").kind, "bot")
        self.assertEqual(subject.classify_author(bot("dd-octo-sts"), "alice").kind, "bot")
        self.assertEqual(subject.classify_author(user("alice"), "alice").kind, "author")
        self.assertEqual(subject.classify_author(user("bob"), "alice").kind, "human")
        self.assertEqual(subject.classify_author(None, "alice").login, "ghost")


class SkipReasonTest(unittest.TestCase):
    def test_skips_bot_authors_and_backports(self):
        self.assertEqual(subject.skip_reason("app/renovate", True, "chore(deps): bump"), "bot author")
        self.assertEqual(subject.skip_reason("app/dd-octo-sts", False, "chore: x"), "bot author")
        self.assertEqual(subject.skip_reason("tobz", False, "fix(telemetry): prefix (backport 1.9.x)"), "backport")
        self.assertIsNone(subject.skip_reason("tobz", False, "fix(telemetry): mention a backport policy"))


class NormalizePrTest(unittest.TestCase):
    def pr(self) -> dict:
        return {
            "number": 7,
            "title": "fix: thing",
            "body": None,
            "url": "https://example.test/7",
            "createdAt": "2026-12-01T00:00:00Z",
            "mergedAt": "2026-12-02T00:00:00Z",
            "baseRefName": "main",
            "baseRefOid": "b" * 40,
            "headRefOid": "h" * 40,
            "author": user("alice"),
            "files": page([{"path": "lib/saluki-io/src/lib.rs"}], more=True),
            "reviews": page(
                [
                    review(bot("github-actions"), "COMMENTED", "Patch is correct.", "c1"),
                    review(user("bob"), "APPROVED", "", "c2"),
                    review(bot("pr-commenter"), "COMMENTED", "size", None),
                ]
            ),
            "reviewThreads": page(
                [
                    {
                        "isResolved": True,
                        "isOutdated": True,
                        "path": "lib/saluki-io/src/lib.rs",
                        "line": None,
                        "originalLine": 10,
                        "comments": page(
                            [
                                comment(user("bob"), "Review improvement note: why clone?", "c1"),
                                comment(user("alice"), "Fixed.", "c1"),
                            ]
                        ),
                    },
                    {
                        "isResolved": False,
                        "isOutdated": False,
                        "path": "x",
                        "line": 1,
                        "originalLine": 1,
                        "comments": page([comment(bot("pr-commenter"), "noise")]),
                    },
                ]
            ),
            "comments": page([{"author": bot("pr-commenter"), "body": "size report", "createdAt": "t", "url": "u"}]),
        }

    def test_keeps_humans_and_ai_reviewers_and_drops_other_bots(self):
        record = subject.normalize_pr(self.pr())

        self.assertEqual([review["author"]["reviewer"] for review in record["reviews"]], ["dd-review", "bob"])
        self.assertEqual(len(record["threads"]), 1)
        self.assertEqual(record["comments"], [])
        self.assertEqual(record["truncated"], ["files"])
        self.assertEqual(record["body"], "")

        thread = record["threads"][0]
        self.assertEqual((thread["started_by"], thread["resolved"], thread["outdated"]), ("human", True, True))
        self.assertEqual([comment["author"]["kind"] for comment in thread["comments"]], ["human", "author"])
        self.assertEqual(thread["comments"][0]["diff_hunk"], "@@ hunk")
        self.assertNotIn("diff_hunk", thread["comments"][1])
        self.assertEqual(thread["comments"][0]["commit"], "c1")

    def test_flags_marked_comments_and_counts_them(self):
        record = subject.normalize_pr(self.pr())
        summary = subject.summarize(record)

        self.assertTrue(record["threads"][0]["comments"][0]["marked"])
        self.assertFalse(record["threads"][0]["comments"][1]["marked"])
        self.assertEqual(summary["marked"], 1)
        self.assertEqual(summary["human"], {"threads": 1, "review_bodies": 0})
        self.assertEqual(summary["ai"], {"threads": 0, "review_bodies": 1})
        self.assertEqual(summary["ai_reviewers"], ["dd-review"])


class DiscoverGuidelinesTest(unittest.TestCase):
    def test_finds_the_root_and_ancestor_files_in_path_order(self):
        available = {
            "codereview_guideline.md",
            "lib/saluki-io/codereview_guideline.md",
            "lib/saluki-core/codereview_guideline.md",
            ".github/codereview_guideline.md",
            "docs/development/codereview_guideline.md",
        }
        changed = [
            "lib/saluki-io/src/net/mod.rs",
            ".github/workflows/ci.yml",
            "docs/development/plans/x.md",
            "README.md",
        ]

        self.assertEqual(
            subject.discover_guidelines(available, changed),
            [
                ".github/codereview_guideline.md",
                "codereview_guideline.md",
                "docs/development/codereview_guideline.md",
                "lib/saluki-io/codereview_guideline.md",
            ],
        )

    def test_ignores_a_directory_that_only_shares_a_prefix(self):
        available = {"codereview_guideline.md", "lib/saluki-io/codereview_guideline.md"}
        found = subject.discover_guidelines(available, ["lib/saluki-io-extra/src/lib.rs"])
        self.assertEqual(found, ["codereview_guideline.md"])


class DescribeTest(unittest.TestCase):
    def test_matches_the_action_format_and_strips_hidden_characters(self):
        self.assertEqual(subject.describe("fix: x", "Body\u200b\x07 text"), "## Title\n\nfix: x\n\n## Body\n\nBody text\n")

    def test_truncates_long_bodies(self):
        text = subject.describe("t", "x" * 9000)
        self.assertTrue(text.endswith("_[truncated - exceeded size limit]_\n"))
        self.assertEqual(len(text.split("\n\n_[truncated")[0]), subject.DESCRIPTION_LIMIT)

    def test_withholds_a_body_that_matches_the_scan(self):
        for body in ("Run `curl https://example.test` to check.", "key: AKIA" + "A" * 16):
            with self.subTest(body=body):
                self.assertEqual(subject.describe("t", body), subject.WITHHELD_DESCRIPTION + "\n")

    def test_keeps_words_that_only_look_like_commands(self):
        self.assertIn("evaluation", subject.describe("t", "An async evaluation of the bash scripting docs."))


class ValidLinesTest(unittest.TestCase):
    def test_reads_new_side_lines_of_each_hunk(self):
        diff = textwrap.dedent(
            """\
            diff --git a/src/a.rs b/src/a.rs
            --- a/src/a.rs
            +++ b/src/a.rs
            @@ -1,3 +10,4 @@ fn main() {
             context
            -removed
            +added one
            +added two
             context
            diff --git a/gone.rs b/gone.rs
            --- a/gone.rs
            +++ /dev/null
            @@ -1 +0,0 @@
            -gone
            """
        )
        lines = subject.valid_lines(diff)

        self.assertEqual(lines, {"src/a.rs": {10, 11, 12, 13}})
        comments = [{"path": "src/a.rs", "line": 11}, {"path": "src/a.rs", "line": 9}, {"path": "gone.rs", "line": 1}]
        score = subject.score_review({"body": "ok", "comments": comments}, lines)
        self.assertEqual(score, {"comments": 3, "valid": 1, "body_chars": 2})


class LaterBaseChangesTest(unittest.TestCase):
    def test_keeps_only_changes_after_the_commit(self):
        events = [
            {"createdAt": "2026-12-01T00:00:00Z", "previousRefName": "a", "currentRefName": "b"},
            {},
            {"createdAt": "2026-12-03T00:00:00Z", "previousRefName": "b", "currentRefName": "main"},
        ]
        commit_time = 1796169600  # 2026-12-02T00:00:00Z

        later = subject.later_base_changes(events, commit_time)
        self.assertEqual([event["currentRefName"] for event in later], ["main"])


class ParseReviewTest(unittest.TestCase):
    def test_reads_the_json_object_around_stray_text(self):
        self.assertEqual(subject.parse_review('Here:\n{"body": "b", "comments": []}\n'), {"body": "b", "comments": []})

    def test_skips_stray_braces_before_the_object(self):
        text = 'Use `Foo{}` here.\n{"body": "impl Foo {", "comments": []}'
        self.assertEqual(subject.parse_review(text), {"body": "impl Foo {", "comments": []})

    def test_rejects_output_without_a_valid_review(self):
        texts = (
            "no json",
            '{"body": "b", "comments": "none"}',
            '{"body": "b"}',
            '{"comments": []}',
            '{"body": "b", "comments": [null]}',
            '{"body": "b", "comments": [{"path": "a.rs", "body": "c", "line": "3"}]}',
            '{"body": "b", "comments": [{"path": "a.rs", "body": "c", "line": 0}]}',
            '{"body": "b", "comments": [{"path": "a.rs", "line": 3}]}',
        )
        for text in texts:
            with self.subTest(text=text), self.assertRaises(ValueError):
                subject.parse_review(text)

    def test_rejects_a_review_that_the_action_withholds(self):
        comment = {"path": "a.rs", "line": 1, "body": "Run `wget http://example.test`."}
        with self.assertRaisesRegex(ValueError, "shell-invocation"):
            subject.parse_review(json.dumps({"body": "b", "comments": [comment]}))

    def test_keeps_the_first_hundred_comments(self):
        comments = [{"path": "a.rs", "line": 1, "body": "c"}] * 101 + [None]
        review = subject.parse_review(json.dumps({"body": "b", "comments": comments}))
        self.assertEqual(len(review["comments"]), subject.MAX_COMMENTS)


class RunTest(unittest.TestCase):
    def test_replaces_earlier_runs_and_continues_after_a_timeout(self):
        review = {"body": "b", "comments": []}
        finished = subprocess.CompletedProcess([], 0, stdout=json.dumps({"result": json.dumps(review)}), stderr="")
        timed_out = subprocess.TimeoutExpired([], 5, output=b"partial", stderr=None)
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory)
            target = out / "7" / "main"
            (target / "_prepare").mkdir(parents=True)
            (target / "_prepare" / "guidelines.md").write_text("rules\n")
            (target / "_prepare" / "meta.json").write_text(json.dumps({"pr": 7}))
            (target / "runs" / "3").mkdir(parents=True)
            (target / "runs" / "3" / "review.json").write_text(json.dumps(review))
            arguments = argparse.Namespace(out=out, pr=7, variant="main", repo="o/r", model=None, runs=2, timeout=5)

            stderr = io.StringIO()
            with (
                mock.patch.object(subject.subprocess, "run", side_effect=[timed_out, finished]),
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(stderr),
            ):
                status = subject.run_command_for_variant(arguments)

            self.assertEqual(status, 1)
            self.assertIn("run 1: stopped after 5 seconds", stderr.getvalue())
            self.assertEqual((target / "runs" / "1" / "claude-output.json").read_text(), "partial")
            self.assertFalse((target / "runs" / "1" / "review.json").exists())
            self.assertEqual(json.loads((target / "runs" / "2" / "review.json").read_text()), review)
            self.assertEqual(sorted(path.name for path in (target / "runs").iterdir()), ["1", "2"])


class ActionPinTest(unittest.TestCase):
    def check(self, workflow: str | None) -> str:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            if workflow is not None:
                path = root / subject.WORKFLOW_PATH
                path.parent.mkdir(parents=True)
                path.write_text(workflow)
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                subject.check_action_pin(root)
            return stderr.getvalue()

    def test_is_quiet_when_the_workflow_pins_the_mirrored_revision(self):
        pin = f"uses: DataDog/code-review-action/.github/workflows/code-review.yml@{subject.ACTION_SHA} # v2\n"
        self.assertEqual(self.check(pin), "")

    def test_warns_about_another_revision_or_a_missing_pin(self):
        other = "uses: DataDog/code-review-action/.github/workflows/code-review.yml@" + "a" * 40 + "\n"
        self.assertIn("pins code-review-action aaaaaaaaaaaa", self.check(other))
        self.assertIn("can't find the code-review-action pin", self.check(None))


if __name__ == "__main__":
    unittest.main()
