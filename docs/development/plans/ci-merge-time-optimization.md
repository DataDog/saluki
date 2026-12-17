# Saluki CI Merge-Time Optimization Plan

This plan tracks the multi-PR effort to cut Saluki's end-to-end PR merge time (PR pipeline + Merge Queue pipeline) from ~58m median / ~70m p90 down to ~35–40m median / ~42–44m p90 (and Merge Queue alone from ~24m median / ~33m p90 down to ~10–12m median / ~14m p90), while keeping SMP quality gates required on production `optimized-release` builds.

## Baseline (Measured 2026-12-17)

Data aggregated from **46 recent GitLab pipelines** (`DataDog/saluki`: 25 PRs, 12 Merge Queue `mq-working-branch-*`, 9 `main`, plus 93 correctness child jobs) and **60 GitHub Actions PR workflow runs**.

GitHub `main` branch rulesets require only `devflow/mergegate` and `dd-gitlab/required-checks` (`.gitlab/required-checks.yml`). GitHub Actions PR workflows all finish in `< 2m30s` and are never on the critical path.

| Pipeline | Sample | Median | Mean | p90 | #1 Bottleneck (last `required-checks` dep) |
|---|---:|---:|---:|---:|---|
| **PR / dev branch** | 25 | **34m00s** | 34m27s | **37m24s** | `run-benchmarks-adp` (**84%**), `test-integration-windows-amd64` (**16%**) |
| **Merge Queue (`mq-working-branch-*`)** | 12 | **24m23s** | 25m56s | **33m03s** | `test-integration-macos-arm64` (**50%**), `check-features-linux-arm64` (**25%**), `test-integration-windows-amd64` (**25%**) |
| **`main` branch** | 9 | **24m40s** | 26m17s | **35m16s** | `test-integration-macos-arm64` (44%), `test-integration-windows-amd64` (33%), `check-features-linux-arm64` (22%) |
| **Combined CI wait to merge (PR + MQ)** | — | **~58m23s** | ~60m23s | **~70m27s** | — |

### Critical-Path Walls

Gains stack only as each wall drops below the next:

1. **Wall 1 — PR only (~33m27s med / 35m51s p90):** SMP benchmark chain (`build-adp-comparison-image` → `run-benchmarks-adp`). Already skipped on MQ.
2. **Wall 2 — PR & MQ (~20–22m med / 26–33m p90):** Three co-bottlenecks finishing together:
   - `test-integration-macos-arm64` (22m12s PR / 22m05s MQ med, 25m35s–27m08s p90)
   - `test-integration-windows-amd64` (19m59s PR / 16m20s MQ med, **32m38s p90**)
   - `check-features-linux-arm64` (19m57s PR / 20m04s MQ med, 21m40s p90)
3. **Wall 3 — PR & MQ (~16–19m med / 19–21m p90):** Linux E2E & correctness chain (`calculate-build-metadata` → `build-adp-image-*` → `build-adp-image` → `build-bundled-agent-adp-image` → `test-integration-linux-arm64` & `generate-correctness-pipeline` → `run-correctness-tests`).

---

## Prioritized Optimization Backlog

### Tier 0 — Immediate Quick Wins

- [ ] **P0.1 — Align Windows runner pool & build image to eliminate cold pulls** (`.gitlab/windows.yml`)
  - **Root cause (verified 2026-12-17):** `.gitlab/windows.yml` uses `tags: ["windows-v2:2025"]` while pulling `windows_ltsc2022_x64:v116983866-e2293bec`. In `DataDog/datadog-agent` (`.gitlab/deploy/conditions.yml`), `windows-v2:2025` pairs with `windows_ltsc2025_x64` and `windows-v2:2022` pairs with `windows_ltsc2022_x64`. As a result, ~40% of Saluki Windows jobs miss local host cache (`10.5–12.8m` cold pull, spiking `test-integration-windows-amd64` to 32–35m and `unit-tests-windows-amd64` to 22m), and simply bumping the `ltsc2022` tag on `windows-v2:2025` still misses.
  - **Fix:** Investigate switching `.windows-amd64-test-job` to `tags: ["windows-v2:2022"]` + current `CI_IMAGE_WIN_LTSC2022_X64` (or `windows_ltsc2025_x64` on `windows-v2:2025` if compatible with the `ltsc2022` Agent test image) and confirm pre-cache hits with `#ci-infra`.
  - **Expected gain:** **-10 to -13m** on cold Windows runs; **-7 to -9m on MQ p90**.
