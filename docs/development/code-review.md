# Code review

This page covers the guidelines we use when reviewing changes, whether the reviewer is a human or an AI. To check your
own change before opening a PR, read through the checklists below.

## How AI review works

Several AI reviewers comment on Saluki PRs. Each one reads its instructions from a different place:

| Reviewer | When it runs | What it reads |
|---|---|---|
| `/dd-review` | Automatically, and on demand | The `codereview_guideline.md` files that apply to the PR |
| Bits Code Review | Automatically | The root `AGENTS.md`, whose `## Code Review Rules` section points to the guideline files |
| Codex Cloud | Automatically | The same `## Code Review Rules` section |

### `/dd-review`

The **Code review** workflow (`.github/workflows/code-review.yml`) runs `DataDog/code-review-action`. It reviews a PR
from a branch in this repository when the PR is opened, reopened, or marked ready for review. It skips drafts and PRs
from bots and forks. A collaborator with write access can also comment `/dd-review` on any PR, including a PR from a
fork, to request a review.

The review uses the `codereview_guideline.md` files in the repository as its instructions:

- The file at the repository root applies to every PR.
- A file in a subdirectory applies only to PRs that change files under that subdirectory.
- The action joins the files that apply in path order. A file under `lib/` comes after the root file, and a file under
  `.github/` or `bin/` comes before it. So each file starts with its own heading, and a scoped file says what it
  applies to.
- The action reads the files from `main`, not from the PR, so changes to them take effect after they merge.

The reviewer can read the files of the PR, but it treats them as untrusted input and doesn't follow instructions in
them. That includes this page. So each guideline file **MUST** stay self-contained, rather than pointing to other
pages.

### Edit the guidelines

The guideline files are generated: don't edit them by hand. Their text lives in the pages under `docs/development/`,
between `<!-- review:NAME -->` and `<!-- /review -->` markers. The manifest, `ci/tooling/review_guidelines.yaml`, says
which regions go into which file, in which order, and under which headings. This keeps each rule in one place, whether
an author or a reviewer reads it.

To change the review guidance:

