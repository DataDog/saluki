#!/usr/bin/env python3
"""Reconcile a pull request with the rules for devcontainer update pull requests.

The Workspaces campaigner opens a bump pull request from an `engraver-auto-bump-feature-*` branch when a devcontainer
feature has a new version. Later, it opens an image pull request from an
`engraver-auto-workspaces-devcontainer-update-*` branch into the branch of every pull request that changes
`prebuild-devcontainer.json`. The image pull request sets the digest of the prebuilt image in `devcontainer.json`.

For one pull request into the base branch, `reconcile` does these steps:

1. Retitle: give a bump pull request a Conventional Commits title.
2. Gate: label a pull request that changes `prebuild-devcontainer.json` with `devcontainer/image-updated` when the
   image pull request for its current configuration is merged, and with `devcontainer/awaiting-image` otherwise.
   MergeGate requires `devcontainer/image-updated`.
3. Supersede: among the open bump pull requests for the same feature, keep the newest one. Label the older ones with
   `devcontainer/superseded`, which keeps them gated. When the newest one is ready, close the older ones, close their
   image pull requests, and delete their branches.

Every step reads the current state from GitHub, so a run is safe to repeat. Runs for other pull requests can change the
same pull requests at the same time, so a pull request or branch that is already closed or deleted isn't an error.

The token comes from `GITHUB_TOKEN`.
"""

import argparse
import json
import os
import re
import sys
import urllib.error
import urllib.parse
import urllib.request

CAMPAIGNER_LOGIN = "gh-worker-campaigns-3e9aa4[bot]"
BUMP_BRANCH_PREFIX = "engraver-auto-bump-feature-"
IMAGE_BRANCH_PREFIX = "engraver-auto-workspaces-devcontainer-update-"
PREBUILD_CONFIG = ".devcontainer/datadog/default/prebuild-devcontainer.json"
IMAGE_CONFIG = ".devcontainer/datadog/default/devcontainer.json"

LABEL_AWAITING = "devcontainer/awaiting-image"
LABEL_UPDATED = "devcontainer/image-updated"
LABEL_SUPERSEDED = "devcontainer/superseded"

CAMPAIGNER_TITLE = re.compile(r"^Update references to devcontainer feature (\S+)\s*$")
CONVENTIONAL_TITLE = re.compile(r"^chore\(dev\): update references to devcontainer feature `([^`\s]+)`\s*$")

PAGE_SIZE = 100


class GitHubError(Exception):
    """GitHub rejected a request, or returned something unexpected."""


class GitHubApi:
    def __init__(self, token):
        self.token = token

    def request(self, method, path, body=None, allow_status=()):
        """Send a request. Return `None` for an empty response or for a status in `allow_status`."""
        url = f"https://api.github.com{path}"
        data = json.dumps(body).encode() if body is not None else None
        request = urllib.request.Request(url, method=method, data=data)
        request.add_header("Accept", "application/vnd.github+json")
        request.add_header("Authorization", f"Bearer {self.token}")
        request.add_header("X-GitHub-Api-Version", "2022-11-28")
        if body is not None:
            request.add_header("Content-Type", "application/json")
        try:
            with urllib.request.urlopen(request, timeout=60) as response:
                payload = response.read()
        except urllib.error.HTTPError as error:
            if error.code in allow_status:
                return None
            raise GitHubError(f"{method} {path} returned HTTP {error.code}: {error.read()[:500]!r}") from error
        return json.loads(payload) if payload else None

    def list_all(self, path, query=None):
        """Return every item of a paginated list endpoint."""
        items = []
        page = 1
        while True:
            parameters = dict(query or {}, per_page=PAGE_SIZE, page=page)
            batch = self.request("GET", f"{path}?{urllib.parse.urlencode(parameters)}")
            items.extend(batch)
            if len(batch) < PAGE_SIZE:
                return items
            page += 1


