---
name: Build and check
description: Build agent-data-plane and run the full lint and test suites, then report the results.
# No schedule: run it by hand with `ddworkflow test` or `ddworkflow run`.
repo: DataDog/saluki
branch: main
pull_request: none
model: claude-sonnet
team: agent-data-plane
notifications:
  slack:
    channel: "#agent-data-plane"
    on: [session_completed, session_failed]
---
Check that this repository builds, lints and tests cleanly in this sandbox. Don't change any files.

Run each command from the repository root. Run every command, even if an earlier one failed, and don't
join them with `&&`:

1. `make build-adp`
2. `make -k check-all`
3. `make -k test-all`

`-k` keeps `make` going after a failed prerequisite, so one failure doesn't hide others.

These commands are slow: `make -k check-all` and `make -k test-all` can each take more than 30 minutes. If a
command can outlast your tool's time limit, run it in the background. Write its output and its exit status from
the same background job, for example:

    (make -k check-all; echo "exit=$?") < /dev/null > /tmp/check-all.log 2>&1 &

Check the log until the `exit=` line appears. Don't finish until all three commands have exited.

Capture the real exit status of each command. For each failure, find the failed `make` target and its
first error. Say whether the cause is the sandbox (a missing tool, network access, permissions) or
the code (a compile error, a lint, a failed test), and quote the evidence.

Finish with the commit SHA, a table of each command with its exit status, and the first error of each
failed target.
