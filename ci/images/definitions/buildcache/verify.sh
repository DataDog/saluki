#!/usr/bin/env bash
#
# Checks a buildcache-ci image. The image is `FROM scratch`, so this script runs in another image that has crane. It
# extracts `/buildcache` for the architecture of the host and runs it. The `verify-buildcache-ci-image` job runs it on
# Ubuntu 24.04, the release of the build images that use buildcache.
#
# Set CANDIDATE_IMAGE to the image to check, which CI pins by digest, and VERIFY_ARCH to the architecture of the host:
# `amd64` or `arm64`.

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
# shellcheck source=ci/images/definitions/verify-lib.sh
source "${repo_root}/ci/images/definitions/verify-lib.sh"

image="${CANDIDATE_IMAGE:?Set CANDIDATE_IMAGE to the image to check.}"
arch="${VERIFY_ARCH:?Set VERIFY_ARCH to amd64 or arm64.}"

workdir="$(mktemp -d)"
trap 'rm -rf "${workdir}"' EXIT
cd "${workdir}"

extract_buildcache() {
    crane export --platform "linux/${arch}" "${image}" - | tar -x buildcache
}

# buildcache links libstdc++, libgcc, and OpenSSL statically, so it needs only glibc in the image that runs it.
check_libraries() {
    local output library status=0
    output="$(ldd ./buildcache)" || return 1
    echo "${output}"
    while read -r library _; do
        case "${library}" in
            linux-vdso.so.* | libc.so.* | libm.so.* | libpthread.so.* | libdl.so.*) ;;
            ld-linux*.so.* | /lib*/ld-linux*.so.*) ;;
            *)
                echo "Unexpected library: ${library}"
                status=1
                ;;
        esac
    done <<< "${output}"
    if [[ "${output}" == *"not found"* ]]; then
        echo "A library is missing."
        status=1
    fi
    return "${status}"
}

echo "[*] $(ldd --version | head -n 1)"
check "the extraction of /buildcache from ${image} for linux/${arch}" extract_buildcache
check "that /buildcache is executable" test -x ./buildcache
if [[ -x ./buildcache ]]; then
    check "that buildcache runs" ./buildcache --version
    check "that buildcache links only to libc, libm, and the loader" check_libraries
fi

finish
