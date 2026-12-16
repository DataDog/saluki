#!/usr/bin/env bash
#
# Print the reference of the Linux Agent image that CI builds on, from `.datadog-agent-version.json`.
#
# Usage: ci-agent-image.sh <amd64|arm64>
#        ci-agent-image.sh index <repository>
#
#   <amd64|arm64>      - print the image of one architecture
#   index <repository> - push an index of the amd64 and arm64 images to <repository>, and print it by digest
#
# The file names a nightly by its Docker Hub copy, `datadog/agent-dev`, and Docker Hub often refuses CI pulls. The Agent
# CI keeps its own copy of each nightly in `registry.ddbuild.io`, with the same platform images. For a nightly, the
# script uses that copy, by the platform digests of the file. Release candidates and stable releases come from
# `registry.datadoghq.com`, so the script prints their image unchanged.

set -euo pipefail

NIGHTLY_REPOSITORY="registry.ddbuild.io/ci/datadog-agent/agent-nightly"
VERSION_FILE=".datadog-agent-version.json"

die() {
    echo "ci-agent-image.sh: $*" >&2
    exit 1
}

image="$(jq -er '.integration.linux.image' "${VERSION_FILE}")" || die "no integration.linux.image in ${VERSION_FILE}"
kind="$(jq -er '.integration.kind' "${VERSION_FILE}")" || die "no integration.kind in ${VERSION_FILE}"

# Print the internal image of one architecture of the nightly.
nightly_platform_image() {
    local digest
    digest="$(jq -er --arg arch "$1" '.integration.linux.platform_digests[$arch]' "${VERSION_FILE}")" ||
        die "no integration.linux.platform_digests.$1 in ${VERSION_FILE}"
    echo "${NIGHTLY_REPOSITORY}@${digest}"
}

case "${1:-}" in
amd64 | arm64)
    if [[ "${kind}" == "nightly" ]]; then
        nightly_platform_image "$1"
    else
        echo "${image}"
    fi
    ;;
index)
    repository="${2:-}"
    [[ -n "${repository}" ]] || die "index needs a repository"
    if [[ "${kind}" != "nightly" ]]; then
        echo "${image}"
        exit 0
    fi
    # The tag names the pin by the digest of the Docker Hub index.
    tag="${repository}:nightly-${image##*@sha256:}"
    amd64_image="$(nightly_platform_image amd64)"
    arm64_image="$(nightly_platform_image arm64)"
    docker buildx imagetools create --tag "${tag}" "${amd64_image}" "${arm64_image}" >&2
    digest="$(docker buildx imagetools inspect "${tag}" --format '{{.Manifest.Digest}}')"
    [[ "${digest}" == sha256:* ]] || die "can't read the digest of ${tag}"
    echo "${repository}@${digest}"
    ;;
*)
    die "usage: ci-agent-image.sh <amd64|arm64> | index <repository>"
    ;;
esac
