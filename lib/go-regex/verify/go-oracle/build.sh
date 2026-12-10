#!/bin/sh
set -eu

cd "$(dirname "$0")"
GOWORK=off GOTOOLCHAIN="go${GO_REGEX_GO_VERSION:-1.26.11}" \
    go build -trimpath -o "${1:-go-oracle}" .
