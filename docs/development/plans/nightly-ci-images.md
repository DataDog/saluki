# Nightly CI images plan

This document tracks moving every install from a remote source out of CI jobs and CI-time Docker builds and into
container images that a schedule rebuilds every night. Each pull request in the stack updates its own row in
[Stack](#stack). The last one moves [Rules for CI images](#rules-for-ci-images) into a new page,
`docs/development/ci-images.md`, and deletes this file.

Line references are against `2287fe00acf`.

## Goal

- CI jobs and the Docker builds that run in every pipeline don't fetch packages or tools from remote sources. That
  covers apt, pip, npm, rustup toolchain installs, `cargo install`, and curl downloads of tools.
- Only scheduled image builds fetch from remote sources. A schedule rebuilds every image each night. When a build
  fails, `:latest` stays on the last good image, and consumers never see the failure.
- Each image is checked inside itself, on each architecture that its consumers use, before it becomes `:latest`.

## Background

- Jobs install tools at job time. Examples:
  - fuzz:infra installs packages with apt, pip, and `cargo install` (`.gitlab/fuzz.yml:16-21`).
  - The release push jobs install `awscli` with apt (`.gitlab/release.yml:128,200,233`).
  - check-fmt, the miri jobs, and check-aix-cross install their pinned nightly toolchains. build-ci has only an
    unpinned nightly (`ci/images/scripts/install-rust.sh:26-27`).
  - Each Linux test job downloads `dd-sts` (`ci/tooling/upload-test-results.sh:76-83`).
- Builds in every pipeline run apt:
  - The public ADP image installs `ca-certificates`, because `mirror/ubuntu:24.04` doesn't ship them
    (`docker/scripts/agent-data-plane/app/00-install-ca-certs.sh`).
  - The correctness-tools builder runs apt and rustup (`docker/Dockerfile.correctness-tools:15-24`).
  - The SMP jobs build `smp-build` on demand whenever its content hash misses (`.gitlab/benchmark.yml:58-89`). The hash
    covers the build-ci index digest, which changes on every rebuild, so with nightly rebuilds it misses every day.
- The image schedule is weekly. Because `.gitlab-ci.yml` includes every `.gitlab/*.yml` file and most jobs have no
  `rules`, the schedule also runs the full test suite, against the old images. The `AGENT_NIGHTLY` schedule already
  runs that suite every night.
- Promotion has no check. On the schedule, promote runs right after generate. Generate has `allow_failure`, and a job
  that fails with `allow_failure` counts as passed for `needs`. So an image that was pushed but failed `ddsign sign`
  can become `:latest` (`.gitlab/internal.yml:12-13,29,41-42`).
- The image bases use two Ubuntu releases. general-ci, smp-ci, and the buildcache builder use 22.04 (jammy), through
  `registry.ddbuild.io/docker:*`. build-ci, smp-build, and the ADP app bases use 24.04 (noble).

## Decisions

1. **build-ci keeps the toolchains of the Datadog Agent build image, but not its base.** The Agent image supplies the
   crosstool-NG toolchains that set the glibc floor, and Go. Its host binaries need glibc 2.38, so the base must be
   24.04 or later. The Agent image is about 3 GB, and almost all of build-ci, while what build-ci adds is small. Every
   ADP image build pulls build-ci into an empty Docker daemon, about 105 seconds each time (#3338). So build-ci builds
   on the mirror `ubuntu:24.04`, and copies only the toolchain of its architecture, Go, Vault, the AWS CLI, and
   `datadog-ci` from the pinned Agent image. A schedule rebuilds build-ci every night, and build-ci takes over every
   install that its jobs do today. Every ADP image build uses it, including the SMP builds, so `smp-build` goes away.
2. **A new `base` image definition supplies the job images that drive Docker.** It lives in
   `ci/images/definitions/base/` and builds the image `saluki/base-ci`, the same `<dir>` to `<dir>-ci` naming as the
   other images. Its parent is `registry.ddbuild.io/docker:29.4.0-noble`: GBI 24.04, the Docker CLI 29.4, the Datadog
   buildx fork 0.38.2-dd.3, crane, ddsign, and the credential helpers. general-ci, smp-ci, and the buildcache builder
   move onto it, and off 22.04.
3. **A new nightly `adp-app-base` image supplies the public ADP image's base.** It is the mirror `ubuntu:24.04` plus
   `ca-certificates`. Its layers, labels, and environment stay the same as the mirror's. The internal (GBI) ADP images
   are built in `ddoghq/images`, so they are out of scope.
4. **The image count follows the isolation needs.** build-ci has the Agent toolchain, and every Rust build uses it. The
   job images share `base-ci`. The shipped base stays plain Ubuntu. The image that runs the generate and promote jobs
   stays an image we don't build, so a broken `base-ci` can't block its own rebuild.
5. **Out of scope** (see [Follow-ups](#follow-ups)):
   - Docker Hub pulls at job time.
   - Installs at job time on macOS and Windows.
   - Data fetches from crates.io, the advisory database, and GitHub.

## Images

The CI build pins the mirror, and each parent that the image pipeline builds, by digest. `build-ci` and `base-ci` name
their parents by tag.

| Image | Parent | Arches | Contents |
|---|---|---|---|
| `build-ci` | mirror `ubuntu:24.04`, plus copies from the Agent build image | amd64, arm64 | The jobs' tools as today, plus the pinned `RUST_NIGHTLY_VERSION` (rustfmt, miri, rust-src, and a sysroot from `cargo miri setup`), the pinned `RUST_AIX_NIGHTLY_VERSION` (rust-src, rustfmt), a pinned `cargo-fuzz`, `dd-sts`, and `requests`. From the Agent build image, pinned by tag as `AGENT_BUILD_IMAGE`: `/opt/toolchains/<arch>` for its own architecture, `/usr/local/go`, Vault, the AWS CLI, and `datadog-ci`. The C build tools come from apt. `install-protoc.sh` also installs the well-known types of its release under `/usr/include/google`, which the Agent image supplied before. The image sets `PKG_CONFIG_LIBDIR` empty, as the Agent image does, and `XDG_CACHE_HOME`, for the Miri sysroot. It drops `entrypoint.sh`, which only loaded the Agent image's conda `.bashrc`. A new step, `make toolchain-preinstall`, runs after `install-rust.sh`. Image layers keep file times only to the second, and `cargo miri setup` rebuilds the sysroot when a file time in `rust-src` changes. So the step installs the toolchains first (`ensure-rust-miri-toolchain` installs the Miri components without the sysroot), sets those times to a whole second, and then runs `make toolchain-preinstall`, which builds the sysroot once. `install-dd-sts.sh` installs `dd-sts` into `/usr/local/bin`. `install-docker-cli.sh` reads the Ubuntu release from `/etc/os-release` instead of the jammy value it hard-codes today. The generate job pins the mirror by digest, with the same `before_script` lines as `adp-app-base`. |
| `base-ci` (new) | `docker:29.4.0-noble` | amd64, arm64 | Adds AWS CLI v2 at the version that `install-awscli.sh` pins, from the versioned download URL. general-ci and smp-ci installed whatever was latest. Sets `USER 0`. It sets no environment of its own. Its children set their environment with `ENV` only, because the Kubernetes executor ignores `ENTRYPOINT`. |
| `general-ci` | `base-ci` | amd64, arm64 | Nothing of its own: the `Dockerfile` is only `FROM ${BASE_IMAGE}`. Its jobs use the Docker CLI, `buildx`, `crane`, `ddsign`, the AWS CLI, `jq`, `tar`, and `sha256sum`, and `base-ci` has all of them. It drops the NodeSource repository, `nodejs`, `datadog-ci@3.0.1`, `binutils`, the AWS CLI install, and `entrypoint.sh`, which only sources the stock `/root/.bashrc`. |
| `smp-ci` | `base-ci` | amd64 | Installs `rustup`, and then runs `rustup show active-toolchain` next to a bind mount of `rust-toolchain.toml`, so `rustup` installs the channel with `clippy` and `rustfmt` from that one file. Before, the image installed the channel with the minimal profile and without those components, so `cargo metadata` downloaded them at job time. It also has `binutils`, `python3`, `bloaty`, and `pr-commenter`. Git and `jq` come from `base-ci`. It drops the `buildcache` stage, `bc`, `lsb-release`, `bzip2`, the AWS CLI install, `entrypoint.sh`, and `dd-package-dev`, because no job uses them. `dd-package-dev` holds only `dd-build-package` and `fakeroot`. |
| `buildcache-ci` | builder on `base-ci`, final stage `FROM scratch` | amd64, arm64 | `/buildcache`, built as before, but on Ubuntu 24.04. It now needs glibc 2.39. Its consumers are the ADP image builds on build-ci, which has glibc 2.39. |
| `adp-app-base` (new) | mirror `ubuntu:24.04` | amd64, arm64 | Runs `run-stage.sh agent-data-plane app`, so it reuses `00-install-ca-certs.sh`. The generate job pins `PUBLIC_BASE_IMAGE` by digest. The build pushes gzip layers with OCI media types, like the mirror and the public image, with no forced compression, no `--label`, and no `ENV`. The local default is `ubuntu:24.04`. |

## Image pipeline

`.gitlab/internal.yml` moves to `.gitlab/images/ci-images.yml`.

1. **Image pipelines hold only image jobs.**
   - `.gitlab-ci.yml` always includes `.gitlab/images/ci-images.yml`.
   - It includes `.gitlab/*.yml` with `rules: [{if: '$BUILD_HELPER_IMAGES != "true"'}]`. An undefined variable
     compares as null, so normal pipelines include the files. The `*` wildcard doesn't match subfolders.
   - The remote slack-notifier include stays unconditional.
   - Image jobs run when `$BUILD_HELPER_IMAGES == "true"` and the source is `schedule` or `web`.
   - The manual job per image on web pipelines goes away. To run the image jobs by hand, run a pipeline with
     `BUILD_HELPER_IMAGES=true`.
2. **Generate.** The template stays, with these changes:
   - It adds `retry: 2`.
   - The template sets defaults for `PLATFORMS`, `OUTPUT_OPTS`, `LABEL_ARGS`, and `BUILD_ARGS`, and an image job
     overrides them. So smp-ci can build only amd64, and adp-app-base can push gzip layers with no
     labels.
   - Every image gets `RUST_VERSION` from `rust-toolchain.toml`.
   - It drops `allow_failure`, so that a failure makes the pipeline red.
   - Its last line writes the pushed index digest (`containerimage.digest` in the build metadata) to a dotenv report
     as `CANDIDATE_DIGEST`.
3. **Verify.** Each image has a `verify.sh` next to its Dockerfile. A job runs that script inside the candidate image
   by the digest that generate wrote (`image: …/<name>@${CANDIDATE_DIGEST}`), on each runner tag that the image's consumers use,
   through `parallel:matrix`. The job has no `allow_failure`. It retries only runner, timeout, and scheduler failures,
   so a failed check fails at once.
   - GitLab uploads dotenv reports even when a job fails. So the **last** line of the job writes
     `VERIFIED_<IMAGE>_<ARCH>=<candidate digest>`, with one key for each instance and dashes changed to underscores.
   - Checks run offline where they can, with an unreachable `HTTPS_PROXY`, an unreachable `RUSTUP_DIST_SERVER`, and
     `CARGO_NET_OFFLINE=true`. The `offline` helper in `ci/images/definitions/verify-lib.sh` applies to the Rust,
     Cargo, Python, and apt checks only. The Docker CLI would also send its daemon traffic through the proxy.
   - PR 1 adds the checks that pass on the images as they are today. The pull request that changes an image adds the
     checks for its new contents. The lists below are the end state.
   - build-ci:
     - `CI=true make toolchain-preinstall cargo-preinstall` finds everything already installed.
     - `make check-fmt` passes.
     - `cargo miri setup` doesn't rebuild the sysroot.
     - The tool versions are correct: protoc, vale, kind, docker, datadog-ci, dd-sts, vault, and aws.
     - The `requirements.txt` pins are installed in `/usr/bin/python3` and import, and `python3` on PATH is
       `/usr/bin/python3`.
     - A test crate without dependencies, built offline with `targets/<triple>.sh`, passes `20-check-glibc-floor.sh`.
       That script takes the binary as an optional argument, and fails when the binary is missing.
     - The parts of a build that the Agent image supplied before: the crosstool-NG GCC under `/opt/toolchains/<arch>`,
       the host `cc`, CMake, Perl, Go, the pinned `protoc`, which compiles a file that imports a well-known type from
       `/usr/include/google`, and a `PKG_CONFIG_LIBDIR` that is set and empty.
   - base-ci, in the candidate on amd64 and arm64, without a Docker daemon: the job runs as root; the Docker CLI;
     `docker buildx version` contains `-dd`; `crane`, `ddsign`, and `dd-package`; `aws --version` shows the pin of
     `install-awscli.sh`; `jq`, Git, `curl`, and `unzip`. These checks are `base_ci_checks` in `verify-lib.sh`, and the
     verify scripts of general-ci and smp-ci run them too.
   - general-ci and smp-ci, on DinD runners: `docker version`, which logs the daemon version; a buildx build with the
     `docker-container` driver; and each image's own tools.
   - smp-ci: `bloaty --version`; pr-commenter loads its entry point, because its `--help` exits with an error;
     `objcopy`, `strip`, and python3; `--help` of `analyze-binary-size.py` and `build-smp-report.py`; and, offline in
     the repository, `rustc` and `cargo` of the channel, `clippy`, `rustfmt`, and `cargo metadata --no-deps`.
   - buildcache-ci is `FROM scratch`, so its job runs on `docker:29.4.0-noble` (glibc 2.39). It extracts
     `/buildcache` with `crane export --platform`, runs `buildcache --version`, and checks that `ldd` shows only `libc`,
     `libm`, `libpthread` or `libdl` if present, and the loader.
   - adp-app-base, in the candidate on amd64 and arm64: `/usr/share/ca-certificates` exists, `ca-certificates.crt`
     isn't empty, and `00-install-ca-certs.sh` exits 0 through `offline`, so it can't install the package.
   - adp-app-base, from the registry: a second job, `verify-adp-app-base-layers`, runs `verify-layers.sh` with crane on
     `DOCKER_BUILD_IMAGE`. The generate job saves the mirror digest that it built on as the `base-image.txt` artifact.
     For amd64 and arm64, the candidate's layers start with all of the mirror's layers in order, and every layer is
     gzip. `Labels`, `Env`, `User`, `Entrypoint`, `Cmd`, and `WorkingDir` are the same as the mirror's, where an empty
     value and a missing value count as the same. The promote job needs both verify jobs.
4. **Children build on the parent that passed.** `general-ci`, `smp-ci`, and `buildcache-ci` are children of
   `base-ci`, with `PARENT_ARG` `BASE_IMAGE`. PR 3 adds this step, with them.
   - A child's generate job extends `.generate-child-ci-image-definition`, which has `when: always`, and a
     `.<parent>-parent-variables` template (`PARENT_NAME`, `PARENT_KEY`, and `PARENT_ARCHES`). It sets `PARENT_ARG`
     and `needs: [{job: verify-<parent>-image, artifacts: true}]`.
   - Its `before_script` runs `ci/tooling/choose-ci-image-parent.sh`. The script compares each
     `VERIFIED_<PARENT_KEY>_<ARCH>` value with `crane digest` of the parent's candidate tag. If every value matches,
     the child builds on `<parent>@<candidate digest>`. Otherwise, it builds on `<parent>@<digest of :latest>`. It logs
     which one it chose.
   - Until a parent has a `:latest`, there is no fallback. Before the first promotion of `base-ci`, a failure of
     `base-ci` also fails the generate jobs of its children.
   - The child passes the reference it chose as `--build-arg <PARENT_ARG>`, and as the `ci.parent_image` label when the
     image has labels.
5. **Promote.** `ci/tooling/promote-ci-image.sh` tags the one digest that every verify job reported as `latest`, with
   `retry: 2`, and fails when the reports differ. It needs the image's verify jobs with their artifacts, keeps the
   default `on_success`, and has no `allow_failure`. It runs only when `$CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH`. The
   promote jobs of every image share the resource group `ci-image-promote`, with the `oldest_first` process mode.
6. **Visibility.**
   - A slack-notifier `on_failure` job, `notify-ci-images-failure`, posts to `#agent-data-plane` on main schedules.
   - A new `check-ci-images-freshness` job reads `created` from the `linux/amd64` config of each `:latest` image. It
     fails when an image is more than 72 hours old, after it checks every image and logs the age of each one. It runs
     in scheduled `AGENT_NIGHTLY` pipelines, so `notify-nightly-failure` posts the failure. The script is
     `ci/tooling/check-ci-images-freshness.sh`, and the job extends a template that sets the age limit.
   - The check fails on images that are more than 72 hours old. So the image schedule must run every night from
     the day that PR 1 merges.
   - Each pull request that adds an image to the image pipeline adds its name to `CI_IMAGES_TO_CHECK`:
     `adp-app-base` in PR 2, and `base-ci` in PR 3. The check fails until the new image has a
     `:latest`, so run an image pipeline on `main` after each of these pull requests merges.
   - PR 2 adds a second job from the same template, `check-adp-app-base-freshness`. It checks `adp-app-base` in tag
     pipelines, with `allow_failure`, because a release ships the CA certificates of `adp-app-base:latest`.
7. **Branch testing and rollback.**
   - A branch pipeline with `BUILD_HELPER_IMAGES=true` builds and verifies every image, and promotes none.
   - To test consumers on a candidate, override the image variables when you run the pipeline, for example
     `SALUKI_BUILD_CI_IMAGE=…:v<pid>-<sha>`.
   - To roll back, retry the promote job of the last good pipeline.

**Schedule changes in the GitLab UI.** A maintainer makes these changes after PR 1 merges and one manual image
pipeline on `main` passes:

- Set the `BUILD_HELPER_IMAGES=true` schedule to run every night on `main`, for example `0 4 * * *` UTC.
- Run the `AGENT_NIGHTLY`, `SMP_NIGHTLY`, and `FUZZ_SCHEDULED` schedules after it. Then the nightly suite tests the
  images that were just promoted.
- Delete any `BUILD_HELPER_IMAGES` schedule on another branch.

## Consumer changes

| Consumer | Change |
|---|---|
| The 8 `push-release-*` jobs (`.gitlab/release.yml:124-233`) | Use `${SALUKI_GENERAL_CI_IMAGE}`, which already has AWS CLI v2 and crane. Delete the `apt install awscli` lines. |
| check-fmt, generate-api-docs, the miri jobs, check-aix-cross | `ensure-rust-nightly`, `ensure-rust-aix-nightly`, and `ensure-rust-miri` (`Makefile:789-812`) skip `rustup toolchain install` when the toolchain and all of its components are already installed. `rustup toolchain install` downloads the channel manifest even for an installed toolchain. The checks use `rustup toolchain list` and `rustup component list --installed`, because `--no-update` needs rustup 1.29. `ensure-rust-miri` adds `rust-src` explicitly, through a new `ensure-rust-miri-toolchain` target that installs the Miri components without building the sysroot. A new target, `toolchain-preinstall`, depends on all three. build-ci runs it with the Makefile bind mount that `cargo-preinstall` uses. |
| fuzz:infra (`.gitlab/fuzz.yml:14-21`) | Delete `before_script` and the hard-coded `RUST_NIGHTLY_VERSION`. Add `export CARGO_TOOL_VERSION_cargo-fuzz ?= <version>`, which the Renovate regex already matches, and add `cargo-fuzz` to `cargo-preinstall`. The job runs a new target, `make fuzz-infra`. It depends on `ensure-rust-nightly` and `cargo-install-cargo-fuzz`, and runs `fuzz_infra.py` with `$(PYTHON)` and `--cfg tokio_unstable` added to `RUSTFLAGS`. `fuzz_infra.py` drops its copy of the nightly pin and fails when `RUST_NIGHTLY_VERSION` isn't set, so the `Makefile` is the one source. Add a pinned `requests` to `requirements.txt`. Change `fuzz_infra.py` from `toml` to `tomllib`, which needs `open(…, "rb")`. Delete `install-vault.sh`, because build-ci already has `/usr/bin/vault` 1.17.2, and `fuzz_infra.py` only runs `vault read`. |
| Linux test-result uploads (`ci/tooling/upload-test-results.sh:76-83`) | Use `dd-sts` from the image when it is there. Otherwise run `ci/images/scripts/install-dd-sts.sh`, which holds the one pinned version and checksum, as macOS still does. This also works with the image of today. |
| `build-correctness-tools-image` (`.gitlab/e2e.yml:1-20`) | Add `ARG BUILD_BASE=build-clean`. `build-clean` is today's stage and stays the local default. `build-prepped` is `FROM ${BUILD_IMAGE}`, with `/root/.cargo/bin` first in `PATH`. The builder is `FROM ${BUILD_BASE} AS builder`, the same pattern as `Dockerfile.agent-data-plane:28-39`. Delete the unused `ARG RUST_VERSION`. CI passes `BUILD_IMAGE=${ADP_BUILD_IMAGE}` and `BUILD_BASE=build-prepped`. `datadog-intake` and `millstone` need `protoc` with the well-known types (`datadog-protos`) and the host `cc` (`zstd-sys`, with its bundled sources), and no system library, so `build-ci` has what they need. |
| SMP baseline and comparison builds (`.gitlab/benchmark.yml`) | Delete `.resolve-smp-build-image` and `SMP_BUILD_BASE_IMAGE`, and the `smp-build` definition. `.smp-adp-image-build` sets `SMP_BUILD_IMAGE` to `${ADP_BUILD_IMAGE}`, the same build image as the shipped builds. `ci/tooling/build-smp-images.sh` pins it by digest and keys its reuse of SMP images on that digest, so the first SMP build after each nightly promotion builds again. That happened with `smp-build` too, because its hash covered the build-ci digest. |
| Public `build-adp-image-*` (`.gitlab/build.yml:95-122`) | Set `ADP_PUBLIC_BASE_IMAGE`, their `APP_IMAGE`, to `${SALUKI_ADP_APP_BASE_IMAGE}` in `.gitlab-ci.yml`. A new variable, `APP_IMAGE_BASE_NAME`, sets the `org.opencontainers.image.base.name` label (`build.yml:48`). It defaults to `${APP_IMAGE}` in `.build-adp-definition`, so the internal jobs keep their label. The public jobs set it to `${PUBLIC_BASE_IMAGE}`, so the shipped label keeps the mirror name that it has today and never names `adp-app-base`. |
| `.gitlab-ci.yml:57-66` | Add `SALUKI_BASE_CI_IMAGE` and `SALUKI_ADP_APP_BASE_IMAGE`. |

Local builds stay the same. Each Dockerfile that runs in every pipeline keeps its public defaults: `ubuntu:26.04`, the
`*-clean` stages, and `scratch`. No Makefile target uses `registry.ddbuild.io`. The rustup checks also let local
re-runs work offline.

## Stack

Merge order is top to bottom. Each pull request has the `changelog/no-changelog` label. Each pull request adds images
together with the consumers that use them. A new image has no `:latest` until an image pipeline on `main` promotes it,
so PR 2 has a bootstrap step before its consumers can run.

The status of each one is not started, in review (with a link), or merged.

| PR | Scope | Status |
|---|---|---|
| 1 | The image pipeline: verify jobs, promotion only from `main`, the Slack notification, and the freshness check | Merged ([#3631](https://github.com/DataDog/saluki/pull/3631)) |
| 2 | No installs at CI time: `adp-app-base`, and build-ci on the mirror with the preinstalls, with their consumers | In review ([#3632](https://github.com/DataDog/saluki/pull/3632)) |
| 3 | The job images on `base-ci`, the final `ci-images.md`, and the removal of this file | Not started |

### PR 1: the image pipeline

- [x] This plan.
- [x] Push release artifacts from general-ci.
- [x] Image-only pipeline (include rules, move to `.gitlab/images/`); verify jobs for the four current images; `main`
  guard; Slack notification; first version of `docs/development/ci-images.md`, with sidebar and agents.md entries;
  delete the stub READMEs under `ci/images/definitions/{build,general,smp}/`.
- [x] Freshness check in the `AGENT_NIGHTLY` pipeline.

Before merge:

- Run one branch pipeline with `BUILD_HELPER_IMAGES=true`. It holds only image jobs and no promote job, and every
  verify job passes on each architecture.
- Run one release push to `…/saluki/dev/` on the branch pipeline.

After merge, on the same day, because the freshness check fails on images that are more than 72 hours old:

- Run an image pipeline on `main` with `BUILD_HELPER_IMAGES=true`, so that every `:latest` is new.
- Make the [schedule changes](#image-pipeline) in the GitLab UI.
- Set the process mode of the `ci-image-promote` resource group to `oldest_first` through the API. The group exists
  after the first promote job runs.

### PR 2: no installs at CI time

- [x] Add `adp-app-base`, and add it to the freshness check.
- [x] Build the public ADP images on `adp-app-base`, with `APP_IMAGE_BASE_NAME`; freshness check of `adp-app-base` in
  tag pipelines.
- [x] build-ci: pinned nightlies, Miri sysroot, cargo-fuzz, `dd-sts`, `requests`, the noble Docker CLI; Makefile checks
  and `toolchain-preinstall`; `tomllib`; the test-result upload uses `dd-sts` from the image.
- [x] Remove the installs from fuzz:infra, which runs `make fuzz-infra`; delete `install-vault.sh`.
- [x] build-ci on the mirror, with copies from the Agent build image; `install-protoc.sh` installs the well-known types;
  the glibc floor check of a test crate, `glibc_floor` in `verify-lib.sh`, and the checks of the parts of a build in
  the verify job of `build-ci`.
- [x] Use `build-ci` for the SMP and correctness-tools builds; delete `smp-build`.

Before merge:

1. Run an image pipeline on the branch with `BUILD_HELPER_IMAGES=true`. Every verify job passes, including the layer
   check of `adp-app-base` and the Miri sysroot, glibc floor, and build-part checks of build-ci. Compare the size of
   the build-ci candidate with `:latest`.
2. Bootstrap `adp-app-base`. It has no `:latest` yet, and the public ADP builds of this pull request fail without one.
   Tag the verified candidate of step 1 by hand:
   `crane tag registry.ddbuild.io/saluki/adp-app-base:v<pipeline ID>-<short SHA> latest`. No job on `main` uses it
   yet, so this changes nothing on `main`.
3. Run an override pipeline on the branch with `SALUKI_BUILD_CI_IMAGE` set to the build-ci candidate of step 1. When
   PR 2 merges, the next image pipeline promotes that image, and every job that uses build-ci switches to it at once.
   So every job of the pipeline must pass on it, including the integration and correctness tests, the Miri jobs,
   check-aix-cross, the FIPS builds, and fuzz:infra, started by hand. A job that fails names a tool or a file that the
   Agent base image supplied: add it to the `Dockerfile` and a check to `verify.sh`.
4. In that pipeline, compare the GNU build IDs of the shipped binaries (amd64, arm64, and their FIPS variants) with a
   pipeline on `build-ci:latest` from the same commit, as #3338 did. The binaries must be the same.
5. Compare its public image with a build from `main` ([Verification](#verification) item 5). The SMP builds and
   `build-correctness-tools-image` pass, and their logs show no `apt-get` or `syncing channel updates` lines
   ([Verification](#verification) items 3 and 4).

After merge:

- Run an image pipeline on `main`, so that it promotes the new build-ci. Until then, fuzz:infra runs on the old
  build-ci, which has no `requests`, and fails. The job has `allow_failure`.
- Then start fuzz:infra by hand. The job passes even when a fuzz build fails, so check its log: `is already installed`,
  no `Installing cargo-fuzz`, no `❌`, and `Started fuzzer` for each target.

### PR 3: the job images on base-ci

- [ ] Add `base-ci`, with a pinned AWS CLI, and add it to the freshness check.
- [ ] general-ci on `base-ci`.
- [ ] smp-ci on `base-ci`.
- [ ] The `buildcache` builder on `base-ci`.
- [ ] Finish `ci-images.md` (rules, catalog, nightly graph, branch testing, rollback, follow-ups); delete this file.

Before merge:

- Pin a pr-commenter that loads on Python 3.12 (see [Risks and checks](#risks-and-checks)).
- Run an image pipeline on the branch. `base-ci` verifies on both architectures, the generate jobs of general-ci,
  smp-ci, and buildcache-ci show `Building on the verified candidate`, and `bloaty` builds on noble.
- Run one override pipeline with `SALUKI_GENERAL_CI_IMAGE`, `SALUKI_SMP_CI_IMAGE`, and `SALUKI_BUILDCACHE_CI_IMAGE` set
  to the candidates. These jobs pass: the public ADP image builds, `build-adp-image`, `build-adp-image-fips`, one
  release push to `…/saluki/dev/`, the SMP baseline and comparison builds, `run-benchmarks-adp`,
  `report-benchmarks-adp`, and `binary-size-analysis`. The logs of `binary-size-analysis` have no
  `syncing channel updates` line, and the ADP and SMP build logs show the statistics of `buildcache --show-stats`.

After merge:

- Run an image pipeline on `main`, so that `base-ci:latest` exists before the next `AGENT_NIGHTLY` pipeline. The
  promotion of general-ci, smp-ci, and buildcache-ci switches every consumer of those images at once.

## Rules for CI images

These rules move to `docs/development/ci-images.md` in the last pull request.

- CI jobs and the Docker builds that run in every pipeline **MUST NOT** fetch packages or tools from remote sources.
  Put the install in a scheduled image.
- Each pinned version **MUST** have one source of truth, and both the image build and the fallback path in the
  Makefile read it.
- Make targets **MAY** install tools for local use, but they **MUST** skip the install when the pinned version is
  already installed.
- Dockerfiles that run in every pipeline **MUST** keep public defaults for local builds, through clean and prepped
  stages.
- Each image **MUST** have a `verify.sh` that runs inside the candidate, on each architecture that its consumers use.
  For an image without a shell, such as a `FROM scratch` image, the verify job extracts the files of the candidate and
  checks them on another image.
- Shipped bases **MUST NOT** carry CI labels or `ENV`, and **MUST** keep gzip layers.

## Risks and checks

| Risk | Check | If it fails |
|---|---|---|
| A build-ci job uses a tool or a file of the Agent base image without saying so, for example a package of its apt layer, conda, or its environment. build-ci now has only what its `Dockerfile` installs or copies. | The override pipeline of PR 2 runs every job on the candidate. | Install the tool in the `Dockerfile`, or copy it from the Agent image, and add a check to `verify.sh`. |
| The shipped binaries change, because the C build tools come from Ubuntu's apt instead of the Agent image's. The crosstool-NG toolchain, Rust, Go, and `protoc` stay the same. | The build IDs of the shipped binaries in the override pipeline of PR 2. | Find the build input that changed, and copy it from the Agent image too. |
| Docker CLI 29 against the DinD daemon (smp-ci uses `login`, `pull`, and `cp`) | The verify jobs log the daemon version. The override pipeline of PR 3. | Install the noble 27.3.1 CLI package, or set `DOCKER_API_VERSION`. |
| pr-commenter on noble with `--distribution 20.04`. dd-package is in the GBI layer of `docker:29.4.0-noble`. It reads the release with `lsb_release`, and assumes 22.04 when that command is missing. It installs the `.deb` with apt unless the release is 14.04. The package depends only on `python3-venv`. Its `postinst` installs the Python dependencies into `/opt/pr-commenter/venv`, so PEP 668 doesn't apply. | `verify.sh` for base-ci checks for dd-package. The smp-ci verify job loads pr-commenter. The override pipeline of PR 3 posts a PR comment. | Pass `24.04` to `install-pr-commenter.sh`, which takes the release as its argument. |
| The pinned pr-commenter, `14692290-a6440fd1`, doesn't load on Python 3.12. Its `requirements.txt` pins `boto3==1.14.53`, which brings `botocore` 1.17.63 and `urllib3` 1.25.11. Both include a copy of `six` older than 1.16. Its import hook has only `find_module`, and Python 3.12 no longer calls that method, so `import boto3` fails. pr-commenter imports `boto3` and `github` when it starts. A finder with only `find_module` fails the same way on Python 3.12.3. | The smp-ci verify job loads the entry point of pr-commenter. If it fails, smp-ci doesn't promote, the jobs keep the jammy `smp-ci:latest`, and the freshness check fails 72 hours later. | Pin a newer pr-commenter. The package source in `DataDog/devtools` (`deb/pr-commenter`) pins `boto3==1.40.30` and `urllib3==2.5.0`. Its CLI posts through the pr-commenter service unless it gets `--legacy`, so check the jobs that post comments in an override pipeline. |
| `bloaty` 1.1 doesn't build with GCC 13. The one GCC 13 failure in the issues of `google/bloaty` (#332) is in `tests/fuzz_driver.cc`. The release tarball has no `tests` directory, and the `bloaty` target doesn't build it. A syntax check with GCC 13.3 of the bundled abseil, re2, protobuf 3.9.1, and `demumble` sources passes. | The branch image pipeline of PR 3 | Keep a jammy builder stage. The binary still runs on noble. |
| The Miri sysroot path depends on the Miri version, because upstream moved to a cache per toolchain in November 2026 | `verify.sh` checks that `cargo miri setup` doesn't rebuild | Don't hard-code `MIRI_SYSROOT`. Build the sysroot in the image's own environment. Set the file times of `rust-src` to a whole second before the last build, because image layers drop the fractions. |
| build-ci gets bigger with the nightlies and the sysroot | Measure the size in the branch image pipeline of PR 2. A local estimate on arm64 is about 1 GB more before compression: the two nightlies, the sysroot, and `dd-sts` add about 1.4 GB, and the unpinned nightly that PR 2 removes was about 0.35 GB. | Split them into a `build-nightly-ci` image. |
| Which `python3` the build-ci jobs use. The `entrypoint.sh`, `.bashrc`, conda chain applies if the runner honors `ENTRYPOINT`, or if the login shell of the job sources `/root/.bashrc`. The `conda` environment `ddpy3` has PyYAML 6.0.1, `reno` 3.5.0, Jinja2 3.1.6, `requests`, and `toml`, not the `requirements.txt` pins. | `verify.sh` logs `command -v python3`. One job log. | Install the requirements into the interpreter that the jobs use. |
| The runner pull policy for `:latest` | The "effective pull policy" line in a job log | Pin consumers by digest. |
| Each rebuild changes the digests of build-ci's own layers, because of timestamps, so runners pull them again each night | `crane manifest` of two nightly builds | Follow-up: `SOURCE_DATE_EPOCH` with timestamp rewriting. |

## Verification

1. Lint in the pipeline editor. Then run a branch pipeline with `BUILD_HELPER_IMAGES=true`. It holds only image jobs,
   no promote jobs run, and every verify job passes on both architectures. The log of each child's generate job shows
   `Building on the verified candidate`. If it doesn't, the digest in the dotenv reports differs from the digest of the
   candidate tag, and every child builds on the `:latest` of its parent.
2. Make one verify job fail in a temporary commit. The child's log shows that it built on `:latest`, and the pipeline
   is red.
3. On a pull request branch, run pipelines with the `SALUKI_*_IMAGE` variables set to the candidates. Check that these
   jobs pass:
   - the ADP image builds;
   - correctness-tools;
   - the SMP baseline and comparison builds;
   - check-fmt, the miri jobs, and check-aix-cross;
   - fuzz:infra, started by hand;
   - one release push to `…/saluki/dev/`.
4. Search the logs of those jobs for `apt-get`, `syncing channel updates`, `pip install`, and download lines. Only the
   crate fetches that are out of scope remain.
5. Compare the public image with a build from `main`:
   - `layers[0]` is the mirror's first layer;
   - every layer is gzip;
   - the label keys, `Env`, and `User` are the same.
6. Run `make check-docs` for the new page. On a laptop without registry access, check that `make build-adp-image` and
   `make build-correctness-tools-image` still work.
7. In the first `AGENT_NIGHTLY` pipeline after PR 1 merges, `check-ci-images-freshness` logs the age of each image and
   passes.

## Follow-ups

- Docker Hub pulls at job time:
  - the `# syntax=docker/dockerfile:1.29` frontends;
  - moby/buildkit for `buildx create --driver docker-container`;
  - kindest/node;
  - datadog/agent-dev.
- Installs at job time on the macOS and Windows runners.
- Fetches from crates.io and GitHub, including the `-Zbuild-std` dependencies of check-aix-cross and the empty cargo
  caches of each new buildx builder.
- `apt-get install pandoc` in `.github/workflows/release-notes.yml:79`.
- Reproducible image layers. `SOURCE_DATE_EPOCH` also sets `created` in the image config. A layer cache, such as
  `--cache-from`, can keep an old `created`, because BuildKit takes `created` from the newest layer. Then the
  freshness check needs another source for the build time, such as a label.
- Move `DOCKER_BUILD_IMAGE` to noble.
- Update the Agent build image pin.
- Put the SMP CLI in smp-ci. A fetch job can get it through the SSM-based AWS profile.
- `USER root` in the final stage of the shipped image (`docker/Dockerfile.agent-data-plane:118`).
- `lib/saluki-io/fuzz/README.md` copies the `RUST_NIGHTLY_VERSION` pin and installs an unpinned `cargo-fuzz`. Move its
  content to `docs/development/testing.md#fuzzing`, and point to the `Makefile` pins.
