#!/usr/bin/env bash
#
# Installs dd-sts as `<dir>/dd-sts`. dd-sts exchanges the GitLab ID token of a job for a short-lived Datadog API key.
#
# Usage: install-dd-sts.sh <dir>
#
# This script holds the one pinned dd-sts version. The build-ci image installs dd-sts into /usr/local/bin, and
# ci/tooling/upload-test-results.sh runs this script where dd-sts isn't installed, such as on macOS.

set -euo pipefail

readonly VERSION="v0.1.9"
# The checksum of the tarball, which holds the binaries for every platform.
readonly CHECKSUM="941c8f7e0dfd6bb91b6389bdaafd7970d67197c8714619630d65048faf99cb9c"

install_dir="${1:?usage: $0 <dir>}"

case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) binary="dd-sts-linux-amd64" ;;
    Linux-aarch64) binary="dd-sts-linux-arm64" ;;
    Darwin-x86_64) binary="dd-sts-darwin-amd64" ;;
    Darwin-arm64) binary="dd-sts-darwin-arm64" ;;
    *)
        echo "dd-sts has no binary for $(uname -s)-$(uname -m)." >&2
        exit 1
        ;;
esac

workdir="$(mktemp -d "${TMPDIR:-/tmp}/install-dd-sts.XXXXXX")"
trap 'rm -rf "${workdir}"' EXIT

tarball="${workdir}/dd-sts.tar.gz"
curl -sSfL --retry 3 -o "${tarball}" "https://binaries.ddbuild.io/dd-source/dd-sts/${VERSION}/dd-sts-tar.tar.gz"

# macOS has `shasum` but not `sha256sum`.
if command -v sha256sum >/dev/null 2>&1; then
    echo "${CHECKSUM}  ${tarball}" | sha256sum -c --quiet -
else
    echo "${CHECKSUM}  ${tarball}" | shasum -a 256 -c --quiet -
fi

tar -xzf "${tarball}" -C "${workdir}" "${binary}"
mkdir -p "${install_dir}"
install -m 0755 "${workdir}/${binary}" "${install_dir}/dd-sts"
