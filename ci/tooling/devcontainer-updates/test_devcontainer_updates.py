import contextlib
import copy
import importlib.util
import io
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "devcontainer_updates", Path(__file__).with_name("devcontainer_updates.py")
)
subject = importlib.util.module_from_spec(spec)
spec.loader.exec_module(subject)

REPOSITORY = "DataDog/saluki"
FEATURE = "registry.ddbuild.io/workspaces/features/base"
OTHER_FEATURE = "registry.ddbuild.io/workspaces/features/trajectory"
RAW_TITLE = f"Update references to devcontainer feature {FEATURE}"
NEW_TITLE = f"chore(dev): update references to devcontainer feature `{FEATURE}`"


class FakeGitHub(subject.GitHub):
    """An in-memory repository. Reads return copies, as the real API does, and writes change the stored state."""

    def __init__(self):
        super().__init__(api=None, repository=REPOSITORY)
        self.prs = {}
        self.files = {}
        self.blobs = {}
        self.branches = set()
        self.comments = []
        self.writes = []
        # Pull requests that another run closes after this run listed them.
        self.closed_by_other_run = set()

    def add_pr(self, number, head, base="main", login=subject.CAMPAIGNER_LOGIN, title=RAW_TITLE, state="open",
               created_at=None, merged_at=None, labels=(), files=(subject.PREBUILD_CONFIG,), repository=REPOSITORY):
        sha = f"sha-{head}"
        self.prs[number] = {
            "number": number,
            "state": state,
            "title": title,
            "user": {"login": login},
            "head": {"ref": head, "sha": sha, "repo": {"full_name": repository} if repository else None},
            "base": {"ref": base},
            "created_at": created_at or f"2026-12-02T{number % 24:02d}:00:00Z",
            "merged_at": merged_at,
            "labels": [{"name": label} for label in labels],
        }
        self.files[number] = list(files)
        if state == "open":
            self.branches.add(head)
        return self.prs[number]

    def add_bump(self, number, feature=FEATURE, **kwargs):
        kwargs.setdefault("title", f"Update references to devcontainer feature {feature}")
        return self.add_pr(number, f"{subject.BUMP_BRANCH_PREFIX}{number}", **kwargs)

    def add_image(self, number, bump, state="merged", configuration=None, login=subject.CAMPAIGNER_LOGIN):
        """Add an image pull request into `bump`'s branch, built for `configuration` (the bump's head by default)."""
        merged = state == "merged"
        image = self.add_pr(
            number, f"{subject.IMAGE_BRANCH_PREFIX}{number}", base=bump["head"]["ref"], login=login,
            title="chore: Update devcontainer prebuilt image reference", state="closed" if merged else state,
            merged_at=f"2026-12-03T{number % 24:02d}:00:00Z" if merged else None, files=(subject.IMAGE_CONFIG,),
        )
        self.set_config(image["head"]["sha"], configuration or ("prebuild", f"digest-{number}"))
        return image

    def set_config(self, sha, configuration):
        prebuild, digest = configuration
        self.blobs[(subject.PREBUILD_CONFIG, sha)] = prebuild
        self.blobs[(subject.IMAGE_CONFIG, sha)] = digest

    def labels(self, number):
        return {label["name"] for label in self.prs[number]["labels"]}

    # Reads.

    def pull(self, number):
        if number in self.closed_by_other_run:
            self.prs[number]["state"] = "closed"
        return copy.deepcopy(self.prs[number])

    def pull_files(self, number):
        return list(self.files[number])

    def pulls(self, base, state):
        return [
            copy.deepcopy(pr) for pr in sorted(self.prs.values(), key=lambda pr: pr["number"])
            if pr["base"]["ref"] == base and (state == "all" or pr["state"] == state)
        ]

    def blob_sha(self, path, ref):
        return self.blobs.get((path, ref))

    # Writes.

    def set_title(self, number, title):
        self.writes.append(("title", number, title))
        self.prs[number]["title"] = title

    def add_label(self, number, label):
        self.writes.append(("add", number, label))
        if label not in self.labels(number):
            self.prs[number]["labels"].append({"name": label})

    def remove_label(self, number, label):
        self.writes.append(("remove", number, label))
        self.prs[number]["labels"] = [entry for entry in self.prs[number]["labels"] if entry["name"] != label]

    def comment(self, number, body):
        self.writes.append(("comment", number))
        self.comments.append((number, body))

    def close(self, number):
        self.writes.append(("close", number))
        self.prs[number]["state"] = "closed"

    def delete_branch(self, branch):
        self.writes.append(("delete", branch))
        self.branches.discard(branch)


