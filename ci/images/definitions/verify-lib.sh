# shellcheck shell=bash
#
# Helpers for the `verify.sh` script of each CI image. A `verify.sh` sources this file, runs `check` once for each
# property of the image, and calls `finish` last.
#
# `check` runs its command in an `if` condition, so `set -e` doesn't apply in a check function. Join the steps of a
# check function with `&&`, or return when a step fails.

failures=()

# Runs a check and records a failure instead of exiting, so that one run reports every problem.
check() {
    local name="$1"
    shift
    echo "[*] Checking ${name}..."
    if "$@"; then
        echo "[+] ${name}: passed."
    else
        echo "[!] ${name}: FAILED."
        failures+=("${name}")
    fi
}

# Runs a command, prints its output, and fails if the output doesn't contain the expected text.
expect_output() {
    local expected="$1" output status
    shift
    if [[ -z "${expected}" ]]; then
        echo "No expected text for: $*"
        return 1
    fi
    output="$("$@" 2>&1)"
    status=$?
    echo "${output}"
    if ((status != 0)); then
        return "${status}"
    fi
    if [[ "${output}" != *"${expected}"* ]]; then
        echo "Expected the output to contain '${expected}'."
        return 1
    fi
}

# Runs a command with the network closed to rustup, cargo, and pip, so that a check fails if it downloads anything.
# Don't use it for Docker daemon checks: the Docker CLI also sends its daemon traffic through the proxy.
# It runs its command through env, so pass a program, not a shell function.
offline() {
    env -u NO_PROXY -u no_proxy \
        HTTPS_PROXY=http://127.0.0.1:9 HTTP_PROXY=http://127.0.0.1:9 \
        https_proxy=http://127.0.0.1:9 http_proxy=http://127.0.0.1:9 \
        RUSTUP_DIST_SERVER=http://127.0.0.1:9 CARGO_NET_OFFLINE=true "$@"
}

# Prints the value of a `NAME="value"` line in an install script, such as the version that the script pins.
pinned_value() {
    sed -nE "s/^(readonly )?$2=\"([^\"]+)\".*/\2/p" "$1" | head -n 1
}

# Builds a small image with the `docker-container` driver, as the image build jobs do. It pushes nothing.
buildx_smoke_build() {
    local dir builder="verify-${CI_JOB_ID:-local}" status=0
    dir="$(mktemp -d)" || return 1
    printf 'verify\n' > "${dir}/verify.txt"
    printf 'FROM scratch\nCOPY verify.txt /verify.txt\n' > "${dir}/Dockerfile"
    if docker buildx create --name "${builder}" --driver docker-container; then
        docker buildx build --builder "${builder}" --progress plain "${dir}" || status=1
        docker buildx rm "${builder}" || true
    else
        status=1
    fi
    rm -rf "${dir}"
    return "${status}"
}

# Prints a summary, and exits with an error if a check failed.
finish() {
    if ((${#failures[@]} > 0)); then
        echo "[!] ${#failures[@]} check(s) failed:"
        printf '    - %s\n' "${failures[@]}"
        exit 1
    fi
    echo "[+] All checks passed."
}
