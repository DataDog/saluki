# Go Perl-mode regex specification: source departures

This is an executable specification for Go **1.26.11** (`go1.26.11 linux/amd64`), using Lean **4.35.0** (`eb6cafb7290e8bd5f2937522d8d804f58f02bafc`). The Go references below are paths in that toolchain. The comparison covers `regexp.Compile` admission, `NumSubexp`, `SubexpNames`, `FindAllStringSubmatchIndex`, and the text produced by `ReplaceAllString` and `ExpandString`, over valid UTF-8 pattern, input, and template strings. It compares ordered match rows and byte offsets, not slice identity or `nil` vs. empty slices. It compares the suffix appended by `ExpandString`, using valid match rows, not the caller's destination prefix or allocation. The parser-limit boundary below qualifies compile admission. This is not a Go implementation proof, an equivalence proof for the Rust engine, or a CPU/memory bound.

Go-backed extraction uses `GOWORK=off` and `GOTOOLCHAIN=go${GO_REGEX_GO_VERSION:-1.26.11}`. The checked-in
artifacts use Unicode **15.0.0**. `go-extract/extract.sh --check` verifies the selected Go version and reproduces
`GoExtract/GoRegexp.lean`, `UnicodeData.lean` and Rust's `src/unicode_tables.rs` byte-for-byte with that same Go.
Freshness checks are not proofs that the generators preserve the meaning of their inputs. The Go extractor
enumerates nonidentity `unicode.SimpleFold` rows. Lean checks the sparse table against the generated cycles by
kernel decision, with identity as the default. The Rust MIR refinement checks the ASCII shortcut and sparse lookup.

## Rust extraction coverage