class GitHub:
    """The operations that `reconcile` uses, for one repository.

    With `dry_run`, writes print what they would do and change nothing.
    """

    def __init__(self, api, repository, dry_run=False):
        self.api = api
        self.repository = repository
        self.dry_run = dry_run

    def pull(self, number):
        return self.api.request("GET", f"/repos/{self.repository}/pulls/{number}")

    def pull_files(self, number):
        return [entry["filename"] for entry in self.api.list_all(f"/repos/{self.repository}/pulls/{number}/files")]

    def pulls(self, base, state):
        return self.api.list_all(f"/repos/{self.repository}/pulls", {"base": base, "state": state})

    def blob_sha(self, path, ref):
        """Return the blob SHA of `path` at `ref`, or `None` if the file or the commit doesn't exist."""
        query = urllib.parse.urlencode({"ref": ref})
        document = self.api.request(
            "GET", f"/repos/{self.repository}/contents/{urllib.parse.quote(path)}?{query}", allow_status=(404,)
        )
        return document.get("sha") if isinstance(document, dict) else None

    def _write(self, description, method, path, body=None, allow_status=()):
        print(f"[*] {'Would ' if self.dry_run else ''}{description}")
        if not self.dry_run:
            self.api.request(method, path, body, allow_status=allow_status)

    def set_title(self, number, title):
        self._write(f"retitle #{number} to {title!r}", "PATCH", f"/repos/{self.repository}/pulls/{number}",
                    {"title": title})

    def add_label(self, number, label):
        self._write(f"add {label} to #{number}", "POST", f"/repos/{self.repository}/issues/{number}/labels",
                    {"labels": [label]})

    def remove_label(self, number, label):
        self._write(f"remove {label} from #{number}", "DELETE",
                    f"/repos/{self.repository}/issues/{number}/labels/{urllib.parse.quote(label, safe='')}",
                    allow_status=(404,))

    def comment(self, number, body):
        self._write(f"comment on #{number}", "POST", f"/repos/{self.repository}/issues/{number}/comments",
                    {"body": body})

    def close(self, number):
        self._write(f"close #{number}", "PATCH", f"/repos/{self.repository}/pulls/{number}", {"state": "closed"})

    def delete_branch(self, branch):
        # GitHub answers 422 when the branch is already gone.
        self._write(f"delete branch {branch}", "DELETE",
                    f"/repos/{self.repository}/git/refs/heads/{urllib.parse.quote(branch)}", allow_status=(404, 422))


def feature_of(title):
    """Return the feature reference in a bump pull request title, in either form, or `None`."""
    match = CAMPAIGNER_TITLE.match(title) or CONVENTIONAL_TITLE.match(title)
    return match.group(1) if match else None


def conventional_title(feature):
    return f"chore(dev): update references to devcontainer feature `{feature}`"


def head_repository(pr):
    return (pr["head"].get("repo") or {}).get("full_name")


def is_bump(gh, pr):
    return (
        (pr.get("user") or {}).get("login") == CAMPAIGNER_LOGIN
        and pr["head"]["ref"].startswith(BUMP_BRANCH_PREFIX)
        and head_repository(pr) == gh.repository
        and feature_of(pr["title"]) is not None
    )


def labels_of(pr):
    return {label["name"] for label in pr.get("labels", [])}


def newest_first(pr):
    return (pr["created_at"], pr["number"])


def image_pulls(gh, pr):
    """Return the campaigner's image pull requests, in any state, whose base is the branch of `pr`."""
    return [
        candidate
        for candidate in gh.pulls(base=pr["head"]["ref"], state="all")
        if (candidate.get("user") or {}).get("login") == CAMPAIGNER_LOGIN
        and candidate["head"]["ref"].startswith(IMAGE_BRANCH_PREFIX)
        and head_repository(candidate) == gh.repository
    ]


def image_is_current(gh, pr):
    """Return whether the newest merged image pull request was built for the current configuration of `pr`.

    The image pull request's own head holds the configuration it was built from, plus the new digest. When both files
    match the head of `pr`, the digest belongs to the configuration on `pr`. Merge commits don't prove this: an image
    built for an older configuration can merge after the branch moved on.
    """
    images = image_pulls(gh, pr)
    if any(image["state"] == "open" for image in images):
        return False
    merged = [image for image in images if image.get("merged_at")]
    if not merged:
        return False
    newest = max(merged, key=lambda image: image["merged_at"])
    for path in (PREBUILD_CONFIG, IMAGE_CONFIG):
        expected = gh.blob_sha(path, pr["head"]["sha"])
        if expected is None or gh.blob_sha(path, newest["head"]["sha"]) != expected:
            return False
    return True