- [ ] **P0.2 — Eliminate Docker Hub `403` retry storms** (`.datadog-agent-version.json`, `.gitlab/e2e.yml`, `ci/tooling/build-smp-images.sh`)
  - **Root cause:** Anonymous pulls of `docker.io/datadog/agent-dev@sha256:...` fail with `403 Forbidden` from `auth.docker.io/token`, driving 20% retries on `build-adp-comparison-image` (often after 14m of building), 8% on `build-adp-baseline-image`, and 12% on `build-bundled-agent-adp-image`. Tracked in `docs/development/ci-images.md` ("Known gaps").
  - **Fix:** Pull `datadog/agent-dev` through `registry.ddbuild.io` mirror or authenticated Docker Hub credentials.
  - **Expected gain:** Eliminates **2–15m** retry penalties on ~20–30% of PRs; **-3.5m** on `build-adp-comparison-image` p90.
- [x] **P0.3 — Optimize & shard `check-features`** (`Makefile`, `.gitlab/test.yml`, `.gitlab/required-checks.yml`)
  - **Root cause:** Runs 84 sequential `cargo check --tests` commands in one `arm64` job (**20m04s** med). Eight crates have empty `default = []`, so `--feature-powerset` runs every permutation twice (e.g., `saluki-components` 5m34s, `agent-data-plane` 4m45s). Same job is **6m24s faster on `amd64`** (13m38s vs 20m02s).
  - **Fix:** Skip empty `default` features in `cargo hack --feature-powerset`, run the required dev/MQ check on `amd64` (keeping `arm64` on `main`/release via `.skip-on-development-push`), and shard across 3 parallel jobs (`saluki-components`, `agent-data-plane`, remaining crates).
  - **Expected gain:** Job **20m04s → ~2–4m (-16 to -18m)** on both PR and MQ; removes `check-features` as an MQ bottleneck (25% of MQs).
- [ ] **P0.4 — Delete `calculate-build-metadata`** (`.gitlab/build.yml`, `Makefile`)
  - **Root cause:** Spawns a full container + git checkout (**47s med / 1m15s p90**) only to echo `$CI_COMMIT_SHA` and `$CI_PIPELINE_CREATED_AT`, blocking all 4 `build-adp-image-*` jobs.
  - **Fix:** Remove the job and pass `$CI_COMMIT_SHA` directly in `.build-adp-definition`.
  - **Expected gain:** **-50s to -1m15s** directly off Wall 3 on every PR, MQ, and `main` pipeline.

### Tier 1 — Speed Up Wall 1 (PR Pipeline SMP Benchmarks)

