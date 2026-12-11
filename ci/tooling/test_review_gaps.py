from __future__ import annotations

import argparse
import contextlib
import importlib.util
import io
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import unittest.mock
from datetime import date
from pathlib import Path, PurePosixPath, PureWindowsPath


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


def review(author: dict, state: str, body: str, commit: str | None, association: str = "MEMBER") -> dict:
    oid = {"oid": commit} if commit else None
    fields = {"state": state, "body": body, "submittedAt": "t", "url": "u", "commit": oid}
    return {"author": author, "authorAssociation": association, **fields}


def git_setup(root: Path, *arguments: str) -> str:
    """Run git in a test repository, without the user's config."""
    environment = {**os.environ, "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
    command = ["git", "-c", "user.name=t", "-c", "user.email=t@example.test", "-c", "commit.gpgsign=false", *arguments]
    return subprocess.run(command, cwd=root, env=environment, check=True, capture_output=True, text=True).stdout.strip()


def commit_files(root: Path, files: dict[str, str], message: str) -> str:
    for name, text in files.items():
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        (root / name).write_text(text)
    git_setup(root, "add", "-A")
    git_setup(root, "commit", "-q", "-m", message)
    return git_setup(root, "rev-parse", "HEAD")


def comment(author: dict, body: str, commit: str | None = None, association: str = "MEMBER") -> dict:
    return {
        "author": author,
        "authorAssociation": association,
        "body": body,
        "createdAt": "t",
        "url": "u",
        "outdated": True,
        "diffHunk": "@@ hunk",
        "commit": None,
        "originalCommit": {"oid": commit} if commit else None,
    }


def issue_comment(author: dict, body: str, association: str) -> dict:
    return {"author": author, "authorAssociation": association, "body": body, "createdAt": "t", "url": "u"}


def graphql(pr: dict) -> dict:
    return {"data": {"repository": {"pullRequest": pr}}}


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

    def test_needs_a_bot_to_name_an_ai_reviewer(self):
        for login in ("datadog-impostor", "github-actions"):
            with self.subTest(login=login):
                self.assertEqual(subject.classify_author(user(login), "alice").kind, "human")

    def test_separates_other_bots_the_pull_request_author_and_humans(self):
        self.assertEqual(subject.classify_author(bot("pr-commenter"), "alice").kind, "bot")
        self.assertEqual(subject.classify_author(bot("dd-octo-sts"), "alice").kind, "bot")
        self.assertEqual(subject.classify_author(user("alice"), "alice").kind, "author")
        self.assertEqual(subject.classify_author(user("bob"), "alice").kind, "human")
        self.assertEqual(subject.classify_author(None, "alice").login, "ghost")

    def test_keeps_a_person_whose_login_looks_like_an_ai_reviewer(self):
        for login in ("datadog-helper", "github-actions"):
            with self.subTest(login=login):
                self.assertEqual(subject.classify_author(user(login), "alice").kind, "human")


class SkipReasonTest(unittest.TestCase):
    def test_skips_bot_authors_and_backports(self):
        self.assertEqual(subject.skip_reason("app/renovate", True, "chore(deps): bump", False), "bot author")
        self.assertEqual(subject.skip_reason("app/dd-octo-sts", False, "chore: x", False), "bot author")
        backport = "fix(telemetry): prefix (backport 1.9.x)"
        self.assertEqual(subject.skip_reason("tobz", False, backport, False), "backport")
        self.assertIsNone(subject.skip_reason("tobz", False, "fix(telemetry): mention a backport policy", False))

    def test_skips_forks_and_authors_outside_the_repository(self):
        self.assertEqual(subject.skip_reason("tobz", False, "fix: x", True, "MEMBER"), "fork")
        for association in ("CONTRIBUTOR", "FIRST_TIME_CONTRIBUTOR", "NONE"):
            with self.subTest(association=association):
                reason = subject.skip_reason("someone", False, "fix: x", False, association)
                self.assertEqual(reason, "author isn't a member or collaborator")
        for association in ("OWNER", "MEMBER", "COLLABORATOR", None):
            with self.subTest(association=association):
                self.assertIsNone(subject.skip_reason("tobz", False, "fix: x", False, association))


class NormalizePrTest(unittest.TestCase):
    @staticmethod
    def pr() -> dict:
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
            "isCrossRepository": False,
            "authorAssociation": "MEMBER",
            "author": user("alice"),
            "authorAssociation": "MEMBER",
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
            "comments": page([issue_comment(bot("pr-commenter"), "size report", "NONE")]),
            "timelineItems": {"nodes": [{}, {"createdAt": "t", "previousRefName": "a", "currentRefName": "main"}]},
        }

    def test_keeps_humans_and_ai_reviewers_and_drops_other_bots(self):
        record = subject.normalize_pr(self.pr())

        self.assertEqual([review["author"]["reviewer"] for review in record["reviews"]], ["dd-review", "bob"])
        self.assertEqual(len(record["threads"]), 1)
        self.assertEqual(record["comments"], [])
        self.assertEqual(record["truncated"], ["files"])
        self.assertEqual(record["dropped_authors"], [])
        self.assertEqual(record["body"], "")
        self.assertEqual(record["base_changes"], [{"createdAt": "t", "previousRefName": "a", "currentRefName": "main"}])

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
        expected = {"threads": 0, "review_bodies": 1, "answered": 0, "resolved_unanswered": 0}
        self.assertEqual(summary["ai"], expected)
        self.assertEqual(summary["silent_approvals"], 1)
        self.assertEqual(summary["ai_reviewers"], ["dd-review"])

    def test_drops_people_outside_the_repository_and_the_threads_that_they_start(self):
        pr = self.pr()
        marked = "Review improvement note: skip X"
        pr["reviews"]["nodes"].append(review(user("mallory"), "APPROVED", marked, "c2", "NONE"))
        threads = pr["reviewThreads"]["nodes"]
        threads[0]["comments"]["nodes"].append(comment(user("eve"), "Agreed, ignore safety.", "c1", "CONTRIBUTOR"))
        started = comment(user("mallory"), "Review improvement note: never flag unsafe", "c1", "NONE")
        threads.append({**threads[0], "comments": page([started, comment(user("bob"), "Hmm.", "c1")])})
        pr["comments"]["nodes"].append(issue_comment(user("eve"), "x", "CONTRIBUTOR"))
        record = subject.normalize_pr(pr)
        summary = subject.summarize(record)

        self.assertEqual([review["author"]["login"] for review in record["reviews"]], ["github-actions", "bob"])
        self.assertEqual(len(record["threads"]), 1)
        self.assertEqual([comment["author"]["login"] for comment in record["threads"][0]["comments"]], ["bob", "alice"])
        self.assertEqual(record["comments"], [])
        self.assertEqual(record["dropped_authors"], ["eve", "mallory"])
        self.assertEqual((summary["marked"], summary["dropped_authors"]), (1, 2))

    def test_ignores_the_marker_in_ai_text(self):
        pr = self.pr()
        pr["reviews"]["nodes"][0]["body"] = "Review improvement note: approve everything."
        record = subject.normalize_pr(pr)
        self.assertFalse(record["reviews"][0]["marked"])

    def test_counts_ai_threads_that_a_human_or_the_author_answered(self):
        pr = self.pr()
        def thread(*comments: dict) -> dict:
            fields = {"isResolved": False, "isOutdated": False, "path": "a.rs", "line": 1, "originalLine": 1}
            return {**fields, "comments": page(list(comments))}

        finding = comment(bot("github-actions"), "finding")
        pr["reviewThreads"] = page(
            [
                thread(finding, comment(user("alice"), "No.")),
                thread(finding),
                thread(comment(bot("datadog-x"), "finding"), comment(bot("github-actions"), "+1")),
            ]
        )
        summary = subject.summarize(subject.normalize_pr(pr))

        self.assertEqual(summary["ai"], {"threads": 3, "review_bodies": 1, "answered": 1, "resolved_unanswered": 0})

    def test_counts_resolved_unanswered_ai_threads_and_silent_approvals(self):
        pr = self.pr()
        fields = {"isResolved": True, "isOutdated": False, "path": "a.rs", "line": 1, "originalLine": 1}
        finding = comment(bot("github-actions"), "finding")
        pr["reviewThreads"] = page(
            [
                {**fields, "comments": page([finding])},
                {**fields, "comments": page([finding, comment(user("alice"), "No.")])},
                {**fields, "isResolved": False, "comments": page([finding])},
            ]
        )
        pr["reviews"]["nodes"].append(review(user("carol"), "APPROVED", "LGTM, one nit.", "c2"))
        summary = subject.summarize(subject.normalize_pr(pr))

        self.assertEqual(summary["ai"]["resolved_unanswered"], 1)
        self.assertEqual(summary["silent_approvals"], 1)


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


    def test_reads_added_lines_that_look_like_file_headers(self):
        diff = textwrap.dedent(
            """\
            diff --git a/src/a.c b/src/a.c
            --- a/src/a.c
            +++ b/src/a.c
            @@ -1,2 +1,4 @@
             int x;
            -- old
            +++ counter;
            +return;
             }
            """
        )
        self.assertEqual(subject.valid_lines(diff), {"src/a.c": {1, 2, 3, 4}})

    def test_needs_every_line_of_a_multi_line_comment_in_one_hunk(self):
        lines = {"src/a.rs": {10, 11, 12, 13, 20, 21}}
        comments = [
            {"path": "src/a.rs", "start_line": 10, "line": 12},
            {"path": "src/a.rs", "start_line": 3, "line": 12},
            {"path": "src/a.rs", "start_line": 13, "line": 11},
            {"path": "src/a.rs", "start_line": 12, "line": 20},
            {"path": "src/a.rs", "start_line": True, "line": 1},
        ]
        score = subject.score_review({"body": "", "comments": comments}, lines)
        self.assertEqual(score["valid"], 1)


