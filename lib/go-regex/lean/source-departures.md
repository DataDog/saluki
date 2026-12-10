# Go Perl-mode regex specification: source departures

This is an executable specification for Go **1.26.11** (`go1.26.11 linux/amd64`), using Lean **4.35.0** (`eb6cafb7290e8bd5f2937522d8d804f58f02bafc`). The Go references below are paths in that toolchain. The comparison covers `regexp.Compile` admission, `NumSubexp`, `SubexpNames`, `FindAllStringSubmatchIndex`, and the text produced by `ReplaceAllString` and `ExpandString`, over valid UTF-8 pattern, input, and template strings. It compares ordered match rows and byte offsets, not slice identity or `nil` vs. empty slices. It compares the suffix appended by `ExpandString`, using valid match rows, not the caller's destination prefix or allocation. The parser-limit boundary below qualifies compile admission. This is not a Go implementation proof, an equivalence proof for the Rust engine, or a CPU/memory bound.

Go-backed extraction selects its toolchain with `GO_REGEX_GO_VERSION` (default `1.26.11`); the checked-in artifacts
use Unicode **15.0.0**. The Go extractor enumerates the nonidentity `unicode.SimpleFold` pairs. Lean compares their
complete sparse table against the `UnicodeData.lean` cycles by kernel decision, including the identity default
for every unlisted code point. The Rust MIR refinement checks both the ASCII shortcut and the sparse table search.

