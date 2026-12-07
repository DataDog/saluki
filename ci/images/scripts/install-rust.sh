#!/usr/bin/env bash
#
# Installs rustup and the Rust toolchain that `RUST_VERSION` names. The image installs the pinned nightly toolchains
# afterwards, with `make toolchain-preinstall`.
#
set -euo pipefail
set -x

# Install rustup itself, but without any toolchains.
curl https://sh.rustup.rs -sSf | sh -s -- -y --default-toolchain none

# Update our path so we can use Cargo commands.
export PATH="/root/.cargo/bin:${PATH}"

# Install the default toolchain, which is provided via the `RUST_VERSION` environment variable. The
# host gnu target it installs is the one we build ADP for; the old-glibc floor comes from the build
# image's crosstool-NG toolchain at link/compile time, not from a separate Rust target.
rustup toolchain install --profile minimal --component clippy,rustfmt ${RUST_VERSION}

# Panoramic's courier is built as a static musl binary (`make build-courier`).
rustup target add --toolchain ${RUST_VERSION} "$(uname -m)-unknown-linux-musl"