def ready_bump(gh, number, image_number, **kwargs):
    """Add a bump pull request whose merged image pull request matches its head."""
    bump = gh.add_bump(number, **kwargs)
    configuration = (f"prebuild-{number}", f"digest-{image_number}")
    gh.add_image(image_number, bump, configuration=configuration)
    gh.set_config(bump["head"]["sha"], configuration)
    return bump


def reconcile(gh, number):
    with contextlib.redirect_stdout(io.StringIO()):
        subject.reconcile(gh, number)


class TitleTest(unittest.TestCase):
    def test_parses_both_title_forms(self):
        self.assertEqual(subject.feature_of(RAW_TITLE), FEATURE)
        self.assertEqual(subject.feature_of(NEW_TITLE), FEATURE)
        self.assertIsNone(subject.feature_of("chore: Update devcontainer prebuilt image reference"))

    def test_retitles_a_bump_pull_request(self):
        gh = FakeGitHub()
        gh.add_bump(1)
        reconcile(gh, 1)
        self.assertEqual(gh.prs[1]["title"], NEW_TITLE)

    def test_leaves_a_converted_title_alone(self):
        gh = FakeGitHub()
        gh.add_bump(1, title=NEW_TITLE)
        reconcile(gh, 1)
        self.assertNotIn("title", [write[0] for write in gh.writes])

    def test_ignores_campaigner_titles_from_other_authors_and_forks(self):
        gh = FakeGitHub()
        gh.add_bump(1, login="someone")
        gh.add_bump(2, repository="someone/saluki")
        reconcile(gh, 1)
        reconcile(gh, 2)
        self.assertEqual(gh.prs[1]["title"], RAW_TITLE)
        self.assertEqual(gh.prs[2]["title"], RAW_TITLE)


class GateTest(unittest.TestCase):
    def test_awaits_without_an_image_pull_request(self):
        gh = FakeGitHub()
        gh.add_bump(1)
        reconcile(gh, 1)
        self.assertEqual(gh.labels(1), {subject.LABEL_AWAITING})

    def test_awaits_while_an_image_pull_request_is_open(self):
        gh = FakeGitHub()
        bump = ready_bump(gh, 1, 2)
        gh.add_image(3, bump, state="open")
        reconcile(gh, 1)
        self.assertEqual(gh.labels(1), {subject.LABEL_AWAITING})

    def test_marks_updated_after_the_image_pull_request_merges(self):
        gh = FakeGitHub()
        ready_bump(gh, 1, 2)
        reconcile(gh, 1)
        self.assertEqual(gh.labels(1), {subject.LABEL_UPDATED})

    def test_awaits_when_the_image_was_built_for_an_older_configuration(self):
        gh = FakeGitHub()
        bump = gh.add_bump(1)
        gh.add_image(2, bump, configuration=("prebuild-old", "digest-2"))
        gh.set_config(bump["head"]["sha"], ("prebuild-new", "digest-2"))
        reconcile(gh, 1)
        self.assertEqual(gh.labels(1), {subject.LABEL_AWAITING})

    def test_awaits_when_the_digest_differs_from_the_image_pull_request(self):
        gh = FakeGitHub()
        bump = gh.add_bump(1)
        gh.add_image(2, bump, configuration=("prebuild", "digest-2"))
        gh.set_config(bump["head"]["sha"], ("prebuild", "digest-from-elsewhere"))
        reconcile(gh, 1)
        self.assertEqual(gh.labels(1), {subject.LABEL_AWAITING})

    def test_uses_the_newest_merged_image_pull_request(self):
        gh = FakeGitHub()
        bump = ready_bump(gh, 1, 3)
        gh.add_image(2, bump, configuration=("prebuild-old", "digest-2"))
        reconcile(gh, 1)
        self.assertEqual(gh.labels(1), {subject.LABEL_UPDATED})

    def test_flips_back_when_the_configuration_changes_again(self):
        gh = FakeGitHub()
        bump = ready_bump(gh, 1, 2)
        reconcile(gh, 1)
        gh.set_config(bump["head"]["sha"], ("prebuild-edited", "digest-2"))
        reconcile(gh, 1)
        self.assertEqual(gh.labels(1), {subject.LABEL_AWAITING})

    def test_gates_human_pull_requests(self):
        gh = FakeGitHub()
        human = gh.add_pr(1, "someone/workspaces-setup", login="someone", title="chore(dev): tweak the devcontainer")
        reconcile(gh, 1)
        self.assertEqual(gh.labels(1), {subject.LABEL_AWAITING})
        configuration = ("prebuild-human", "digest-2")
        gh.add_image(2, human, configuration=configuration)
        gh.set_config(human["head"]["sha"], configuration)
        reconcile(gh, 1)
        self.assertEqual(gh.labels(1), {subject.LABEL_UPDATED})

    def test_clears_the_gate_when_the_prebuild_change_goes_away(self):
        gh = FakeGitHub()
        gh.add_pr(1, "someone/branch", login="someone", title="fix: something",
                  labels=[subject.LABEL_AWAITING], files=["lib/x.rs"])
        reconcile(gh, 1)
        self.assertEqual(gh.labels(1), set())

    def test_ignores_pull_requests_without_the_prebuild_change(self):
        gh = FakeGitHub()
        gh.add_pr(1, "someone/branch", login="someone", title="fix: something", files=["lib/x.rs"])
        reconcile(gh, 1)
        self.assertEqual(gh.writes, [])

    def test_removes_a_hand_applied_updated_label(self):
        gh = FakeGitHub()
        gh.add_bump(1, labels=[subject.LABEL_UPDATED])
        reconcile(gh, 1)
        self.assertEqual(gh.labels(1), {subject.LABEL_AWAITING})

    def test_ignores_image_pull_requests_from_others(self):
        gh = FakeGitHub()
        bump = gh.add_bump(1)
        configuration = ("prebuild", "digest-2")
        gh.add_image(2, bump, configuration=configuration, login="someone")
        gh.set_config(bump["head"]["sha"], configuration)
        reconcile(gh, 1)
        self.assertEqual(gh.labels(1), {subject.LABEL_AWAITING})

    def test_skips_closed_pull_requests_and_other_bases(self):
        gh = FakeGitHub()
        gh.add_bump(1, state="closed")
        gh.add_bump(2, base="releases/1.9.x")
        reconcile(gh, 1)
        reconcile(gh, 2)
        self.assertEqual(gh.writes, [])


