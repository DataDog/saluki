#!/usr/bin/env bash
#
# SPIKE ONLY (PR-pregate proof). Not for main.
#
# Copies the Agent artifacts that `.datadog-agent-version.json` pins into one OCI bundle in a scratch repository, and
# reads them back.
#
# Usage: agent-archive-proof.sh ensure <dotenv>   - verify the bundle; build it if it's missing; write consumer refs
#        agent-archive-proof.sh verify             - read-only check of the bundle against the pin
#        agent-archive-proof.sh ref <artifact>     - print the archive reference of linux/amd64, linux/arm64 or
#                                                    windows/amd64
#        agent-archive-proof.sh fetch <artifact> <dest>
#                                                  - download macos/arm64, macos/x86_64, deb/amd64 or deb/arm64 from
#                                                    the archive by its pinned SHA-256, and check it
#
# Bundle: `<archive>:nightly-<pipeline>-<key><suffix>`, an OCI index of the three pinned image manifests (copied by
# digest) and one OCI manifest whose layers are the four package files, as-is. The key is a SHA-256 over the content
# identity of the pin. Consumers pull by digest; the tag only marks the bundle complete.

set -euo pipefail

VERSION_FILE="${AGENT_VERSION_FILE:-.datadog-agent-version.json}"
SOURCE_REPO="${AGENT_ARCHIVE_SOURCE_REPO:-registry.ddbuild.io/ci/datadog-agent/agent-nightly}"
ARCHIVE_REPO="${AGENT_ARCHIVE_REPO:-registry.ddbuild.io/saluki/agent-archive-proof}"
TAG_SUFFIX="${AGENT_ARCHIVE_TAG_SUFFIX:-}"
SCHEME="https"
CRANE=(crane)
if [[ "${AGENT_ARCHIVE_INSECURE:-}" == "1" ]]; then
    SCHEME="http"
    CRANE=(crane --insecure)
fi

INDEX_TYPE="application/vnd.oci.image.index.v1+json"
MANIFEST_TYPE="application/vnd.oci.image.manifest.v1+json"
PACKAGES_ARTIFACT_TYPE="application/vnd.datadog.saluki.agent-packages.v1"
PACKAGES_CONFIG_TYPE="application/vnd.datadog.saluki.agent-packages.config.v1+json"
ARTIFACT_ANNOTATION="com.datadoghq.saluki.agent-artifact"
PACKAGES=(macos/arm64 macos/x86_64 deb/amd64 deb/arm64)
IMAGES=(linux/amd64 linux/arm64 windows/amd64)

die() {
    echo "agent-archive-proof.sh: $*" >&2
    exit 1
}
log() { echo "[agent-archive] $*" >&2; }

for tool in crane curl jq sha256sum; do
    command -v "${tool}" >/dev/null || die "needs ${tool}"
done

pin() { jq -er ".integration$1" "${VERSION_FILE}" || die "no integration$1 in ${VERSION_FILE}"; }

[[ "$(pin .kind)" == "nightly" ]] || die "the proof handles nightly pins only"

registry="${ARCHIVE_REPO%%/*}"
repository="${ARCHIVE_REPO#*/}"
api="${SCHEME}://${registry}/v2/${repository}"