The MIR extractor has 34 roots. It checks the DFA's context classifier, not determinization or the prefilter.
Charon lowered all three larger kernels, but the pinned Aeneas backend rejected `prefilter::extract_kernel`
(nested-loop return; unexpected array type in `fold_orbit`), `dfa::determinize_step` (continue to an outer loop),
and `dfa::is_match_state` (the same determinization error, plus “Can't copy a mutable borrow” at `&mut []`).
These kernels and prefilter soundness are not covered by the MIR refinements.

## Internal representation and execution

| Go reference | Lean definition | Internal difference |
| --- | --- | --- |
| `src/regexp/syntax/parse.go`: `parse`, `push`, `maybeConcat`, `collapse`, `factor`, `parsePerlFlags` | `Syntax.lean`: `parsePerl`, `mergeTopLiterals`, `mkConcat`, `factor`, `perlGroup` | The parser has explicit immutable group frames instead of Go's mutable node stack and freelist. Literal runs are stored in reverse; non-capturing groups have no wrapper. It retains only flags relevant to each node, so structurally comparing normalized nodes may fold some differently flagged but equivalent alternatives earlier than Go. In particular, `$` in one-line mode and `\z` share one end-text assertion. AST shape, `Regexp.String`, and flags on AST nodes are not outputs. |
| `src/regexp/syntax/parse.go`: `checkSize`, `checkHeight`, `checkLimits`, `repeatIsValid` | `Syntax.lean`: `calcSize`, `calcHeight`, `checkLimits`, `repeatValid` | Height and counted repetition use the Go limits of 1,000. Exact-zero stops the repeat-product traversal; `{0,}` does not. The model uses Go's static size formula and budget constants but not its allocation-based trigger, per-node caches, or transient rune accounting. The parser-limit boundary below limits the behavior claim. |
| `src/regexp/syntax/parse.go`: `nextRune`, `checkUTF8`, `parseClass`, `parseUnicodeClass`; `src/unicode/tables.go`, `letter.go` | `CharClass.lean`, `UnicodeData.lean`, `tools/unicode-data.go` | Classes are closed, sorted, coalesced intervals. The universe includes surrogates accepted as escaped code points, but the VM consumes only Unicode scalars. `compileGoString` models the separate Go one-pass literal-prefix substitution at string entry. Unicode **15.0.0** categories, aliases, scripts, fold additions, and SimpleFold cycles come from pinned Go **1.26.11** by default. The generator records provenance; it does not prove table translation. |
| `src/regexp/syntax/simplify.go`: `Simplify`; `src/regexp/syntax/compile.go`: `compile`, `star`, `quest`, `loop` | `PikeVM.lean`: `lower`, `lowerRepeat`, `compileCore`, `compile` | Compilation uses backwards continuations and patches loop entries. Go uses forward fragments and patch lists. The model elides `InstNop`, puts the accept state at PC 1, uses one rune instruction form, and retains branches that can target failure. Instruction identities, count, machine storage, and optimizer effects can differ. Capture inventory comes from the original AST before simplification; lowered `{0}` has no capture writes. |
| `src/regexp/exec.go`: `machine.match`, `machine.add`, `machine.step`; `src/regexp/onepass.go`, `backtrack.go` | `PikeVM.lean`: `advance`, `search`, `pikeSearch` | The model uses one leftmost-first VM without prefix acceleration, one-pass optimization, bounded backtracking, or pooling. It drains epsilon paths and propagates consuming paths in one ordered traversal per boundary. Visited PCs include epsilon instructions, and the first thread to each PC wins. An accept prunes only lower-priority threads. The API takes a starting **rune** index; exposed matches use UTF-8 **byte** offsets. Fuel exhaustion and invalid jumps are distinct from no match. Steps count popped paths, not interval-membership, array copying, allocation, decoding, or wall time. |
| `src/regexp/regexp.go`: `matches`, `pad`, `replaceAll` | `PikeVM.lean`: `findAllSubmatchIndex`; `Expand.lean`: `replaceSubmatches` | A rune cursor models Go's UTF-8 advance, including advancing past EOF after an empty match. The scan skips abutting empty matches. The oracle reuses accepted FindAll rows for replacement instead of running a separate replacement loop. |
| `src/regexp/regexp.go`: `extract`, `expand` | `Expand.lean`: `extract`, `expandPieces`, `expand` | The model splits the whole template into tokens before resolving captures. The lookup trace is the ordered subsequence of `.lookup` tokens. Both scanners check the numeric prefix limit **before** accumulating a digit, so 999,999,999 is still numeric. |

## Observable behavior and comparison boundaries

The pinned Go and Lean evaluators agreed on **2,000 of 2,000** generated UTF-8 pattern, input, and replacement tuples (`diff-verify --tuple-space 2000 --seed 4 --perf-samples 0`). The run found zero differences in compile admission, subexpression metadata, match rows, or replacement text. Of the 963 compile-valid tuples, 413 had a match.

A separate direct check of ten UTF-8 fixtures found zero differences in 60 FindAll calls (counts `-2`, `-1`, `0`, `1`, `2`, and `4`) and in the standalone `ExpandString` suffix for 24 valid match rows. The fixtures include delayed empty matches, duplicate names, zero-count captures, and multi-byte capture boundaries. These checks provide executable evidence within the comparison boundary, not a universal Go-to-Lean equivalence proof. The universal Lean proofs establish properties of the model itself.

The following differences can be observed outside that comparison:

- **FindAll representation:** Go returns `nil` on no match. Lean returns an empty array, and the Go JSON oracle normalizes `nil` to `[]`.
- **Expand destination and malformed spans:** Go appends to a caller-supplied byte slice. Lean returns the appended text only. For manually supplied invalid spans, Lean defines empty or absent capture text instead of using Go's unchecked slicing. The valid-row comparison excludes those spans.
- **Oracle transport:** `verify/go-oracle/main.go` and `OracleMain.lean` compare decoded `eval` values, not JSON key order or escaping. The Lean oracle defaults a missing `op` to `eval`. Non-`eval` operations, the Go scanner's size cap, and malformed JSON and invalid UTF-8 JSON strings are outside the protocol comparison. A Lean VM failure produces `ok: false` with a VM diagnostic.

**Parser-limit boundary.** Admission and error precedence are not specified to match Go when an intermediate state in either parser can exceed 1,000 AST levels, an estimated 3,355,443 instructions, or 33,554,432 stored rune entries. The boundary includes states that are later folded away and states whose estimates differ because of flag-sensitive factoring, class interval normalization, or Go's cumulative accounting. The threshold applies to those states and estimates, not the source text length or just the final AST. Outside this boundary the static count and nested count-product limits are still enforced; the executable differential checks are evidence, not a universal diagnostic-parity claim.

**Unicode property lookup.** Go 1.26.11 normalizes the name, handles `Any`, `Assigned`, `ASCII`, and `LC`, then checks direct category keys, direct script keys, and canonical category aliases, in that order. Only already-canonical script keys are reachable, so `Canadian_Aboriginal` is rejected even with different case or separators. Lean normalizes ASCII case and removes ASCII spaces, underscores, and hyphens. It handles `Any`, `Assigned`, and `ASCII` first, then looks up generated category and reachable script keys (including `lc`) or a canonical category alias. The generator rejects direct-key collisions, conflicting aliases, and collisions with the special spellings.

**Zero-count rewrite.** `Regexp.rewriteZeroCounts` models the exact-zero capture rewrite from `lib/go-regex/src/ast.rs::normalize` across a whole AST. It preserves capture indices and names in pre-order in an impossible `\P{Any}` branch. It does not model Rust's other normalization passes or assert Rust execution correspondence.

`regexp.CompilePOSIX`, `Regexp.Longest`, reader/byte-slice APIs, regexp serialization, and Go's engine selection are outside the selected surface. The spec does not silently substitute Go or Rust code to evaluate inputs.

## Challenge closure and evidence

`GoRegexSpec.Challenge` imports `PikeVM` (through `Syntax` and the character-class/Unicode modules) and `Expand` (through character classes). `OracleMain` and `Witnesses` do not import the challenge. `comparator.json` names the six original challenge theorems; `GoRegexSpec.Solution` supplies their proofs. `GoRegexSpec.Proofs.ExtendedTheorems` is a separate model proof target and does not change the original comparator surface.

On the Nix workstation, the inherited `LEAN_CC` points to a different Lean release. To build a native executable that uses the workstation's loader, run:

```sh
LEAN_CC="$(command -v cc)" LIBRARY_PATH="$(lean --print-prefix)/lib${LIBRARY_PATH:+:$LIBRARY_PATH}" lake build
lake build GoRegexSpec.Challenge
lake build GoRegexSpec.Proofs.ExtendedTheorems
```

The original concrete witness theorems use Lean's checked native evaluator (`decide +native`); the Unicode control and the new executable examples in `ExtendedTheorems` use `#guard`. These checks execute Lean's model; none is in the challenge's import closure.

| Target | Required observation | Checked witness / wrong outcome to challenge |
| --- | --- | --- |
| `compile_valid_targets` | The start PC and every stored edge index the array, and every capture write has an allocated slot, even in unreachable code. | `compile_valid_targets_witness` checks a program with a split, back edge, and capture writes. A one-past-end jump or save slot should invalidate the claim. |
| `pikevm_bounded_steps` | Actual popped paths are bounded and execution returns normally, not by fuel exhaustion. | `pikevm_steps_and_captures_witness` consumes distinct byte spans and uses multiple boundaries; a fault that enqueues the same cyclic path without deduplication should exhaust fuel. |
| `pikevm_captures_well_formed` | Complete UTF-8 byte spans lie within the overall match, which begins at or after the requested rune offset and ends at the stated rune boundary; missing captures are paired `-1`s. | `pikevm_steps_and_captures_witness` starts after two multi-byte runes and checks the byte geometry of a repeated capture and slot 0. `duplicate_name_first_participating` also exercises unmatched capture slots. |
| `zero_count_rewrite_sound` | Compiled capture metadata and complete search results agree before and after rewriting exact-zero repetitions anywhere in the AST. Step counts need not agree. | `contextual_zero_count_rewrite_witness` checks both compiled search results for `(a)(?P<z>b){0}(c)`, including the participating neighbors and the unpopulated `z` slot. Dropping declarations with the dead body should falsify the claim. |
| `expand_no_dollar_identity` | No-dollar templates return verbatim. | `expand_no_dollar_witness` exercises nonempty, non-ASCII text. Dropping the final unexpanded suffix would fail. |
| `expand_double_dollar_sound` | After a dollar-free prefix, the pair adds one literal token, no extra lookup, and the same suffix expansion. | `expand_double_dollar_witness` checks `$$1`; `expand_interior_double_dollar_witness` checks `x$$1`. Both give capture 1 an observable value. |

Witnesses and native differential checks do not establish the universal claims. The fault controls above identify what independent falsification should check; they are not claims that mutations have been proved to falsify the targets. The linear bound is for one search; it does not assert linear cost for an entire FindAll traversal.
