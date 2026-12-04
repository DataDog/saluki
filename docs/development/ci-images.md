# CI images

Most Linux CI jobs run in container images that we build from this repository. Each image holds the tools that its jobs
use, so that the jobs don't install them at run time. `build-ci` is also the build stage of every ADP image build, and
`adp-app-base`, the Ubuntu mirror plus CA certificates, is the base of the public ADP image. This page lists the images,
explains how the image pipeline builds and checks them, and shows how to test a change and how to roll back an image.

## Images

Each image has a definition directory under `ci/images/definitions/`, with a `Dockerfile` and a `verify.sh`. The image
pipeline pushes the image to `registry.ddbuild.io/saluki/<image>`. CI jobs use the `:latest` tag through the
`SALUKI_*_IMAGE` variables in `.gitlab-ci.yml`.

| Image | Definition | Parent | Contents | Used by |
|---|---|---|---|---|
| `build-ci` | `build` | The Ubuntu 24.04 mirror, `PUBLIC_BASE_IMAGE`, pinned by digest when the image builds. It copies a few parts of the Datadog Agent Linux build image, pinned by tag (see [The build image](#the-build-image)). | The crosstool-NG toolchain of its architecture, Go, `datadog-ci`, Vault, and the AWS CLI, from the Agent build image. The C build tools. The Rust toolchain from `rust-toolchain.toml` with `clippy`, `rustfmt`, and the musl target. The nightly toolchains that the `Makefile` pins, which `make toolchain-preinstall` installs: `RUST_NIGHTLY_VERSION` with `rustfmt`, Miri, `rust-src`, and the Miri sysroot, and `RUST_AIX_NIGHTLY_VERSION` with `rust-src` and `rustfmt`. The Cargo tools that `make cargo-preinstall` pins, which include `cargo-fuzz`. Python with `requirements.txt`, `protoc` with the well-known types, Vale, `kind`, the Docker CLI, and `dd-sts`. | The test, lint, correctness, integration, and release check jobs, and `fuzz:infra`. Every ADP image build uses it as its build stage, through `ADP_BUILD_IMAGE`: the shipped images, the SMP baseline and comparison builds, and `build-correctness-tools-image`, which uses it as the `build-prepped` stage of `docker/Dockerfile.correctness-tools`. |
| `general-ci` | `general` | `registry.ddbuild.io/docker:27.3.1` (Ubuntu 22.04) | The Docker CLI with the Datadog fork of `buildx`, `crane`, `ddsign`, and AWS CLI v2. Node.js and `datadog-ci` 3.0.1. | The ADP image builds (`build-adp-image*`) and the `push-release-*` jobs |
| `smp-ci` | `smp` | `registry.ddbuild.io/docker:24.0.4-jammy` (Ubuntu 22.04) | The Rust toolchain from `rust-toolchain.toml`, with the minimal profile. `bloaty`, `pr-commenter`, `binutils`, Python, the AWS CLI, the Docker CLI with `buildx`, and `buildcache`. | The SMP jobs in `.gitlab/benchmark.yml`, and `binary-size-analysis` |
| `buildcache-ci` | `buildcache` | `scratch`, with a builder stage on `registry.ddbuild.io/docker:24.0.4-jammy` | `/buildcache` only. It links only to glibc. | The ADP image builds and the SMP baseline and comparison builds, through the `BUILDCACHE_IMAGE` build argument of `docker/Dockerfile.agent-data-plane` |
| `adp-app-base` | `adp-app-base` | The Ubuntu 24.04 mirror, `PUBLIC_BASE_IMAGE`, pinned by digest when the image builds | The mirror plus the `ca-certificates` package, which the mirror doesn't ship. See [The ADP base image](#the-adp-base-image). | The public ADP image builds (`build-adp-image-amd64`, `build-adp-image-arm64`, and their `-fips` variants), as their application base, through `ADP_PUBLIC_BASE_IMAGE`. The internal ADP images build on GBI. |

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

1. `generate-<image>-image` builds the image for `linux/amd64` and `linux/arm64`. The job pushes the candidate,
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
| `build-ci` | `docker-in-docker:amd64`, because the integration and correctness jobs drive Docker, and `arch:arm64`. On the Docker-in-Docker runner, the job also checks the Docker daemon. |
| `general-ci` | `docker-in-docker:amd64` and `docker-in-docker:arm64`, because its jobs drive Docker |
| `smp-ci` | `docker-in-docker:amd64`, because every job that uses it runs on amd64 |
| `buildcache-ci` | `arch:amd64` and `arch:arm64`. The image is `FROM scratch`, so the job runs on `registry.ddbuild.io/docker:29.4.0-noble` and extracts `/buildcache` from the candidate. |
| `adp-app-base` | `arch:amd64` and `arch:arm64`. `verify-adp-app-base-layers` runs once, on `arch:amd64` in `DOCKER_BUILD_IMAGE`, because it reads the manifests and configs of both architectures from the registry. |

The generate job writes the digest of the candidate to a dotenv report, as `CANDIDATE_DIGEST`. Each verify job pulls
the candidate by that digest, not by its tag, so a retry of generate can't change the image that it checks. Then it
writes that digest as `VERIFIED_<IMAGE>_<ARCH>`, for example `VERIFIED_BUILD_CI_ARM64`, and prints it in its log.
`verify-adp-app-base-layers` writes `VERIFIED_ADP_APP_BASE_LAYERS`. GitLab uploads a dotenv report even when the job
fails, so the last line of each job writes the report.

### The schedule

A pipeline schedule on `main` sets `BUILD_HELPER_IMAGES=true` and starts the image pipeline every night. The
`AGENT_NIGHTLY`, `SMP_NIGHTLY`, and `FUZZ_SCHEDULED` schedules start after it, so they test the images that the image
pipeline promoted.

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

When you add an image to the image pipeline, add its name to `CI_IMAGES_TO_CHECK` of `check-ci-images-freshness`. The
check fails until an image pipeline on `main` promotes the new
image, so run one after the change merges.

To run the check on your computer, sign in to `registry.ddbuild.io` with `crane`. Then run the script with the
variables of `check-ci-images-freshness` in `.gitlab/images/ci-images.yml`, for example:

```shell
SALUKI_IMAGE_REPO_BASE=registry.ddbuild.io/saluki CI_IMAGES_MAX_AGE_HOURS=72 \
  CI_IMAGES_TO_CHECK="build-ci general-ci smp-ci buildcache-ci adp-app-base" \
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

## Test a change from a branch

1. Push your branch.
2. In GitLab, open **Build > Pipelines** and start a new pipeline on your branch. Add the variable
   `BUILD_HELPER_IMAGES` with the value `true`. The pipeline builds and verifies every image, and promotes none.
3. To test the jobs that use an image, run a second pipeline on your branch without `BUILD_HELPER_IMAGES`. Set the
   variable of the image to the candidate, for example
   `SALUKI_BUILD_CI_IMAGE=registry.ddbuild.io/saluki/build-ci:v<pipeline ID>-<short commit SHA>`.

The image variables are `SALUKI_BUILD_CI_IMAGE`, `SALUKI_GENERAL_CI_IMAGE`, `SALUKI_SMP_CI_IMAGE`,
`SALUKI_BUILDCACHE_CI_IMAGE`, and `SALUKI_ADP_APP_BASE_IMAGE`. A variable that you set for a pipeline overrides the
default in `.gitlab-ci.yml`.

To run the checks of `build-ci` on your computer, run its `verify.sh` in the image, from the repository root. The
checks compare the image with the pins in your checkout, so use the candidate that the image pipeline built from the
same commit:

```shell
docker run --rm -v "$PWD:/src" -w /src \
  registry.ddbuild.io/saluki/build-ci:v<pipeline ID>-<short commit SHA> \
  bash ci/images/definitions/build/verify.sh
```

The checks of `general-ci` and `smp-ci` also need a Docker daemon.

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

The next image pipeline promotes a new candidate again. Fix the cause first, or deactivate the schedule until the fix
merges. The [freshness check](#the-freshness-check) fails when the image that you roll back to becomes more than 72
hours old, and it stays red until the image pipeline promotes a new image. When the schedule is off, the image
pipeline promotes no image, so the freshness check fails for every image 72 hours after the last image pipeline.