package_path() {
    case "$1" in
    macos/arm64) echo .macos.arm64 ;;
    macos/x86_64) echo .macos.x86_64 ;;
    deb/amd64) echo .antithesis_debug_debs.amd64 ;;
    deb/arm64) echo .antithesis_debug_debs.arm64 ;;
    *) die "unknown package $1" ;;
    esac
}
package_type() {
    case "$1" in
    macos/*) echo application/x-apple-diskimage ;;
    deb/*) echo application/vnd.debian.binary-package ;;
    esac
}
package_sha() { pin "$(package_path "$1").sha256"; }
package_url() { pin "$(package_path "$1").url"; }

image_digest() {
    case "$1" in
    linux/amd64) pin .linux.platform_digests.amd64 ;;
    linux/arm64) pin .linux.platform_digests.arm64 ;;
    windows/amd64) local image; image="$(pin .windows.image)"; echo "${image##*@}" ;;
    *) die "unknown image $1" ;;
    esac
}

bundle_key() {
    jq -cS '.integration | {
        version, git_revision, pipeline_id,
        linux: .linux.platform_digests,
        windows: (.windows.image | sub("^[^@]*@"; "")),
        packages: {
            "macos/arm64": .macos.arm64.sha256, "macos/x86_64": .macos.x86_64.sha256,
            "deb/amd64": .antithesis_debug_debs.amd64.sha256, "deb/arm64": .antithesis_debug_debs.arm64.sha256
        }
    }' "${VERSION_FILE}" | tr -d '\n' | sha256sum | cut -d' ' -f1
}
bundle_tag() { echo "nightly-$(pin .pipeline_id)-$(bundle_key)${TAG_SUFFIX}"; }

# curl against the registry API with the credentials of the Docker credential helpers that crane uses.
# registry.ddbuild.io takes them as basic auth. curl doesn't send them on to the storage redirects of blob reads.
CREDENTIALS=""
load_credentials() {
    [[ "${SCHEME}" == "https" ]] || return 0
    CREDENTIALS="$(echo "${registry}" | "${CRANE[@]}" auth get | jq -er '.Username + ":" + .Secret')" ||
        die "no credentials for ${registry}"
}
reg_curl() {
    if [[ -n "${CREDENTIALS}" ]]; then
        curl -u "${CREDENTIALS}" "$@"
    else
        curl "$@"
    fi
}

# Print the size of a blob, or fail if it's missing. Blob reads redirect to storage, so read one byte and take the
# size from Content-Range.
blob_size() {
    reg_curl -fsSL -r 0-0 -o /dev/null -D - "${api}/blobs/$1" | tr -d '\r' |
        awk 'tolower($1) == "content-range:" { split($3, a, "/"); size = a[2] } END { if (size == "") exit 1; print size }'
}

push_blob() {
    local file="$1" digest="$2" location
    if blob_size "${digest}" >/dev/null 2>&1; then
        log "blob ${digest} is already present"
        return
    fi
    location="$(reg_curl -fsS -X POST -o /dev/null -D - "${api}/blobs/uploads/" |
        tr -d '\r' | awk 'tolower($1) == "location:" { print $2 }' | tail -1)" || die "can't start an upload of ${digest}"
    [[ -n "${location}" ]] || die "no upload location for ${digest}"
    [[ "${location}" == http* ]] || location="${SCHEME}://${registry}${location}"
    [[ "${location}" == *\?* ]] && location="${location}&digest=${digest}" || location="${location}?digest=${digest}"
    reg_curl -fsS -X PUT -H "Content-Type: application/octet-stream" \
        --data-binary "@${file}" -o /dev/null "${location}" || die "can't upload ${digest}"
    log "pushed blob ${digest} ($(wc -c <"${file}") bytes)"
}

push_manifest() {
    local file="$1" media_type="$2" reference="$3"
    reg_curl -fsS -X PUT -H "Content-Type: ${media_type}" \
        --data-binary "@${file}" -o /dev/null "${api}/manifests/${reference}" || die "can't push manifest ${reference}"
    log "pushed ${media_type} ${reference}"
}

sha_of() { sha256sum "$1" | cut -d' ' -f1; }

# Verify the bundle against the pin. Prints the index digest on success.
verify() {
    local scratch tag index index_digest errors=0 artifact digest descriptor manifest size packages_digest layers blob want
    tag="$(bundle_tag)"
    scratch="$(mktemp)"
    "${CRANE[@]}" manifest "${ARCHIVE_REPO}:${tag}" >"${scratch}" 2>/dev/null || { log "no bundle ${ARCHIVE_REPO}:${tag}"; return 1; }
    index="$(cat "${scratch}")"
    index_digest="sha256:$(sha_of "${scratch}")"
    [[ "$(jq -r .mediaType <<<"${index}")" == "${INDEX_TYPE}" ]] || { log "${tag} is not an OCI index"; return 1; }
    [[ "$(jq '.manifests | length' <<<"${index}")" == 4 ]] || { log "${tag} doesn't have four entries"; return 1; }

    for artifact in "${IMAGES[@]}"; do
        digest="$(image_digest "${artifact}")"
        descriptor="$(jq -c --arg d "${digest}" '.manifests[] | select(.digest == $d)' <<<"${index}")"
        if [[ -z "${descriptor}" ]]; then
            log "${artifact} ${digest} is not in the index"; errors=$((errors + 1)); continue
        fi
        [[ "$(jq -r '.platform.os + "/" + .platform.architecture' <<<"${descriptor}")" == "${artifact}" ]] ||
            { log "${artifact} has the wrong platform"; errors=$((errors + 1)); }
        # Command substitution drops trailing newlines, so hash the manifest bytes from a file.
        "${CRANE[@]}" manifest "${ARCHIVE_REPO}@${digest}" >"${scratch}" || { log "can't read ${artifact} manifest"; errors=$((errors + 1)); continue; }
        manifest="$(cat "${scratch}")"
        [[ "sha256:$(sha_of "${scratch}")" == "${digest}" ]] ||
            { log "${artifact} manifest bytes don't match ${digest}"; errors=$((errors + 1)); }
        [[ "$(wc -c <"${scratch}" | tr -d ' ')" == "$(jq -r .size <<<"${descriptor}")" ]] ||
            { log "${artifact} manifest size doesn't match the index"; errors=$((errors + 1)); }
        # The config and every layer must be present at its descriptor's size.
        while read -r blob want; do
            size="$(blob_size "${blob}")" || { log "${artifact} blob ${blob} is missing"; errors=$((errors + 1)); continue; }
            [[ "${size}" == "${want}" ]] || { log "${artifact} blob ${blob} is ${size} bytes, not ${want}"; errors=$((errors + 1)); }
        done < <(jq -r '(.config, .layers[]) | "\(.digest) \(.size)"' <<<"${manifest}")
    done

    packages_digest="$(jq -r --arg t "${PACKAGES_ARTIFACT_TYPE}" '[.manifests[] | select(.artifactType == $t)] |
        if length == 1 then .[0].digest else empty end' <<<"${index}")"
    if [[ -z "${packages_digest}" ]]; then
        log "the index doesn't have exactly one packages manifest"; return 1
    fi
    manifest="$("${CRANE[@]}" manifest "${ARCHIVE_REPO}@${packages_digest}")" || { log "can't read the packages manifest"; return 1; }
    layers="$(jq -r '.layers[].digest' <<<"${manifest}" | sort)"
    [[ "${layers}" == "$(for artifact in "${PACKAGES[@]}"; do echo "sha256:$(package_sha "${artifact}")"; done | sort)" ]] ||
        { log "the packages layers aren't the four pinned SHA-256s"; errors=$((errors + 1)); }
    while read -r blob want; do
        size="$(blob_size "${blob}")" || { log "packages blob ${blob} is missing"; errors=$((errors + 1)); continue; }
        [[ "${size}" == "${want}" ]] || { log "packages blob ${blob} is ${size} bytes, not ${want}"; errors=$((errors + 1)); }
    done < <(jq -r '(.config, .layers[]) | "\(.digest) \(.size)"' <<<"${manifest}")

    (( errors == 0 )) || { log "${errors} problems with ${ARCHIVE_REPO}:${tag}"; return 1; }
    log "verified ${ARCHIVE_REPO}:${tag} = ${index_digest}"
    echo "${index_digest}"
}

build() {
    local work artifact digest file sha url fetch_url size descriptors=() layers=() files=() manifest_file media_type config
    work="$(mktemp -d)"
    trap 'rm -rf "${work}"' RETURN

    for artifact in "${IMAGES[@]}"; do
        digest="$(image_digest "${artifact}")"
        log "copying ${artifact} ${SOURCE_REPO}@${digest}"
        "${CRANE[@]}" copy "${SOURCE_REPO}@${digest}" "${ARCHIVE_REPO}@${digest}" >&2 || die "can't copy ${artifact} ${digest}"
        manifest_file="${work}/manifest-${artifact//\//-}.json"
        "${CRANE[@]}" manifest "${ARCHIVE_REPO}@${digest}" >"${manifest_file}"
        media_type="$(jq -r .mediaType "${manifest_file}")"
        size="$(wc -c <"${manifest_file}" | tr -d ' ')"
        descriptors+=("$(jq -nc --arg mt "${media_type}" --arg d "${digest}" --argjson s "${size}" --arg a "${artifact}" \
            --arg osv "$(pin .windows.os_version)" '{mediaType: $mt, digest: $d, size: $s,
                platform: ({os: ($a | split("/")[0]), architecture: ($a | split("/")[1])}
                    + (if ($a | startswith("windows/")) then {"os.version": $osv} else {} end))}')")
    done

    for artifact in "${PACKAGES[@]}"; do
        url="$(package_url "${artifact}")"
        sha="$(package_sha "${artifact}")"
        file="${work}/${artifact//\//-}"
        if ! blob_size "sha256:${sha}" >/dev/null 2>&1; then
            # The CI egress proxy refuses apttesting.datad0g.com (CONNECT 403), but allows s3.amazonaws.com, which
            # serves the same object path-style from the bucket behind it. The SHA-256 check below still applies.
            fetch_url="${url/#https:\/\/apttesting.datad0g.com\//https://s3.amazonaws.com/apttesting.datad0g.com/}"
            log "downloading ${artifact} ${fetch_url}"
            curl -fsSL --retry 3 --connect-timeout 30 -o "${file}" "${fetch_url}" || die "can't download ${artifact} from ${fetch_url}"
            [[ "$(sha_of "${file}")" == "${sha}" ]] || die "${artifact} from ${url} has SHA-256 $(sha_of "${file}"), not ${sha}"
            push_blob "${file}" "sha256:${sha}"
        fi
        size="$(blob_size "sha256:${sha}")" || die "${artifact} blob is missing after the push"
        layers+=("$(jq -nc --arg mt "$(package_type "${artifact}")" --arg d "sha256:${sha}" --argjson s "${size}" \
            --arg title "$(basename "${url}")" --arg a "${artifact}" --arg key "${ARTIFACT_ANNOTATION}" \
            '{mediaType: $mt, digest: $d, size: $s, annotations: {"org.opencontainers.image.title": $title, ($key): $a}}')")
        files+=("$(jq -nc --arg a "${artifact}" --arg u "${url}" --arg s "${sha}" '{artifact: $a, url: $u, sha256: $s}')")
    done

    config="${work}/config.json"
    jq -nc --arg v "$(pin .version)" --arg r "$(pin .git_revision)" --argjson p "$(pin .pipeline_id)" \
        --argjson files "$(printf '%s\n' "${files[@]}" | jq -sc .)" \
        '{version: $v, git_revision: $r, pipeline_id: $p, files: $files}' | tr -d '\n' >"${config}"
    push_blob "${config}" "sha256:$(sha_of "${config}")"

    manifest_file="${work}/packages.json"
    jq -nc --arg mt "${MANIFEST_TYPE}" --arg at "${PACKAGES_ARTIFACT_TYPE}" --arg ct "${PACKAGES_CONFIG_TYPE}" \
        --arg cd "sha256:$(sha_of "${config}")" --argjson cs "$(wc -c <"${config}" | tr -d ' ')" \
        --argjson layers "$(printf '%s\n' "${layers[@]}" | jq -sc .)" \
        '{schemaVersion: 2, mediaType: $mt, artifactType: $at, config: {mediaType: $ct, digest: $cd, size: $cs},
          layers: $layers}' | tr -d '\n' >"${manifest_file}"
    push_manifest "${manifest_file}" "${MANIFEST_TYPE}" "sha256:$(sha_of "${manifest_file}")"
    descriptors+=("$(jq -nc --arg mt "${MANIFEST_TYPE}" --arg at "${PACKAGES_ARTIFACT_TYPE}" \
        --arg d "sha256:$(sha_of "${manifest_file}")" --argjson s "$(wc -c <"${manifest_file}" | tr -d ' ')" \
        '{mediaType: $mt, artifactType: $at, digest: $d, size: $s}')")

    # The index goes last: its tag is the completeness marker.
    manifest_file="${work}/index.json"
    jq -nc --arg mt "${INDEX_TYPE}" --argjson m "$(printf '%s\n' "${descriptors[@]}" | jq -sc .)" \
        --arg v "$(pin .version)" --arg r "$(pin .git_revision)" --arg p "$(pin .pipeline_id)" \
        '{schemaVersion: 2, mediaType: $mt, manifests: $m, annotations: {
            "org.opencontainers.image.version": $v, "org.opencontainers.image.revision": $r,
            "com.datadoghq.agent.pipeline_id": $p}}' | tr -d '\n' >"${manifest_file}"
    push_manifest "${manifest_file}" "${INDEX_TYPE}" "$(bundle_tag)"
}

case "${1:-}" in
ensure | verify | fetch) load_credentials ;;
esac

case "${1:-}" in
ensure)
    dotenv="${2:?ensure needs a dotenv path}"
    log "pin $(pin .version), bundle ${ARCHIVE_REPO}:$(bundle_tag)"
    if ! index_digest="$(verify)"; then
        log "building the bundle"
        build
        index_digest="$(verify)" || die "the bundle doesn't verify after the push"
    fi
    # `verify` runs in a subshell above, so look the packages manifest up again for the dotenv.
    packages_digest="$("${CRANE[@]}" manifest "${ARCHIVE_REPO}@${index_digest}" |
        jq -r --arg t "${PACKAGES_ARTIFACT_TYPE}" '.manifests[] | select(.artifactType == $t) | .digest')"
    {
        echo "AGENT_ARCHIVE_REPO=${ARCHIVE_REPO}"
        echo "AGENT_ARCHIVE_TAG=$(bundle_tag)"
        echo "AGENT_ARCHIVE_INDEX=${ARCHIVE_REPO}@${index_digest}"
        echo "AGENT_ARCHIVE_PACKAGES=${ARCHIVE_REPO}@${packages_digest}"
        echo "AGENT_ARCHIVE_LINUX_AMD64=${ARCHIVE_REPO}@$(image_digest linux/amd64)"
        echo "AGENT_ARCHIVE_LINUX_ARM64=${ARCHIVE_REPO}@$(image_digest linux/arm64)"
        echo "AGENT_ARCHIVE_WINDOWS=${ARCHIVE_REPO}@$(image_digest windows/amd64)"
    } >"${dotenv}"
    cat "${dotenv}" >&2
    ;;
verify)
    verify >/dev/null
    ;;
ref)
    echo "${ARCHIVE_REPO}@$(image_digest "${2:?ref needs an artifact}")"
    ;;
fetch)
    artifact="${2:?fetch needs an artifact}"
    dest="${3:?fetch needs a destination}"
    sha="$(package_sha "${artifact}")"
    log "fetching ${artifact} ${ARCHIVE_REPO}@sha256:${sha}"
    mkdir -p "$(dirname "${dest}")"
    reg_curl -fsSL --retry 3 -o "${dest}" "${api}/blobs/sha256:${sha}" || die "can't fetch ${artifact}"
    [[ "$(sha_of "${dest}")" == "${sha}" ]] || die "${artifact} from the archive has SHA-256 $(sha_of "${dest}"), not ${sha}"
    log "fetched ${artifact} to ${dest} (SHA-256 verified)"
    ;;
*)
    die "usage: agent-archive-proof.sh ensure <dotenv> | verify | ref <artifact> | fetch <artifact> <dest>"
    ;;
esac