`run-benchmarks-adp` remains required on PRs as a quality gate, and SMP + binary-size analysis remain on `optimized-release` so they measure the exact build profile shipped to customers (see [Decisions & Constraints](#decisions--constraints)).

- [ ] **P1.1 — Move SMP `optimized-release` builds to high single-core frequency runners** (`.gitlab/benchmark.yml`)
  - **Root cause:** `SMP_BUILD_PROFILE=optimized-release` (`lto = "fat"`, `codegen-units = 1`, `debug = true`) spends **8m25s** in the single-threaded fat-LTO link of `agent-data-plane` despite 99.9% `buildcache` hits (total job **13m25s med / 17m00s p90**).
  - **Fix:** Request access to higher single-core frequency CI runners (e.g., `m8azn` instance types) for `build-adp-comparison-image` and `build-adp-baseline-image` to accelerate straight-line LTO/linking performance without altering `optimized-release`.
  - **Expected gain:** **-3 to -5m** on `build-adp-comparison-image` (and PR critical path) depending on runner single-core speedup.
- [ ] **P1.2 — Evaluate reusing `build-adp-image-amd64` for the SMP comparison side** (`.gitlab/benchmark.yml`, `.gitlab/build.yml`)
  - **Root cause:** Every PR currently compiles `agent-data-plane` for `amd64` twice (`build-adp-image-amd64` in `release` and `build-adp-comparison-image` in `optimized-release`).
  - **Fix:** Evaluate consolidating the comparison image with `build-adp-image-amd64` to shrink total pipeline jobs and DinD compute (accounting for the current profile split: `build-adp-image-amd64` uses `release` with debug assertions for correctness/integration tests, while SMP/binary-size requires `optimized-release`).
  - **Expected gain:** Eliminates a duplicate `amd64` ADP build job per PR (~187h/14d compute savings).
- [ ] **P1.3 — Pre-warm `main` SMP baseline images & trim SMP runtime** (`.gitlab/benchmark.yml`, `test/smp/regression/adp/quality-gates/config.yaml`)
  - **Root cause:** `build-adp-baseline-image` spikes to **13m56s p90** on fresh `main` commits; `run-benchmarks-adp` spends 1m47s pod startup, 11s S3 `smp` download, ~13m on 20 replicates + `ddprof_replicas: 2`, and 69s `job sync`.
  - **Fix:** Build & push keyed baseline images on `main` pushes; bake `smp` CLI into `SALUKI_SMP_CI_IMAGE`; review `ddprof_replicas` on PR quality gates.
  - **Expected gain:** Baseline p90 **14m → 2m**; SMP run **-1 to -3m**.

### Tier 2 — Knock Down Wall 2 (macOS & Windows Integration — PR & MQ)

- [ ] **P2.1 — Unify macOS & Windows integration builds with fast dev profile + skip `cargo-auditable` on dev runs** (`Makefile`, `.gitlab/e2e.yml`, `ci/tooling/windows-integration-tests.ps1`)
  - **Root cause:** Both `test-integration-macos-arm64` (**11m31s** compile out of 22m05s) and warm `test-integration-windows-amd64` (**9m21s** compile out of 15–20m) run **3 serial `cargo build --profile release`** calls (`panoramic` [+ `courier`], `agent-data-plane`, `datadog-intake` + `millstone`) with `lto = "thin"` + full DWARF `debug = true` and zero compiler cache, serializing 3 separate LTO links (6m23s of serial LTO tail on macOS!).
  - **Fix:** On dev/PR/MQ (`BUILD_PROFILE=release`, leaving tagged `optimized-release` untouched), compile all binaries in **one unified `cargo build --profile release`** with `CARGO_PROFILE_RELEASE_LTO=false`, `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`, and `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16` (preserving `opt-level = 3`, `debug-assertions = true`, `overflow-checks = true`, backtraces, and `target/release/` paths). Skip `cargo-auditable` on dev macOS integration builds.
  - **Expected gain:** macOS **-5 to -7m** (22m → ~15–16m); Windows warm **-4 to -5m** (16–20m → ~11–13m).
- [ ] **P2.2 — Enable S3 `buildcache`/`sccache` and pre-bake tools on macOS Tart VM & Windows** (`tart-vm:saluki-sonoma-latest`, `.gitlab/e2e.yml`, `.gitlab/windows.yml`, `Makefile`)
  - **Root cause:** Neither macOS nor Windows uses S3 compiler caching (`dd-saluki-build-cache-us1-ddbuild-io`); `unit-tests-macos-arm64` spends **3m09s** compiling `cargo-nextest@0.9.152` from source on every run because `Makefile:66` overrides `CARGO_BINSTALL_STRATEGIES = compile` in CI and the Tart image lacks `cargo-nextest`.
  - **Fix:** Bake `cargo-nextest`, `cargo-binstall`, `buildcache`, and the pinned macOS Agent DMG into `tart-vm:saluki-sonoma-latest`; wire S3 `buildcache`/`sccache` on macOS and Windows runners.
  - **Expected gain:** macOS integration another **-3 to -4m**; `unit-tests-macos-arm64` **12.7m → ~6m**; Windows integration another **-2 to -3m**.
- [ ] **P2.3 — Parallelize macOS integration test execution** (`bin/correctness/panoramic/src/runner.rs`, `.gitlab/e2e.yml`)
  - **Root cause:** 40 macOS integration cases run strictly 1 at a time (**7m37s**) because `host: Semaphore::new(1)` serializes fixed host ports.
  - **Fix:** Allocate per-case ephemeral/shifted ports in `panoramic` host mode and raise `host` semaphore to `2–4` (or shard across `parallel: 2` Tart jobs if fleet capacity allows).
  - **Expected gain:** **-4 to -5m** on `test-integration-macos-arm64` (combined with P2.1 + P2.2: **22m → ~8–10m**).

### Tier 3 — Knock Down Wall 3 (Linux E2E & Correctness Chain)

- [ ] **P3.1 — Parallelize/shard `test-integration-linux-arm64`** (`.gitlab/e2e.yml`, `bin/correctness/panoramic/src/cli.rs`)
  - **Root cause:** Runs 72 cases in 1 job (**9m30s**, 8m03s in `panoramic run`) at default `-p 4` with no `KUBERNETES_CPU_REQUEST`.
  - **Fix:** Request adequate CPU + pass `-p 8` to `-p 12`, and/or shard via `parallel: 2–3`.
  - **Expected gain:** Runtime **9m30s → ~3.5–4.5m (-5 to -6m)**.
- [ ] **P3.2 — Decouple single-arch bundled images from multi-arch fan-in** (`.gitlab/build.yml`, `.gitlab/e2e.yml`)
  - **Root cause:** `test-integration-linux-arm64` waits for slower `build-adp-image-amd64` (5m13s vs 4m12s) + `build-adp-image` manifest (37s) + multi-arch `build-bundled-agent-adp-image` (1m10s).
  - **Fix:** Build per-arch `bundled-agent-adp` directly off `build-adp-image-<arch>`.
  - **Expected gain:** **-2.5 to -3.5m** off Linux integration start time; **-1.5m** off correctness start time.
- [ ] **P3.3 — Decouple `generate-correctness-pipeline` & batch 93 correctness pods** (`.gitlab/e2e.yml`, `.gitlab/correctness-mixins.yml`)
  - **Root cause:** `generate-correctness-pipeline` waits 53s serially after image builds; `run-correctness-tests` schedules 93 separate 24-CPU pods (65–80s startup each = >100 pod-minutes wasted; 9 `kind` jobs each spend 2m01s creating a cluster for a 70s test).
  - **Fix:** Generate YAML at `t=0`; batch non-`kind` cases into ~8–12 sharded pods and share 1 `kind` cluster across 3–5 `kind` cases per pod.
  - **Expected gain:** **-1 to -2m** wall time + **~60–70%** reduction in Kubernetes cluster load.

### Tier 4 — Fleet Efficiency & Workflow Hygiene

- [ ] **P4.1 — Enable `buildcache` on remaining Linux Rust test/check/tool-build jobs** (`.gitlab/test.yml`, `.gitlab/e2e.yml`)
- [ ] **P4.2 — Skip unused `build-adp-image-fips*` on PRs & MQ** (`.gitlab/build.yml`) — *CI Visibility 14d: **410.5 compute-hours** & **353 errors** wasted in 14 days on FIPS images no PR/MQ job consumes.*
- [ ] **P4.3 — Mark Linux jobs `interruptible: true` & add docs-only `rules:changes` fast-path** (`.gitlab-ci.yml`)
- [ ] **P4.4 — Narrow bare `retry: 2` on DinD build jobs** (`.gitlab/build.yml`, `.gitlab/e2e.yml`, `.gitlab/benchmark.yml`) — *CI Visibility 14d: the top 8 erroring jobs are all DinD builds (**1,392 errors / 9.2–13.1% fail rate**), largely because bare `retry: 2` retries deterministic Rust compilation errors 3× in a row! Restrict to transient runner/infra failures (`runner_system_failure`, `stuck_or_timeout_failure`, `api_failure`, `scheduler_failure`, `job_execution_timeout`) once Docker Hub `403`s are fixed (P0.2) for 3× faster failure feedback.*

---

## 14-Day Datadog CI Visibility Validation (`pup --org prod`, 2026-12-03 – 2026-12-17)

Queried across **~1,600+ parent pipelines** and **130,000+ jobs** in the Datadog `prod` org:

- **Confirms top 3 single non-correctness compute & tail bottlenecks** (the exact 3 jobs targeted by PR #3952 and PR #3953):
  1. `check-features-linux-arm64`: **547.7h** (`n=1,626`, avg `20.0m`, p90 `21.6m`) — addressed in PR #3952 (`→ 7m38s`).
  2. `test-integration-macos-arm64`: **489.0h** (`n=1,296`, avg `20.0m`, p90 `24.4m`) — addressed in PR #3953 (`→ 14m49s`).
  3. `test-integration-windows-amd64`: **483.8h** (`n=1,306`, avg `19.8m`, p90 `32.2m`) — compile cut `-3m33s` in PR #3953; cold-pull alignment in P0.1.
- **`test-correctness-*` dominates total fleet cost:** **8,544.9 compute-hours** across **130,172 jobs** (`1,303` errors) in 14 days (~2× all other Saluki jobs combined, each requesting 24 CPUs / 24Gi RAM) — strongly reinforces P3.3 batching.
- **SMP PR gate signal-to-cost ratio:** `run-benchmarks-adp` failed only **4 of 1,243 runs (0.3%)** over 14 days while consuming **820 compute-hours** (`run-benchmarks-adp` 368.9h + `build-adp-comparison-image` 301.9h + `build-adp-baseline-image` 149.0h) and blocking 84% of PRs for +11–12m.
- **Queue-time bottlenecks (`@ci.queue_time`):**
  - Linux (`amd64`/`arm64`) (`< 3s` p95) and **`macos:tart` (`arm64`) (`0.5s` p90 / `0.7s` p95)**: effectively zero queueing — confirms fleet headroom for sharding both Linux and macOS (`P2.3`, `P3.1`).
  - Windows (`windows-v2:2025`): **`3.3m` p90 / `7.1m` p95** (compounds with cold image pulls).
  - Bare-metal `macos-amd64` (`main`/releases): **`24.9m` p90 / `31.1m` p95** (not on PR/MQ path).
- **Correctness tail & flake concentration (`kind` cases):** All 9 slowest `test-correctness-*` jobs (**7.3–7.6m p90**) and 6 of the top 10 failing correctness jobs (`1.7–3.5%` fail rate each; compound probability of >=1 failure across 9 independent `kind` boots is ~18–20%) are `dsd-origin-detection-*` `kind` cases — batching them onto 2 shared `kind` clusters (`P3.3`) improves both tail latency and merge reliability.
- **Additional reliability hotspots:**
  - `check-deny`: **109 errors (6.5% fail rate)** in 14d, driven by transient `HTTP 401` errors fetching GitHub git dependencies / crates index (`P4.5`).
  - Top Test Optimization failure hotspot: `airlock.host::tests::stop_signals_the_whole_group_and_kills_what_ignores_sigterm` (17 failures in 14d).

---

## Decisions & Constraints

- **`run-benchmarks-adp` stays required on PRs:** We keep it in `required-checks` as a quality gate rather than making it advisory.
- **SMP and binary-size analysis stay on `optimized-release`:** Both must measure the exact build profile shipped to customers, so we will not relax `SMP_BUILD_PROFILE` to thin LTO / `release` on PRs. PR-side speedups for Wall 1 therefore focus on faster single-core hardware (`m8azn`), eliminating Docker Hub `403` retries (`P0.2`), pre-warming `main` baselines, and trimming SMP job overhead (`P1.3`).

---

## Projected Merge-Time Roadmap

| Phase | PR Pipeline (med / p90) | MQ Pipeline (med / p90) | Total Merge Wait (PR + MQ) |
|---|---:|---:|---:|
| **Current Baseline** | **34m00s** / 37m24s | **24m23s** / 33m03s | **~58m** med / **~70m** p90 |
| **Phase 1: PR #1 (`check-features`) + PR #2 (unified fast Windows/macOS integration builds)** | ~33m / ~35m *(Wall 1 still gates PR)* | **~16–17m** / **~26–28m** *(Windows cold pull remains until P0.1)* | **~49–50m** med / **~61–63m** p90 |
| **Phase 2: + P0.1 (Windows runner/image) + P0.2 (Docker Hub mirror) + P1.1/P1.3 (`m8azn` + baseline pre-warm) + P2.2/P2.3** | **~25–28m** / ~29–31m | **~13–15m** / ~17m | **~38–43m** med / **~46–48m** p90 |
| **Phase 3: + Tier 3 & Tier 4** | **~24–27m** / ~28–30m *(SMP quality-gate floor)* | **~10–12m** / ~14m (**-55%**) | **~35–39m** med / **~42–44m** p90 (**-37%**) |

---

## Execution Status (PR Stack)

1. [x] **PR 1 (P0.3 + Plan):** Optimize `check-features` (skip empty `default`, `amd64` default on dev/MQ, 3-way parallel shard) + add `docs/development/plans/ci-merge-time-optimization.md` — Draft PR: https://github.com/DataDog/saluki/pull/3952 *(measured: `20m04s → 7m38s`, -62%)*
2. [x] **PR 2 (P2.1):** Unify Windows and macOS dev integration `cargo build` calls with fast non-LTO / `line-tables-only` release overrides — Draft PR: https://github.com/DataDog/saluki/pull/3953 *(measured: macOS `22m05s → 14m49s` [-7m16s], Windows compile `9m21s → 5m48s` [-3m33s])*
3. [ ] **PR 3 (P0.1):** Align `.gitlab/windows.yml` runner tag (`windows-v2:2022` vs `windows-v2:2025`) with pre-cached `WINBUILDIMAGE`.
4. [ ] **PR 4 (P0.4 + P3.1 + P3.2):** Remove `calculate-build-metadata`, parallelize `test-integration-linux-arm64`, decouple single-arch bundled images.
5. [ ] **PR 5 (P0.2):** Pull `datadog/agent-dev` via `registry.ddbuild.io` mirror to stop Docker Hub `403` retries.
6. [ ] **PR 6 (P1.1 / P1.2 / P1.3):** High single-core frequency runners (`m8azn`) for `optimized-release` builds, evaluate comparison image consolidation, pre-warm `main` baselines, and bake `smp` into `smp-ci`.
7. [ ] **PR 7+ (P2.2, P2.3, P3.3, Tier 4):** macOS/Windows S3 compiler caching + Tart image pre-baking, macOS host-mode parallelism, correctness pod batching, fleet hygiene. Delete this plan file in the final PR.
