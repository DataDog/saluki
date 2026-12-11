#!/usr/bin/env bash
set -euo pipefail

proofs=$(cd -- "$(dirname -- "$0")" && pwd)
cd "$proofs/../../../.."
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
export RUSTC="$(command -v rustc)"
export RUSTUP_TOOLCHAIN="$(charon toolchain-version)"

charon cargo --preset aeneas --error-on-warnings \
    --start-from crate::compile::emit \
    --start-from crate::compile::patch \
    --start-from crate::compile::append \
    --start-from crate::compile::charge \
    --start-from crate::compile::cat \
    --start-from crate::compile::alt \
    --start-from crate::compile::dot_opcode \
    --start-from crate::compile::fold_literal_inst \
    --start-from crate::compile::repeat_branch_order \
    --start-from crate::compile::capture_slot_index \
    --start-from crate::compile::coalesce_empty_width \
    --start-from crate::compile::lower_kernel \
    --start-from crate::syntax::coalesce_concat \
    --start-from crate::syntax::escape_simple \
    --start-from crate::syntax::check_size \
    --start-from crate::syntax::parse_input_admitted \
    --start-from crate::syntax::repeat_count_admitted \
    --start-from crate::syntax::counted \
    --start-from crate::prog::Inst::new \
    --start-from crate::prog::Inst::op \
    --start-from crate::prog::Inst::out \
    --start-from crate::prog::Inst::arg \
    --start-from crate::prog::Inst::runes \
    --start-from crate::prog::Inst::set_branches \
    --start-from crate::prog::Inst::matches \
    --start-from crate::prog::matches_basic \
    --start-from crate::prog::matches_class \
    --start-from crate::prog::matches_fold \
    --start-from crate::unicode_tables::simple_fold \
    --start-from crate::exec::match_empty_width \
    --start-from crate::exec::select_literal_match \
    --start-from crate::exec::record_match \
    --start-from crate::exec::write_capture \
    --start-from crate::exec::next_match_cursor \
    --start-from crate::exec::visit_pc \
    --start-from crate::exec::pike_kernel \
    --start-from crate::replace::should_expand_template \
    --start-from crate::replace::dollar_prefix \
    --start-from crate::replace::parse_group_index \
    --start-from crate::replace::after_dollar \
    --start-from crate::replace::is_name_rune \
    --start-from crate::replace::reference_bounds \
    --start-from crate::replace::lookup_capture \
    --start-from crate::replace::expand_bytes_kernel \
    --start-from crate::dfa::context \
    --start-from crate::dfa::determinize_step \
    --start-from crate::dfa::is_match_state \
    --start-from crate::prefilter::extract_kernel \
    --dest-file "$work/go_regex.llbc" -- -p go-regex --lib
aeneas -backend lean -namespace GoRegexMIR -warnings-as-errors -no-progress-bar \
    -dest "$work" "$work/go_regex.llbc"
python3 "$proofs/normalize-fold.py" "$work/GoRegex.lean"
# Normalized Unicode tables are kernel-only, including their extracted callers.
if ! grep -qx 'noncomputable section' "$work/GoRegex.lean"; then
    sed -i '/^namespace GoRegexMIR$/i noncomputable section' "$work/GoRegex.lean"
fi

output="$proofs/../GoRegexSpec/Aeneas/GoRegex.lean"
if [[ ${1:-} == --check ]]; then
    diff -u "$output" "$work/GoRegex.lean"
else
    mkdir -p -- "$(dirname -- "$output")"
    cp -- "$work/GoRegex.lean" "$output"
fi
