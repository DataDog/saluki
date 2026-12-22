#!/usr/bin/env bash
#
# Build, or reuse, the ADP image and the converged Agent image for one side of an SMP run.
#
# Usage: build-smp-images.sh <baseline|comparison>
#
# Writes `<ROLE>_ADP_SHA`, `<ROLE>_ADP_IMG`, `<ROLE>_SMP_IMG`, `<ROLE>_ADP_KEY`,
# `<ROLE>_SMP_CONTENT_KEY`, `<ROLE>_BENCH_CONFIG_HASH`, and `<ROLE>_BINARY_SIZE_TOOL_HASH` to
# `smp-vars.env`, for the downstream benchmark and binary size jobs.
#
# An `optimized-release` build takes about 15 minutes, and many runs rebuild an image that already
# exists. For example, every push to a PR rebuilds the same merge-base baseline, and PRs that only
# touch docs, CI, or unrelated tests produce the exact same ADP image as their baseline. So the
# script tags each image with a key over the content of its build inputs at the resolved commit,
# and skips the build when the registry already has an image with that key:
#
# - ADP key: the deterministic hash of the `src` stage exported from
#   `docker/Dockerfile.agent-data-plane` at the ADP commit, the hash of
#   `docker/Dockerfile.agent-data-plane`, the ADP build arguments, and the recipe hash.
#   Every later stage in `docker/Dockerfile.agent-data-plane` reads only from `src` (never from the
#   raw build context), so the Dockerfile itself is the single source of truth for its inputs and
#   drift fails the build instead of silently skipping. The build arguments include the build
#   profile and target, the compiler cache settings, and the images that the build starts from,
#   resolved to digests because their tags move. These images include the build image, `build-ci`,
#   which has the toolchain. The recipe hash covers this script and the reference to the BuildKit
#   frontend image (`DOCKERFILE_FRONTEND_IMAGE`). The key doesn't include the credentials for the
#   compiler cache: they change on each run, and they don't change the output.
# - SMP key: the deterministic hash of the `src` stage exported from
#   `docker/Dockerfile.datadog-agent` at the ADP commit, the hash of
#   `docker/Dockerfile.datadog-agent`, the ADP image digest, the Agent image (which
#   `.datadog-agent-version.json` pins by digest), and the recipe hash.
# - SMP content key: the same logical inputs as the SMP key, using `adp_key` instead of the pushed
#   ADP image digest. Downstream PR jobs compare `BASELINE_SMP_CONTENT_KEY` and
#   `COMPARISON_SMP_CONTENT_KEY` (together with `*_BENCH_CONFIG_HASH`) to short-circuit when both
#   sides build from identical inputs, even if baseline and comparison built concurrently and
#   produced different OCI image timestamps.
#
# Some inputs are outside the key, for example the packages that `apt-get install` gets during the
# build, the BuildKit version, and the digest behind the frontend image tag. So the script reuses an
# image only while it is younger than `SMP_IMAGE_REUSE_MAX_AGE_DAYS`. Set `SMP_IMAGE_REUSE=false` to
# always build. If the script can't compute a key (for example, a baseline commit whose Dockerfile
# predates the `src` stage), it builds under a pipeline-scoped tag. If the registry lifecycle policy
# deletes a keyed image, the next run builds it again.
#
# Caveats:
#
# - The downstream jobs pull the ADP image by digest. If another pipeline pushes a new build under
#   the same tag, the old digest becomes untagged, and a lifecycle rule for untagged images can
#   delete it before those jobs pull it.
# - Every pipeline that runs this script can push a keyed tag, which other pipelines then reuse.
#   This adds no new access: the same pipelines can already push any image to this repository.
#   But a bad image under a keyed tag, for example from a changed copy of this script that keeps
#   the key of `main`, affects every PR and nightly run that reuses it, until it is older than the
#   age limit. Set `SMP_IMAGE_REUSE=false` to stop reuse while you remove such an image.
#
# Many pipelines can use one keyed image. So the labels on a keyed image identify the ADP commit and
# the key, and not the pipeline that built the image. An image under a pipeline-scoped tag also gets
# labels for its branch, pipeline, and job.
#
# Expects `AGENT_IMAGE_LINUX_AMD64` from the dotenv report of `agent-archive`, the environment from
# `.setup-smp-env` and `.smp-adp-image-build` in `.gitlab/benchmark.yml`,
# AWS credentials, a Docker login to `${SMP_ECR_HOST}`, the `adp-builder` builder, and
# `SMP_BUILD_IMAGE`, the build image.

