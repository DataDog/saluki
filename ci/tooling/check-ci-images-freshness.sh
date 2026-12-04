#!/usr/bin/env bash
#
# Fails when the `:latest` tag of a CI image is older than a limit, which means that the image pipeline stopped
# promoting the image. It checks every image before it exits, and prints the age of each one.
#
# Environment:
#   SALUKI_IMAGE_REPO_BASE   the repository prefix, for example `registry.ddbuild.io/saluki`
#   CI_IMAGES_TO_CHECK       the image names, separated by spaces, for example `build-ci general-ci`
#   CI_IMAGES_MAX_AGE_HOURS  the maximum age, in whole hours
#
# The age comes from `created` in the `linux/amd64` image config. Every image that we build has that platform.

set -euo pipefail

: "${SALUKI_IMAGE_REPO_BASE:?must be set}"
: "${CI_IMAGES_TO_CHECK:?must be set}"
: "${CI_IMAGES_MAX_AGE_HOURS:?must be set}"

if [[ ! "${CI_IMAGES_MAX_AGE_HOURS}" =~ ^[0-9]+$ ]]; then
    echo "CI_IMAGES_MAX_AGE_HOURS must be a whole number of hours, not '${CI_IMAGES_MAX_AGE_HOURS}'." >&2
    exit 1
fi

now=$(date -u +%s)
max_age=$((CI_IMAGES_MAX_AGE_HOURS * 3600))
failures=()

read -ra images <<<"${CI_IMAGES_TO_CHECK}"
for name in "${images[@]}"; do
    image="${SALUKI_IMAGE_REPO_BASE}/${name}:latest"

    # jq parses the time, because `date -d` is GNU only. `fromdateiso8601` doesn't accept fractional seconds.
    if ! config=$(crane config --platform linux/amd64 "${image}") ||
        ! created=$(jq -er '.created' <<<"${config}") ||
        ! created_at=$(jq -er '.created | sub("\\.[0-9]+"; "") | fromdateiso8601' <<<"${config}"); then
        echo "[!] ${image}: can't read the creation time."
        failures+=("${name}")
        continue
    fi

    age=$((now - created_at))
    age_text=$(printf '%dh%02dm' $((age / 3600)) $((age % 3600 / 60)))
    if ((age > max_age)); then
        echo "[!] ${image}: ${age_text} old (created ${created}), more than ${CI_IMAGES_MAX_AGE_HOURS}h."
        failures+=("${name}")
    else
        echo "[+] ${image}: ${age_text} old (created ${created})."
    fi
done

if ((${#failures[@]} > 0)); then
    echo "[!] Stale or unreadable images: ${failures[*]}. See docs/development/ci-images.md."
    exit 1
fi
