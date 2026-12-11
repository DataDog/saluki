#!/usr/bin/env bash
# Shared paths and resource limits for the local CodeQL commands.

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
work="$root/target/codeql"
codeql=${SALUKI_CODEQL_BIN:-$work/codeql/codeql}
bundle_version=2.27.4
threads=${SALUKI_CODEQL_THREADS:-4}
ram=${SALUKI_CODEQL_RAM_MB:-8192}

require_codeql() {
  if [[ "$("$codeql" version --format=terse 2>/dev/null || true)" != "$bundle_version" ]]; then
    echo "Expected CodeQL $bundle_version at $codeql. Run make codeql-db or set SALUKI_CODEQL_BIN." >&2
    exit 1
  fi
}