set -euo pipefail

# Repository paths that affect `run-benchmarks-adp` and `report-benchmarks-adp` even when the
# baseline and comparison target images are identical.
# Keep sorted; verified by `ci/tooling/test_smp_image_keys.py`.
BENCH_CONFIG_PATHS=(
    ".gitlab/benchmark.yml"
    "ci/tooling/build-smp-images.sh"
    "ci/tooling/build-smp-report.py"
    "ci/tooling/smp_condensed_report.md.j2"
    "test/smp/regression/adp/quality-gates"
)

# Repository paths that affect `binary-size-analysis` even when the baseline and comparison ADP
# images are identical.
# Keep sorted; verified by `ci/tooling/test_smp_image_keys.py`.
BINARY_SIZE_TOOL_PATHS=(
    ".gitlab/benchmark.yml"
    "ci/tooling/analyze-binary-size.py"
)

log() {
    echo "[build-smp-images] $*" >&2
}

die() {
    log "error: $*"
    exit 1
}

# Print the SHA-256 hash of stdin, as hex.
sha256() {
    sha256sum | cut -c1-64
}

# Print the SHA-256 hash of tracked git tree entries at `<commit>` under `<paths...>`.
# `git ls-tree --full-tree -r` emits sorted `<mode> <type> <object>\t<path>` lines, so the hash
# captures file paths, permissions, and exact contents while ignoring unrelated files and commit
# metadata.
tree_hash() {
    local commit="$1" tree_listing
    shift
    tree_listing="$(git ls-tree --full-tree -r "${commit}" -- "$@")" || return 1
    [[ -n "${tree_listing}" ]] || die "git ls-tree returned no entries for ${commit} under: $*"
    printf '%s\n' "${tree_listing}" | sha256
}

# Succeed if `<dockerfile>` declares a build stage named `src`.
dockerfile_has_src_stage() {
    grep -Eq '^[[:space:]]*FROM[[:space:]].*[[:space:]]+[Aa][Ss][[:space:]]+src([[:space:]]|$)' "$1"
}

# Print a deterministic SHA-256 hash of `<dir>`.
#
# The hash covers relative POSIX paths, entry types, normalized executable bits (`100755` vs
# `100644`, matching Git so runner umask differences don't change the key), symlink targets, and
# file contents. It ignores timestamps, ownership, and filesystem traversal order.
hash_directory() {
    python3 - "$1" <<'PY'
import hashlib
import os
import stat
import sys

root = sys.argv[1]
if not os.path.isdir(root):
    sys.exit(f"hash_directory: not a directory: {root}")

entries = []
for dirpath, dirnames, filenames in os.walk(root, topdown=True, followlinks=False):
    dirnames.sort()
    filenames.sort()
    rel_dir = os.path.relpath(dirpath, root)
    if rel_dir != ".":
        entries.append(("dir", rel_dir.replace(os.sep, "/")))
    for name in dirnames:
        full = os.path.join(dirpath, name)
        if os.path.islink(full):
            # os.walk lists symlinks to directories in dirnames; record the link without recursing.
            rel = os.path.relpath(full, root).replace(os.sep, "/")
            entries.append(("symlink", rel, os.readlink(full)))
    dirnames[:] = [d for d in dirnames if not os.path.islink(os.path.join(dirpath, d))]
    for name in filenames:
        full = os.path.join(dirpath, name)
        rel = os.path.relpath(full, root).replace(os.sep, "/")
        st = os.lstat(full)
        if stat.S_ISLNK(st.st_mode):
            entries.append(("symlink", rel, os.readlink(full)))
        elif stat.S_ISREG(st.st_mode):
            mode = "100755" if (st.st_mode & 0o111) else "100644"
            file_hash = hashlib.sha256()
            with open(full, "rb") as f:
                for chunk in iter(lambda: f.read(1 << 20), b""):
                    file_hash.update(chunk)
            entries.append(("file", rel, mode, file_hash.hexdigest()))
        else:
            sys.exit(f"hash_directory: unsupported file type at {rel}")

entries.sort(key=lambda item: (item[1], item[0]))
if not entries:
    sys.exit(f"hash_directory: directory is empty: {root}")

digest = hashlib.sha256()
for entry in entries:
    for field in entry:
        encoded = field.encode("utf-8", errors="surrogateescape")
        digest.update(f"{len(encoded)}:".encode("ascii"))
        digest.update(encoded)
        digest.update(b"\0")
    digest.update(b"\n")
print(digest.hexdigest())
PY
}