The [48-root inventory](../docs/methodology.md#layer-b-symmetric-mechanized-extraction) includes
`dfa::determinize_step`, `dfa::is_match_state`, and `prefilter::extract_kernel`.
Extraction coverage and refinement coverage are different:

1. **Universal local theorems.** `GoRustBridge` covers rune, fold, character class, word-character, empty-width,
   dot, and `$name` behavior with the stated input and encoding premises. The proof package also checks
   `determinize_step_refines_pikevm` (a successful, capture-erased boundary on agreeing code),
   `is_match_state_eq_determinize_eof`, `coalesce_concat_refines` and `coalesce_concat_sound`, `check_size_refines`,
   `expand_bytes_kernel_refines`, `parse_input_admission_iff`, `repeat_count_admission_iff`, and
   `counted_digits_refines`. These do not compose into a full parser, compiler, or search refinement.
   `determinize_step_refines_encoded_pikevm` derives agreement for the supported structural encodings, and
   `packed_literal_step_witness` applies it to a consuming boundary on instructions produced by the MIR
   constructor and branch update. It does not establish the encoding relation for arbitrary compiler output.
2. **Extracted kernels with partial proofs.** `compile::lower_kernel` includes compound lowering,
   `exec::pike_kernel` includes the general Pike loop, and `prefilter::extract_kernel` includes the full prefilter
   walk. Theorems cover atomic lowering, selected parts of these routines, and concrete witnesses, including
   `pike_kernel_empty_accept_witness`. For the prefilter, `extract_kernel_returns_multiple` bounds the result
   count from below by two, and `extract_kernel_entry` proves the leading epsilon path to the split. There is
   no refinement theorem for the full `walk` or proof that the extracted literals form a sound prefilter.
   Three-way symbolic checks compare compiled programs for the patterns checked. A 60-second CGO soak reported
   zero differences in 13.2 million tier evaluations. These checks are evidence, not universal proofs.
3. **Not extracted.** The full Rust parser, `syntax::parse_core`, remains blocked on pinned Aeneas `5a392f4`:
   handling `PtrMetadata` and nested mutable borrows in `merge_chars` is not supported on that path.

## Source-correspondence trusted computing base

Lean's kernel checks theorems about the generated Lean terms. Linking those terms to Go or Rust source also
trusts the pinned toolchains, the generators and the extraction conventions below. Source hashes and reproducible
output identify the inputs and transformations; neither certifies semantic preservation.

- **Go extraction (`go-extract/main.go`).** The translator selects typed Go ASTs from `GOROOT` using `go/parser`
  and `go/types`. Its slice and receiver model assumes non-nil receivers and the no-panic bounds of 64-bit Go.
  Patching returns the updated program explicitly or `none` on invalid access or exhaustion; it does not model Go
  pointer identity or mutation of aliased slices. Callers must establish the domain of any applied refinement.
- **Go arithmetic and slices.** Go `int` and signed runes (including the `-1` sentinel) become mathematical `Int`;
  unsigned values use fixed-width Lean integers (`uint` as `UInt64`). Rune casts use the signed interpretation of
  the low 32 bits. Integer division and remainder use Lean operators, so correspondence requires the relevant
  operand and no-overflow domains. Slices become lists. The class searches and replacement scanner use `Nat` for
  nonnegative cursors, including `MatchRunePos`'s `lo`, `hi` and `m`. Its `uint(lo+hi)` midpoint cast is erased
  on the slice-index domain, where the nonnegative sum fits without overflow.
- **Go string decoding and library calls.** `Regexp.extract` models a valid UTF-8 string as `List Char`. The
  recognized `DecodeRuneInString`/break/advance idiom becomes a character `takeWhile`; byte widths are erased and
  `len`, indexing and slicing on the scan use character positions. The ASCII delimiters and numeric digits have
  width one; the numeric phase stops on the first non-ASCII digit candidate without consuming it as a digit.
  `unicode.IsLetter`, `unicode.IsDigit` and `unicode.SimpleFold` are hooks in the emitted bodies, not translations
  of the library implementations. The refinements must supply and justify their chosen interpretations separately.
- **Go loop totalization.** `MatchRunePos` uses fuel `0x110001` for SimpleFold and `len(Rune)/2 + 1` for class
  search, with fallback `-1`. `Syntax.matchRune` uses `len(Rune)/2 + 2` with fallback `false`. The patch-list walk
  uses `2 * len(Inst) + 1` with fallback `none`; the numeric phase of `Regexp.extract` uses `len(name) + 1` in
  character positions and falls back to the scanned name, zero, an empty suffix and failure. Applying the
  refinements to Go requires domain arguments that exclude spurious exhaustion, not just an equality involving
  the totalized model.
- **Rust extraction (`aeneas-proofs/extract.sh`).** Source binding trusts rustc's MIR lowering, Charon's export and
  Aeneas's Lean translation for the selected roots and callees. The generated `Aeneas/GoRegex.lean` also passes
  through `aeneas-proofs/normalize-fold.py` before the freshness comparison. The postpass checks row count and
  U32 bounds, then replaces the fold table literal with ordered chunks of `Nat` pairs mapped back through
  `BitVec.ofNat 32`. It removes the table's `global_simps` attribute, keeps `irreducible`, and marks the table,
  `simple_fold_search` and `simple_fold` noncomputable to avoid Lean code generation for this partial fixpoint.
  The proofs use the normalized terms; they do not certify equivalence to the raw Aeneas export. The postpass is
  trusted to preserve row values, order, and the search bodies.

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

**Zero-count rewrite.** Lean's `Regexp.rewriteZeroCounts` preserves capture indices and names in preorder in an
impossible `\P{Any}` branch. Rust's arena parser records the capture inventory separately when it opens each group
(`src/syntax.rs`), and `simplify`/`lower_repeat` replace exact-zero repeats with `EmptyMatch` without retaining the
dead body. Its parser cost check still accounts for the historical impossible-branch representation.
`src/compile.rs::compile` sizes the slots from the separate name inventory. `zero_count_rewrite_sound` proves a
Lean model equivalence, not refinement of that native metadata or lowering path.

`regexp.CompilePOSIX`, `Regexp.Longest`, reader/byte-slice APIs, regexp serialization, and Go's engine selection are outside the selected surface. The spec does not silently substitute Go or Rust code to evaluate inputs.

## Challenge closure and evidence

`GoRegexSpec.Challenge` imports `PikeVM` (through `Syntax` and the character-class/Unicode modules) and `Expand`
(through character classes). `OracleMain` and `Witnesses` do not import the challenge. `comparator.json` names the
six original model theorems and `compileGoString_valid_targets`; `GoRegexSpec.Solution` supplies their proofs.
`GoRegexSpec.Proofs.ExtendedTheorems` is a separate model proof target. The existing search-step and capture-span
theorems still concern `compile`, not `compileGoString` in general.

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
| `compileGoString_valid_targets` | The same entry, edge and slot bounds hold for the oracle's Go string compiler, including after prefix repair. | The theorem proves `\A\x{D800}` parses to the witness AST and that on U+FFFD the repaired program grows and returns the UTF-8 span `[0,3)`, while the scalar `compile` program returns no match. |
| `pikevm_bounded_steps` | Actual popped paths are bounded and execution returns normally, not by fuel exhaustion. | `pikevm_steps_and_captures_witness` consumes distinct byte spans and uses multiple boundaries; a fault that enqueues the same cyclic path without deduplication should exhaust fuel. |
| `pikevm_captures_well_formed` | Complete UTF-8 byte spans lie within the overall match, which begins at or after the requested rune offset and ends at the stated rune boundary; missing captures are paired `-1`s. | `pikevm_steps_and_captures_witness` starts after two multi-byte runes and checks the byte geometry of a repeated capture and slot 0. `duplicate_name_first_participating` also exercises unmatched capture slots. |
| `zero_count_rewrite_sound` | Compiled capture metadata and complete search results agree before and after rewriting exact-zero repetitions anywhere in the AST. Step counts need not agree. | `contextual_zero_count_rewrite_witness` checks both compiled search results for `(a)(?P<z>b){0}(c)`, including the participating neighbors and the unpopulated `z` slot. Dropping declarations with the dead body should falsify the claim. |
| `expand_no_dollar_identity` | No-dollar templates return verbatim. | `expand_no_dollar_witness` exercises nonempty, non-ASCII text. Dropping the final unexpanded suffix would fail. |
| `expand_double_dollar_sound` | After a dollar-free prefix, the pair adds one literal token, no extra lookup, and the same suffix expansion. | `expand_double_dollar_witness` checks `$$1`; `expand_interior_double_dollar_witness` checks `x$$1`. Both give capture 1 an observable value. |

Witnesses and native differential checks do not establish the universal claims. The fault controls above identify what independent falsification should check; they are not claims that mutations have been proved to falsify the targets. The linear bound is for one search; it does not assert linear cost for an entire FindAll traversal.
