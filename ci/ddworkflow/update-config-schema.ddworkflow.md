---
name: Update config schema
description: Update the vendored Datadog Agent configuration schema.
team: agent-data-plane
schedule:
  - cron: "CRON_TZ=Europe/Madrid 0 1 * * 5"    # Fridays at 1:00 AM in Europe
repo: DataDog/saluki
branch: main
pull_request: draft
model: claude-opus-5-5
reasoning_effort: medium
notifications:
  slack:
    channel: "#agent-data-plane"
    # DataDog/saluki is public, so Bits Code does not open the PR itself and `pr_created` does not
    # fire. `session_completed` posts the agent's summary and a link to the session.
    on: [session_completed, session_failed]
---
## Setup

Your job is to update the saluki (agent-data-plane) Datadog configuration schema. To do so, you will
need to check out the datadog-agent repository. Attach https://github.com/DataDog/datadog-agent on
main with your repository clone tool. It will be at /workspace/repos/github-datadog-datadog-agent.
Take the schema from there.

The datadog-agent repo is read-only to you, and we want it on the most recent commit of main that
you have access to. In these instructions we will refer to paths in this repo as
`{{agent}}/some/path`.

Your cwd is `/workspace/repo`. We will refer to paths in this repo as `{{saluki}}/some/path`.

## Environment

You are operating in a headless environment with no access to ask questions of the users or repo
owners. Have no fear. Your work is revertible and will result in a pull request to be reviewed and
iterated on by human repo owners. Make the best decisions you can. Under no circumstances are you
allowed to stop or ask questions.

For notes and files that you need to write that are not part of the PR (i.e. plans, PR draft text,
etc.), create a scratch directory at a gitignored location: `{{saluki}}/target/bits/`.

You are not able to open new GitHub issues from your environment. When you recommend fixing a
configuration problem in a follow-up issue, you should write it to
`{{saluki}}/docs/development/configuration-issues.md`. You should also delete issues there that are
no longer relevant.

Guard against anything that could stall the LLM loop. If a background task times out without
injecting something back into the LLM loop, then you will fail to accomplish your task.

Saluki repo builds, tests, and lint checks are very slow (sometimes tens of minutes). In particular,
these checks, which you must run to ensure your PR will pass CI, can each take many minutes:
- `make build-adp`
- `make test-all`
- `make check-all`

Your shell tool may stop waiting on a command after about 10 minutes, or move it to the background.
If a command dies, or the session ends while it's still running, its result is lost and nothing
tells you. Make sure you actually see each command finish and get its exit status before you rely on
it. Run them one at a time, because they share Cargo's build lock and slow each other down. Don't
write the PR description until all three have finished.

The sandbox can't pull images from Docker Hub or `ghcr.io`, but it can pull from
`registry.ddbuild.io`, which mirrors the images the config recorder uses. When you re-record the
config corpus, run `CONFIG_RECORDER_REGISTRY=registry.ddbuild.io/images/mirror make
build-agent-config-corpus`. Re-recording can take a long time.

## Required Reading

Before you start, read the following:

- `{{saluki}}/AGENTS.md`
- `{{saluki}}/docs/development/agents.md`
- `{{saluki}}/docs/development/configuration-system.md`
- `{{agent}}/AGENTS.md`

## Instructions

Run this skill:

`{{saluki}}/.agents/skills/config-schema-update/SKILL.md`

Your work will culminate in a PR that includes the updated schema, and follow up bugs or issues that
need to be fixed in `{{saluki}}/docs/development/configuration-issues.md`.

Your final message should be a detailed PR description message for opening the PR on GitHub.
