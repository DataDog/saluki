#!/usr/bin/env bash
#
# Checks a general-ci image from inside it. The `verify-general-ci-image` job runs this script in the candidate image,
# on a Docker-in-Docker runner of each architecture, before the candidate can become `:latest`.

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
# shellcheck source=ci/images/definitions/verify-lib.sh
source "${repo_root}/ci/images/definitions/verify-lib.sh"

check "that the job runs as root" test "$(id -u)" -eq 0
check "the Docker CLI" docker --version
check "the Datadog buildx fork" expect_output "-dd" docker buildx version
check "crane" crane version
check "ddsign" command -v ddsign
check "the AWS CLI" aws --version
check "jq" jq --version
check "Git" git --version
check "the Docker daemon" docker version
check "a buildx build with the docker-container driver" buildx_smoke_build

finish
