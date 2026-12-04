#!/usr/bin/env bash
#
# Fails when the current commit changes any path outside `.devcontainer/`, compared to where it branched from the base
# branch. The devcontainer pipeline runs this check, because it skips the full suite for the Workspaces campaigner's
# devcontainer branches.
#
# Environment:
#   DEVCONTAINER_BASE_BRANCH  the base branch to compare against, `main` by default
#   DEVCONTAINER_BASE_REMOTE  the remote to fetch the base branch from, `origin` by default

set -euo pipefail

base_branch="${DEVCONTAINER_BASE_BRANCH:-main}"
base_remote="${DEVCONTAINER_BASE_REMOTE:-origin}"

git fetch --no-tags --quiet "${base_remote}" "+refs/heads/${base_branch}:refs/remotes/${base_remote}/${base_branch}"
merge_base="$(git merge-base "${base_remote}/${base_branch}" HEAD)"

changed="$(git diff --name-only --no-renames "${merge_base}" HEAD)"
outside="$(grep -v '^\.devcontainer/' <<<"${changed}" | grep -v '^$' || true)"

if [[ -n "${outside}" ]]; then
    echo "This branch changes files outside .devcontainer/, so it needs the full CI pipeline:" >&2
    sed 's/^/  /' <<<"${outside}" >&2
    echo "Rename the branch so that it doesn't start with 'engraver-auto-'." >&2
    exit 1
fi

if [[ -z "${changed}" ]]; then
    echo "This branch has no changes compared to ${base_remote}/${base_branch}."
else
    echo "This branch changes only devcontainer files:"
    sed 's/^/  /' <<<"${changed}"
fi