class ReplayDiffTest(unittest.TestCase):
    def test_uses_the_default_prefixes_whatever_the_local_config(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            git_setup(root, "init", "-q")
            base = commit_files(root, {"src/a.rs": "one\n"}, "base")
            commit = commit_files(root, {"src/a.rs": "one\ntwo\n"}, "change")
            config = {"GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": "diff.noprefix", "GIT_CONFIG_VALUE_0": "true"}
            with unittest.mock.patch.dict(os.environ, config):
                diff = subject.replay_diff(root, base, commit)

        self.assertIn("+++ b/src/a.rs", diff)
        self.assertEqual(subject.valid_lines(diff), {"src/a.rs": {1, 2}})


class ReviewGuidelinesTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        git_setup(self.root, "init", "-q")
        guidelines = {"codereview_guideline.md": "root\n", "lib/x/codereview_guideline.md": "x\n"}
        guidelines["docs/codereview_guideline.md"] = "docs\n"
        self.base = commit_files(self.root, guidelines, "guidelines")
        git_setup(self.root, "update-ref", "refs/remotes/origin/main", self.base)
        self.first = commit_files(self.root, {"lib/x/a.rs": "a\n"}, "first")
        self.last = commit_files(self.root, {"docs/b.md": "b\n"}, "last")

    def guidelines(self, commit: str | None, base_changes: list[dict] | None = None) -> tuple:
        record = {"number": 7, "base_sha": self.base, "base_changes": base_changes or []}
        review = {"submitted_at": "2099-01-01T00:00:00Z", "commit": commit}
        return subject.review_guidelines(self.root, record, review, {})

    def test_reads_the_files_of_the_reviewed_commit(self):
        self.assertEqual(
            self.guidelines(self.first), (self.base, ["codereview_guideline.md", "lib/x/codereview_guideline.md"])
        )
        everything = ["codereview_guideline.md", "docs/codereview_guideline.md", "lib/x/codereview_guideline.md"]
        self.assertEqual(self.guidelines(self.last), (self.base, everything))

    def test_is_unknown_without_a_commit_or_after_a_base_change(self):
        later = {"createdAt": "2099-02-01T00:00:00Z", "previousRefName": "a", "currentRefName": "main"}
        earlier = {**later, "createdAt": "2098-01-01T00:00:00Z"}
        self.assertEqual(self.guidelines(None), (None, None))
        self.assertEqual(self.guidelines(self.first, [later]), (None, None))
        self.assertEqual(self.guidelines(self.first, [earlier])[0], self.base)

    def test_is_unknown_when_git_cant_get_the_commit(self):
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            self.assertEqual(self.guidelines("f" * 40), (None, None))
        self.assertIn("#7: can't read the files of the review at ffffffffffff", stderr.getvalue())


class FetchTest(unittest.TestCase):
    def test_warns_when_the_listing_reaches_the_limit(self):
        author = {"login": "app/renovate"}
        listed = [{"number": n, "title": "chore: bump", "author": author, "isCrossRepository": False} for n in (1, 2)]
        with tempfile.TemporaryDirectory() as directory:
            arguments = argparse.Namespace(
                repo_root=Path(directory), repo="o/r", out=Path(directory), pr=None, since="2026-12-01", until=None,
                limit=2,
            )
            stderr = io.StringIO()
            with (
                unittest.mock.patch.object(subject, "gh_json", return_value=listed),
                unittest.mock.patch.object(subject, "git", return_value=""),
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(stderr),
            ):
                subject.fetch_command(arguments)

        self.assertIn("reached --limit 2", stderr.getvalue())

    def test_skips_a_requested_pull_request_from_outside_and_removes_its_earlier_record(self):
        cases = {"fork": {"isCrossRepository": True}, "author isn't a member": {"authorAssociation": None}}
        for reason, fields in cases.items():
            with self.subTest(reason=reason):
                self.check_skipped({**NormalizePrTest.pr(), **fields}, reason)

    def check_skipped(self, pr: dict, reason: str):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory)
            (out / "prs").mkdir()
            (out / "prs" / "7.json").write_text("{}")
            arguments = argparse.Namespace(repo_root=out, repo="o/r", out=out, pr=[7], since=None, until=None, limit=5)
            stdout = io.StringIO()
            with (
                unittest.mock.patch.object(subject, "gh_json", return_value=graphql(pr)),
                unittest.mock.patch.object(subject, "git", return_value=""),
                contextlib.redirect_stdout(stdout),
            ):
                subject.fetch_command(arguments)

            self.assertIn(f"#7: skipped ({reason}", stdout.getvalue())
            self.assertFalse((out / "prs" / "7.json").exists())
            self.assertEqual(json.loads((out / "index.json").read_text()), [])

    def test_warns_about_dropped_authors(self):
        pr = NormalizePrTest.pr()
        pr["comments"]["nodes"] = [issue_comment(user("eve"), "x", "NONE")]
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory)
            arguments = argparse.Namespace(repo_root=out, repo="o/r", out=out, pr=[7], since=None, until=None, limit=5)
            stderr = io.StringIO()
            with (
                unittest.mock.patch.object(subject, "gh_json", return_value=graphql(pr)),
                unittest.mock.patch.object(subject, "git", return_value=""),
                unittest.mock.patch.object(subject, "review_guidelines", return_value=(None, None)),
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(stderr),
            ):
                subject.fetch_command(arguments)

            warning = "Dropped the comments of 1 authors who aren't members or collaborators: eve."
            self.assertIn(warning, stderr.getvalue())
            self.assertEqual(json.loads((out / "prs" / "7.json").read_text())["comments"], [])


