#!/usr/bin/env bash
# Uploads symbols for the four official Linux ADP builds and creates a perf debuginfo bundle.
#
# Usage: upload-adp-symbols.sh [--bundle-output PATH] [--skip-upload] [VERSION]
#
# VERSION defaults to the latest GitHub release of DataDog/saluki.
# The bundle uses the standard /usr/lib/debug/.build-id layout.

set -euo pipefail

readonly BINARIES_BASE_URL="https://binaries.ddbuild.io/saluki"
readonly BINARY_PATH="opt/datadog-agent/embedded/bin/agent-data-plane"
readonly ARCHES=(amd64 arm64)
readonly AUTH_DOMAINS=("" "ddstaging.datadoghq.com")

usage() {
    cat <<'USAGE'
Usage: upload-adp-symbols.sh [--bundle-output PATH] [--skip-upload] [VERSION]

Downloads AMD64, ARM64, FIPS, and non-FIPS official Linux ADP tarballs.
Creates a build-ID indexed debuginfo bundle for perf. Uploads the original
ELF binaries to Datadog unless --skip-upload is set.

Options:
  --bundle-output PATH  Write the debuginfo archive to PATH.
  --skip-upload         Create the bundle without uploading symbols.
  -h, --help            Show this help.
USAGE
}

bundle_output=""
skip_upload=false
version=""

while (($#)); do
    case "$1" in
        --bundle-output)
            (($# >= 2)) || { echo "--bundle-output requires a path" >&2; exit 2; }
            bundle_output="$2"
            shift 2
            ;;
        --skip-upload)
            skip_upload=true
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        --*)
            echo "Unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
        *)
            [[ -z "$version" ]] || { echo "Only one VERSION may be supplied" >&2; exit 2; }
            version="$1"
            shift
            ;;
    esac
done

for cmd in curl tar llvm-objcopy readelf sha256sum; do
    command -v "$cmd" >/dev/null 2>&1 || { echo "${cmd} not found" >&2; exit 1; }
done

if [[ -z "$version" ]]; then
    command -v gh >/dev/null 2>&1 || { echo "gh not found; pass VERSION explicitly" >&2; exit 1; }
    version="$(gh release view -R DataDog/saluki --json tagName -q .tagName)"
    echo "Using latest released version: ${version}"
fi
version="${version#v}"
[[ "$version" =~ ^[A-Za-z0-9][A-Za-z0-9.+_-]*$ ]] || {
    echo "Invalid release version: ${version}" >&2
    exit 2
}

if [[ -z "$bundle_output" ]]; then
    bundle_output="agent-data-plane-${version}-debuginfo.tar.gz"
fi
bundle_parent="$(dirname "$bundle_output")"
mkdir -p "$bundle_parent"

if [[ "$skip_upload" == false ]]; then
    command -v npx >/dev/null 2>&1 || { echo "npx not found" >&2; exit 1; }
    if [[ -n "${DD_STS_POLICY:-}" ]]; then
        command -v dd-sts >/dev/null 2>&1 || { echo "dd-sts not found" >&2; exit 1; }
    else
        command -v dd-auth >/dev/null 2>&1 || {
            echo "dd-auth not found; set DD_STS_POLICY to use dd-sts authentication" >&2
            exit 1
        }
    fi
fi

workdir="$(mktemp -d "${TMPDIR:-/tmp}/adp-symbols.XXXXXX")"
trap 'rm -rf "$workdir"' EXIT
bundle_dir="${workdir}/bundle"
mkdir -p "${bundle_dir}/usr/lib/debug/.build-id"
manifest="${bundle_dir}/manifest.tsv"
printf 'version\tvariant\tarchitecture\tbuild_id\tdebug_file\n' > "$manifest"