# Print `<ref>@<digest>` for an image reference, with the digest that the tag points at now.
pin_digest() {
    local digest
    digest="$(docker buildx imagetools inspect "$1" --format '{{.Manifest.Digest}}')" || return 1
    [[ "${digest}" == sha256:* ]] || return 1
    echo "${1%@*}@${digest}"
}

# Succeed if the image exists and is younger than `max_age_days` days. If the script can't read the
# age of the image, it builds the image again.
fresh_image_exists() {
    local image="$1" max_age="$2" created created_epoch age_days
    # A multi-platform index has one config for each platform, keyed by platform.
    created="$(docker buildx imagetools inspect "${image}" --format '{{json .Image}}' 2>/dev/null \
        | jq -er 'if has("created") then .created else ([.[].created] | max) end' 2>/dev/null)" || return 1
    if ! created_epoch="$(date -u -d "${created}" +%s 2>/dev/null)"; then
        log "${image} exists, but its creation time '${created}' isn't a date; rebuilding."
        return 1
    fi
    age_days=$(( ( $(date -u +%s) - created_epoch ) / 86400 ))
    if (( age_days >= max_age )); then
        log "${image} exists but is ${age_days} days old (limit ${max_age}); rebuilding."
        return 1
    fi
    log "${image} exists (built ${created}); reusing it."
}

work_root=""
src_dir=""

cleanup() {
    if [[ -n "${src_dir}" ]]; then
        git worktree remove --force "${src_dir}" 2>/dev/null || true
    fi
    if [[ -n "${work_root}" ]]; then
        rm -rf "${work_root}" 2>/dev/null || true
    fi
}

# Prepare a build worktree, once. The build uses a separate worktree of the ADP commit, so that this
# script, the Agent version file, and the SMP build image stay at the pipeline commit.
prepare_build() {
    local commit="$1"
    [[ -z "${src_dir}" ]] || return 0
    work_root="$(mktemp -d)"
    src_dir="${work_root}/adp-src"
    git worktree add --detach "${src_dir}" "${commit}" >&2
}

# Export the `src` stage of `<dockerfile>` from `${src_dir}` into `<dest>`.
export_src_stage() {
    local dockerfile="$1" dest="$2" arg
    shift 2
    local flags=(
        --file "${src_dir}/docker/${dockerfile}"
        --target src
        --output "type=local,dest=${dest}"
    )
    if [[ -n "${DOCKERFILE_FRONTEND_IMAGE:-}" ]]; then
        flags+=(--build-arg "BUILDKIT_SYNTAX=${DOCKERFILE_FRONTEND_IMAGE}")
    fi
    for arg in "$@"; do
        flags+=(--build-arg "${arg}")
    done
    docker buildx build "${flags[@]}" "${src_dir}" >&2
}