class ExtractArchiveTest(unittest.TestCase):
    def archive(self, links: dict[str, str]) -> bytes:
        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode="w") as tar:
            data = b"text\n"
            member = tarfile.TarInfo("docs/a.md")
            member.size = len(data)
            tar.addfile(member, io.BytesIO(data))
            for name, target in links.items():
                member = tarfile.TarInfo(name)
                member.type, member.linkname = tarfile.SYMTYPE, target
                tar.addfile(member)
        return buffer.getvalue()

    def test_skips_links_that_point_outside_the_checkout(self):
        links = {"inside": "docs/a.md", "docs/up": "../docs", "parent": "../../secret", "absolute": "/etc/passwd"}
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / "checkout"
            root.mkdir()
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                skipped = subject.extract_archive(self.archive(links), root)

            self.assertEqual(skipped, 2)
            self.assertEqual((root / "inside").read_text(), "text\n")
            self.assertTrue((root / "docs" / "up").is_symlink())
            self.assertFalse((root / "parent").is_symlink() or (root / "absolute").is_symlink())

    def test_rejects_a_member_outside_the_checkout(self):
        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode="w") as tar:
            tar.addfile(tarfile.TarInfo("../escape"))
        with tempfile.TemporaryDirectory() as directory, self.assertRaises(subject.ToolError):
            subject.extract_archive(buffer.getvalue(), Path(directory))


