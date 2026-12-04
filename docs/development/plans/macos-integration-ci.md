# macOS integration CI speed-up plan

This file tracks the effort to make the macOS integration jobs, `test-integration-macos-arm64` and
`test-integration-macos-amd64` (`.gitlab/e2e.yml`), finish in under 6–7 minutes, consistently. Today they take 15–22
minutes and are the long pole of the pipeline.

Related work: [#3473](https://github.com/DataDog/saluki/pull/3473) runs a subset of the macOS cases on development and
merge queue pushes. It shortens the test phase on its own, and it combines with the host slots below.

The last pull request of the effort deletes this file and moves anything of lasting value into
`docs/development/panoramic.md` and `docs/development/testing.md`.

## Baseline

Measured on 2026-12-01 over the 40 most recent traces per arch. The duration percentiles also agree with the GitLab API
data for more than 2,600 arm64 runs and 1,900 amd64 runs since 2026-11-10. Reference jobs: arm64 2312980475 and
2314583606, amd64 2312980477.

| Phase | arm64 p50 / p90 | amd64 p50 / p90 |
|---|---|---|
| Queue | 0s / 1s | 27–54 min / 98–119 min |
| Tart VM prepare + sources | 36s / 46s | – |
| Toolchain, cargo-binstall, cargo-auditable (built from source in CI) | 25s / 48s | ~0 / 21s |
| Builds (panoramic, then ADP, then intake + millstone) | 8m13s / 13m26s | 11m12s / 11m53s |
| Provision the Agent DMG | 15s / 18s | 0s / 35s |
| Panoramic run (strictly serial) | 7m17s / 7m43s | 8m34s / 8m49s |
| Total | 17.1 min / 22.3 min | 19.9 min / 21.2 min |

## Root causes

1. **The tests run one at a time.**
   - Panoramic gives host-process cases a single permit (`host: Semaphore::new(1)` in
     `bin/correctness/panoramic/src/runner.rs`).
   - The permit exists because every macOS case shares the state root `/tmp/panoramic` (`core/backend.rs`) and a fixed
     set of ports. Some ports come from endpoints in `participants/agent_adp.rs` and `participants/datadog_intake.rs`.
     Six are literals in `participants/datadog_agent.rs` `DEFAULT_ENV`.
   - The 40 macOS cases add up to 464s on arm64 and 511s on amd64. About 70% of that time is idle 10s stability
     windows, so the cases can run in parallel well.
2. **The builds are cold and sequential, and their link tails are long.**
   - About half of each cargo step comes after its last `Compiling` line, mostly thin LTO and linking.
   - `build-panoramic` uses `--package panoramic`, so it resolves different features from the workspace-wide `--bin`
     builds. With cargo-auditable's workspace wrapper, the ADP step therefore compiles about 79 crates a second time.
   - `APP_GIT_HASH` and `APP_BUILD_TIME` rerun `lib/saluki-metadata/build.rs` on every commit. That invalidates 7
     heavy crates.
3. **arm64 run times have two peaks because the VMs share hosts.**
   - Two Tart VMs share one mac2.metal host, and each VM runs 4 cargo jobs.
   - When the other VM compiles saluki, our build time goes from a p50 of 7.8 min to 12.9 min.
   - The other VM is often `unit-tests-macos-arm64`. It compiles cargo-nextest from source for about 3.5 min, because
     CI sets `CARGO_BINSTALL_STRATEGIES=compile`.
4. **amd64 doesn't reuse its builds.** The 5 bare-metal hosts are persistent, but git clean deletes `target/` at the
   start of every job.
5. **Retries are expensive.** `retry: 2` retries every failure. In one week that included:
   - 51 amd64 `dogstatsd-replay-unix` failures;
   - 14 arm64 failures downloading cargo-binstall from GitHub;
   - configuration errors that fail every time, retried twice.

## Decisions

- **Build topology:** build the harness (panoramic, datadog-intake, millstone) in a parallel job, and cache it by a hash
  of its inputs. ADP builds in the test job.
- **ADP profile:** always test the shipped ADP profile. ADP keeps `--profile $BUILD_PROFILE` and cargo-auditable.
- **Compile cache:** none on the macOS jobs. PR 1's timings showed that each build ends with about 2 minutes on one
  core, in the thin LTO and the link of the binary, which a compile cache can't shorten. buildcache could save at most
  about a minute of the ADP build, for an S3 credentials check, a build of buildcache on the VM and CMake and Ninja on
  the image.
- **Intel unit tests:** `unit-tests-macos-amd64` stays pre-merge. Queueing on the Intel pool at the pipeline level is
  out of scope.
- **Stability windows:** shorten them in cases that aren't about lasting behavior.
- **Tag pipelines:** they build optimized-release (fat LTO), so they don't have to meet the 6–7 minute target.
- **Parallel tests:** use a slot pool inside the panoramic runner, not several panoramic processes.

## Pull requests

The effort lands as four stacked pull requests. Each one ticks its box and adds its measured result to
[Results](#results) in the same commit.

- [x] **1. Measurement and cheap fixes.**
  - Split the macOS job script into one `make` call per step, so the log timestamps show the duration of each step.
    The Tart runner doesn't emit `FF_SCRIPT_SECTIONS` sections, so the job doesn't turn them on. Build with
    `cargo --timings` and keep the reports as artifacts. Log the runner's CPU count and memory.
  - Ignore `integration-logs/`, so the harness build doesn't count the job's log directory as a dirty checkout.
  - Retry the cargo-binstall download.
  - Build the harness (panoramic, datadog-intake, millstone) in one invocation with `--bin`, using the same cargo
    subcommand as the ADP build (`make build-integration-harness-host`).
  - Provision the Agent in the background while the builds run.
  - Expected saving: 1–1.5 min.
- [x] **2. Parallel host slots in panoramic.**
  - The harness owns every port: the six literal `DEFAULT_ENV` ports become endpoints, and macOS gets endpoints for the
    Agent's relocated OTLP receiver (4319/4320).
  - Each host case is planned for a host slot. Slot k gets `/tmp/panoramic-k` and +10·k on every host port. Slot 0
    keeps today's behavior.
  - The runner runs host cases in slots (`run --host-slots`). Before the first case, a check fails if two slots would
    hold the same address.
  - The macOS Agent gets its own `log_file` and `confd_path`, and reclaim stops host processes in parallel.
  - CI runs 4 slots on arm64. A temporary sampler records the runner's listeners, to check the first runs for
    listeners that panoramic doesn't declare.
  - Expected saving: about 5 min per job.
- [x] **3. Shorter cases.**
  - Shorten stability windows from 10s to 5s where the case isn't about lasting behavior and a readiness step comes
    before the window. Cases that check the configuration stream keep 10s, because the stream retries every 5s.
  - Fix the `dogstatsd-replay-unix` stats race: the replay starts only after ADP logs that the statistics window is
    open.
  - Check the `adp-config-otlp` keys against one configuration snapshot.
  - ADP retries its first IPC connect with exponential backoff.
- [x] **4. Build caches.**
  - Panoramic reads its revision at run time, so a cached binary reports the right revision.
  - `build-macos-harness-arm64` builds the harness when the cache doesn't have it, keyed by a hash of its inputs and
    stored in the GitLab generic package registry. The arm64 test job builds only ADP and takes the harness from the
    cache.
  - Build metadata moves into the binary crate, so the shared crates stop rebuilding on every commit.
  - The amd64 job keeps its target directory between jobs, with a size cap.
  - The jobs retry only infrastructure failures. A failed download exits with 75, which is retried.

## Follow-ups

- Turn on host slots on amd64, after a check of `dogstatsd-replay-unix` there.
- Remove the listener sampler once the first runs with host slots show no undeclared listeners.
- Lower the job timeouts once the new p99 is known.
- Confirm that `CI_JOB_TOKEN` can upload to the generic package registry with the `JOB-TOKEN` header. The registry is
  enabled. The first run sent the token as a basic-auth password, and the registry answered 401.
- Ask CI-platform to:
  - bake the toolchain, cargo-binstall, cargo-auditable and cargo-nextest into the Tart image;
  - place saluki's compile jobs one VM per host, or use larger VMs.

## Expected outcome

| After | arm64 p50 | amd64 p50 (main and tags) |
|---|---|---|
| Baseline | 17 min | 20 min |
| PR 1 | ~15.5 min | ~19 min |
| PR 2 | ~10.5 min | ~13.5 min |
| PR 3 | ~10 min | ~12.5 min |
| PR 4 | ~7–7.5 min (p90 ~9) | ~6–7.5 min |
| Follow-ups | ~6.5–7 min (p90 ~8) | ~6–7 min |

## Results

| Pull request | arm64 p50 / p90 | amd64 p50 / p90 | Notes |
|---|---|---|---|
| Baseline | 17.1 / 22.3 min | 19.9 / 21.2 min | Jobs 2312980475, 2314583606, 2312980477 |
| 1 | 16.6, 17.6 min (2 runs) | Not run (main only) | Jobs 2320769188 (harness 4m45s, ADP 2m45s, run 7m40s) and 2316713016 (a slow VM). Each build ends with about 2 min on one core |