# Hash the exported `src` stage and `<dockerfile>` itself so both source and recipe changes bust the
# image key. Callers invoke this inside command substitution (where Bash disables `set -e` by
# default), so each step propagates failures explicitly and cleans up `export_dir`.
dockerfile_inputs_hash() {
    local dockerfile="$1" export_dir src_tree_hash dockerfile_hash
    shift
    export_dir="$(mktemp -d "${work_root}/src-export.XXXXXX")" || return 1
    if ! export_src_stage "${dockerfile}" "${export_dir}" "$@"; then
        rm -rf "${export_dir}"
        return 1
    fi
    if ! src_tree_hash="$(hash_directory "${export_dir}")"; then
        rm -rf "${export_dir}"
        return 1
    fi
    rm -rf "${export_dir}"
    dockerfile_hash="$(sha256 < "${src_dir}/docker/${dockerfile}")" || return 1
    [[ "${src_tree_hash}" =~ ^[0-9a-f]{64}$ && "${dockerfile_hash}" =~ ^[0-9a-f]{64}$ ]] || return 1
    printf '%s\n' "${src_tree_hash}" "${dockerfile_hash}" | sha256
}

# Run `docker buildx build` and push the image. Arguments: the commit, the Dockerfile, the tag, the
# image key (`none` for a pipeline-scoped tag), any extra `docker buildx build` flags, `--`, and
# the build arguments.
build_and_push() {
    local commit="$1" dockerfile="$2" tag="$3" key="$4" arg label flags=()
    local labels=("git.repository=${CI_PROJECT_NAME}" "git.commit=${commit}" "smp.image_key=${key}")
    shift 4
    while [[ "$1" != "--" ]]; do
        flags+=("$1")
        shift
    done
    shift
    if [[ "${key}" == "none" ]]; then
        labels+=("git.branch=${CI_COMMIT_REF_NAME}" "ci.pipeline_id=${CI_PIPELINE_ID}" "ci.job_id=${CI_JOB_ID}")
    fi
    if [[ -n "${DOCKERFILE_FRONTEND_IMAGE:-}" ]]; then
        flags+=(--build-arg "BUILDKIT_SYNTAX=${DOCKERFILE_FRONTEND_IMAGE}")
    fi
    for arg in "$@"; do
        flags+=(--build-arg "${arg}")
    done
    for label in "${labels[@]}"; do
        flags+=(--label "${label}")
    done
    prepare_build "${commit}"
    log "Building ${tag}..."
    SECONDS=0
    docker buildx build --file "${src_dir}/docker/${dockerfile}" --tag "${tag}" "${flags[@]}" --push "${src_dir}"
    log "Built ${tag} in ${SECONDS}s."
}

