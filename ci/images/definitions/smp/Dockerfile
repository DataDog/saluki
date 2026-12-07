# The `smp-ci` image, for the SMP jobs and `binary-size-analysis` in `.gitlab/benchmark.yml`. `base-ci` supplies the
# Docker CLI, the AWS CLI, Git, and jq. This image adds the tools of the binary size analysis and the PR comments.
#
# The image pipeline builds this image as a child of `base-ci`, for amd64 only (see docs/development/ci-images.md).
ARG BASE_IMAGE=registry.ddbuild.io/saluki/base-ci:latest

# The install scripts, which `RUN` steps bind-mount, so that they don't go into a layer.
FROM scratch AS ci-scripts
COPY --chmod=+x ci/images/scripts/*.sh /

# bloaty has no release binaries, so we build it from source. Its build tools stay in this stage.
FROM ${BASE_IMAGE} AS bloaty-builder

RUN --mount=type=bind,from=ci-scripts,target=/scripts \
    apt-get update && \
    apt-get install -y --no-install-recommends bzip2 cmake g++ ninja-build && \
    /scripts/install-bloaty.sh

FROM ${BASE_IMAGE}

ENV PATH="/root/.cargo/bin:${PATH}"

# `analyze-binary-size.py` needs Python, and `objcopy` and `strip` from binutils.
RUN --mount=type=bind,from=ci-scripts,target=/scripts \
    apt-get update && \
    apt-get install -y --no-install-recommends binutils python3 && \
    /scripts/clean-temporary-caches.sh

# The Rust toolchain of `rust-toolchain.toml`, with its components, for `cargo metadata` in `analyze-binary-size.py`.
# `rustup toolchain install` with no toolchain installs the one that the file names, with its components.
RUN --mount=type=bind,source=rust-toolchain.toml,target=/tmp/rust/rust-toolchain.toml \
    --mount=type=bind,from=ci-scripts,target=/scripts \
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --default-toolchain none && \
    cd /tmp/rust && rustup toolchain install && rustup show active-toolchain && \
    /scripts/clean-temporary-caches.sh

# The pr-commenter package installs its Python dependencies into its own virtual environment, so the externally managed
# Python of Ubuntu 24.04 (PEP 668) doesn't block pip.
RUN --mount=type=bind,from=ci-scripts,target=/scripts \
    /scripts/install-pr-commenter.sh && \
    rm -rf /root/.cache/pip && \
    /scripts/clean-temporary-caches.sh

COPY --from=bloaty-builder /usr/local/bin/bloaty /usr/local/bin/bloaty