class SupersedeTest(unittest.TestCase):
    def test_marks_older_pull_requests_while_the_newest_awaits(self):
        gh = FakeGitHub()
        ready_bump(gh, 1, 2)
        gh.add_bump(3)
        reconcile(gh, 3)
        self.assertEqual(gh.labels(1), {subject.LABEL_SUPERSEDED, subject.LABEL_AWAITING})
        self.assertEqual(gh.labels(3), {subject.LABEL_AWAITING})
        self.assertEqual(gh.prs[1]["state"], "open")
        self.assertIn(gh.prs[1]["head"]["ref"], gh.branches)

    def test_closes_older_pull_requests_once_the_newest_is_ready(self):
        gh = FakeGitHub()
        gh.add_bump(1)
        stacked = gh.add_image(2, gh.prs[1], state="open")
        ready_bump(gh, 3, 4)
        reconcile(gh, 3)

        self.assertEqual(gh.prs[1]["state"], "closed")
        self.assertEqual(gh.prs[2]["state"], "closed")
        self.assertIn(subject.LABEL_SUPERSEDED, gh.labels(1))
        self.assertNotIn(gh.prs[1]["head"]["ref"], gh.branches)
        self.assertNotIn(stacked["head"]["ref"], gh.branches)
        self.assertEqual(gh.comments, [(1, "Superseded by #3, which updates the same devcontainer feature.")])
        self.assertEqual(gh.labels(3), {subject.LABEL_UPDATED})
        # The stacked image pull request closes before its base branch goes away.
        self.assertLess(gh.writes.index(("close", 2)), gh.writes.index(("delete", gh.prs[1]["head"]["ref"])))

    def test_an_older_pull_request_event_closes_itself_once_the_newest_is_ready(self):
        gh = FakeGitHub()
        gh.add_bump(1)
        ready_bump(gh, 3, 4)
        reconcile(gh, 1)
        self.assertEqual(gh.prs[1]["state"], "closed")
        self.assertEqual(gh.prs[3]["state"], "open")

    def test_keeps_bumps_for_other_features(self):
        gh = FakeGitHub()
        gh.add_bump(1, feature=OTHER_FEATURE)
        ready_bump(gh, 3, 4)
        reconcile(gh, 3)
        self.assertEqual(gh.prs[1]["state"], "open")
        self.assertEqual(gh.labels(1), set())

    def test_matches_features_across_title_forms(self):
        gh = FakeGitHub()
        gh.add_bump(1, title=NEW_TITLE)
        ready_bump(gh, 3, 4)
        reconcile(gh, 3)
        self.assertEqual(gh.prs[1]["state"], "closed")

    def test_ignores_bumps_from_others(self):
        gh = FakeGitHub()
        gh.add_bump(1, login="someone")
        gh.add_bump(2, repository="someone/saluki")
        ready_bump(gh, 3, 4)
        reconcile(gh, 3)
        self.assertEqual(gh.prs[1]["state"], "open")
        self.assertEqual(gh.prs[2]["state"], "open")

    def test_a_reopened_older_pull_request_stays_superseded(self):
        gh = FakeGitHub()
        ready_bump(gh, 1, 2)
        gh.add_bump(3, created_at="2026-12-02T23:00:00Z")
        reconcile(gh, 1)
        self.assertEqual(gh.labels(1), {subject.LABEL_SUPERSEDED, subject.LABEL_AWAITING})
        self.assertEqual(gh.prs[1]["state"], "open")

    def test_the_newest_pull_request_loses_a_stale_superseded_label(self):
        gh = FakeGitHub()
        gh.add_bump(1, labels=[subject.LABEL_SUPERSEDED])
        reconcile(gh, 1)
        self.assertEqual(gh.labels(1), {subject.LABEL_AWAITING})

    def test_tolerates_an_older_pull_request_that_another_run_closed(self):
        gh = FakeGitHub()
        gh.add_bump(1)
        ready_bump(gh, 3, 4)
        gh.closed_by_other_run.add(1)
        reconcile(gh, 3)
        self.assertNotIn(("close", 1), gh.writes)
        self.assertEqual(gh.comments, [])

    def test_closing_the_newest_restores_the_next_one(self):
        gh = FakeGitHub()
        ready_bump(gh, 1, 2)
        gh.add_bump(3)
        reconcile(gh, 3)
        self.assertIn(subject.LABEL_SUPERSEDED, gh.labels(1))
        gh.prs[3]["state"] = "closed"
        reconcile(gh, 3)
        self.assertEqual(gh.labels(1), {subject.LABEL_UPDATED})
        self.assertEqual(gh.prs[1]["state"], "open")

    def test_closing_the_only_bump_does_nothing(self):
        gh = FakeGitHub()
        gh.add_bump(1, state="closed")
        gh.add_bump(2, feature=OTHER_FEATURE)
        reconcile(gh, 1)
        self.assertEqual(gh.writes, [])

    def test_only_deletes_campaigner_branches(self):
        gh = FakeGitHub()
        gh.add_bump(1)
        gh.add_pr(2, "someone/stacked", base=gh.prs[1]["head"]["ref"], login="someone", title="fix: x")
        ready_bump(gh, 3, 4)
        reconcile(gh, 3)
        deleted = [write[1] for write in gh.writes if write[0] == "delete"]
        self.assertEqual(deleted, [gh.prs[1]["head"]["ref"]])


