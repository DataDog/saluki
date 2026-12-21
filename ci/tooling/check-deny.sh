#!/usr/bin/env bash
#
# Runs cargo-deny's bans/licenses/sources checks strictly (any failure blocks), and runs the
# advisories check with the following policy:
#
#   - On `main`, or a tagged release build, or when run outside of CI (i.e. locally), advisories
#     are strict too: any outstanding advisory fails, so regressions on trunk stay visible until
#     fixed.
#   - On any other branch (a pull request), we only fail on advisories that are *new* relative to
#     `main` -- i.e. introduced by this branch. An advisory that already fails on `main` (for
#     example, a freshly-published RUSTSEC entry against a dependency nobody in the PR touched) is
#     reported but does not block the PR, since fixing it isn't something the PR is responsible
#     for.
#
# This avoids blocking unrelated PRs every time a new vulnerability is published against an
# existing dependency, while still catching PRs that introduce a newly-vulnerable dependency.
#
# The advisories check also covers the published release of each vendored crate, which cargo-deny
# doesn't match against advisories on its own. See `vendored-crates-manifest.sh`.

set -euo pipefail

# The `main` checkout below can predate the helper scripts, so they run from this checkout.
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

readonly RETRY_MAX_ATTEMPTS=3
readonly RETRY_BACKOFF_SECONDS=(2 5)

# Logs a transient failure and sleeps for the configured backoff interval before the next attempt.
retry_wait() {
    local attempt="$1"
    local message="$2"
    local output="${3:-}"
    local sleep_seconds="${RETRY_BACKOFF_SECONDS[$((attempt - 1))]}"
    echo "${message} (attempt ${attempt}/${RETRY_MAX_ATTEMPTS}); retrying in ${sleep_seconds}s..." >&2
    if [[ -n "${output}" ]]; then
        printf '%s\n' "${output}" >&2
    fi
    sleep "${sleep_seconds}"
}

# Runs a command and retries non-zero exits up to RETRY_MAX_ATTEMPTS times.
retry_command() {
    local attempt=1 status
    while true; do
        status=0
        "$@" || status=$?
        if [[ "${status}" -eq 0 ]]; then
            return 0
        fi
        if [[ "${attempt}" -ge "${RETRY_MAX_ATTEMPTS}" ]]; then
            return "${status}"
        fi
        retry_wait "${attempt}" "Command failed (exit ${status}): $*"
        attempt=$((attempt + 1))
    done
}

# Returns 0 if a cargo-deny failure is a transient operational or fetch error that is safe to retry.
# Never returns 0 for exit status 0 or for policy and advisory findings.
is_transient_cargo_deny_error() {
    local status="$1"
    local output="$2"

    if [[ "${status}" -gt 1 ]]; then
        return 0
    fi
    if [[ "${status}" -ne 1 ]]; then
        return 1
    fi

    # Never retry when cargo-deny emitted JSON diagnostics, a summary, or a policy error.
    if grep -Eq '"type"[[:space:]]*:[[:space:]]*"(diagnostic|summary)"|(^|[[:space:]])(advisories|bans|licenses|sources)[[:space:]]+FAILED|error\[[A-Z][0-9]+\]:' <<< "${output}"; then
        return 1
    fi

    # Retry exit status 1 only when output confirms a transient HTTP or transport fetch error.
    # Include HTTP 401 because GitHub git-dependency and crates-index fetches intermittently return
    # transient 401 responses in CI before succeeding on retry.
    grep -Eiq \
        '(HTTP[^0-9]*(401|408|429|50[0234])|status( code)?[^0-9]*(401|408|429|50[0234])|failed to fetch|unable to fetch|failed to download|error sending request|transport error|connection reset|connection refused|timed out|unexpected eof|early eof|temporary failure in name resolution|could not resolve host|failed to lookup address information|tls handshake|ssl connect error|remote end hung up unexpectedly|broken pipe)' \
        <<< "${output}"
}

