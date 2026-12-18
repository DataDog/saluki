#!/usr/bin/env bash
# Emit a GitLab child-pipeline YAML for sharded correctness tests on stdout.
#
# Run by .gitlab/e2e.yml's generate-correctness-pipeline job. Uses panoramic's
# `list --json` subcommand to enumerate test cases, then delegates sharding and
# YAML emission to generate_correctness_pipeline.py.

set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

./target/release/panoramic list -d test/correctness/cases --json \
    | python3 "${script_dir}/generate_correctness_pipeline.py"
