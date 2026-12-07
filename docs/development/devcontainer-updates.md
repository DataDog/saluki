# Devcontainer updates

The Workspaces campaigner keeps the devcontainer up to date. It opens pull requests that change only files under
`.devcontainer/`. This page explains how CI handles those pull requests.

## The campaigner's pull requests

The campaigner opens two kinds of pull request:

- A **bump pull request** changes a feature reference in `.devcontainer/datadog/default/prebuild-devcontainer.json`.
  Its branch starts with `engraver-auto-bump-feature-`, and it targets `main`.
- An **image pull request** sets the digest of a new prebuilt image in `.devcontainer/datadog/default/devcontainer.json`.
  Its branch starts with `engraver-auto-workspaces-devcontainer-update-`. It targets the branch of the pull request
  that changed `prebuild-devcontainer.json`, and arrives about 15 minutes after it.

Merge the image pull request before you merge the bump pull request. Otherwise workspaces keep the old image.

## The devcontainer pipeline

A pipeline for a branch that starts with `engraver-auto-bump-feature-` or
`engraver-auto-workspaces-devcontainer-update-` doesn't run the full suite. `.gitlab-ci.yml` includes
`.gitlab/devcontainer/pipeline.yml` instead of `.gitlab/*.yml`. That file has two jobs:

- `check-devcontainer-only` runs `ci/tooling/check-devcontainer-only.sh`. The script fails when the branch changes a
  file outside `.devcontainer/`, compared to where the branch started from `main`. Thus a branch name alone can't skip
  the full suite.
- `required-checks` passes when `check-devcontainer-only` passes.

Merge queue branches don't match these names, so the merge queue runs the full suite. Like every development push, it
runs only one architecture variant of each test job. See [Architectures in CI](./testing.md#architectures-in-ci).

## The required status

The `main` ruleset requires one status: `dd-gitlab/required-checks`. Every pipeline has a `required-checks` job:

- In the full pipeline, `.gitlab/required-checks.yml` defines it. It runs after the lint, unit test, and correctness
  jobs that it needs.
- In the devcontainer pipeline, `.gitlab/devcontainer/pipeline.yml` defines it.

To make a job required, add it to the `needs` of `required-checks` in `.gitlab/required-checks.yml`. Don't add it to
the ruleset, because the devcontainer pipeline doesn't have it.

`needs` can't name a job of a child pipeline. Thus `required-checks` needs `run-correctness-tests`, and every
correctness case must pass.

## Pull request automation

`.github/workflows/devcontainer-updates.yml` runs `ci/tooling/devcontainer-updates/devcontainer_updates.py` for each
change to a pull request into `main`. The tool reads the current state from GitHub each time, so you can safely run
the workflow again from the Actions UI. Before you change the rules, run the tool with a read-only token and
`--dry-run`:

```sh
GITHUB_TOKEN="$(gh auth token)" python3 ci/tooling/devcontainer-updates/devcontainer_updates.py reconcile \
  --repository DataDog/saluki --pr <number> --dry-run
```

### Titles

The campaigner titles a bump pull request `Update references to devcontainer feature <feature>`. The workflow changes
the title to ``chore(dev): update references to devcontainer feature `<feature>` ``, so that the squashed commit
follows [Conventional Commits](./contributing.md).

### The image gate

A pull request that changes `prebuild-devcontainer.json` can't merge until it has the `devcontainer/image-updated`
label. A MergeGate rule in `repository.datadog.yml` enforces this through the `devflow/mergegate` check. The rule
applies to every such pull request, not only to the campaigner's.

The workflow sets one of two labels:

| Label | Meaning |
|---|---|
| `devcontainer/awaiting-image` | The pull request doesn't have the image for its current configuration yet. |
| `devcontainer/image-updated` | The image pull request for the current configuration merged. |

The image is current when all of these are true:

- No image pull request into the branch is open.
- At least one image pull request into the branch merged.
- The newest merged image pull request has the same `prebuild-devcontainer.json` and `devcontainer.json` as the
  head of the pull request.

The workflow runs again when the image pull request merges, because the merge pushes a commit to the branch. If you
change `prebuild-devcontainer.json` again, the label goes back to `devcontainer/awaiting-image` until the campaigner's
next image pull request merges.

Some pull requests never get an image pull request, for example a pull request from a fork. The workflow keeps them at
`devcontainer/awaiting-image`, and it removes `devcontainer/image-updated` if you add the label by hand. To merge one
of them, a repository administrator or owner comments `/mergegate override`. To check MergeGate again after a label change,
comment `/mergegate trigger`.

### Superseded pull requests

The campaigner can open a new bump pull request for a feature while an older one is still open. Both change the same
lines, so only the newest one can merge:

1. When a newer bump pull request for the same feature exists, the workflow adds `devcontainer/superseded` to the older
   ones. They stay at `devcontainer/awaiting-image`, so MergeGate blocks them.
2. When the newest bump pull request has its image, the workflow closes the older ones. For each one, it closes the
   image pull requests that are still open on it, comments with a link to the newest pull request, and deletes the
   branches.

The workflow doesn't close an older pull request before the newest one has its image, because sometimes the newest
one never gets an image. To keep an older pull request, close the newer one. The workflow then removes
`devcontainer/superseded` from the newest bump pull request that's still open, and gates it again.

The workflow only counts image pull requests that the campaigner opened. An image pull request from anyone else
doesn't satisfy the gate.
