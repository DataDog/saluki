#!/usr/bin/env bash
# Puts the macOS integration harness (panoramic, datadog-intake and millstone) in target/release/.
#
# Without HARNESS_CACHE_WAIT, the script builds the harness. With it, the script installs the harness from the harness
# cache, and waits up to HARNESS_CACHE_WAIT seconds for build-macos-harness-arm64 to publish it. With a wait of 0, the
# script looks once. When the cache has no harness:
#
# - if the build job failed, the script fails
# - otherwise, for example when the wait ends or the script can't read the cache, the script builds the harness
#
# When HARNESS_CACHE_PUBLISH is "true" and the job runs on the default branch, the script publishes the harness that it
# builds, for all pipelines. When the upload fails, the script prints a warning and continues.
#
# See "The macOS harness cache" in docs/development/panoramic.md.
set -euo pipefail

# The exit code of `harness_cache.py fetch` when the harness build job of the pipeline failed.
readonly FETCH_BUILD_FAILED=3

if [[ -n "${HARNESS_CACHE_WAIT:-}" ]]; then
    status=0
    python3 ci/tooling/harness_cache.py fetch --wait "$HARNESS_CACHE_WAIT" || status=$?
    case "$status" in
        0) exit 0 ;;
        "$FETCH_BUILD_FAILED") exit 1 ;;
        *) echo "[*] The harness cache can't give this job a harness, so this job builds the harness." ;;
    esac
fi

make build-integration-harness-host

if [[ "${HARNESS_CACHE_PUBLISH:-}" == "true" ]]; then
    if [[ -n "${CI_COMMIT_BRANCH:-}" && "${CI_COMMIT_BRANCH}" == "${CI_DEFAULT_BRANCH:-}" ]]; then
        python3 ci/tooling/harness_cache.py publish ||
            echo "WARNING: could not publish the harness; the job continues with the harness that it built" >&2
    else
        echo "[*] This job isn't on the default branch, so it doesn't publish the harness."
    fi
fi
