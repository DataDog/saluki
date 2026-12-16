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
# CI keeps its own copy of each nightly in `registry.ddbuild.io`, with the same platform images, so for a nightly the
# script uses that copy, by the platform digests of the file. Release candidates and stable releases come from
# `registry.datadoghq.com`, so the script prints their image unchanged.

set -euo pipefail

VERSION_FILE=".datadog-agent-version.json"

die() {
    echo "ci-agent-image.sh: $*" >&2
    exit 1
}

image="$(jq -er '.integration.linux.image' "${VERSION_FILE}")" || die "no integration.linux.image in ${VERSION_FILE}"
kind="$(jq -er '.integration.kind' "${VERSION_FILE}")" || die "no integration.kind in ${VERSION_FILE}"

# SPIKE: print the archive image of one architecture of the nightly, from the references that the agent-archive job
# wrote. There is no fallback to the Agent CI copy or Docker Hub.
nightly_platform_image() {
    local digest variable reference
    digest="$(jq -er --arg arch "$1" '.integration.linux.platform_digests[$arch]' "${VERSION_FILE}")" ||
        die "no integration.linux.platform_digests.$1 in ${VERSION_FILE}"
    variable="AGENT_ARCHIVE_LINUX_$(echo "$1" | tr '[:lower:]' '[:upper:]')"
    reference="${!variable:-}"
    [[ -n "${reference}" ]] || die "${variable} is not set; the job needs agent-archive"
    [[ "${reference}" == *"@${digest}" ]] || die "${variable}=${reference} is not the pinned ${digest}"
    echo "${reference}"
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
    docker buildx imagetools create --tag "${tag}" \
        "$(nightly_platform_image amd64)" "$(nightly_platform_image arm64)" >&2
    digest="$(docker buildx imagetools inspect "${tag}" --format '{{.Manifest.Digest}}')"
    [[ "${digest}" == sha256:* ]] || die "can't read the digest of ${tag}"
    echo "${repository}@${digest}"
    ;;
*)
    die "usage: ci-agent-image.sh <amd64|arm64> | index <repository>"
    ;;
esac
