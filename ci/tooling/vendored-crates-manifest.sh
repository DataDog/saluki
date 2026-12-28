#!/usr/bin/env bash
#
# Prints the path of the manifest of a throwaway package that depends on the published release of each vendored crate,
# for cargo-deny to check against advisories. A vendored crate builds from a local path, so cargo-deny doesn't match it
# against the advisory database. The release that the copy holds still has the advisories of the published crate.
#
# Usage: vendored-crates-manifest.sh <repository root>
#
# Prints nothing if the repository has no vendored crates. The package is in `target/vendored-crates` of the repository,
# which each run replaces. Its own `[workspace]` table keeps it out of the repository's workspace, so
# `[patch.crates-io]` doesn't apply to it.

set -euo pipefail

root="${1:?usage: $0 <repository root>}"
if [[ ! -f "${root}/lib/prost/Cargo.toml" ]]; then
    exit 0
fi

version="$(cargo read-manifest --manifest-path "${root}/lib/prost/Cargo.toml" | jq -r .version)"
dir="${root}/target/vendored-crates"
rm -rf "${dir}"
mkdir -p "${dir}/src"
: > "${dir}/src/lib.rs"
# deny.toml resolves the graph with the `fips` feature, so the package needs one too.
cat > "${dir}/Cargo.toml" <<MANIFEST
[package]
name = "vendored-crates"
version = "0.0.0"
edition = "2021"
publish = false

[workspace]

[dependencies]
prost = { version = "=${version}", default-features = false }

[features]
fips = []
MANIFEST
(cd "${dir}" && cargo generate-lockfile --quiet)
echo "${dir}/Cargo.toml"
