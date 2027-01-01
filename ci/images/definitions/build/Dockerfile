# The `build-ci` image: the image of most CI jobs, and the build stage of every ADP image build (see `BUILD_IMAGE` in
# `docker/Dockerfile.agent-data-plane`).
#
# The image starts from plain Ubuntu, and copies only a few parts of the Datadog Agent Linux build image. The most
# important part is the crosstool-NG toolchain under `/opt/toolchains/<arch>`, which targets an old glibc (x86_64 ->
# glibc 2.17, aarch64 -> glibc 2.23). ADP is built with that toolchain (see
# docker/scripts/agent-data-plane/build/targets/*-unknown-linux-gnu.sh), so its glibc floor follows the Agent's. The
# Agent build image holds about 3 GB of tools that we don't use, and an ADP image build pulls its build stage into an
# empty Docker daemon each time. So we don't build on top of it.
ARG BASE_IMAGE=ubuntu:24.04
ARG AGENT_BUILD_IMAGE=registry.ddbuild.io/ci/datadog-agent-buildimages/linux:v123467524-627631bf

# Create a helper image with all of our CI scripts that we'll bindmount on `RUN` commands as needed.
#
# This lets us avoid having to actually copy them into a layer that makes it into the final image.
FROM scratch AS ci-scripts
COPY --chmod=+x ci/images/scripts/*.sh /

FROM ${AGENT_BUILD_IMAGE} AS agent-build-image

# The crosstool-NG toolchain of the architecture of the image. No job builds for the other architecture.
FROM scratch AS toolchain-amd64
COPY --from=agent-build-image /opt/toolchains/x86_64 /opt/toolchains/x86_64

FROM scratch AS toolchain-arm64
COPY --from=agent-build-image /opt/toolchains/aarch64 /opt/toolchains/aarch64

FROM toolchain-${TARGETARCH} AS toolchain

# buildcache, the compiler cache of the ADP image builds. It links OpenSSL, libstdc++, and libgcc_s statically, so its
# build dependencies stay out of the image.
FROM ${BASE_IMAGE} AS buildcache
RUN --mount=type=bind,from=ci-scripts,target=/scripts \
    apt-get update && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      ca-certificates cmake g++ git libssl-dev ninja-build && \
    BUILDCACHE_STATIC=1 /scripts/install-buildcache.sh

FROM ${BASE_IMAGE}

ARG RUST_VERSION=1.96.0
ARG TARGETARCH

# The plain `/root/.cargo` layout that our install scripts and Makefile assume, and that the build caches of
# docker/Dockerfile.agent-data-plane mount at (`/root/.cargo/registry`, `/root/.cargo/git`).
#
# `PKG_CONFIG_LIBDIR` is empty, as in the Agent build image, so that pkg-config finds no library of the image and every
# native dependency builds its vendored copy. `XDG_CACHE_HOME` fixes where the Miri sysroot goes, whatever `HOME` a job
# has.
ENV CARGO_HOME=/root/.cargo \
    RUSTUP_HOME=/root/.rustup \
    CARGO_INSTALL_ROOT=/root/.cargo \
    XDG_CACHE_HOME=/root/.cache \
    PKG_CONFIG_LIBDIR= \
    PATH="/root/.cargo/bin:/usr/local/go/bin:/opt/toolchains/x86_64/bin:/opt/toolchains/aarch64/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"

# The host C toolchain (for build scripts, procedural macros, and the correctness tools), the tools that native
# dependencies use to build, and the tools that the jobs and our install scripts use.
RUN --mount=type=bind,from=ci-scripts,target=/scripts \
    apt-get update && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      build-essential binutils ca-certificates cmake gcc g++ linux-libc-dev llvm make ninja-build perl pkg-config \
      bzip2 curl file git gnupg2 jq procps tzdata unzip xz-utils zstd \
      python3 python3-pip python3-venv && \
    /scripts/clean-temporary-caches.sh

# The parts of the Agent build image that we use:
#
# - the crosstool-NG toolchain;
# - Go, which the FIPS build of AWS-LC needs;
# - Vault, which fuzz:infra uses to get the token of the fuzzing platform;
# - the AWS CLI and datadog-ci, which the jobs use to upload artifacts and test results.
COPY --from=toolchain /opt/toolchains /opt/toolchains
COPY --from=agent-build-image /usr/local/go /usr/local/go
COPY --from=agent-build-image /usr/bin/vault /usr/bin/vault
COPY --from=agent-build-image /usr/local/aws-cli /usr/local/aws-cli
COPY --from=agent-build-image /usr/local/bin/datadog-ci /usr/local/bin/datadog-ci
RUN ln -s /usr/local/aws-cli/v2/current/bin/aws /usr/local/bin/aws

COPY --from=buildcache /usr/local/bin/buildcache /usr/local/bin/buildcache

# Pre-install the Python dependencies our tooling needs (requirements.txt), so jobs don't pay to download them on every
# run. They go to the system interpreter, which is what the Makefile falls back to when there is no local virtualenv,
# and the versions stay pinned to the same file developers install from.
#
# - `--break-system-packages`, because Ubuntu marks its interpreter as externally managed. In a single-purpose CI image
#   that is exactly what we want.
# - `--ignore-installed`, because `python3-pip` brings some packages as dpkg packages. pip can't uninstall those, because
#   they have no RECORD file, and fails rather than upgrading them. This installs our pinned versions alongside, into
#   /usr/local/lib, which precedes the distro's dist-packages on `sys.path`.
RUN --mount=type=bind,source=requirements.txt,target=/tmp/requirements.txt \
    --mount=type=bind,from=ci-scripts,target=/scripts \
    pip3 install --no-cache-dir --break-system-packages --ignore-installed --requirement /tmp/requirements.txt && \
    /scripts/clean-temporary-caches.sh

# Install the Docker CLI directly, as well as the CI-specific credential helper.
# Also install kind (Kubernetes in Docker), used for kind-based correctness tests.
RUN --mount=type=bind,from=ci-scripts,target=/scripts \
    /scripts/install-docker-cli.sh && \
    /scripts/install-kind.sh && \
    /scripts/clean-temporary-caches.sh

# Install protoc.
RUN --mount=type=bind,from=ci-scripts,target=/scripts \
    /scripts/install-protoc.sh

# Install vale (prose linter), used for documentation lint checks.
RUN --mount=type=bind,from=ci-scripts,target=/scripts \
    /scripts/install-vale.sh

# Install dd-sts, which the test jobs use to upload their results.
RUN --mount=type=bind,from=ci-scripts,target=/scripts \
    /scripts/install-dd-sts.sh /usr/local/bin

# Install Rust and common Cargo tooling that we depend on.
RUN --mount=type=bind,from=ci-scripts,target=/scripts \
    /scripts/install-rust.sh && \
    /scripts/clean-temporary-caches.sh

# Pre-install the pinned nightly toolchains and the Miri sysroot. The sysroot goes to `${XDG_CACHE_HOME}/miri`.
#
# `cargo miri setup` rebuilds the sysroot when a file time in `rust-src` changes, and image layers keep file times only
# to the second. So we install the toolchains first, set those times to a whole second, and then build the sysroot.
RUN --mount=type=bind,source=Makefile,target=/tmp/Makefile \
    --mount=type=bind,source=bin/agent-data-plane/Cargo.toml,target=/tmp/bin/agent-data-plane/Cargo.toml \
    --mount=type=bind,from=ci-scripts,target=/scripts \
    CI=true make -C /tmp ensure-rust-aix-nightly ensure-rust-miri-toolchain && \
    find ${RUSTUP_HOME}/toolchains/*/lib/rustlib/src -type f -exec touch -m -d "@$(date +%s)" {} + && \
    CI=true make -C /tmp toolchain-preinstall && \
    /scripts/clean-temporary-caches.sh

# Pre-install the relevant Cargo tools we use in the build process.
RUN --mount=type=bind,source=Makefile,target=/tmp/Makefile \
    --mount=type=bind,source=bin/agent-data-plane/Cargo.toml,target=/tmp/bin/agent-data-plane/Cargo.toml \
    --mount=type=bind,from=ci-scripts,target=/scripts \
    CI=true make -C /tmp cargo-preinstall && \
    /scripts/clean-temporary-caches.sh