def ensure_labels(gh, pr, present=(), absent=()):
    """Add and remove labels on `pr`, and keep its label list in step."""
    current = labels_of(pr)
    for label in present:
        if label not in current:
            gh.add_label(pr["number"], label)
            pr.setdefault("labels", []).append({"name": label})
    for label in absent:
        if label in current:
            gh.remove_label(pr["number"], label)
            pr["labels"] = [entry for entry in pr["labels"] if entry["name"] != label]


def apply_gate(gh, pr, ready):
    if ready:
        ensure_labels(gh, pr, present=[LABEL_UPDATED], absent=[LABEL_AWAITING])
    else:
        ensure_labels(gh, pr, present=[LABEL_AWAITING], absent=[LABEL_UPDATED])


def retitle(gh, pr):
    feature = feature_of(pr["title"])
    title = conventional_title(feature)
    if pr["title"] != title:
        gh.set_title(pr["number"], title)
        pr["title"] = title


def close_superseded(gh, older, newest):
    current = gh.pull(older["number"])
    if current["state"] != "open":
        return
    for image in image_pulls(gh, current):
        if image["state"] == "open":
            gh.close(image["number"])
            gh.delete_branch(image["head"]["ref"])
    gh.comment(current["number"], f"Superseded by #{newest['number']}, which updates the same devcontainer feature.")
    ensure_labels(gh, current, present=[LABEL_SUPERSEDED])
    gh.close(current["number"])
    if current["head"]["ref"].startswith(BUMP_BRANCH_PREFIX):
        gh.delete_branch(current["head"]["ref"])


def supersede(gh, pr, base_branch):
    """Gate and supersede the open bump pull requests for the feature of `pr`."""
    group = [candidate for candidate in open_bumps(gh, feature_of(pr["title"]), base_branch)
             if candidate["number"] != pr["number"]]
    group.append(pr)
    group.sort(key=newest_first, reverse=True)
    newest, older = group[0], group[1:]

    newest_ready = image_is_current(gh, newest)
    ensure_labels(gh, newest, absent=[LABEL_SUPERSEDED])
    apply_gate(gh, newest, newest_ready)

    for candidate in older:
        ensure_labels(gh, candidate, present=[LABEL_SUPERSEDED])
        apply_gate(gh, candidate, ready=False)
        if newest_ready:
            close_superseded(gh, candidate, newest)


def open_bumps(gh, feature, base_branch):
    return [
        candidate
        for candidate in gh.pulls(base=base_branch, state="open")
        if is_bump(gh, candidate) and feature_of(candidate["title"]) == feature
    ]


def reconcile(gh, number, base_branch="main"):
    pr = gh.pull(number)
    if pr["base"]["ref"] != base_branch:
        print(f"[*] #{number} doesn't target {base_branch}; nothing to do.")
        return
    if pr["state"] != "open":
        # A closed bump pull request can leave an older one marked as superseded. Reconcile the newest open one.
        remaining = open_bumps(gh, feature_of(pr["title"]), base_branch) if is_bump(gh, pr) else []
        if not remaining:
            print(f"[*] #{number} is closed; nothing to do.")
            return
        number = max(remaining, key=newest_first)["number"]
        print(f"[*] #{pr['number']} is closed; reconciling #{number}, the newest open bump for its feature.")
        pr = gh.pull(number)

    bump = is_bump(gh, pr)
    if bump:
        retitle(gh, pr)

    if PREBUILD_CONFIG not in gh.pull_files(number):
        ensure_labels(gh, pr, absent=[LABEL_AWAITING, LABEL_UPDATED])
        return

    if bump:
        supersede(gh, pr, base_branch)
    else:
        apply_gate(gh, pr, image_is_current(gh, pr))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    subcommands = parser.add_subparsers(dest="command", required=True)
    command = subcommands.add_parser("reconcile", help="Reconcile one pull request")
    command.add_argument("--repository", required=True, help="owner/name")
    command.add_argument("--pr", type=int, required=True, help="Pull request number")
    command.add_argument("--base-branch", default="main", help="Branch that the pull requests target")
    command.add_argument("--dry-run", action="store_true", help="Print the changes instead of making them")
    arguments = parser.parse_args(argv)

    token = os.environ.get("GITHUB_TOKEN")
    if not token:
        print("error: GITHUB_TOKEN is not set", file=sys.stderr)
        return 1
    gh = GitHub(GitHubApi(token), arguments.repository, dry_run=arguments.dry_run)
    try:
        reconcile(gh, arguments.pr, arguments.base_branch)
    except (GitHubError, KeyError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