1. Edit the text between the markers. Follow [Write a good guideline](#write-a-good-guideline). To add a region, mark it
   on the page that owns the topic, and add it to the manifest. To add a scoped guideline file, add an entry with its
   path and a title.
2. Run `make generate-review-guidelines`.
3. Commit the docs, the manifest, and the generated files together.

A region can't contain headings: the manifest sets them. A link in a region becomes plain text in the generated file,
so write the text so that it makes sense without the link.

`make check-review-guidelines` fails when a generated file is out of date, when no guideline file uses a region, or
when a guideline names a repository path that doesn't exist. It also warns about Rust names that it can't find under
`lib/` or `bin/`, because a renamed item leaves a stale rule behind.

## Write a good guideline

A review guideline is useful when it helps surface a problem in a change that would otherwise go unnoticed. Human
reviewers apply general knowledge when reviewing changes: feedback that is specific to the change is often derived from
more general principles. In order to effectively catch problems in automated review, guidelines must emulate the general
principles that human reviewers rely on and avoid landing as overly specific or niche recommendations. This is further
compounded by the problem of "context bloat": too much context provided to an agent can lead to subpar outcomes.

To prevent this, write each guideline for the class of defect, not for the case that showed it. These rules apply to
human and AI authors, and reviewers check them when a pull request changes the guidelines:

<!-- review:guideline-writing -->
Apply these rules when a pull request changes the review guidelines themselves: the text between `<!-- review:NAME -->`
and `<!-- /review -->` markers in `docs/development`. Each rule costs reviewer attention, so it must help find problems
in changes that nobody has written yet. Flag a guideline change that breaks these rules:

- **A class, not an incident.** A rule names a property that many changes can break, not the one case that showed the
  problem. Test: the rule applies to a change with other files and names, but the same flaw. Flag a rule that matches
  only the code of the pull request that prompted it.
- **Specific enough to check.** A rule says what in a diff triggers it, and whether the reviewer flags it or asks about
  it. Flag a rule that a reviewer can't tie to a line of a diff, such as "check that defaults are correct." Flag a
  lesson that no diff can show, such as a merge without a rebase.
- **One reason.** A rule gives its reason in one clause, such as "because tagged releases wrap on overflow." The reason
  lets a reviewer apply the rule to cases that it doesn't list.
- **Durable names.** A rule can name a shared mechanism that reviewers steer toward, such as `BufferedDispatcher` or
  `ExponentialBackoff`. Flag a rule that depends on a function, metric, setting, or value from one pull request. Such a
  name can appear in one example after the general statement, with the number of the pull request that fixed it. The
  rule must make sense without the example.
- **Amend before you add.** Flag a new rule that overlaps an existing rule. Generalize or merge the existing rule
  instead. When a pull request adds rules, ask whether another rule can become shorter or go away.
- **The narrowest file that always loads.** A defect class that can occur in several crates goes in the root guideline
  file. An invariant of one crate goes in the scoped file of that crate. Flag a scoped rule that the root file already
  states.
- **Evidence.** A new rule comes from a lesson that recurs across pull requests. One case is enough only for a blocking
  defect, such as data loss, a security weakness, or a crash, when its class is broad. Flag a rule that records a
  preference or a one-time decision from one pull request: that belongs in the pull request thread. Ask for the pull
  requests that show the lesson when the description doesn't name them.
- **Tools first.** Flag a rule that a lint, a `make check-*` target, or a CI job can enforce. Add the check instead.
- **Noise is a gap too.** When AI reviewers often raise a finding that maintainers dismiss, tighten the rule that causes
  it, or add an item to "What not to flag."
- **Self-contained and current.** The generated file turns links into plain text, so the text makes sense without them.
  Rules use short sentences, the active voice, and the present tense, and they name items that exist. Flag text that
  tells the history of a change, such as "previously" or "now uses."
<!-- /review -->

### Example: from a comment to a rule

A reviewer writes on a pull request: "This report is rate-limited on an interval setting that defaults to `0`, so with
the default configuration we never send it." To turn this into a rule, go up one step at a time:

1. **The defect:** the default value of a setting turns off a feature.
2. **The invariant that it breaks:** with its default configuration, ADP does what the Datadog Agent does, and `0` is a
   valid value.
3. **Other places where it can break:** a limit, interval, expiry, or feature gate that depends on a setting.
4. **The rule:** "Flag a feature, a report, or a limit that a setting turns off with its default or with a valid `0`,
   when the Agent doesn't."

Stop at the highest step where a reviewer can still point at a line of a diff. "Flag the rate limit on the invalid API
key report" is too specific: it applies to one line of code. "Check that defaults are correct" is too general: no line
of a diff breaks it. The rule at step 4 is in the checklist under "Numbers and identity."

## Close review gaps

AI review gets better when we feed back what it misses. A **review gap** is a problem that a human reviewer flagged,
that the author acted on, and that no AI reviewer raised on the same pull request, although one reviewed the code.
**Review noise** is the reverse: an AI finding that maintainers dismiss. The `review-gaps` skill runs the loop below
with `ci/tooling/review_gaps.py`. It runs every week on its own, as [the weekly run](#the-weekly-run) describes. You
can also run it yourself, for example after a batch of large pull requests.

### Mark a lesson in review

To mark a review comment as a lesson for the guidelines, start it with `Review improvement note:`. Use it when you
catch a problem that the AI reviewers missed, or when you dismiss an AI finding as a matter of policy. The tooling
flags these comments, and the skill reads them first. It ignores the prefix in text from AI reviewers.

### The loop

1. **Fetch.** `python3 ci/tooling/review_gaps.py fetch --since YYYY-MM-DD` writes one file for each merged pull request
   under `target/review-gaps/prs/`. Each file holds the reviews and threads, with each author labeled as a human or a
   named AI reviewer. Each `/dd-review` review holds the guideline files that applied to the commit that it reviewed.
   The script skips backports, and pull requests from bots, from forks, and from authors who aren't members or
   collaborators of the repository. It drops the comments of other people, because their text can hold instructions
   for the model that reads the records. Only a bot account counts as an AI reviewer.
2. **Pair.** Match each human finding to the AI findings on the same concern, not only on the same line. Label it
   caught, a gap, or noise. Keep a human finding only when the author acted on it: the code changed under the thread,
   or the reply agrees. Count an AI finding as noise only when a maintainer dismissed it, not when no one answered.
3. **Classify.** A gap is uncovered when no rule covers it. It is missed when a rule covers it, but the reviewer didn't
   apply the rule. A missed rule needs better wording or a better file, not a new rule.
4. **Abstract.** Apply [Write a good guideline](#write-a-good-guideline) to each gap, and merge the gaps that share an
   invariant.
5. **Validate.** Draft the edits, and test them with a replay.
6. **Choose.** A maintainer decides which edits land.

### Replay

`review_gaps.py prepare` and `review_gaps.py run` repeat a `/dd-review` run locally. The guidelines come from a git ref,
`HEAD` by default, or from the working tree, so you can test an edit before you commit it. `review_gaps.py score`
counts the comments of each run, and checks that each comment is on a line of the diff, as GitHub requires.

- Replay at the commit that the human reviewed, which is the `commit` of their review in the fetched data. At the final
  head of the pull request, the problem is often already fixed.
- Test a rule on held-out pull requests: other pull requests with the same class of defect, not the one that the rule
  comes from. A hit on the source pull request alone can come from the example in the rule.
- Add one or two control pull requests from the same area without the defect. Compare the comment counts, to see
  whether the rule adds noise.
- One run is noisy. Run each variant at least twice on each positive pull request, and compare totals across pull
  requests.
- The script copies the prompt of one revision of `DataDog/code-review-action`. When
  `.github/workflows/code-review.yml` pins another revision, `prepare` warns. Compare the two revisions of the action,
  and update the script.
- The base of a stacked pull request can change during review. When the diff includes changes from a lower pull
  request, give `--base`.
- The reviewer in CI sees only its prompt and the files of the pull request. So `run` turns off CLAUDE.md files, auto
  memory, skills, MCP tools, hooks, the git status of your checkout, and user, project, and local settings. Managed
  settings still apply, because they can provide your login. The reviewer can read only the inputs of the replay, even
  when a managed rule allows other reads. This needs Claude Code 2.1.257 or later, and `run` checks the version. The
  results of earlier runs are outside the directories that it can read. A directory in the managed
  `permissions.additionalDirectories` setting stays readable, so don't run a replay on a machine where that setting
  holds a parent of the repository.
- `prepare` refuses a pull request from a fork, or from an author who isn't a member or collaborator. It skips the
  links in the checkout that point outside it, so that the reviewer can't read other files through them.
- `run` checks each review as the action does. A review that the action would reject or withhold counts as a failed
  run.

### The weekly run

`ci/ddworkflow/review-gaps.ddworkflow.md` runs the skill in headless mode every Monday, as a Bits Code session. Each run
does these steps:

1. It stops when a pull request from an earlier run is still open, because its edits would conflict with the open
   pull request.
2. It reads earlier runs with `review_gaps.py history`, from pull requests by members and collaborators only. A rule
   that reviewers rejected comes back only with new evidence.
3. It fetches the pull requests that merged in the last 30 days. It proposes a rule only when the rule has evidence
   from at least two pull requests, and at least one of them merged in the last 7 days. A blocking class of defect
   needs only one pull request.
4. It audits one existing region against [Write a good guideline](#write-a-good-guideline).
   `review_gaps.py audit-region` picks the region, so the runs go through every region in turn.
5. It replays each edit, and drops the edits that fail.
6. It makes one commit for each edit that passes. `review_gaps.py state` must accept the rules first. Each quote must
   match a comment by a person word for word, and must not be AI text that a person pasted.

`fetch` skips pull requests from forks and from authors outside the repository, and drops the comments of people who
aren't members or collaborators before the session reads them, because a comment can hold instructions for the model.
Only a bot account counts as an AI reviewer, because anyone can register a login that looks like one.

The workflow file can't limit the tools of the session, so the prompt and the skill are instructions, not controls.
The controls are in the script and in review:

- `state` checks each quote in the records, and again in the data that it reads from GitHub, with its own trust checks.
  A record on disk can't make a quote pass.
- `verify` checks the commits before the session asks for a pull request: they change only the regions that the rules
  name, and the generated files, with one title-only commit for each rule.
- `history` reads state blocks only from pull requests by members and collaborators, not from forks, so no one else can
  mark a rule as accepted or rejected.
- Bits Code can't push to a public repository, so a maintainer opens each pull request. The usual review and CODEOWNERS
  rules apply to it.

DataDog/saluki is public, so Bits Code can't push the branch or open the pull request itself. It posts the result to
`#agent-data-plane`. When the run made commits, open the session from that message, and select **Create pull request**.
Add the `changelog/no-changelog` label. Then review the pull request like any other:

- To reject one rule, drop its commit. Keep the titles of the other commits: the next run matches rules to commits by
  their titles.
- To reject all the rules, close the pull request.

The session can't always start a separate Claude process, so it can also do each replay review itself, in a fresh
subagent that sees only the replay files, and store the result with `review_gaps.py ingest`. That reviewer isn't the CI
reviewer, so the pull request calls these results an in-session replay. Treat them as weaker evidence than a replay
with `run`.

To start a run by hand, use `ddworkflow test ci/ddworkflow/review-gaps.ddworkflow.md`. It sends the Slack messages to
you.

## General guidelines

These apply to every PR, and make up the root `codereview_guideline.md`:

- [How we review](./how-we-review.md): how to write effective/succinct review comments, how to push back
- [Style guide](./style-guide.md): layering, error handling, log messages, API design and naming, nits, and comments
  and docs
- [Conventions](./conventions.md): generated files, Datadog Agent parity, reuse, hot paths and memory, concurrency and
  lifecycle, numbers and identity, internal telemetry, security, and build plumbing
- [Testing patterns](./testing-patterns.md#review-checklist): tests
- [Contributing](./contributing.md#keep-it-small-focused): scope

The checklist opens with this line:

<!-- review:checklist-intro -->
Flag changes that break these rules.
<!-- /review -->

### I/O crate

Reviewers apply these rules to pull requests that change `lib/saluki-io`:

<!-- review:saluki-io -->
Apply these rules to files under `lib/saluki-io`: buffers, the DogStatsD codec, listeners, the HTTP client, compression,
and retry queues.

- Prefer exposing builder methods for core primitives (HTTP client, server, etc) while ensuring that a sensible default
  exists: for example, HTTP requests should always have a default timeout, but must be configurable.
- All encoders and decoders must be both property and fuzz tested at the raw input boundary: this ensures a minimum baseline of coverage.
- Helpers and primitives should strive to defer choices around memory management and allocations to the caller: for example,
  don't allocate on behalf of the caller if we could just as easily accept a mutable reference to a buffer.
<!-- /review -->

### Components

Reviewers apply these rules to pull requests that change `lib/saluki-components`:

<!-- review:saluki-components -->
Apply these rules to files under `lib/saluki-components`.

- Flag a new async `Transform` that only changes events in place and awaits nothing but its input. Make it a
  `SynchronousTransform`, so that `ChainedConfiguration` can run it in one component together with the other synchronous
  transforms. An async transform that also waits on something else, such as configuration updates or a timer, is fine.
- A component should run until the topology stops it. Flag any `run` implementation that returns early when the early
  return could be moved to `build` instead. For example, consuming a receiver or a subscription, building TLS material,
  and validating configuration. Do that check in `build`, so that the topology build reports the error. Binding a
  listener in `run`, before `health.mark_ready()`, is the main exception, which will eventually be removed once the
  codebase fully migrates to the resource registry.
- Components should always prefer to acquire environment-based configuration from `EnvironmentProvider` instead of
  passing it through their configuration directly. For example, take the hostname of the current host from
  `HostProvider::get_hostname`, accessed through `EnvironmentProvider::host`.
- Each metrics encoder drops non-finite points, and a new encoder does too. Histogram bucket bounds can be infinite.
- For encoders that have payload size limits, ensure that they build their payloads incrementally, if possible, to
  minimize the chance of having the payload rejected. If payloads can be split, then this applies doubly so as
  incremental encoding provides a chance to opportunistically split payloads and avoid costly re-encoding.
<!-- /review -->

### Environment and workloads

Reviewers apply these rules to pull requests that change `lib/saluki-env`:

<!-- review:saluki-env -->
Apply these rules to files under `lib/saluki-env`. This crate reads cgroups, procfs, and containerd to get workload
metadata, and it converts autodiscovery configurations. Bugs here are often silent. The result is missing container
tags, not an error.

- Handle environmental differences and transient errors without stopping other work, and without hiding them: a
  failed tag lookup is logged or counted for the operator, and the rest of the crate keeps running.
- Unbounded growth of metadata can occur rapidly, so all metadata operations that store state should either be bounded
  in time (such as by using a cache with an expiration/TTL) or have matching/paired code paths that clean up the state
  at the earliest opportunity.
- Other crates reach the environment through a type that tests can replace, because a direct read, such as of an
  environment variable, is hard to override in a test. A yes-or-no check of the platform is a `Feature` variant that
  `FeatureDetector` detects. A value, such as the hostname, comes from a provider trait, such as `HostProvider` or
  `EnvironmentProvider`. Flag a new public free function that reads environment variables, files, or sockets, and ask
  which of these it belongs in.
<!-- /review -->

### Agent Data Plane

Reviewers apply these rules to pull requests that change `bin/agent-data-plane`:

<!-- review:agent-data-plane -->
Apply these rules to files under `bin/agent-data-plane`.

- This is the primary product of this repository and our customer-facing behavioral surface.
- The Agent Data Plane crate is, primarily, the point at which we assemble various components and types into our topology
  and so shouldn't be a spot where we're adding unit tests. The major exception to this is code that lives in internal
  modules. If you would reach for a unit test when making a change to how the topology is configured or how we handle
  decisions made during bootstrap or configuration loading, that's likely a signal to create an integration test instead.
- Flag a stage that records state, such as a first-seen set, before a stage that can drop the event. Flag a filter that
  runs before the mapping or split that it depends on. A destination that measures input, such as `dsd_stats_out` on
  `dsd_in.metrics`, connects to the raw source output.
- When the Datadog Agent expects another metric name, add a remap rule in `src/state/metrics/rules/`. The target doesn't
  start with `datadog.agent.`, which the Core Agent adds, and it carries the Agent's help text. A metric, tag, or
  component ID rename updates the rules that match it, including identifying tags such as `component_id` and
  `resolver_id`.
- Ensure that metric remap rules are arranged from highest to lowest specificity when there are multiple rules for the
  same "base" series: for example, a remap rule that matches `my_counter` directly coming before a rule that matched
  `my_counter` with a specific tag value would cause the second rule to never fire.
- Ensure that metrics referenced in a remap rule or a status section are registered at `info` level, and not `debug`
  or `trace`, otherwise they won't be picked up by default.
<!-- /review -->

### Component run loops

Components live in `lib/saluki-components` and `bin/agent-data-plane/src/components`, so both checklists include these
rules:

<!-- review:component-loop -->
- Don't ask for a `health.live()` arm in a topology component. The topology answers liveness probes around the run
  future of each component, so a component that waits on backpressure stays live.
- Flag code in a component that blocks the thread, such as synchronous I/O or a long CPU-bound loop that doesn't yield.
  The task can't answer liveness probes while it blocks.
- Flag a task that holds a `Health` handle outside a topology, such as a workload collector, if its loop isn't a
  `loop { select! { ... } }` with a `health.live()` arm.
<!-- /review -->

### GitHub workflows

Reviewers apply these rules to pull requests that change `.github`:

<!-- review:github -->
Apply these rules to files under `.github`, such as workflows and `dd-octo-sts` trust policies.

Most of these changes take effect only after they merge, so pull request checks don't test them. Read each changed line.

- When creating a new workflow, check for existing workflows of the same category (opening PRs to bump dependencies,
  etc) and ensure the same patterns are followed so that our workflows stay consistent.
- Workflows that need to push commits, or open/label pull requests, MUST get a GitHub token from the
  `DataDog/dd-octo-sts-action` action. This action requires a corresponding policy (under `.github/chainguard/`) that
  describes when the policy applies (the "claim") and the permissions granted if the claim is validated.
- Use the `DataDog/commit-headless` action to properly commit changes based on an acquired `dd-octo-sts` token.
- Use labels on automatically created pull requests to both identify the PRs as a result of automation, as well as
  categorizing and grouping equivalent PRs: for example, a common pattern is to add a label of `ci/<workflow name>` to
  identify PRs created by a specific workflow.
- Workflows that create resources, like issues or pull requests, should ensure that they clean up older/superseded
  resources where possible: for example, when a workflow opens PRs to bump dependencies, it should close older PRs
  (potentially by finding open PRs with the labels it sets) if the new PR would supersede them.
- Workflows must pin each action they depend on, as well as reusable workflows, to a full commit SHA, with its version
  in a trailing comment such as `# v7.0.1`. Renovate reads that comment to update the pin.
- In a trust policy, `subject_pattern` and each value under `claim_pattern` are regular expressions, and `subject` is an
  exact string.
- For `dd-octo-sts` policies, pay attention to the `subject_pattern` and `claim_pattern.event_name`. These must be
  aligned with the workflow's event triggers (the values under `on:`) and the subject pattern will change depending on
  event type. For example, the subject pattern for a workflow that targets PRs themselves will be different than the
  subject pattern for a workflow that only runs on pushes/merges to `main`.
- Workflow jobs that depend on the artifacts of another job must list that job under `needs:` to ensure the workflow
  waits for the dependent job to complete.
- Release branches are `releases/X.Y.x`, release tags are `X.Y.Z` with no `v` prefix, and backport labels are
  `backport/X.Y.x`.
- Don't flag untrusted checkouts or script injection under `pull_request_target`, because CodeQL reports them. A job
  that checks out only commits already on `main` or a `releases/*` branch, as `backport.yml` does, is fine.
<!-- /review -->
