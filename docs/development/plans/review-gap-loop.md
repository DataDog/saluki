# Review gap loop

This plan tracks the work to make our review guidelines improve from observed review gaps. The work lands as a stack of
three pull requests. Each one updates this file, and the last one deletes it.

## Goal

AI reviewers find what human reviewers find. When a human flags a problem that the AI reviewers missed on the same pull
request, we fold the lesson back into the guidelines at the level of its defect class, not as a copy of the comment.
Rules that copy specific comments make the guidelines long and niche, and that makes AI review worse.

## Stack

1. **Rubric.** `code-review.md` gets "Write a good guideline", with a `guideline-writing` region. That region generates
   `docs/development/codereview_guideline.md`, so reviewers check guideline changes against the rubric. The generator
   skips guideline files in `docs/development`, and the docs site doesn't publish them.
2. **Tooling and skill.** `ci/tooling/review_gaps.py` fetches review threads for recent merged pull requests and labels
   each author as a human or a named AI reviewer. It also replays `/dd-review` locally, at the commit that a human
   reviewed, with the guidelines from `main` or from the working tree. The `review-gaps` skill pairs human and AI
   findings, abstracts each gap with the rubric, drafts edits, and validates them by replay on held-out pull requests.
   `code-review.md` gets "Close review gaps" as the reference for the skill.
3. **Audit.** Apply the rubric to every existing region: generalize rules that read like incidents, merge overlaps,
   move mechanical rules to checks, and drop rules that fail the rubric. Delete this file.

## Status

- [x] 1. Rubric
- [x] 2. Tooling and skill
- [ ] 3. Audit

## Decisions

- The rubric lives in `code-review.md`, next to the mechanics of editing the guidelines.
- A script fetches review data, so that each run of the skill classifies authors the same way.
- A maintainer marks a lesson with a comment that starts with `Review improvement note:`. The tooling flags these
  comments, and the skill weighs them most.
- The tooling reads only members and collaborators. It skips pull requests from forks and from other authors, and
  drops the comments of other people, rather than keep them with a label.
- The replay harness is in the repository. It mirrors the prompt of the pinned `DataDog/code-review-action` revision,
  and warns when the workflow pins another revision. It runs Claude without CLAUDE.md files, memory, skills, hooks,
  or user settings. It doesn't use `--bare`, which can't use a managed `apiKeyHelper` login.
- A proposed rule counts as validated when it catches the defect class on a pull request other than the one that
  prompted it, and doesn't add noise on control pull requests from the same area.
