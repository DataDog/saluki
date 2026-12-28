#!/usr/bin/env bash
#
# Checks each workspace package with non-default feature flags across its feature powerset.
#
# Set `CHECK_FEATURES_SHARD` to run a subset of packages:
# - `all` (default): checks every matching package.
# - `saluki-components`: checks only `saluki-components`.
# - `agent-data-plane`: checks only `agent-data-plane`.
# - `other`: checks every matching package except `saluki-components` and `agent-data-plane`.
#
# Packages with an empty `default = []` feature pass `--skip default` to `cargo hack`.
# Without `--skip default`, `--feature-powerset` checks every combination twice with identical features.

set -euo pipefail

shard="${CHECK_FEATURES_SHARD:-all}"

case "${shard}" in
    all | saluki-components | agent-data-plane | other) ;;
    *)
        echo "Unknown CHECK_FEATURES_SHARD value: '${shard}'. Valid values: all, saluki-components, agent-data-plane, other." >&2
        exit 1
        ;;
esac

echo "[*] Checking feature flag compatibility matrix (shard: ${shard})..."

# Tab-separated fields for each selected package: package name and whether `.features.default` is present and empty.
packages="$(
    cargo metadata --no-deps --format-version 1 |
        jq -r --arg shard "${shard}" '
            .packages[]
            | select(.features | del(.default) | length > 0)
            | select(
                if $shard == "all" then true
                elif $shard == "other" then (.name != "saluki-components" and .name != "agent-data-plane")
                else .name == $shard
                end
            )
            | "\(.name)\t\(.features | has("default") and (.default | length == 0))"
        '
)"

if [[ -z "${packages}" ]]; then
    echo "Shard '${shard}' matched zero packages with feature flags." >&2
    exit 1
fi

while IFS=$'\t' read -r pkg skip_default; do
    hack_args=(--feature-powerset)
    if [[ "${skip_default}" == "true" ]]; then
        hack_args+=(--skip default)
    fi

    echo "[*] Checking package '${pkg}' (${hack_args[*]})..."
    cargo hack "${hack_args[@]}" --package "${pkg}" check --tests --quiet
done <<<"${packages}"
