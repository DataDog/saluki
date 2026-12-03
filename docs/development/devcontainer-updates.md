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

Merge queue branches don't match these names, so the merge queue runs the full suite.

## The required status

The `main` ruleset requires one status: `dd-gitlab/required-checks`. Every pipeline has a `required-checks` job:

- In the full pipeline, `.gitlab/required-checks.yml` defines it. It runs after the lint, unit test, and correctness
  jobs that it needs.
- In the devcontainer pipeline, `.gitlab/devcontainer/pipeline.yml` defines it.

To make a job required, add it to the `needs` of `required-checks` in `.gitlab/required-checks.yml`. Don't add it to
the ruleset, because the devcontainer pipeline doesn't have it.

`needs` can't name a job of a child pipeline. Thus `required-checks` needs `run-correctness-tests`, and every
correctness case must pass.
