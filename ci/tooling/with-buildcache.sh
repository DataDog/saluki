#!/usr/bin/env bash
#
# Runs a command with buildcache as the rustc wrapper, on the shared remote cache of the ADP image builds. The CI jobs
# that extend `.buildcache-test-job` run their build through this script, for example:
#
#   bash ci/tooling/with-buildcache.sh make test
#
# buildcache caches a rustc call only when it emits an rlib or a static library, with `link` and `metadata`. So it
# caches the library crates of `cargo build`, `cargo test`, and `cargo nextest`, but not `cargo check`, `cargo clippy`,
# binaries, test binaries, or procedural macros.
#
# When the image has no buildcache, `BUILDCACHE_REMOTE` isn't set, or the job gets no AWS credentials, the command runs
# without the cache.

set -euo pipefail

if (($# == 0)); then
    echo "Usage: $0 <command> [arguments...]" >&2
    exit 2
fi

without_cache() {
    echo "[!] $1 Running without the compiler cache." >&2
}

if ! command -v buildcache >/dev/null 2>&1; then
    without_cache "The image has no buildcache."
    exec "$@"
fi

if [[ -z "${BUILDCACHE_REMOTE:-}" ]]; then
    without_cache "BUILDCACHE_REMOTE isn't set."
    exec "$@"
fi

# buildcache reads the AWS credential variables. The job gets them from the IAM role of the runner.
if ! credentials="$(aws configure export-credentials --format env)"; then
    without_cache "The job got no AWS credentials."
    exec "$@"
fi
eval "${credentials}"
unset credentials

export RUSTC_WRAPPER=buildcache
# Cargo builds the workspace crates incrementally by default, and buildcache doesn't support incremental builds.
export CARGO_INCREMENTAL=0

echo "[*] Using buildcache $(buildcache --version | head -n 1) with ${BUILDCACHE_REMOTE}."
buildcache --zero-stats >/dev/null

status=0
"$@" || status=$?

buildcache --show-stats || true
exit "${status}"
