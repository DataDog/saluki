#!/usr/bin/env bash
set -euo pipefail

case ${1-}:$# in
    :0|--check:1) ;;
    *) printf 'usage: %s [--check]\n' "$0" >&2; exit 2 ;;
esac

cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
export GOTOOLCHAIN=local GOWORK=off
output=../GoRegexSpec/GoExtract/GoRegexp.lean
scratch=$(mktemp)
trap 'rm -f -- "$scratch"' EXIT
go run . "$(go env GOROOT)/src/regexp" > "$scratch"
if [[ ${1-} == --check ]]; then
    cmp -- "$output" "$scratch" || {
        printf 'GoRegexp.lean differs from live GOROOT; run %s to regenerate it.\n' "$0" >&2
        exit 1
    }
else
    mkdir -p -- "$(dirname -- "$output")"
    cp -- "$scratch" "$output"
fi
