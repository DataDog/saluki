#!/usr/bin/env bash
#
# Checks a build-ci image from inside it. The `verify-build-ci-image` job runs this script in the candidate image, on
# each architecture, before the candidate can become `:latest`.

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
# shellcheck source=ci/images/definitions/verify-lib.sh
source "${repo_root}/ci/images/definitions/verify-lib.sh"
cd "${repo_root}"

arch="$(uname -m)"
rust_version="$(grep -m 1 '^channel' rust-toolchain.toml | cut -d '"' -f 2)"
scripts=ci/images/scripts

check "that the job runs as root" test "$(id -u)" -eq 0

# The `.bashrc` of the Agent build image activates a conda environment, and a job shell can source it. Log the
# `python3` that the job gets. The Dockerfile installs `requirements.txt` into the system interpreter.
echo "[*] python3 on PATH: $(command -v python3 || echo none) ($(python3 --version 2>&1 || true))"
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
check "the pinned Cargo tools" offline env CI=true AUTOINSTALL=true make --no-print-directory cargo-preinstall

check "protoc" expect_output "$(pinned_value "${scripts}/install-protoc.sh" VERSION)" protoc --version
check "vale" expect_output "$(pinned_value "${scripts}/install-vale.sh" VERSION)" vale --version
check "kind" expect_output "$(pinned_value "${scripts}/install-kind.sh" KIND_VERSION)" kind version
check "the Docker CLI" docker --version
if [[ "${VERIFY_RUNNER:-}" == docker-in-docker:* ]]; then
    check "the Docker daemon" docker version
fi
check "datadog-ci" datadog-ci version
check "Vault" vault version
check "the AWS CLI" aws --version
check "Go" go version
check "CMake" cmake --version
check "jq" jq --version
check "Git" git --version
check "the ${arch} crosstool-NG GCC" "/opt/toolchains/${arch}/bin/${arch}-unknown-linux-gnu-gcc" --version

finish