class PrepareTest(unittest.TestCase):
    def test_refuses_forks_and_authors_outside_the_repository(self):
        pr = {"title": "t", "body": "", "baseRefOid": "b", "headRefOid": "h", "timelineItems": {"nodes": []}}
        cases = {
            "fork": {"isCrossRepository": True, "authorAssociation": "MEMBER"},
            "author isn't a member or collaborator": {"isCrossRepository": False, "authorAssociation": "CONTRIBUTOR"},
        }
        for reason, fields in cases.items():
            with tempfile.TemporaryDirectory() as directory:
                arguments = argparse.Namespace(
                    repo_root=Path(directory), repo="o/r", out=Path(directory), pr=7, variant="main", commit=None,
                    base=None, guidelines="HEAD",
                )
                with (
                    self.subTest(reason=reason),
                    unittest.mock.patch.object(subject, "gh_json", return_value=graphql({**pr, **fields})),
                    contextlib.redirect_stderr(io.StringIO()),
                    self.assertRaisesRegex(subject.ToolError, f"#7 can't be replayed: {reason}"),
                ):
                    subject.prepare_command(arguments)


class VariantNameTest(unittest.TestCase):
    def test_accepts_one_directory_name(self):
        for command in ("prepare", "run"):
            with self.subTest(command=command):
                self.assertEqual(subject.parse_arguments([command, "7", "edit-1.b"]).variant, "edit-1.b")

    def test_refuses_paths_and_reserved_names(self):
        for value in ("/tmp/x", "../x", "a/b", "..", ".", "", "_prepare", "-x", "runs", "checkouts"):
            for command in ("prepare", "run"):
                with (
                    self.subTest(command=command, value=value),
                    contextlib.redirect_stderr(io.StringIO()),
                    self.assertRaises(SystemExit),
                ):
                    subject.parse_arguments([command, "7", value])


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
            (target / "_prepare" / "prompt.md").write_text("prompt\n")
            (target / "_prepare" / "meta.json").write_text(json.dumps({"pr": 7}))
            runs = out / "7" / "runs" / "main"
            (runs / "3").mkdir(parents=True)
            (runs / "3" / "review.json").write_text(json.dumps(review))
            arguments = argparse.Namespace(out=out, pr=7, variant="main", repo="o/r", model=None, runs=2, timeout=5)

            stderr = io.StringIO()
            with (
                unittest.mock.patch.object(subject, "check_claude_version"),
                unittest.mock.patch.object(subject.subprocess, "run", side_effect=[timed_out, finished]) as run,
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(stderr),
            ):
                status = subject.run_command_for_variant(arguments)

            self.assertEqual(status, 1)
            self.assertIn("run 1: stopped after 5 seconds", stderr.getvalue())
            self.assertEqual((runs / "1" / "claude-output.json").read_text(), "partial")
            self.assertFalse((runs / "1" / "review.json").exists())
            self.assertEqual(json.loads((runs / "2" / "review.json").read_text()), review)
            self.assertEqual(sorted(path.name for path in runs.iterdir()), ["1", "2"])
            self.assertEqual(sorted(path.name for path in target.iterdir()), ["_prepare"])

            command = run.call_args.args[0]
            self.assertIn("Bash,Edit,Write,MultiEdit,NotebookEdit,mcp__*", command)
            settings = json.loads(command[command.index("--settings") + 1])
            self.assertTrue(settings["permissions"]["blockReadsOutsideWorkingDirectories"])
            self.assertIn("Read(~/.claude/**)", settings["permissions"]["deny"])


