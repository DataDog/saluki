#!/usr/bin/env bash
#
# Prepares a Bits Code sandbox to build, check and test this repository.
#
# Bits Code runs a setup script for each repository before its agent starts, and caches the result.
# That script is a text field in the Bits Code settings, under Settings > Repositories >
# Environments, for `github.com/datadog/saluki`. It runs from the repository root.
#
# This file is the source of truth for that field. The field either runs `make sandbox-setup` or
# holds a copy of this file. If it holds a copy, update the copy when you change this file. Use
# "Test Environment" in the settings to try a change before you save it.

set -euo pipefail

# The settings field runs from the repository root. When this runs as a file, start from the root too.
if [[ -f "${BASH_SOURCE[0]:-}" ]]; then
    cd "$(dirname "${BASH_SOURCE[0]}")/../.."
fi

# The setup runner can time out during long steps that print nothing, such as the Miri sysroot build.
(while sleep 20; do echo '[setup] Still working...'; done) &
heartbeat_pid=$!
trap 'kill "$heartbeat_pid"' EXIT

echo '[setup] Installing the pinned Rust toolchain'
rustup toolchain install
rustup show active-toolchain

echo '[setup] Installing protoc, vale and kind'
bash ci/images/scripts/install-protoc.sh
bash ci/images/scripts/install-vale.sh
bash ci/images/scripts/install-kind.sh

echo '[setup] Installing the nightly toolchains, Miri and Cargo tools'
make ensure-rust-miri ensure-rust-aix-nightly cargo-preinstall

echo '[setup] Installing Python tooling'
make ensure-python-venv

echo '[setup] Fetching Cargo and documentation dependencies'
# The setup runner cannot fetch our Git dependencies, so this fetch can fail. The agent session
# fetches them later, so continue.
cargo fetch --locked || echo '[setup] cargo fetch failed; continuing'
bun install --frozen-lockfile
vale sync

echo '[setup] Ready'
