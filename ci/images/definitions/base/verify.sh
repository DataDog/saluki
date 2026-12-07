#!/usr/bin/env bash
#
# Checks a base-ci image from inside it. The `verify-base-ci-image` job runs this script in the candidate image, on
# each architecture, before the candidate can become `:latest`. The runners have no Docker daemon.

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
# shellcheck source=ci/images/definitions/verify-lib.sh
source "${repo_root}/ci/images/definitions/verify-lib.sh"
cd "${repo_root}"

base_ci_checks

finish