binaries=()
for flavor in standard fips; do
    fips_suffix=""
    if [[ "$flavor" == fips ]]; then
        fips_suffix="-fips"
    fi

    for arch in "${ARCHES[@]}"; do
        variant="${arch}${fips_suffix}"
        archive_name="agent-data-plane-${version}${fips_suffix}-linux-${arch}.tar.gz"
        archive_path="${workdir}/${archive_name}"
        extract_dir="${workdir}/${variant}"
        mkdir -p "$extract_dir"

        url="${BINARIES_BASE_URL}/${archive_name}"
        echo "Downloading ${url}..."
        curl --retry 3 -sSfL -o "$archive_path" "$url"

        archive_listing="$(tar -tzf "$archive_path")"
        grep -Eq "^([.]/)?${BINARY_PATH}$" <<<"$archive_listing" || {
            echo "Release archive ${archive_name} does not contain ${BINARY_PATH}" >&2
            exit 1
        }
        # Release tarballs store paths with a leading ./.
        tar -xzf "$archive_path" -C "$extract_dir"
        binary="${extract_dir}/${BINARY_PATH}"
        [[ -s "$binary" && -x "$binary" ]] || {
            echo "Missing or non-executable ADP binary in ${archive_name}" >&2
            exit 1
        }

        case "$arch" in
            amd64) expected_machine="Advanced Micro Devices X86-64" ;;
            arm64) expected_machine="AArch64" ;;
        esac
        machine="$(LC_ALL=C readelf -h "$binary" | sed -n 's/^[[:space:]]*Machine:[[:space:]]*//p')"
        [[ "$machine" == "$expected_machine" ]] || {
            echo "${archive_name} contains ${machine:-an unknown ELF machine}; expected ${expected_machine}" >&2
            exit 1
        }

        build_id="$(LC_ALL=C readelf -n "$binary" | awk '/Build ID:/ { print $3; exit }')"
        [[ "$build_id" =~ ^[[:xdigit:]]{16,}$ ]] || {
            echo "No valid ELF build ID found in ${archive_name}" >&2
            exit 1
        }
        sections="$(readelf -S --wide "$binary")"
        grep -q '[.]debug_info' <<<"$sections" || {
            echo "${archive_name} has no DWARF .debug_info section" >&2
            exit 1
        }

        debug_rel="usr/lib/debug/.build-id/${build_id:0:2}/${build_id:2}.debug"
        debug_file="${bundle_dir}/${debug_rel}"
        mkdir -p "$(dirname "$debug_file")"
        [[ ! -e "$debug_file" ]] || {
            echo "Duplicate ELF build ID ${build_id} across release variants" >&2
            exit 1
        }
        llvm-objcopy --only-keep-debug "$binary" "$debug_file"
        [[ -s "$debug_file" ]] || { echo "Failed to extract debug info from ${archive_name}" >&2; exit 1; }

        printf '%s\t%s\t%s\t%s\t%s\n' "$version" "$flavor" "$arch" "$build_id" "$debug_rel" >> "$manifest"
        binaries+=("$binary")
        echo "Prepared ${variant}: build ID ${build_id}"
    done
done

cat > "${bundle_dir}/README.txt" <<'README'
Agent Data Plane debuginfo bundle

The files use the standard GNU/Linux build-ID directory layout:
  usr/lib/debug/.build-id/XX/YYYY.debug

Extract this archive at the filesystem root to install the debug files:
  sudo tar --no-overwrite-dir --no-same-owner -xzf agent-data-plane-VERSION-debuginfo.tar.gz -C / ./usr/lib/debug/.build-id

The manifest.tsv file maps each release variant and architecture to its ELF
build ID and debug file. The build ID matches the corresponding official
agent-data-plane binary. Keep this bundle with the release used to capture
the perf profile.
README

# Normalize permissions so bundles created under restrictive umasks remain readable by perf users.
chmod -R a+rX,go-w "$bundle_dir"
tar -C "$bundle_dir" -czf "$bundle_output" .
sha256sum "$bundle_output"
echo "Created debuginfo bundle: ${bundle_output}"

if [[ "$skip_upload" == true ]]; then
    echo "Skipping Datadog symbol upload."
    exit 0
fi

if [[ -n "${DD_STS_POLICY:-}" ]]; then
    # GitLab CI can provide a short-lived key through the repository's dd-sts policy.
    DD_BETA_COMMANDS_ENABLED=1 dd-sts exchange --policy "$DD_STS_POLICY" -- \
        npx -y @datadog/datadog-ci@v5 elf-symbols upload --disable-git "${binaries[@]}"
else
    for domain in "${AUTH_DOMAINS[@]}"; do
        dd_auth_args=()
        [[ -n "$domain" ]] && dd_auth_args=(--domain "$domain")
        echo "Uploading symbols for ADP ${version} to ${domain:-default org}..."
        dd-auth "${dd_auth_args[@]}" -- env DD_BETA_COMMANDS_ENABLED=1 \
            npx -y @datadog/datadog-ci@v5 elf-symbols upload --disable-git "${binaries[@]}"
    done
fi