# Runs cargo-deny and retries transient operational or fetch failures. Sets CARGO_DENY_OUTPUT and
# CARGO_DENY_STATUS for the caller. The first argument selects which stream to capture:
#   - `combined`: stdout and stderr together (for human-readable runs)
#   - `stderr`: stderr only, discarding stdout (for `--format json` diagnostics)
exec_cargo_deny_with_retry() {
    local capture_mode="$1"
    shift

    local attempt=1
    while true; do
        CARGO_DENY_STATUS=0
        if [[ "${capture_mode}" == "stderr" ]]; then
            CARGO_DENY_OUTPUT="$(cargo deny "$@" 2>&1 1>/dev/null)" || CARGO_DENY_STATUS=$?
        else
            CARGO_DENY_OUTPUT="$(cargo deny "$@" 2>&1)" || CARGO_DENY_STATUS=$?
        fi
        if [[ "${CARGO_DENY_STATUS}" -eq 0 ]]; then
            return 0
        fi
        if [[ "${attempt}" -lt "${RETRY_MAX_ATTEMPTS}" ]] && is_transient_cargo_deny_error "${CARGO_DENY_STATUS}" "${CARGO_DENY_OUTPUT}"; then
            retry_wait "${attempt}" "cargo-deny hit a transient error (exit ${CARGO_DENY_STATUS})" "${CARGO_DENY_OUTPUT}"
            attempt=$((attempt + 1))
            continue
        fi
        return 0
    done
}

# Runs cargo-deny and retries transient operational or fetch failures. Never retries real policy
# or advisory findings.
run_cargo_deny() {
    exec_cargo_deny_with_retry combined "$@"
    if [[ "${CARGO_DENY_STATUS}" -eq 0 ]]; then
        if [[ -n "${CARGO_DENY_OUTPUT}" ]]; then
            printf '%s\n' "${CARGO_DENY_OUTPUT}"
        fi
        return 0
    fi
    if [[ -n "${CARGO_DENY_OUTPUT}" ]]; then
        printf '%s\n' "${CARGO_DENY_OUTPUT}" >&2
    fi
    return "${CARGO_DENY_STATUS}"
}

