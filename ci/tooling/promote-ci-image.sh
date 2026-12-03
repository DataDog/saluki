#!/usr/bin/env bash
#
# Moves `:latest` to the digest that every verify job of the image passed on. See docs/development/ci-images.md.
#
# Generate writes the digest only after `ddsign`. Each verify job pulls the candidate by that digest and reports it only
# after it passes. So this tags only a signed digest that every verify instance checked, even if someone retried
# generate and moved the candidate tag.
set -euo pipefail

: "${SALUKI_IMAGE_REPO_BASE:?must be set}" "${IMAGE_NAME:?must be set}" "${IMAGE_KEY:?must be set}"

# The `[A-Z0-9]*` suffix has no underscore, so the keys of an image such as `BUILD_CI_NIGHTLY` don't match `BUILD_CI`.
mapfile -t digests < <(env | sed -n "s/^VERIFIED_${IMAGE_KEY}_[A-Z0-9]*=//p" | sort -u)
if ((${#digests[@]} != 1)); then
    echo "[!] The verify jobs of ${IMAGE_NAME} report ${#digests[@]} digests (${digests[*]:-none}), not one." >&2
    exit 1
fi

echo "[*] Promoting ${SALUKI_IMAGE_REPO_BASE}/${IMAGE_NAME}@${digests[0]} to latest."
crane tag "${SALUKI_IMAGE_REPO_BASE}/${IMAGE_NAME}@${digests[0]}" latest