main() {
    local role="${1:?usage: build-smp-images.sh <baseline|comparison>}"
    local role_upper
    role_upper="$(echo "${role}" | tr '[:lower:]' '[:upper:]')"

    local reuse="${SMP_IMAGE_REUSE:-true}"
    local max_age_days="${SMP_IMAGE_REUSE_MAX_AGE_DAYS:-7}"
    local image_repo="${SMP_ECR_HOST}/${SMP_TEAM_ID}-saluki"
    local script_dir recipe_hash
    script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
    # The BuildKit frontend can change how a Dockerfile builds, so every key includes it along with this script.
    recipe_hash="$( { cat "${BASH_SOURCE[0]}"; printf 'BUILDKIT_SYNTAX=%s\n' "${DOCKERFILE_FRONTEND_IMAGE:-}"; } | sha256)"

    [[ "${max_age_days}" =~ ^[0-9]+$ ]] \
        || die "SMP_IMAGE_REUSE_MAX_AGE_DAYS must be a number of days, not '${max_age_days}'."

    trap cleanup EXIT

    # A plain assignment, so that `set -e` stops the script if compute-smp-sha.sh fails. The commit
    # goes into the image tags and keys, so the script also stops if it isn't a full commit SHA.
    local adp_sha
    adp_sha="$("${script_dir}/compute-smp-sha.sh" "${role}")"
    [[ "${adp_sha}" =~ ^[0-9a-f]{40}$ ]] || die "compute-smp-sha.sh gave '${adp_sha}', not a commit SHA."

    # Both sides run the Agent from the pipeline commit's `.datadog-agent-version.json`, so the
    # comparison measures only the ADP change. The baseline commit can predate the file, so the
    # script reads it from the pipeline checkout. SMP runs on amd64. The `agent-archive` job
    # passes the image: for a nightly, its copy in the Agent archive.
    local agent_image="${AGENT_IMAGE_LINUX_AMD64:?agent-archive passed no AGENT_IMAGE_LINUX_AMD64}"

    local build_image="${SMP_BUILD_IMAGE}"
    local spdx_image="${SPDX_LICENSES_IMAGE}"
    local app_image="${GBI_BASE_IMAGE}"
    local pinned_build pinned_spdx pinned_app

    if [[ "${reuse}" == "true" ]]; then
        if [[ "${agent_image}" != *@sha256:* ]]; then
            log "Agent image ${agent_image} isn't pinned by digest; not reusing images."
            reuse=false
        elif pinned_build="$(pin_digest "${build_image}")" \
            && pinned_spdx="$(pin_digest "${spdx_image}")" \
            && pinned_app="$(pin_digest "${app_image}")"; then
            # Build from the pinned references, so that the image matches its key if a tag moves
            # during the build.
            build_image="${pinned_build}"
            spdx_image="${pinned_spdx}"
            app_image="${pinned_app}"
        else
            log "Couldn't resolve the base images to digests; not reusing images."
            reuse=false
        fi
    fi

    # The ADP key includes all of these arguments, so a change to them makes a new key.
    #
    # We don't pass `APP_GIT_HASH`. `saluki-metadata` embeds it, so a new value on each commit
    # invalidates that crate and every crate that depends on it in the compiler cache, including
    # `saluki-components`. The binary then reports an unknown Git hash. The image tag and the
    # `git.commit` label still identify the built commit.
    local adp_build_args=(
        "BUILD_PROFILE=${SMP_BUILD_PROFILE}"
        "BUILD_TARGET=${BUILD_TARGET}"
        "BUILD_IMAGE=${build_image}"
        "BUILD_BASE=build-prepped"
        "BUILDCACHE_REMOTE=s3://s3.${BUILDCACHE_S3_REGION}.amazonaws.com/${BUILDCACHE_S3_BUCKET}"
        "SPDX_LICENSES_IMAGE=${spdx_image}"
        "APP_IMAGE=${app_image}"
    )

    local bench_config_hash binary_size_tool_hash
    bench_config_hash="$(tree_hash "${adp_sha}" "${BENCH_CONFIG_PATHS[@]}")"
    binary_size_tool_hash="$(tree_hash "${adp_sha}" "${BINARY_SIZE_TOOL_PATHS[@]}")"

    local adp_inputs_hash="none" adp_key="none" adp_img="${ADP_IMG_BASE}-${adp_sha}"
    if [[ "${reuse}" == "true" ]]; then
        prepare_build "${adp_sha}"
        if dockerfile_has_src_stage "${src_dir}/docker/Dockerfile.agent-data-plane"; then
            adp_inputs_hash="$(dockerfile_inputs_hash Dockerfile.agent-data-plane)"
            adp_key="$(printf '%s\n' "v3" "${adp_inputs_hash}" "${adp_build_args[@]}" "${recipe_hash}" | sha256 | cut -c1-40)"
            adp_img="${image_repo}:adp-reuse-${adp_key}"
        else
            log "Dockerfile.agent-data-plane at ${adp_sha} has no 'src' stage; not reusing images."
            reuse=false
        fi
    fi

    log "${role}: ADP commit ${adp_sha}"
    log "${role}: ADP inputs hash ${adp_inputs_hash}"
    local arg
    for arg in "${adp_build_args[@]}"; do
        log "${role}: ${arg}"
    done
    log "${role}: Agent image ${agent_image}"
    log "${role}: ADP image ${adp_img}"

    if [[ "${reuse}" != "true" ]] || ! fresh_image_exists "${adp_img}" "${max_age_days}"; then
        # Temporary credentials for the shared compiler cache, from the IAM role of the runner and
        # not from the SMP profile. A build secret keeps them out of the image layers.
        "${script_dir}/get-temporary-aws-credentials.sh" >&2
        build_and_push "${adp_sha}" Dockerfile.agent-data-plane "${adp_img}" "${adp_key}" \
            --secret id=aws-creds,src=/tmp/temporary-aws-credentials.sh -- "${adp_build_args[@]}"
    fi

    # The converged image refers to the ADP image by digest, and the SMP key includes that digest.
    # So a rebuild of the ADP image under the same tag makes a new SMP key, and the downstream jobs
    # get the same ADP build.
    local adp_ref="${adp_img}"
    local smp_inputs_hash="none" smp_key="none" smp_content_key="none" smp_img="${SMP_IMG_BASE}-${adp_sha}"
    local smp_build_args=()
    if [[ "${reuse}" == "true" ]]; then
        if adp_ref="$(pin_digest "${adp_img}")"; then
            if dockerfile_has_src_stage "${src_dir}/docker/Dockerfile.datadog-agent"; then
                smp_inputs_hash="$(dockerfile_inputs_hash Dockerfile.datadog-agent "DD_AGENT_IMAGE=${agent_image}")"
                log "${role}: SMP inputs hash ${smp_inputs_hash}"
                smp_build_args=("DD_AGENT_IMAGE=${agent_image}" "ADP_IMAGE=${adp_ref}")
                smp_key="$(printf '%s\n' "v5" "${smp_inputs_hash}" "${smp_build_args[@]}" "${recipe_hash}" | sha256 | cut -c1-40)"
                smp_img="${image_repo}:agent-adp-reuse-${smp_key}"
                smp_content_key="$(printf '%s\n' "v2" "${adp_key}" "${smp_inputs_hash}" "${agent_image}" "${recipe_hash}" | sha256 | cut -c1-40)"
            else
                log "Dockerfile.datadog-agent at ${adp_sha} has no 'src' stage; not reusing the converged image."
                reuse=false
            fi
        else
            log "Couldn't resolve ${adp_img} to a digest; not reusing the converged image."
            adp_ref="${adp_img}"
            reuse=false
        fi
    fi
    if [[ "${reuse}" != "true" ]]; then
        smp_build_args=("DD_AGENT_IMAGE=${agent_image}" "ADP_IMAGE=${adp_ref}")
        smp_key="none"
        smp_content_key="none"
        smp_img="${SMP_IMG_BASE}-${adp_sha}"
    fi
    log "${role}: SMP image ${smp_img}, from ${adp_ref}"

    # SMP runs one target image in each job, and the tag filtering experiments need the Core Agent:
    # a `metric_tag_filterlist` is Agent configuration, and reaches ADP only over the config stream.
    # So every experiment runs against the converged image. The experiments that don't need the Core
    # Agent override the command to run ADP by itself.
    if [[ "${reuse}" != "true" ]] || ! fresh_image_exists "${smp_img}" "${max_age_days}"; then
        build_and_push "${adp_sha}" Dockerfile.datadog-agent "${smp_img}" "${smp_key}" -- "${smp_build_args[@]}"
    fi

    {
        echo "${role_upper}_ADP_SHA=${adp_sha}"
        echo "${role_upper}_ADP_IMG=${adp_ref}"
        echo "${role_upper}_SMP_IMG=${smp_img}"
        echo "${role_upper}_ADP_KEY=${adp_key}"
        echo "${role_upper}_SMP_CONTENT_KEY=${smp_content_key}"
        echo "${role_upper}_BENCH_CONFIG_HASH=${bench_config_hash}"
        echo "${role_upper}_BINARY_SIZE_TOOL_HASH=${binary_size_tool_hash}"
    } >> smp-vars.env
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    main "$@"
fi