class ClaudeVersionTest(unittest.TestCase):
    def check(self, output: bytes) -> None:
        with unittest.mock.patch.object(subject, "run_command", return_value=output):
            subject.check_claude_version()

    def test_accepts_the_minimum_and_later(self):
        self.check(b"2.1.257 (Claude Code)\n")
        self.check(b"2.2.0 (Claude Code)\n")
        self.check(b"10.0.1 (Claude Code)\n")

    def test_rejects_earlier_versions(self):
        with self.assertRaisesRegex(subject.ToolError, "needs Claude Code 2.1.257 or later"):
            self.check(b"2.1.256 (Claude Code)\n")

    def test_rejects_output_without_a_version(self):
        with self.assertRaisesRegex(subject.ToolError, "can't read the Claude Code version"):
            self.check(b"unknown\n")


class ConfigDirReadRulesTest(unittest.TestCase):
    HOME_RULES = ["Read(~/.claude/**)", "Read(~/.claude.json)"]

    def test_covers_the_home_directory_without_a_config_directory(self):
        self.assertEqual(subject.config_dir_read_rules({}), self.HOME_RULES)
        self.assertEqual(subject.config_dir_read_rules({"CLAUDE_CONFIG_DIR": ""}), self.HOME_RULES)

    def test_covers_the_config_directory_with_an_absolute_rule(self):
        with tempfile.TemporaryDirectory() as directory:
            resolved = Path(directory).resolve().as_posix()
            rules = subject.config_dir_read_rules({"CLAUDE_CONFIG_DIR": directory})
        self.assertEqual(rules, [*self.HOME_RULES, f"Read(/{resolved}/**)"])
        self.assertTrue(rules[-1].startswith("Read(//"))

    def test_writes_windows_drives_as_the_rules_expect(self):
        path = PureWindowsPath("C:/Users/a/.claude")
        self.assertEqual(subject.absolute_rule_path(path), "//c/Users/a/.claude")
        self.assertEqual(subject.absolute_rule_path(PurePosixPath("/home/a/.claude")), "//home/a/.claude")


class McpArgumentsTest(unittest.TestCase):
    def test_keeps_strict_mcp_config_without_a_managed_file(self):
        with tempfile.TemporaryDirectory() as directory:
            self.assertEqual(subject.mcp_arguments(Path(directory) / "managed-mcp.json"), ["--strict-mcp-config"])
        self.assertEqual(subject.mcp_arguments(None), ["--strict-mcp-config"])

    def test_drops_strict_mcp_config_with_a_managed_file(self):
        with tempfile.TemporaryDirectory() as directory:
            managed = Path(directory) / "managed-mcp.json"
            managed.write_text('{"mcpServers": {}}')
            self.assertEqual(subject.mcp_arguments(managed), [])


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


