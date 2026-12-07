#!/usr/bin/env bash
#
# Checks an smp-ci image from inside it. The `verify-smp-ci-image` job runs this script in the candidate image, on an
# amd64 Docker-in-Docker runner, before the candidate can become `:latest`.

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
# shellcheck source=ci/images/definitions/verify-lib.sh
source "${repo_root}/ci/images/definitions/verify-lib.sh"
cd "${repo_root}"

rust_version="$(grep -m 1 '^channel' rust-toolchain.toml | cut -d '"' -f 2)"

# Loads the entry point of pr-commenter with the interpreter of its script, and doesn't run it. Its `--help` exits
# with an error.
pr_commenter_loads() {
    local script interpreter
    script="$(command -v pr-commenter)" || return 1
    read -r -a interpreter < <(sed -n '1s/^#!//p' "$(readlink -f "${script}")")
    echo "${script} runs with ${interpreter[*]}"
    offline "${interpreter[@]}" -I -c 'import sys
from importlib.metadata import entry_points
found = entry_points(group="console_scripts", name="pr-commenter")
for entry_point in found:
    entry_point.load()
sys.exit(0 if found else 1)'
}

# `analyze-binary-size.py` reads the workspace crates with `cargo metadata`. The toolchain must not download a
# component of `rust-toolchain.toml`.
workspace_metadata() {
    offline cargo metadata --no-deps --format-version 1 >/dev/null
}

base_ci_checks
check "bloaty" bloaty --version
check "pr-commenter" pr_commenter_loads
check "objcopy" objcopy --version
check "strip" strip --version
check "python3" offline python3 --version
check "analyze-binary-size.py" offline python3 ci/tooling/analyze-binary-size.py --help
check "build-smp-report.py" offline python3 ci/tooling/build-smp-report.py --help

check "rustc ${rust_version}" expect_output "rustc ${rust_version}" offline rustc --version
check "cargo ${rust_version}" expect_output "cargo ${rust_version}" offline cargo --version
check "clippy" offline cargo clippy --version
check "rustfmt" offline cargo fmt --version
check "cargo metadata of the workspace" workspace_metadata

check "the Docker daemon" docker version
check "a buildx build with the docker-container driver" buildx_smoke_build

finish
