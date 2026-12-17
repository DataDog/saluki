#!/usr/bin/env bash
#
# Print the reference of the Linux Agent image of one architecture that CI builds on, from
# `.datadog-agent-version.json`.
#
# Usage: ci-agent-image.sh <amd64|arm64>
#
# The file names a nightly by its Docker Hub copy, `datadog/agent-dev`, and Docker Hub often refuses CI pulls. The Agent
# CI keeps its own copy of each nightly in `registry.ddbuild.io`, with the same platform images. For a nightly, the
# script prints that copy, by the platform digest of the file. Release candidates and stable releases come from
# `registry.datadoghq.com`, so the script prints their image unchanged.

set -euo pipefail

NIGHTLY_REPOSITORY="registry.ddbuild.io/ci/datadog-agent/agent-nightly"
VERSION_FILE=".datadog-agent-version.json"

die() {
    echo "ci-agent-image.sh: $*" >&2
    exit 1
}

arch="${1:-}"
[[ "${arch}" == "amd64" || "${arch}" == "arm64" ]] || die "usage: ci-agent-image.sh <amd64|arm64>"

image="$(jq -er '.integration.linux.image' "${VERSION_FILE}")" || die "no integration.linux.image in ${VERSION_FILE}"
kind="$(jq -er '.integration.kind' "${VERSION_FILE}")" || die "no integration.kind in ${VERSION_FILE}"

if [[ "${kind}" != "nightly" ]]; then
    echo "${image}"
    exit 0
fi
digest="$(jq -er --arg arch "${arch}" '.integration.linux.platform_digests[$arch]' "${VERSION_FILE}")" ||
    die "no integration.linux.platform_digests.${arch} in ${VERSION_FILE}"
echo "${NIGHTLY_REPOSITORY}@${digest}"