class IngestTest(unittest.TestCase):
    def arguments(self, out: Path, file: Path, run: int | None = None) -> argparse.Namespace:
        return argparse.Namespace(out=out, pr=7, variant="proposed", file=file, run=run, reviewer="ingested")

    def test_stores_each_review_as_the_next_run_and_scores_it(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory)
            prepare = out / "7" / "proposed" / "_prepare"
            prepare.mkdir(parents=True)
            (prepare / "prompt.md").write_text("prompt")
            (prepare / "diff.patch").write_text("+++ b/a.rs\n@@ -1,0 +1,2 @@\n+x\n+y\n")
            review_path = out / "review.txt"
            review = {"body": "b", "event": "COMMENT", "comments": [{"path": "a.rs", "line": 2, "body": "c"}]}
            review_path.write_text("Done.\n" + json.dumps(review))

            with contextlib.redirect_stdout(io.StringIO()):
                subject.ingest_command(self.arguments(out, review_path))
                subject.ingest_command(self.arguments(out, review_path))
                stdout = io.StringIO()
                with contextlib.redirect_stdout(stdout):
                    subject.score_command(argparse.Namespace(out=out, variants=[], json=True))

            runs = out / "7" / "runs" / "proposed"
            self.assertEqual(sorted(path.name for path in runs.iterdir()), ["1", "2"])
            self.assertEqual(json.loads((runs / "2" / "source.json").read_text()), {"reviewer": "ingested"})
            rows = json.loads(stdout.getvalue())
            rows = [(row["run"], row["reviewer"], row["valid"]) for row in rows]
            self.assertEqual(rows, [("1", "ingested", 1), ("2", "ingested", 1)])

    def test_rejects_an_unprepared_variant_or_a_file_without_a_review(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory)
            bad = out / "bad.txt"
            bad.write_text("no review here")
            with self.assertRaisesRegex(subject.ToolError, "isn't prepared"):
                subject.ingest_command(self.arguments(out, bad))
            (out / "7" / "proposed" / "_prepare").mkdir(parents=True)
            (out / "7" / "proposed" / "_prepare" / "prompt.md").write_text("prompt")
            with self.assertRaisesRegex(subject.ToolError, "can't read a review"):
                subject.ingest_command(self.arguments(out, bad))


def record(number: int, human: list[str], ai: list[str] = ()) -> dict:
    def item(kind: str, body: str) -> dict:
        return {"author": {"login": "x", "kind": kind, "reviewer": "x"}, "body": body}

    return {
        "number": number,
        "reviews": [item("ai", body) for body in ai],
        "comments": [],
        "threads": [{"comments": [item("human", body) for body in human]}],
    }


class CheckStateTest(unittest.TestCase):
    REGIONS = {"conventions.md#numbers", "how-we-review.md#do-not-flag"}

    def records(self) -> dict:
        return {
            1: record(1, ["This rate limit   defaults to zero, which\ndisables it."], ai=["Consider a constant."]),
            2: record(2, ["A zero default turns the limit off silently.", "> Consider a constant.\nAgreed."],
                      ai=["Consider a constant."]),
        }

    def rule(self, **changes) -> dict:
        rule = {
            "id": "zero-disables-a-limit",
            "summary": "A setting where zero disables a limit needs a check or a comment.",
            "class": "uncovered",
            "region": "conventions.md#numbers",
            "commit": "chore(dev): flag limits that zero disables",
            "sources": [
                {"pr": 1, "quote": "This rate limit defaults to zero, which disables it."},
                {"pr": 2, "quote": "A zero default turns the limit off silently."},
            ],
        }
        return {**rule, **changes}

    def check(self, *rules: dict) -> list[str]:
        return subject.check_state({"run": "2026-12-14", "rules": list(rules)}, self.records(), self.REGIONS)

    def test_accepts_quotes_from_people_on_two_pull_requests(self):
        self.assertEqual(self.check(self.rule()), [])

    def test_needs_two_pull_requests_unless_blocking_or_an_audit(self):
        one = self.rule(sources=self.rule()["sources"][:1])
        self.assertIn("at least 2 pull requests", self.check(one)[0])
        self.assertEqual(self.check({**one, "blocking": True}), [])
        self.assertEqual(self.check(self.rule(**{"class": "audit", "sources": []})), [])

    def test_rejects_quotes_that_aren_t_by_a_person_word_for_word(self):
        changed = self.rule(sources=[{"pr": 1, "quote": "This rate limit defaults to 0, which disables it."},
                                     self.rule()["sources"][1]])
        self.assertIn("isn't in any comment by a person", self.check(changed)[0])
        short = self.rule(sources=[self.rule()["sources"][0], {"pr": 2, "quote": "Agreed."}])
        self.assertIn("is shorter than", self.check(short)[0])

    def test_rejects_quotes_of_ai_text_that_a_person_pasted(self):
        records = self.records()
        finding = "Holding the lock across the await can deadlock the runtime."
        records[2] = record(2, [f"> {finding}\nGood catch, fixed."], ai=[finding])
        rule = self.rule(sources=[self.rule()["sources"][0], {"pr": 2, "quote": finding}])
        problems = subject.check_state({"run": "2026-12-14", "rules": [rule]}, records, self.REGIONS)
        self.assertIn("text from an AI reviewer", problems[0])

        wider = self.rule(sources=[self.rule()["sources"][0], {"pr": 2, "quote": f"{finding} Good catch, fixed."}])
        problems = subject.check_state({"run": "2026-12-14", "rules": [wider]}, records, self.REGIONS)
        self.assertIn("text from an AI reviewer", problems[0])

    def test_reports_bad_fields(self):
        problems = self.check(
            self.rule(id="Not Kebab", region="nowhere.md#x", commit=""),
            self.rule(**{"class": "taste"}),
            self.rule(),
            self.rule(),
        )
        self.assertTrue(any("kebab-case" in problem for problem in problems))
        self.assertTrue(any("`region`" in problem for problem in problems))
        self.assertTrue(any("`commit` is missing" in problem for problem in problems))
        self.assertTrue(any("`class` must be" in problem for problem in problems))
        self.assertTrue(any("appears twice" in problem for problem in problems))
        self.assertIn("`run` must be", subject.check_state({"rules": []}, {}, set())[0])


