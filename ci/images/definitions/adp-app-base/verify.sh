#!/usr/bin/env bash
#
# Checks an adp-app-base image from inside it. The `verify-adp-app-base-image` job runs this script in the candidate
# image, on a runner of each architecture, before the candidate can become `:latest`. `verify-layers.sh` checks the
# layers and the config of the image from outside it.

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
# shellcheck source=ci/images/definitions/verify-lib.sh
source "${repo_root}/ci/images/definitions/verify-lib.sh"

check "that /usr/share/ca-certificates exists" test -d /usr/share/ca-certificates
check "that /etc/ssl/certs/ca-certificates.crt isn't empty" test -s /etc/ssl/certs/ca-certificates.crt
# The ADP image build runs this script again. With the network closed, it fails if it tries to install the package.
check "that 00-install-ca-certs.sh installs nothing" \
    offline sh "${repo_root}/docker/scripts/agent-data-plane/app/00-install-ca-certs.sh"

finish
