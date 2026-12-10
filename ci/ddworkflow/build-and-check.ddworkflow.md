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

Run these commands from the repository root, one at a time, in this order. They share Cargo's build lock,
so running them together is slower. Run every command, even if an earlier one failed:

1. `make build-adp`
2. `make -k check-all`
3. `make -k test-all`

`-k` keeps `make` going after a failed prerequisite, so one failure doesn't hide others.

These commands are slow: `make -k check-all` and `make -k test-all` can each take more than 30 minutes. Run
each one in the background, and write its output and its exit status from the same background job:

    (make -k check-all; echo "exit=$?") < /dev/null > /tmp/check-all.log 2>&1 &

Then wait in long steps, not frequent checks. For example, this waits up to 9 minutes:

    timeout 540 sh -c 'until grep -q "^exit=" /tmp/check-all.log; do sleep 30; done'

Repeat the wait until the `exit=` line appears. Don't finish until all three commands have exited.

Capture the real exit status of each command. For each failure, find the failed `make` target and its
first error. Say whether the cause is the sandbox (a missing tool, network access, permissions) or
the code (a compile error, a lint, a failed test), and quote the evidence.

Finish with the commit SHA, a table of each command with its exit status, and the first error of each
failed target.