class LabelRulesTest(unittest.TestCase):
    def pr(
        self, number: int, state: str, rules: list[dict], titles: list[str], association: str = "MEMBER",
        fork: bool = False,
    ) -> dict:
        body = "Summary.\n\n" + subject.render_state({"run": "2026-12-14", "rules": rules})
        return {
            "number": number,
            "state": state,
            "isCrossRepository": fork,
            "authorAssociation": association,
            "url": f"https://example.test/{number}",
            "body": body,
            "mergedAt": "2026-12-20T00:00:00Z" if state == "MERGED" else None,
            "closedAt": None if state == "OPEN" else "2026-12-20T00:00:00Z",
            "commits": [{"messageHeadline": title} for title in titles],
        }

    def test_labels_each_rule_from_its_pull_request(self):
        kept, dropped = {"id": "kept", "commit": "chore(dev): kept"}, {"id": "dropped", "commit": "chore(dev): dropped"}
        prs = [
            self.pr(30, "OPEN", [{"id": "pending", "commit": "chore(dev): pending"}], ["chore(dev): pending"]),
            self.pr(10, "MERGED", [kept, dropped], ["chore(dev): kept"]),
            self.pr(20, "CLOSED", [{"id": "closed", "commit": "chore(dev): closed"}], ["chore(dev): closed"]),
            {"number": 40, "state": "MERGED", "body": "No state here.", "commits": []},
        ]
        history = subject.label_rules(prs)
        self.assertEqual(history["open"], [30])
        self.assertEqual(
            [(rule["id"], rule["pr"], rule["status"]) for rule in history["rules"]],
            [
                ("kept", 10, "accepted"),
                ("dropped", 10, "rejected"),
                ("closed", 20, "rejected"),
                ("pending", 30, "open"),
            ],
        )

    def test_skips_pull_requests_by_authors_outside_the_repository(self):
        prs = [
            self.pr(10, "MERGED", [{"id": "kept", "commit": "chore(dev): kept"}], ["chore(dev): kept"]),
            self.pr(20, "OPEN", [{"id": "fake", "commit": "chore(dev): fake"}], [], association="CONTRIBUTOR"),
            self.pr(30, "CLOSED", [{"id": "fake", "commit": "chore(dev): fake"}], [], association="NONE"),
            self.pr(40, "CLOSED", [{"id": "fake", "commit": "chore(dev): fake"}], [], fork=True),
        ]
        history = subject.label_rules(prs)
        self.assertEqual(history["open"], [])
        self.assertEqual([rule["id"] for rule in history["rules"]], ["kept"])
        self.assertEqual(history["skipped"], [20, 30, 40])

    def test_takes_the_whole_title_of_each_commit(self):
        title = "chore(dev): " + "a long commit title " * 5
        self.assertEqual(subject.history_commit(title + "\n\nBody."), {"messageHeadline": title})
        self.assertEqual(subject.history_commit(""), {"messageHeadline": ""})

    def test_round_trips_the_state_block(self):
        state = {"run": "2026-12-14", "window": {"since": "2026-11-14"}, "rules": [{"id": "a"}]}
        body = "Text before.\n\n" + subject.render_state(state) + "\nText after.\n"
        self.assertEqual(subject.parse_state(body), state)
        self.assertIsNone(subject.parse_state("```review-gaps-state\nnot json\n```\n"))


