#!/usr/bin/env bash
set -euo pipefail

case ${1-}:$# in
    :0|--check:1) ;;
    *) printf 'usage: %s [--check]\n' "$0" >&2; exit 2 ;;
esac

cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
export GO_REGEX_GO_VERSION="${GO_REGEX_GO_VERSION:-1.26.11}"
export GOTOOLCHAIN="go${GO_REGEX_GO_VERSION}" GOWORK=off
read -r prefix command actual platform < <(go version)
if [[ $prefix != go || $command != version || $actual != "$GOTOOLCHAIN" ]]; then
    printf 'Expected go version %s, got %s.\n' "$GOTOOLCHAIN" "$actual" >&2
    exit 1
fi
output=../GoRegexSpec/GoExtract/GoRegexp.lean
scratch=$(mktemp)
trap 'rm -f -- "$scratch"' EXIT
go run . "$(go env GOROOT)/src/regexp" > "$scratch"
if [[ ${1-} == --check ]]; then
    cmp -- "$output" "$scratch" || {
        printf 'GoRegexp.lean differs from live GOROOT; run %s to regenerate it.\n' "$0" >&2
        exit 1
    }
    go run ../tools/unicode-data.go --check
    go run ../../tools/gen_unicode_tables.go --check
    printf '%s\n' "Fresh under $actual: GoRegexp.lean, UnicodeData.lean, src/unicode_tables.rs"
else
    mkdir -p -- "$(dirname -- "$output")"
    cp -- "$scratch" "$output"
fi
