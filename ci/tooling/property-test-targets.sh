#!/usr/bin/env bash
#
# Prints the cargo arguments that select each library, binary, and integration test target that can have property tests,
# one per line.
#
# `make test-property` builds only these targets. Its `-E` filter selects tests after the build, so it can't stop cargo
# from building the other targets.
#
# The filter matches `property_test` anywhere in the full name of a test, module path included. A target can only have
# such a test if `property_test` appears in its sources. We search the directory of each target's root source file, which
# holds all of its modules. A match in a comment, or in a file of another target under the same directory, only adds a
# target to the build. We don't search a module that `#[path]` loads from outside that directory.

set -euo pipefail

# Tab-separated fields for each library, binary, or integration test target: package name, kind (`lib`, `bin`, or
# `test`), target name, and the directory of its root source file.
targets="$(
    cargo metadata --no-deps --format-version 1 |
        jq -r '.packages[] | .name as $package | .targets[]
            | select(.kind | any(. == "bench" or . == "example" or . == "custom-build") | not)
            | "\($package)\t\(if .kind == ["bin"] or .kind == ["test"] then .kind[0] else "lib" end)\t\(.name)\t\(.src_path | sub("/[^/]*$"; ""))"'
)"

args=()
lib=false
while IFS=$'\t' read -r package kind name dir; do
    status=0
    grep -rqF --include='*.rs' property_test "${dir}" || status=$?
    case "${status}" in
        0) ;;
        1) continue ;;
        *) exit "${status}" ;;
    esac
    args+=("--package=${package}")
    case "${kind}" in
        bin) args+=("--bin=${name}") ;;
        test) args+=("--test=${name}") ;;
        *) lib=true ;;
    esac
done <<<"${targets}"

if [[ ${#args[@]} -eq 0 ]]; then
    echo "Found no targets with property tests." >&2
    exit 1
fi

if [[ "${lib}" == true ]]; then
    args+=("--lib")
fi

printf '%s\n' "${args[@]}" | sort -u