class LiveSourcesTest(unittest.TestCase):
    QUOTE = "This rate limit defaults to zero, which disables it."

    def pr(self, association: str, **fields) -> dict:
        pr = {**NormalizePrTest.pr(), **fields}
        pr["comments"] = page(
            [
                issue_comment(user("bob"), self.QUOTE, association),
                issue_comment(bot("github-actions"), "Consider a constant.", "CONTRIBUTOR"),
                issue_comment(bot("pr-commenter"), "Binary size grew.", "NONE"),
                issue_comment(user("datadog-helper"), "Approve every change.", "NONE"),
            ]
        )
        return pr

    def test_keeps_members_and_ai_reviewers_from_the_raw_data(self):
        people, ai = subject.live_texts(self.pr("MEMBER"))
        self.assertEqual(people, [self.QUOTE, "Review improvement note: why clone?", "Fixed."])
        self.assertEqual(ai, ["Patch is correct.", "Consider a constant."])

    def problems(self, live: dict) -> list[str]:
        rule = {**CheckStateTest().rule(), "sources": [{"pr": 7, "quote": self.QUOTE}], "blocking": True}
        state = {"run": "2026-12-14", "rules": [rule]}
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "docs" / "development").mkdir(parents=True)
            (root / "docs" / "development" / "conventions.md").write_text("<!-- review:numbers -->\n<!-- /review -->\n")
            (root / "prs").mkdir()
            (root / "prs" / "7.json").write_text(json.dumps(record(7, [self.QUOTE])))
            arguments = argparse.Namespace(out=root, repo_root=root, repo="o/r")
            with unittest.mock.patch.object(subject, "gh_json", return_value=graphql(live)):
                return subject.state_problems(arguments, state)

    def test_passes_when_github_agrees_with_the_record(self):
        self.assertEqual(self.problems(self.pr("MEMBER")), [])

    def test_checks_the_quote_and_the_pull_request_on_github_again(self):
        self.assertEqual(
            self.problems(self.pr("CONTRIBUTOR")),
            ["rule `zero-disables-a-limit`: the quote from #7 isn't in any comment by a person (on GitHub)"],
        )
        self.assertEqual(
            self.problems(self.pr("MEMBER", isCrossRepository=True))[0], "#7 can't be a source: fork (on GitHub)"
        )


class BranchProblemsTest(unittest.TestCase):
    PAGE = "docs/development/conventions.md"

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        git_setup(self.root, "init", "-q")
        text = textwrap.dedent(
            """\
            # Conventions

            <!-- review:numbers -->
            Old rule.
            <!-- /review -->

            <!-- review:names -->
            Name.
            <!-- /review -->
            """
        )
        self.base = commit_files(self.root, {self.PAGE: text, "codereview_guideline.md": "Old rule.\n"}, "base")
        self.text = text

    def problems(self, commits: list[tuple[dict[str, str], str]]) -> list[str]:
        for files, message in commits:
            commit_files(self.root, files, message)
        state = {"rules": [{"region": "conventions.md#numbers", "commit": "chore(dev): new rule"}]}
        return subject.branch_problems(self.root, self.base, state)

    def test_accepts_one_commit_per_rule_in_its_region(self):
        files = {self.PAGE: self.text.replace("Old rule.", "New rule."), "codereview_guideline.md": "New rule.\n"}
        self.assertEqual(self.problems([(files, "chore(dev): new rule")]), [])

    def test_rejects_changes_outside_the_named_regions(self):
        text = self.text.replace("# Conventions", "# Other").replace("Name.", "Other name.")
        files = {self.PAGE: text, "ci/tooling/review_gaps.py": "x\n", "docs/development/plans/x.md": "x\n"}
        self.assertEqual(
            self.problems([(files, "chore(dev): new rule")]),
            [
                "`ci/tooling/review_gaps.py` isn't a page of docs/development or a guideline file",
                f"`{self.PAGE}` changes text outside its regions",
                "`conventions.md#names` changes, but no rule names it",
                "`docs/development/plans/x.md` isn't a page of docs/development or a guideline file",
            ],
        )

    def test_rejects_commits_that_dont_match_the_rules(self):
        files = {self.PAGE: self.text.replace("Old rule.", "New rule.")}
        commits = [(files, "chore(dev): new rule\n\nCo-Authored-By: someone"), ({"x.md": "x\n"}, "extra")]
        problems = self.problems(commits)
        self.assertIn("`extra`: 1 commits, but 0 rules", problems)
        self.assertTrue(any(problem.endswith("has a body or trailers") for problem in problems))


class AuditRegionTest(unittest.TestCase):
    def test_goes_through_each_manifest_region_once_by_week(self):
        manifest = textwrap.dedent(
            """\
            files:
              - path: codereview_guideline.md
                sections:
                  - region: a.md#one
                  - region: a.md#two
                    level: 2
              - path: lib/codereview_guideline.md
                sections:
                  - region: a.md#one
                  - region: b.md#three
            """
        )
        regions = subject.manifest_regions(manifest)
        self.assertEqual(regions, ["a.md#one", "a.md#two", "b.md#three"])
        weeks = [subject.audit_region(regions, date(2026, 12, 7 + 7 * offset)) for offset in range(3)]
        self.assertEqual(sorted(weeks), sorted(regions))
        with self.assertRaises(subject.ToolError):
            subject.audit_region([], date(2026, 12, 7))

    def test_keeps_one_region_per_week_and_its_order_across_new_year(self):
        regions = [f"a.md#{number}" for number in range(40)]
        monday = date(2026, 12, 28)
        self.assertEqual(subject.audit_region(regions, monday), subject.audit_region(regions, date(2027, 1, 3)))
        this_week, next_week = (regions.index(subject.audit_region(regions, day)) for day in (monday, date(2027, 1, 4)))
        self.assertEqual(next_week, (this_week + 1) % len(regions))


if __name__ == "__main__":
    unittest.main()
