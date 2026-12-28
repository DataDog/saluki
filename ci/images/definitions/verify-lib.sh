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

# Runs a command with the network closed to rustup, cargo, pip, and apt, so that a check fails if it downloads anything.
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

# Checks the tools that `base-ci` supplies. The verify scripts of `base-ci`, `general-ci`, and `smp-ci` run it from the
# repository root. It doesn't use the Docker daemon.
base_ci_checks() {
    local aws_version
    aws_version="$(pinned_value ci/images/scripts/install-awscli.sh VERSION)"
    check "that the job runs as root" test "$(id -u)" -eq 0
    check "the Docker CLI" docker --version
    check "the Datadog buildx fork" expect_output "-dd" docker buildx version
    check "crane" crane version
    check "ddsign" command -v ddsign
    check "dd-package" command -v dd-package
    check "the AWS CLI" expect_output "${aws_version:+aws-cli/${aws_version} }" aws --version
    check "jq" jq --version
    check "Git" git --version
    check "curl" curl --version
    check "unzip" unzip -v
}

# Builds a test crate for a target and a toolchain, with the environment that the target script sets for the ADP build,
# and runs the glibc floor check of the ADP build on it. The crate has no dependencies, so the build runs offline. A
# target without a glibc floor fails, because the check then skips.
glibc_floor() {
    local target="$1" toolchain="$2" scripts=docker/scripts/agent-data-plane/build dir status=0
    dir="$(mktemp -d)" || return 1
    mkdir "${dir}/src"
    printf '[package]\nname = "glibc-floor"\nversion = "0.1.0"\nedition = "2021"\n' >"${dir}/Cargo.toml"
    printf 'fn main() {\n    println!("{}", std::thread::spawn(|| 1).join().unwrap());\n}\n' >"${dir}/src/main.rs"
    # The inner shell expands the variables that the target script sets.
    # shellcheck disable=SC2016
    offline env BUILD_PROFILE=release RUSTUP_TOOLCHAIN="${toolchain}" sh -euc '
        . "$1"
        RUSTFLAGS="${TARGET_RUSTFLAGS}" cargo build --release ${TARGET_CARGO_ARGS} \
            --manifest-path "$2/Cargo.toml" --target-dir "$2/target"
    ' sh "${scripts}/targets/${target}.sh" "${dir}" &&
        expect_output "glibc floor OK" offline env BUILD_TARGET="${target}" BUILD_PROFILE=release \
            RUSTUP_TOOLCHAIN="${toolchain}" \
            sh "${scripts}/20-check-glibc-floor.sh" "${dir}/target/${target}/release/glibc-floor" ||
        status=1
    rm -rf "${dir}"
    return "${status}"
}

# Builds a small image with the `docker-container` driver, as the image build jobs do. It pushes nothing.
buildx_smoke_build() {
    local dir builder="verify-${CI_JOB_ID:-local}" status=0 opts=()
    dir="$(mktemp -d)" || return 1
    printf 'verify\n' > "${dir}/verify.txt"
    printf 'FROM scratch\nCOPY verify.txt /verify.txt\n' > "${dir}/Dockerfile"
    if [[ -n "${BUILDKIT_IMAGE:-}" ]]; then
        opts=(--driver-opt "image=${BUILDKIT_IMAGE}")
    fi
    if docker buildx create --name "${builder}" --driver docker-container "${opts[@]}"; then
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
