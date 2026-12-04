#!/usr/bin/env bash
set -euo pipefail

proofs=$(cd -- "$(dirname -- "$0")" && pwd)
cd "$proofs/../../../.."
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
export RUSTC="$(command -v rustc)"

charon cargo --preset aeneas --error-on-warnings \
    --start-from crate::compile::emit \
    --start-from crate::compile::patch \
    --start-from crate::compile::append \
    --start-from crate::compile::charge \
    --start-from crate::compile::cat \
    --start-from crate::compile::alt \
    --start-from crate::prog::Inst::new \
    --start-from crate::prog::Inst::op \
    --start-from crate::prog::Inst::out \
    --start-from crate::prog::Inst::arg \
    --start-from crate::prog::Inst::runes \
    --start-from crate::prog::Inst::set_branches \
    --start-from crate::prog::matches_basic \
    --start-from crate::prog::matches_class \
    --start-from crate::exec::match_empty_width \
    --start-from crate::exec::record_match \
    --start-from crate::exec::write_capture \
    --start-from crate::exec::next_match_cursor \
    --start-from crate::exec::visit_pc \
    --start-from crate::replace::dollar_prefix \
    --start-from crate::replace::parse_group_index \
    --start-from crate::replace::after_dollar \
    --start-from crate::replace::reference_bounds \
    --start-from crate::replace::lookup_capture \
    --dest-file "$work/go_regex.llbc" -- -p go-regex --lib
aeneas -backend lean -namespace GoRegexMIR -warnings-as-errors -no-progress-bar \
    -dest "$work" "$work/go_regex.llbc"

output="$proofs/../GoRegexSpec/Aeneas/GoRegex.lean"
if [[ ${1:-} == --check ]]; then
    diff -u "$output" "$work/GoRegex.lean"
else
    mkdir -p -- "$(dirname -- "$output")"
    cp -- "$work/GoRegex.lean" "$output"
fi
