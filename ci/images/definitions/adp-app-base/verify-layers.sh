#!/usr/bin/env bash
#
# Checks that an adp-app-base image is a pass-through of the mirror that it was built on, for each architecture. The
# candidate's layers start with the mirror's layers, every layer is gzip, and the image config has the same labels,
# environment, user, entry point, command, and working directory as the mirror. The `verify-adp-app-base-layers` job
# runs this script on an image that has crane, because the script reads the manifests and configs from the registry.
#
# Set CANDIDATE_IMAGE to the image to check, and BASE_IMAGE to the mirror image that the candidate was built on.

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
# shellcheck source=ci/images/definitions/verify-lib.sh
source "${repo_root}/ci/images/definitions/verify-lib.sh"

candidate="${CANDIDATE_IMAGE:?Set CANDIDATE_IMAGE to the image to check.}"
base="${BASE_IMAGE:?Set BASE_IMAGE to the mirror image that the candidate was built on.}"

read_images() {
    local platform="$1"
    candidate_manifest="$(crane manifest --platform "${platform}" "${candidate}")" &&
        candidate_config="$(crane config --platform "${platform}" "${candidate}")" &&
        base_manifest="$(crane manifest --platform "${platform}" "${base}")" &&
        base_config="$(crane config --platform "${platform}" "${base}")"
}

print_layers() {
    jq -r '.layers[] | "    \(.digest) \(.mediaType)"' <<< "$1"
}

starts_with_base_layers() {
    jq -en --argjson candidate "${candidate_manifest}" --argjson base "${base_manifest}" '
        ($base.layers | map(.digest)) as $layers
        | ($layers | length) > 0
            and ($candidate.layers[0:($layers | length)] | map(.digest)) == $layers' > /dev/null
}

has_only_gzip_layers() {
    jq -e 'all(.layers[]; .mediaType == "application/vnd.oci.image.layer.v1.tar+gzip"
        or .mediaType == "application/vnd.docker.image.rootfs.diff.tar.gzip")' <<< "${candidate_manifest}" > /dev/null
}

# Prints a field of an image config as sorted JSON. An empty value and a missing value are the same, because BuildKit
# omits empty fields.
config_value() {
    jq -cS ".config.$1"' | if . == "" or . == [] or . == {} then null else . end' <<< "$2"
}

same_config_field() {
    local candidate_value base_value
    candidate_value="$(config_value "$1" "${candidate_config}")" &&
        base_value="$(config_value "$1" "${base_config}")" || return 1
    echo "Candidate: ${candidate_value}"
    echo "Mirror: ${base_value}"
    [[ "${candidate_value}" == "${base_value}" ]]
}

for platform in linux/amd64 linux/arm64; do
    echo "[*] Reading ${candidate} and ${base} for ${platform}..."
    if ! read_images "${platform}"; then
        echo "[!] Can't read the images for ${platform}."
        failures+=("reading the images for ${platform}")
        continue
    fi
    echo "Mirror layers:"
    print_layers "${base_manifest}"
    echo "Candidate layers:"
    print_layers "${candidate_manifest}"

    check "that the ${platform} candidate starts with the mirror's layers" starts_with_base_layers
    check "that every ${platform} layer is gzip" has_only_gzip_layers
    for field in Labels Env User Entrypoint Cmd WorkingDir; do
        check "that the ${platform} candidate has the mirror's ${field}" same_config_field "${field}"
    done
done

finish
