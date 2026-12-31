#!/usr/bin/env bash
# Emit a GitLab child-pipeline YAML for correctness tests on stdout.
#
# Run by .gitlab/e2e.yml's generate-correctness-pipeline job. Uses panoramic's
# `list --json` subcommand to enumerate test cases. A case names its runtime
# (kubernetes_in_docker when it runs pods, otherwise its subject OS) and no
# images: its images are in its plan, and PANORAMIC_SET in the base mixin
# replaces them.

set -euo pipefail

# Header: pull in the mixins, declare the lone stage, and set the auto-cancellation policy. A child pipeline doesn't
# inherit `workflow` or `default` from its parent, so this repeats the policy of .gitlab-ci.yml: a new commit cancels
# the jobs, except on `main` and release branches. The policy can't be in the mixins file, because the parent pipeline
# includes that file too. Scheduled pipelines run on `main`, so they need no rule here.
cat <<'EOF'
include:
  - local: .gitlab/correctness-mixins.yml

workflow:
  auto_cancel:
    on_new_commit: interruptible
  rules:
    - if: $CI_COMMIT_BRANCH == "main" || $CI_COMMIT_BRANCH =~ /^releases\//
      auto_cancel:
        on_new_commit: none
    - when: always

default:
  interruptible: true

stages:
  - test
EOF

# Ask panoramic for the test list. jq yields one `<case>\t<runtime>` line per test.
# Kind-runtime tests use .test-correctness-kind-definition (longer timeout); all
# cluster and image management is handled inside panoramic at runtime.
./target/release/panoramic list -d test/correctness/cases --json \
    | jq -r 'to_entries[] | "\(.key)\t\(.value.runtime)"' \
    | while IFS=$'\t' read -r case runtime; do

        case "${runtime}" in
            kubernetes_in_docker)
                base_mixin=".test-correctness-kind-definition" ;;
            linux)
                base_mixin=".test-correctness-definition" ;;
            *)
                echo "case '${case}' has runtime '${runtime}', which no correctness job runs" >&2
                exit 1 ;;
        esac

        # GitLab job names cannot contain '/', so the job name replaces it with
        # '-'. CORRECTNESS_TEST_CASE keeps the case name unchanged.
        job_name="${case//\//-}"

        cat <<EOF

test-correctness-${job_name}:
  extends: ${base_mixin}
  variables:
    CORRECTNESS_TEST_CASE: ${case}
EOF
    done