class RecordingApi:
    def __init__(self, responses=None):
        self.requests = []
        self.responses = responses or {}

    def request(self, method, path, body=None, allow_status=()):
        self.requests.append((method, path, body, allow_status))
        return self.responses.get(path)

    def list_all(self, path, query=None):
        return subject.GitHubApi.list_all(self, path, query)


class GitHubTest(unittest.TestCase):
    def test_paginates_with_the_query(self):
        first = [{"number": n} for n in range(subject.PAGE_SIZE)]
        api = RecordingApi({
            f"/repos/{REPOSITORY}/pulls?base=main&state=open&per_page=100&page=1": first,
            f"/repos/{REPOSITORY}/pulls?base=main&state=open&per_page=100&page=2": [{"number": 100}],
        })
        pulls = subject.GitHub(api, REPOSITORY).pulls(base="main", state="open")
        self.assertEqual(len(pulls), subject.PAGE_SIZE + 1)

    def test_quotes_labels_and_branches(self):
        api = RecordingApi()
        gh = subject.GitHub(api, REPOSITORY)
        with contextlib.redirect_stdout(io.StringIO()):
            gh.remove_label(5, subject.LABEL_AWAITING)
            gh.delete_branch("engraver-auto-bump-feature-1")
        self.assertEqual(api.requests[0][1], f"/repos/{REPOSITORY}/issues/5/labels/devcontainer%2Fawaiting-image")
        self.assertEqual(api.requests[1][1], f"/repos/{REPOSITORY}/git/refs/heads/engraver-auto-bump-feature-1")
        self.assertEqual(api.requests[1][3], (404, 422))

    def test_reads_blob_shas_and_treats_404_as_missing(self):
        path = f"/repos/{REPOSITORY}/contents/.devcontainer/datadog/default/devcontainer.json?ref=abc"
        api = RecordingApi({path: {"sha": "blob"}})
        gh = subject.GitHub(api, REPOSITORY)
        self.assertEqual(gh.blob_sha(subject.IMAGE_CONFIG, "abc"), "blob")
        self.assertIsNone(gh.blob_sha(subject.IMAGE_CONFIG, "other"))
        self.assertEqual(api.requests[0][3], (404,))

    def test_dry_run_makes_no_writes(self):
        api = RecordingApi()
        gh = subject.GitHub(api, REPOSITORY, dry_run=True)
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            gh.close(5)
            gh.add_label(5, subject.LABEL_UPDATED)
        self.assertEqual(api.requests, [])
        self.assertIn("Would close #5", output.getvalue())


if __name__ == "__main__":
    unittest.main()