# Prints one fingerprint per unique error-level diagnostic found by the advisories check in the
# current working directory, one per line, sorted. Covers every advisory-check diagnostic code
# (vulnerability/unsound/unmaintained/notice advisories, plus yanked crates, which have no
# "advisory" field at all), keyed on the diagnostic code, advisory ID (if any), and affected
# package/version (from the diagnostic's primary label span). Arguments go to cargo-deny before
# `check`, such as `--manifest-path`.
advisory_fingerprints() {
    # cargo-deny writes its JSON diagnostics to stderr (even with --format json), so discard stdout
    # and capture stderr. Exit status 0 means no issues, and exit status 1 with diagnostics means it
    # found advisories to report below. Any other exit status or a confirmed fetch error without
    # diagnostics is an operational failure, which we retry before failing so it is never treated as
    # "no advisories found".
    exec_cargo_deny_with_retry stderr "$@" --format json check advisories
    if [[ "${CARGO_DENY_STATUS}" -gt 1 ]] || is_transient_cargo_deny_error "${CARGO_DENY_STATUS}" "${CARGO_DENY_OUTPUT}"; then
        echo "cargo-deny failed to run (exit ${CARGO_DENY_STATUS}):" >&2
        printf '%s\n' "${CARGO_DENY_OUTPUT}" >&2
        return "${CARGO_DENY_STATUS}"
    fi
    # Cargo-deny normally writes one JSON object per stderr line, but Cargo can add non-JSON
    # warnings to the same stream in CI. Preserve those warnings in job output while only sending
    # JSON diagnostics to the fingerprint parser.
    while IFS= read -r line; do
        if [[ "${line}" == \{* ]]; then
            printf '%s\n' "${line}"
        elif [[ -n "${line}" ]]; then
            printf '%s\n' "${line}" >&2
        fi
    done <<< "${CARGO_DENY_OUTPUT}" | jq -r '
        select(.type == "diagnostic")
        | select(.fields.severity == "error")
        | "\(.fields.code)|\(.fields.advisory.id // "")|\(.fields.labels[0].span // "")"
    ' | sort -u
}

# Prints the fingerprints of the workspace in the current working directory, and of the published
# releases of its vendored crates. The callers run it in a command substitution, where bash doesn't
# apply `set -e`, so each step returns its failure explicitly instead of skipping the rest.
all_advisory_fingerprints() {
    local vendored
    advisory_fingerprints || return $?
    vendored="$("${script_dir}/vendored-crates-manifest.sh" .)" || return $?
    if [[ -n "${vendored}" ]]; then
        advisory_fingerprints --manifest-path "${vendored}" --config "$(pwd)/deny.toml"
    fi
}

echo "[*] Checking for banned dependencies, license conflicts, and untrusted dependency sources..."
run_cargo_deny check bans licenses sources

strict=0
if [[ "${CI_COMMIT_BRANCH:-}" == "main" || -n "${CI_COMMIT_TAG:-}" || -z "${CI:-}" ]]; then
    strict=1
fi

if [[ "${strict}" -eq 1 ]]; then
    echo "[*] Checking for dependency advisories (strict)..."
    run_cargo_deny check advisories --hide-inclusion-graph --show-stats
    vendored="$("${script_dir}/vendored-crates-manifest.sh" .)"
    if [[ -n "${vendored}" ]]; then
        echo "[*] Checking the published releases of vendored crates for advisories (strict)..."
        run_cargo_deny --manifest-path "${vendored}" --config "$(pwd)/deny.toml" check advisories --hide-inclusion-graph
    fi
    exit 0
fi

echo "[*] Checking for dependency advisories (only new advisories relative to main will fail this job)..."

pr_failures="$(all_advisory_fingerprints | sort -u)"

# Compare against the current tip of main, not the branch's merge-base with main: if main has
# since fixed an advisory that this (unrebased) branch still carries, merging this branch would
# reintroduce it, so that must still be reported as a new failure rather than waved through as
# "pre-existing".
retry_command git fetch --quiet --depth=1 origin main

worktree_dir="$(mktemp -d)"
trap 'git worktree remove --force "${worktree_dir}" >/dev/null 2>&1 || true' EXIT
git worktree add --quiet --detach "${worktree_dir}" origin/main

main_failures="$(cd "${worktree_dir}" && all_advisory_fingerprints | sort -u)"

new_failures="$(comm -23 <(printf '%s\n' "${pr_failures}") <(printf '%s\n' "${main_failures}") | sed '/^$/d')"

if [[ -n "${new_failures}" ]]; then
    echo "New advisory failure(s) introduced by this branch (not present on main):"
    echo "${new_failures}"
    echo
    echo "Full advisory report:"
    cargo deny check advisories --hide-inclusion-graph --show-stats || true
    vendored="$("${script_dir}/vendored-crates-manifest.sh" .)" || vendored=""
    if [[ -n "${vendored}" ]]; then
        echo
        echo "Full advisory report for the published releases of vendored crates:"
        cargo deny --manifest-path "${vendored}" --config "$(pwd)/deny.toml" check advisories --hide-inclusion-graph || true
    fi
    exit 1
fi

pre_existing_count="$(printf '%s\n' "${pr_failures}" | sed '/^$/d' | wc -l | tr -d ' ')"
if [[ "${pre_existing_count}" -gt 0 ]]; then
    echo "${pre_existing_count} pre-existing advisory issue(s) inherited from main; not blocking this PR:"
    echo "${pr_failures}"
else
    echo "No advisory issues found."
fi
