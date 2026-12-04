# CI images

Most Linux CI jobs run in container images that we build from this repository. Each image holds the tools that its jobs
use, so that the jobs don't install them at run time. An image pipeline builds every image each night, and checks each
one before it moves the `:latest` tag. This page gives the rules for CI images and lists the images. It also explains
how the image pipeline builds and checks them, how to test a change, and how to roll back an image.

## Rules for CI images

These rules use the requirement levels of [Common understanding](./common-language.md#requirement-levels).

- CI jobs and the Docker builds that run in every pipeline **MUST NOT** fetch packages or tools from remote sources.
  Put the install in an image of the image pipeline. [Known gaps](#known-gaps) lists the downloads that remain.
- A change that removes an install from a job **MUST** merge only after an image pipeline on `main` promotes the image
  that holds the tool.
- Each pinned version **MUST** have one source of truth, and both the image build and any fallback install **MUST**
  read it. For example, the `Makefile` pins the nightly toolchains and the Cargo tools, and
  `ci/images/scripts/install-dd-sts.sh` pins `dd-sts`.
- Make targets **MAY** install tools for local use. They **MUST** skip the install when the pinned version is already
  installed, so that a job on a current image downloads nothing.
- Dockerfiles that run in every pipeline **MUST** keep public defaults, through clean and prepped stages, so that local
  builds work without access to `registry.ddbuild.io`. For example, `docker/Dockerfile.agent-data-plane` uses its
  `build-clean` stage on `ubuntu:26.04` by default, and CI selects `build-prepped` on a CI image.
- Each image **MUST** have a `verify.sh` that runs inside the candidate, on each architecture that its consumers use.
  For an image without a shell, such as a `FROM scratch` image, the verify job extracts the files of the candidate and
  checks them on another image.
- A shipped base, such as `adp-app-base`, **MUST NOT** carry CI labels or `ENV`, and **MUST** keep gzip layers.
- The generate, verify, and promote jobs **MUST NOT** use `allow_failure`. A job that needs a job that failed with
  `allow_failure` still runs, so a promote job could move `:latest` to a broken candidate.
- The generate and verify jobs **MUST** write their dotenv report in the last line of `script`, and not in
  `after_script`. GitLab uploads a dotenv report even when the job fails.
- The generate and promote jobs **MUST** run on an image that the image pipeline doesn't build, such as
  `DOCKER_BUILD_IMAGE`. Then a broken image can't stop its own rebuild.
- Each image of the image pipeline **MUST** be in `CI_IMAGES_TO_CHECK` of `check-ci-images-freshness`, as
  [The freshness check](#the-freshness-check) shows.

## Images

Each image has a definition directory under `ci/images/definitions/`, with a `Dockerfile` and a `verify.sh`. The image
pipeline pushes the image to `registry.ddbuild.io/saluki/<image>`. CI jobs use the `:latest` tag through the
`SALUKI_*_IMAGE` variables in `.gitlab-ci.yml`.

| Image | Definition | Parent | Platforms | Contents | Used by |
|---|---|---|---|---|---|
| `build-ci` | `build` | The Ubuntu 24.04 mirror, `PUBLIC_BASE_IMAGE`, pinned by digest when the image builds. It copies a few parts of the Datadog Agent Linux build image, pinned by tag (see [The build image](#the-build-image)). | amd64, arm64 | The crosstool-NG toolchain of its architecture, Go, `datadog-ci`, Vault, and the AWS CLI, from the Agent build image. The C build tools. The Rust toolchain from `rust-toolchain.toml` with `clippy`, `rustfmt`, and the musl target. The nightly toolchains that the `Makefile` pins, which `make toolchain-preinstall` installs: `RUST_NIGHTLY_VERSION` with `rustfmt`, Miri, `rust-src`, and the Miri sysroot, and `RUST_AIX_NIGHTLY_VERSION` with `rust-src` and `rustfmt`. The Cargo tools that `make cargo-preinstall` pins, which include `cargo-fuzz`. Python with `requirements.txt`, `protoc` with the well-known types, Vale, `kind`, the Docker CLI, and `dd-sts`. `buildcache`, the compiler cache of the ADP image builds, built from source with OpenSSL linked statically. | The Linux test and check jobs of `.gitlab/test.yml`, the correctness and integration test jobs, `calculate-build-metadata`, `check-release-agent-version`, and `fuzz:infra`. Every ADP image build uses it as its build stage, through `ADP_BUILD_IMAGE`: the shipped images, the SMP baseline and comparison builds, and `build-correctness-tools-image-amd64` and `-arm64`, which use it as the `build-prepped` stage of `docker/Dockerfile.correctness-tools`. |
| `base-ci` | `base` | `registry.ddbuild.io/docker:29.4.0-noble` (Ubuntu 24.04), by tag | amd64, arm64 | The parent supplies the Docker CLI 29.4, the Datadog fork of `buildx`, `crane`, `ddsign`, `dd-package`, the Docker credential helpers, Git, `jq`, `curl`, and `unzip`. The image adds AWS CLI v2, at the version that `ci/images/scripts/install-awscli.sh` pins. It runs as root. | No job. It is the parent of `general-ci` and `smp-ci`. |
| `general-ci` | `general` | `base-ci` | amd64, arm64 | The tools of `base-ci`, and nothing more. | The ADP image builds (`build-adp-image*`), `build-correctness-tools-image-amd64` and `-arm64`, and the `push-release-*` jobs |
| `smp-ci` | `smp` | `base-ci` | amd64 | The Rust toolchain from `rust-toolchain.toml`, with `clippy` and `rustfmt`. `bloaty`, built from source, `pr-commenter`, `binutils`, and Python. The tools of `base-ci`. | The jobs of `.gitlab/benchmark.yml`: the SMP builds and runs, and `binary-size-analysis` |
| `adp-app-base` | `adp-app-base` | The Ubuntu 24.04 mirror, `PUBLIC_BASE_IMAGE`, pinned by digest when the image builds | amd64, arm64 | The mirror plus the `ca-certificates` package, which the mirror doesn't ship. See [The ADP base image](#the-adp-base-image). | The public ADP image builds (`build-adp-image-amd64`, `build-adp-image-arm64`, and their `-fips` variants), as their application base, through `ADP_PUBLIC_BASE_IMAGE`. The internal ADP images build on GBI. |

Other jobs use images that the image pipeline doesn't build. For example, `DOCKER_BUILD_IMAGE`,
`registry.ddbuild.io/docker:27.3.1` on Ubuntu 22.04, runs the generate and promote jobs, the freshness checks, and
`verify-adp-app-base-layers`. It also runs `build-bundled-agent-adp-image`.

### The build image

`build-ci` doesn't build on the Agent build image, which holds about 3 GB of tools that we don't use. Every ADP image
build pulls its build stage into an empty Docker daemon, so the size of `build-ci` adds to each of those jobs. So
`build-ci` builds on the Ubuntu mirror, and copies only these parts of the Agent build image:

- `/opt/toolchains/<arch>`, the crosstool-NG toolchain, which sets the glibc floor of ADP;
- `/usr/local/go`, which the FIPS build of AWS-LC needs;
- Vault, the AWS CLI, and `datadog-ci`, which the jobs use.

The pin of the Agent build image is `AGENT_BUILD_IMAGE` in `ci/images/definitions/build/Dockerfile`. The image doesn't
take the environment of the Agent build image. It sets its own Cargo and `rustup` layout, `XDG_CACHE_HOME`, `PATH`, and
an empty `PKG_CONFIG_LIBDIR`, so that pkg-config finds no library of the image.

When a job needs a tool that `build-ci` doesn't have, install it in the `Dockerfile` and check it in `verify.sh`. Copy a
part of the Agent build image only when we must use the Agent's copy, as for the toolchain.

`build-ci` also has `buildcache`, the compiler cache, at `/usr/local/bin/buildcache`. A builder stage of the
`Dockerfile` builds it with `ci/images/scripts/install-buildcache.sh`. The ADP image builds run in `build-ci`, so
`10-build-adp.sh` finds it there and uses it as the `rustc` wrapper. A local build on the `build-clean` stage has no
`buildcache`, and builds without a cache.

The Linux unit and property test jobs use the same remote cache. They extend `.buildcache-test-job` and run their build
through `ci/tooling/with-buildcache.sh`. The script gets AWS credentials from the IAM role of the runner, sets
`RUSTC_WRAPPER` and `CARGO_INCREMENTAL=0`, and prints the statistics of `buildcache --show-stats` at the end of the
job. When it can't use the cache, it runs the build without the cache. `buildcache` caches only the `rustc` calls that
build a library crate, so it doesn't help `cargo check` or `cargo clippy` jobs.

### The Miri sysroot

`build-ci` holds the Miri sysroot, so that the Miri jobs don't build it. `cargo miri setup` puts it in
`${XDG_CACHE_HOME}/miri`, and the image sets `XDG_CACHE_HOME`, so it doesn't set `MIRI_SYSROOT`.

`cargo miri setup` builds the sysroot again when the time of a file in `rust-src` changes. Image layers keep file times
only to the second. So the `Dockerfile` installs the toolchains first, sets the times of those files to a whole second,
and then runs `make toolchain-preinstall` to build the sysroot. The verify job checks that `cargo miri setup` finds the
sysroot current, with the network closed.

### The ADP base image

`adp-app-base` must stay a pass-through of the mirror. Then a public ADP image that builds on it keeps the mirror's
layers, labels, and environment, the same as an image that builds on the mirror directly. These rules apply:

- The `Dockerfile` runs only `docker/scripts/run-stage.sh agent-data-plane app`, the same stage that
  `docker/Dockerfile.agent-data-plane` runs on its application base. It has no `LABEL`, `ENV`, `USER`, or `ENTRYPOINT`.
- `generate-adp-app-base-image` builds on the digest that `PUBLIC_BASE_IMAGE` has when the job starts. It adds no
  labels, and it pushes gzip layers without forced compression, so that BuildKit keeps the mirror's layers as they are.
- `verify-adp-app-base-layers` compares the candidate with that mirror digest, for each architecture. The candidate's
  layers must start with all of the mirror's layers, in the same order, and every layer must be gzip. The labels, the
  environment, the user, the entry point, the command, and the working directory must be the same as the mirror's.

The public ADP image builds use `adp-app-base:latest` as the `APP_IMAGE` build argument of
`docker/Dockerfile.agent-data-plane`. The final stage of that file runs the `app` stage again, and
`00-install-ca-certs.sh` finds the certificates, so the build doesn't run apt. Local builds keep the `ubuntu:26.04`
default, and install the certificates themselves.

The `org.opencontainers.image.base.name` label of the public images names the mirror, `PUBLIC_BASE_IMAGE`, and not
`adp-app-base`. The build jobs set the label from `APP_IMAGE_BASE_NAME`, which is `APP_IMAGE` unless a job sets it.

When the image pipeline promotes `adp-app-base`, the next public ADP image builds on it, and a release ships its CA
certificates. So tag pipelines check its age, as [The freshness check](#the-freshness-check) shows.

## The image pipeline

An image pipeline is a pipeline with the variable `BUILD_HELPER_IMAGES=true`. A schedule starts it, or a person starts
it by hand in the GitLab UI. The image jobs run only in pipelines from those two sources. A pipeline with
`BUILD_HELPER_IMAGES=true` that the API or a trigger starts has no jobs, so GitLab doesn't create it. In an image
pipeline, `.gitlab-ci.yml` includes `.gitlab/images/ci-images.yml` and no
other job file, so the pipeline holds only the image jobs. Each image has three jobs:

1. `generate-<image>-image` builds the image for each platform that [Images](#images) lists. It pushes the candidate,
   `registry.ddbuild.io/saluki/<image>:v<pipeline ID>-<short commit SHA>`, and signs it with `ddsign`. Every image gets
   the `RUST_VERSION` build argument from `rust-toolchain.toml`.
2. `verify-<image>-image` runs the image's `verify.sh` inside the candidate, on each runner that the image's consumers
   use. The script checks each tool and prints its version. The checks of Rust, Cargo, and Python tools, and the
   `00-install-ca-certs.sh` check of `adp-app-base`, run with the network closed, so a check fails if it tries to
   download a toolchain, a crate, or a package.
3. `promote-<image>-image` moves `:latest` to the digest that every verify job of the image reported, with
   `crane tag`. It fails when the reports differ, for example after someone retried the generate job. It runs only on
   `main`, after every verify job of the image passed. See [Two image pipelines at once](#two-image-pipelines-at-once).

`adp-app-base` has one more verify job, `verify-adp-app-base-layers`, which compares the candidate with the mirror. See
[The ADP base image](#the-adp-base-image).

The verify jobs use these runners:

| Image | Runners |
|---|---|
| `build-ci` | `docker-in-docker:amd64` and `docker-in-docker:arm64`, because the integration and correctness jobs drive Docker. The job also checks the Docker daemon. |
| `base-ci` | `arch:amd64` and `arch:arm64`. Its checks don't use a Docker daemon. `general-ci` and `smp-ci` run the same checks, and check the daemon. |
| `general-ci` | `docker-in-docker:amd64` and `docker-in-docker:arm64`, because its jobs drive Docker |
| `smp-ci` | `docker-in-docker:amd64`, because every job that uses it runs on amd64 |
| `adp-app-base` | `arch:amd64` and `arch:arm64`. `verify-adp-app-base-layers` runs once, on `arch:amd64` in `DOCKER_BUILD_IMAGE`, because it reads the manifests and configs of both architectures from the registry. |

The generate job writes the digest of the candidate to a dotenv report, as `CANDIDATE_DIGEST`. Each verify job pulls
the candidate by that digest, not by its tag, so a retry of generate can't change the image that it checks. Then it
writes that digest as `VERIFIED_<IMAGE>_<ARCH>`, for example `VERIFIED_BUILD_CI_ARM64`, and prints it in its log.
`verify-adp-app-base-layers` writes `VERIFIED_ADP_APP_BASE_LAYERS`. GitLab uploads a dotenv report even when the job
fails, so the last line of each job writes the report.

### The image graph

`build-ci`, `base-ci`, and `adp-app-base` build on images from outside the image pipeline. Their generate jobs start
when the image pipeline starts. The other images are children of `base-ci`:

| Parent | Children | Build argument | The generate job of each child starts after |
|---|---|---|---|
| `base-ci` | `general-ci` and `smp-ci` | `BASE_IMAGE` | The `amd64` and `arm64` instances of `verify-base-ci-image` pass |

Each image promotes after its own verify jobs pass. A child doesn't wait for the promote job of its parent.

### Child images

A child image builds on the candidate of its parent in the same pipeline. The generate job of the child needs every
verify job of the parent, and reads the digest that they checked from their dotenv reports. So the child builds only
when the parent's candidate passed its checks, and it builds on that digest, even when someone retried the generate job
of the parent and moved the candidate tag. The job fails when the verify jobs report different digests.

When the parent fails, its children don't build in that pipeline, and their `:latest` doesn't change. The pipeline
fails, and the freshness check reports the children too when the parent stays broken.

A child can become `:latest` when its parent doesn't, for example when only the promote job of the parent failed. Then
the child holds the files of the parent's candidate.

To add a child of `base-ci`, extend `.generate-base-ci-child-definition` in `.gitlab/images/ci-images.yml`. Its
`before_script` adds `--build-arg BASE_IMAGE=<base-ci>@<verified digest>` to `BUILD_ARGS`, so a child job can set its
own `BUILD_ARGS`, but not its own `before_script`. For a new parent, add a template of the same form, with the verify
jobs of that parent in `needs` and the `VERIFIED_*` keys that they write.

### The schedule

A pipeline schedule on `main` starts the image pipeline every night. The image schedule has these settings:

- **Interval pattern**: once each night, for example `0 4 * * *` in UTC.
- **Target branch**: `main`. Only `main` promotes, and only a scheduled pipeline on `main` posts failures to Slack.
- **Variables**: `BUILD_HELPER_IMAGES` with the value `true`.
- **Activated**: on.

Set the `AGENT_NIGHTLY`, `SMP_NIGHTLY`, and `FUZZ_SCHEDULED` schedules to start after the image pipeline usually ends.
Then they test the images that the image pipeline promoted. A pipeline with `BUILD_HELPER_IMAGES=true` holds only the
image jobs, so don't add that variable to another schedule or as a project variable. A `BUILD_HELPER_IMAGES` schedule on
another branch builds every image and promotes none, so don't make one.

If the schedule stops, the [freshness check](#the-freshness-check) fails about three days later.

### Two image pipelines at once

Two image pipelines can run on `main` at the same time, for example the schedule and a pipeline that someone started by
hand. Each one promotes the digest that it verified, so the last promote job to run sets `:latest`.

The promote jobs of every image share the resource group `ci-image-promote`, so only one of them runs at a time. GitLab
runs the waiting jobs of a resource group in the order of its process mode. With `oldest_first`, the promote job of the
newer pipeline runs last. A maintainer sets the process mode once, through the API:

```shell
curl --request PUT --header "PRIVATE-TOKEN: <token>" \
  "https://gitlab.ddbuild.io/api/v4/projects/DataDog%2Fsaluki/resource_groups/ci-image-promote?process_mode=oldest_first"
```

The resource group orders only the jobs that wait at the same time. If the newer pipeline promotes before the promote
job of the older pipeline starts, the older pipeline still moves `:latest` back to its own digest. So don't start an
image pipeline on `main` by hand while the scheduled one runs. If it happens, run one more image pipeline after both
end.

### When a job fails

A failed job makes the image pipeline fail. No image job uses `allow_failure`, so the promote job of that image doesn't
run, and `:latest` stays on the last image that passed. Each image promotes on its own, so a failure in one image
doesn't stop the others. In a scheduled pipeline on `main`, `notify-ci-images-failure` posts to `#agent-data-plane` in
Slack.

To find the cause, open the failed job. A verify job runs every check, and the end of its log lists each check that
failed.

### The freshness check

When the image pipeline fails, the jobs that use the image keep working on the old `:latest`. The
`check-ci-images-freshness` job finds an image that stays old. It runs in the `AGENT_NIGHTLY` pipeline, which runs the
full test suite on `main` every night. For each image, it reads the creation time from the `linux/amd64` image config
of `:latest` and prints the age of the image. It fails when an image is more than 72 hours old, which means that the
last three image pipelines didn't promote it. Then the nightly pipeline fails, and `notify-nightly-failure` posts to
`#agent-data-plane` in Slack.

To fix a stale image, find the failed job in the image pipelines on `main` and fix its cause. Then run an image
pipeline on `main` to promote the image.

The limit expects the image schedule to run every night. If the schedule runs less often, increase
`CI_IMAGES_MAX_AGE_HOURS` in `.gitlab/images/ci-images.yml`, or the check fails.

Tag pipelines run `check-adp-app-base-freshness`, which checks only `adp-app-base`, with the same 72-hour limit. The
public images of a release build on that image, so a stale image can put old CA certificates in the release. Every
branch, including each `releases/X.Y.x` branch, builds its public images on the `adp-app-base:latest` that `main`
promotes. So the job also checks that this image has the Ubuntu release of `PUBLIC_BASE_IMAGE` on the tag's branch.
The job has `allow_failure`, so a problem shows a warning and doesn't block the release. If the Ubuntu release is
different, don't publish the tag's public images.

To build the release on a fresh image, fix the image pipeline and run it on `main`. Then, in the tag pipeline, retry
these jobs in this order. Wait until each step passes before you start the next one:

1. `build-adp-image-amd64`, `build-adp-image-arm64`, `build-adp-image-fips-amd64`, and `build-adp-image-fips-arm64`.
2. `build-adp-image` and `build-adp-image-fips`.
3. `build-bundled-agent-adp-image`.
4. `test-integration` and `run-correctness-tests`.
5. `check-adp-app-base-freshness`.

Do this before you publish. Don't run a new pipeline for the tag. A new pipeline also
builds the internal images again, and publishes them to production under the same version.

When you add an image to the image pipeline, add its name to `CI_IMAGES_TO_CHECK` of `check-ci-images-freshness`. Do
this also for a parent image that no job uses. When `base-ci` fails, its children don't build, so the check reports
`general-ci` and `smp-ci` too. Fix `base-ci` first. `general-ci` adds no layer, so it has the creation time of the
`base-ci` image that it builds on. The check fails until an image pipeline on `main` promotes the new image, so run one
after the change merges.

To run the check on your computer, sign in to `registry.ddbuild.io` with `crane`. Then run the script with the
variables of `check-ci-images-freshness` in `.gitlab/images/ci-images.yml`, for example:

```shell
SALUKI_IMAGE_REPO_BASE=registry.ddbuild.io/saluki CI_IMAGES_MAX_AGE_HOURS=72 \
  CI_IMAGES_TO_CHECK="build-ci base-ci general-ci smp-ci adp-app-base" \
  bash ci/tooling/check-ci-images-freshness.sh
```

## Change an image

1. Change the `Dockerfile` or the install scripts under `ci/images/scripts/`. Pin the version of each tool that you
   add.
2. Add a check for the new tool to the image's `verify.sh`. Run the checks of Rust, Cargo, and Python tools, and the
   checks that run apt, through `offline`, from `ci/images/definitions/verify-lib.sh`.
3. Test the change from your branch, as [Test a change from a branch](#test-a-change-from-a-branch) shows.
4. Merge the change. The next image pipeline on `main` promotes the image. To promote it sooner, run a pipeline on
   `main` with `BUILD_HELPER_IMAGES=true`.

A new version of a Cargo tool that `make cargo-preinstall` pins reaches `build-ci` in the next image pipeline. Until
then, CI jobs build the new version from source. In the same way, until a new `RUST_NIGHTLY_VERSION` or
`RUST_AIX_NIGHTLY_VERSION` reaches `build-ci`, the jobs that use it install the toolchain, and the Miri jobs build the
Miri sysroot.

### Add an image

1. Add a definition directory under `ci/images/definitions/`, with a `Dockerfile` and a `verify.sh`. The `verify.sh`
   sources `verify-lib.sh`, runs `check` for each tool, and calls `finish` last.
2. In `.gitlab/images/ci-images.yml`, add a `.<image>-image-variables` template with `IMAGE_NAME`, `IMAGE_DIR`, and
   `IMAGE_KEY`. A dotenv key can hold only letters, digits, and underscores, so `IMAGE_KEY` is the image name in upper
   case, with underscores instead of dashes.
3. Add the generate, verify, and promote jobs of the image. The verify job sets `parallel:matrix`, with `VERIFY_ARCH`
   and `VERIFY_RUNNER` for each runner that the consumers use. The promote job needs every verify job of the image.
4. For a child image, follow [Child images](#child-images).
5. Add a `SALUKI_<IMAGE>_IMAGE` variable to `.gitlab-ci.yml`, and add the image to `CI_IMAGES_TO_CHECK`.
6. Add the image to the tables on this page.
7. After the change merges, run an image pipeline on `main`. Then `:latest` exists before the next `AGENT_NIGHTLY`
   pipeline, and before a consumer change merges.

## Test a change from a branch

1. Push your branch.
2. In GitLab, open **Build > Pipelines** and start a new pipeline on your branch. Add the variable
   `BUILD_HELPER_IMAGES` with the value `true`. The pipeline builds and verifies every image, and promotes none.
3. Check that every verify job passes.
4. To test the jobs that use an image, run a second pipeline on your branch without `BUILD_HELPER_IMAGES`. Set the
   variable of the image to the candidate, for example
   `SALUKI_BUILD_CI_IMAGE=registry.ddbuild.io/saluki/build-ci:v<pipeline ID>-<short commit SHA>`.
5. Check the jobs that the table below lists for the variable. Search their logs for `apt-get`,
   `syncing channel updates`, `pip install`, and download lines. Only the downloads in [Known gaps](#known-gaps) can
   stay.

| Variable | Jobs to check |
|---|---|
| `SALUKI_BUILD_CI_IMAGE` | The test and check jobs, the correctness and integration test jobs, the ADP image builds, the SMP baseline and comparison builds, and `build-correctness-tools-image-amd64` and `-arm64`. The logs of the ADP image builds and the SMP builds show the statistics of `buildcache --show-stats`. Start `fuzz:infra` by hand. It passes even when a fuzz build fails, so read its log. |
| `SALUKI_GENERAL_CI_IMAGE` | The ADP image builds, `build-correctness-tools-image-amd64` and `-arm64`, and one `push-release-*` job that you start by hand. On a branch, it pushes to `s3://binaries-ddbuild-io-prod/saluki/dev/`. |
| `SALUKI_SMP_CI_IMAGE` | The SMP baseline and comparison builds, `run-benchmarks-adp`, `report-benchmarks-adp`, and `binary-size-analysis` |
| `SALUKI_ADP_APP_BASE_IMAGE` | The public ADP image builds. Compare the public image with a build from `main`: the first layer is the first layer of the mirror, every layer is gzip, and the label keys, `Env`, and `User` are the same. |

A variable that you set for a pipeline overrides the default in `.gitlab-ci.yml`, and one pipeline can set more than one
variable. No job runs on `base-ci`, so `SALUKI_BASE_CI_IMAGE` changes no job. To test a change to `base-ci`, set the
variables of its children to their candidates. The image pipeline builds them on the `base-ci` candidate after that
candidate passes its checks.

To run the checks of `build-ci` on your computer, run its `verify.sh` in the image, from the repository root. The
checks compare the image with the pins in your checkout, so use the candidate that the image pipeline built from the
same commit:

```shell
docker run --rm -v "$PWD:/src" -w /src \
  registry.ddbuild.io/saluki/build-ci:v<pipeline ID>-<short commit SHA> \
  bash ci/images/definitions/build/verify.sh
```

The checks of `base-ci` run the same way. The checks of `general-ci` and `smp-ci` also need a
Docker daemon, and those of `smp-ci` need an amd64 computer.

The layer check of `adp-app-base` runs outside the image. Sign in to `registry.ddbuild.io` with `crane`, and set
`BASE_IMAGE` to the mirror image that the candidate was built on, pinned by digest. The `base-image.txt` artifact of
`generate-adp-app-base-image` has it:

```shell
CANDIDATE_IMAGE=registry.ddbuild.io/saluki/adp-app-base:v<pipeline ID>-<short commit SHA> \
  BASE_IMAGE="$(cat base-image.txt)" \
  bash ci/images/definitions/adp-app-base/verify-layers.sh
```

## Roll back an image

To roll back an image, find the last pipeline on `main` that promoted a good version of it. Retry the
`promote-<image>-image` job of that pipeline. The job moves `:latest` back to the verified digest of that pipeline, so
that image must still be in the registry.

The promote job reads the digest from the dotenv reports of the verify jobs of its pipeline. If those artifacts have
expired, the job finds no digest and fails. Then tag the digest by hand. Copy the `VERIFIED_<IMAGE>_<ARCH>` digest
from the log of a verify job of that pipeline, and run:

```shell
crane tag registry.ddbuild.io/saluki/<image>@<digest> latest
```

A rollback of a parent doesn't change its children. Their `:latest` keeps the files of the parent that they built on.
To roll back a child too, retry its promote job in the same pipeline.

The next image pipeline promotes a new candidate again. Fix the cause first, or deactivate the schedule until the fix
merges. The [freshness check](#the-freshness-check) fails when the image that you roll back to becomes more than 72
hours old, and it stays red until the image pipeline promotes a new image. When the schedule is off, the image
pipeline promotes no image, so the freshness check fails for every image 72 hours after the last image pipeline.

## Known gaps

The image pipeline doesn't cover everything yet. Each gap below is a follow-up.

CI jobs still download these at run time:

- Images from Docker Hub:
  - the `docker/dockerfile:1.29` frontend, which the `# syntax=` line of `docker/Dockerfile.agent-data-plane`,
    `docker/Dockerfile.correctness-tools`, and `docker/Dockerfile.datadog-agent` names;
  - the `moby/buildkit` image of each builder that `docker buildx create --driver docker-container` makes;
  - the `kindest/node` image of each kind cluster that a test makes;
  - the `datadog/agent-dev` images of `build-bundled-agent-adp-image` and the Windows jobs.
- The tools that the macOS and Windows jobs install.
- Crates from crates.io, the advisory database of `cargo deny`, and files from GitHub. These include the `-Zbuild-std`
  dependencies of `check-aix-cross`. Each ADP image build also downloads its crates, because each build job makes a new
  `buildx` builder with empty Cargo cache mounts.
- The `smp` binary, which the SMP jobs copy from S3. To put it in `smp-ci`, a job of the image pipeline can fetch it
  through the SSM-based AWS profile.
- `pandoc`, which the `release-notes.yml` GitHub workflow installs with apt.

These gaps are also open:

- The pinned pr-commenter, `14692290-a6440fd1`, pins `boto3==1.14.53`. Its `botocore` and `urllib3` don't load on
  Python 3.12, the Python of Ubuntu 24.04, so `ci/images/scripts/install-pr-commenter.sh` replaces them, and `boto3`,
  in the virtual environment of the package. A newer pr-commenter doesn't need that. It posts through the pr-commenter
  service unless it gets `--legacy`, so test the three jobs of `.gitlab/benchmark.yml` that post comments in an
  override pipeline when you move to it.
- The image layers aren't reproducible. Each rebuild of `build-ci` changes the digests of its own layers, because of
  file times, so runners pull those layers again each night. `SOURCE_DATE_EPOCH` with timestamp rewriting can fix this.
  It also sets `created` in the image config, so the freshness check then needs another source for the build time,
  such as a label.
- Jobs use `:latest` by tag. A runner that keeps a cached `:latest` can run a job on an older image. A job log shows
  the effective pull policy of its runner. If the runners reuse cached images, pin the consumers by digest.
- `DOCKER_BUILD_IMAGE` is on Ubuntu 22.04. Move it to Ubuntu 24.04.
- `build-ci` pins the Agent build image by tag in its `Dockerfile`, and the image pipeline doesn't change that pin.
  Move the pin to a current Agent build image.
- The final stage of `docker/Dockerfile.agent-data-plane` sets `USER root` for apt, and doesn't set the user again, so
  the ADP images run as root.
- `lib/saluki-io/fuzz/README.md` copies the `RUST_NIGHTLY_VERSION` pin, and installs `cargo-fuzz` without a version.
  Move its content to [Fuzzing](./testing.md#fuzzing), and point to the pins of the `Makefile`.
