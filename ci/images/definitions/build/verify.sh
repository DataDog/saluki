#!/usr/bin/env bash
#
# Checks a build-ci image from inside it. The `verify-build-ci-image` job runs this script in the candidate image, on
# each architecture, before the candidate can become `:latest`.

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
# shellcheck source=ci/images/definitions/verify-lib.sh
source "${repo_root}/ci/images/definitions/verify-lib.sh"
cd "${repo_root}"

# Prints the value of an `export NAME ?= value` line in the Makefile.
makefile_value() {
    sed -nE "s/^export $1 \?= (.+)$/\1/p" Makefile | head -n 1
}

# The ADP build gets the well-known types through the default include path of protoc, `/usr/include`.
well_known_types() {
    local dir status=0
    dir="$(mktemp -d)" || return 1
    printf '%s\n' 'syntax = "proto3";' 'import "google/protobuf/timestamp.proto";' \
        'message T { google.protobuf.Timestamp t = 1; }' >"${dir}/t.proto"
    protoc --proto_path="${dir}" --descriptor_set_out=/dev/null t.proto || status=1
    rm -rf "${dir}"
    return "${status}"
}

# Prints the installed components of a toolchain, and fails if one of the given components is missing.
installed_components() {
    local toolchain="$1" installed component status=0
    shift
    installed="$(offline rustup component list --toolchain "${toolchain}" --installed)" || return 1
    echo "${installed}"
    for component in "$@"; do
        if ! grep -Eq "^${component}(-|\$)" <<<"${installed}"; then
            echo "${toolchain} doesn't have ${component}."
            status=1
        fi
    done
    return "${status}"
}

arch="$(uname -m)"
rust_version="$(grep -m 1 '^channel' rust-toolchain.toml | cut -d '"' -f 2)"
nightly="$(makefile_value RUST_NIGHTLY_VERSION)"
aix_nightly="$(makefile_value RUST_AIX_NIGHTLY_VERSION)"
cargo_fuzz_version="$(makefile_value CARGO_TOOL_VERSION_cargo-fuzz)"
scripts=ci/images/scripts
dd_sts_version="$(pinned_value "${scripts}/install-dd-sts.sh" VERSION)"

check "that the job runs as root" test "$(id -u)" -eq 0

# The Dockerfile installs `requirements.txt` into the system interpreter, and the jobs run the `python3` on PATH.
check "that python3 on PATH is /usr/bin/python3" test "$(command -v python3)" = /usr/bin/python3
check "requirements.txt in /usr/bin/python3" offline /usr/bin/python3 -I - requirements.txt <<'PY'
import importlib
import importlib.metadata as metadata
import re
import sys


def normalize(name):
    return re.sub(r"[-_.]+", "-", name).lower()


modules = metadata.packages_distributions()
failed = False
for line in open(sys.argv[1], encoding="utf-8"):
    requirement = line.split("#", 1)[0].strip()
    if not requirement:
        continue
    name, _, pinned = (part.strip() for part in requirement.partition("=="))
    try:
        installed = metadata.version(name)
    except metadata.PackageNotFoundError:
        print(f"{name}: not installed")
        failed = True
        continue
    print(f"{name}=={installed}")
    if pinned and installed != pinned:
        print(f"{name}: requirements.txt pins {pinned}")
        failed = True
    for module, dists in sorted(modules.items()):
        if module.isidentifier() and not module.startswith("_") and normalize(name) in map(normalize, dists):
            try:
                importlib.import_module(module)
            except Exception as error:
                print(f"{name}: cannot import {module}: {error}")
                failed = True
sys.exit(1 if failed else 0)
PY

check "rustc ${rust_version}" expect_output "rustc ${rust_version}" offline rustc --version
check "cargo ${rust_version}" expect_output "cargo ${rust_version}" offline cargo --version
check "clippy" offline cargo clippy --version
check "rustfmt" offline cargo fmt --version
check "the ${arch} gnu and musl targets" offline rustup target add --toolchain "${rust_version}" \
    "${arch}-unknown-linux-gnu" "${arch}-unknown-linux-musl"
check "the pinned toolchains and Cargo tools" offline env CI=true AUTOINSTALL=true \
    make --no-print-directory toolchain-preinstall cargo-preinstall
check "the components of ${nightly}" installed_components "${nightly}" miri rust-src rustfmt
check "the components of ${aix_nightly}" installed_components "${aix_nightly}" rust-src rustfmt
check "that the Miri sysroot is current" expect_output "A sysroot for Miri is already available" \
    offline cargo "+${nightly}" miri setup
check "make check-fmt" offline make --no-print-directory check-fmt
check "cargo-fuzz" expect_output "${cargo_fuzz_version:+cargo-fuzz ${cargo_fuzz_version}}" \
    offline cargo fuzz --version

check "protoc" expect_output "$(pinned_value "${scripts}/install-protoc.sh" VERSION)" protoc --version
check "the well-known types in /usr/include/google" well_known_types
check "vale" expect_output "$(pinned_value "${scripts}/install-vale.sh" VERSION)" vale --version
check "kind" expect_output "$(pinned_value "${scripts}/install-kind.sh" KIND_VERSION)" kind version
check "the Docker CLI" expect_output "$(pinned_value "${scripts}/install-docker-cli.sh" DOCKER_CLI_VERSION)" \
    docker --version
if [[ "${VERIFY_RUNNER:-}" == docker-in-docker:* ]]; then
    check "the Docker daemon" docker version
fi
check "datadog-ci" datadog-ci version
check "dd-sts" expect_output "${dd_sts_version:+dd-sts ${dd_sts_version}}" dd-sts version
check "Vault" vault version
check "the AWS CLI" aws --version
check "Go" go version
check "buildcache" buildcache --version
check "CMake" cmake --version
check "Perl" perl --version
check "the host C compiler" cc --version
check "jq" jq --version
check "Git" git --version
check "the ${arch} crosstool-NG GCC" "/opt/toolchains/${arch}/bin/${arch}-unknown-linux-gnu-gcc" --version
# An empty `PKG_CONFIG_LIBDIR` stops pkg-config from finding the libraries of this image. Unset, it finds them.
check "that PKG_CONFIG_LIBDIR is set and empty" test "${PKG_CONFIG_LIBDIR-unset}" = ""
check "the glibc floor of a test build for ${arch}-unknown-linux-gnu" \
    glibc_floor "${arch}-unknown-linux-gnu" "${rust_version}"

finish
