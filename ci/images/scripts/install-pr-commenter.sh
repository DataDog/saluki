#!/usr/bin/env bash
#
# Installs pr-commenter for CI builds.
# Uses dd-package to install from internal Datadog repositories.
#
set -euo pipefail
set -x

readonly VERSION="14692290-a6440fd1"
readonly DISTRIBUTION="20.04"
readonly VENV=/opt/pr-commenter/venv
# The package pins boto3 1.14.53. Its botocore and urllib3 vendor a `six` that doesn't import on Python 3.12, so we
# replace them in the virtual environment of the package. boto3 and botocore match the pins of the current package
# source. urllib3 stays on 1.x for the PyGithub 1.53 of the package.
readonly BOTO3_VERSION="1.40.30"
readonly URLLIB3_VERSION="1.26.20"

# Verify dd-package is available.
check_dependencies() {
    if ! command -v dd-package >/dev/null 2>&1; then
        echo "ERROR: dd-package must be installed and available on \$PATH" >&2
        exit 1
    fi
}

show_maintainer_note() {
    cat << 'EOF'
+----------------------------- NOTE TO MAINTAINERS -------------------------------+
|                                                                                 |
|  Ignore the `bdist_wheel` error raised when installing 'devtools/pr-commenter'  |
|  This error is known behavior, and you should see a successful install          |
|  beneath the error message in the GitLab CI logs                                |
|                                                                                 |
+---------------------------------------------------------------------------------+
EOF
}

install_pr_commenter() {
    apt-get update
    dd-package \
        --bucket binaries-ddbuild-io-prod \
        --package devtools/pr-commenter \
        --version "${VERSION}" \
        --distribution "${DISTRIBUTION}"
    apt-get clean
    "${VENV}/bin/python3" -m pip install --no-cache-dir \
        "boto3==${BOTO3_VERSION}" "botocore==${BOTO3_VERSION}" "urllib3==${URLLIB3_VERSION}"
    "${VENV}/bin/python3" -m pip check
}

check_dependencies
show_maintainer_note
install_pr_commenter
