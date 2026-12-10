import GoRegexSpec.PikeVM
import GoRegexSpec.Expand
import GoRegexSpec.Proofs.ExpandAndTargets
import GoRegexSpec.Proofs.PikeVMProofs
import GoRegexSpec.Proofs.ZeroCountProof

namespace GoRegexSpec

/-- Validity includes the entry point, jump targets, and capture writes, even in unreachable code. -/
theorem compile_valid_targets (r : Regexp) :
    let p := compile r
    p.entry < p.size ∧
      (∀ (pc : Nat) (inst : Inst) (target : Nat),
        p.code[pc]? = some inst → target ∈ inst.targets → target < p.size) ∧
      (∀ (pc slot next : Nat), p.code[pc]? = some (Inst.save slot next) → slot < 2 * p.subexpNames.size) := by
  exact Proofs.compile_valid_targets r

/-- The Go string compiler, including D1 prefix repair, produces valid programs. -/
theorem compileGoString_valid_targets (r : Regexp) :
    let p := compileGoString r
    (p.entry < p.size ∧
      (∀ (pc : Nat) (inst : Inst) (target : Nat),
        p.code[pc]? = some inst → target ∈ inst.targets → target < p.size) ∧
      (∀ (pc slot next : Nat), p.code[pc]? = some (Inst.save slot next) → slot < 2 * p.subexpNames.size)) ∧
    (let w := Regexp.concat [.emptyWidth .beginText, .literal false [0xd800]]
     parsePerl "\\A\\x{D800}" = .ok w ∧
     (compile w).size < (compileGoString w).size ∧
      (pikeSearch (compile w) "�" 0).result = .ok none ∧
      (pikeSearch (compileGoString w) "�" 0).result = .ok (some ⟨0, 3, 1, #[0, 3]⟩)) := by
  exact Proofs.compileGoString_valid_targets r

/-- The work bound counts actual popped threads. A run cannot meet it by exhausting fuel. -/
theorem pikevm_bounded_steps (r : Regexp) (input : String) (start : Nat) :
    let p := compile r
    let run := pikeSearch p input start
    (∃ answer, run.result = .ok answer) ∧ run.steps ≤ 4 * p.size * (input.utf8ByteSize + 1) := by
  exact Proofs.pikevm_bounded_steps r input start

/-- Participating groups are complete UTF-8 byte spans within the search and match bounds. -/
theorem pikevm_captures_well_formed (r : Regexp) (input : String) (start : Nat) (m : Match)
    (hStart : start ≤ input.length) (h : (pikeSearch (compile r) input start).result = .ok (some m)) :
    let offset (k : Nat) := (String.ofList (input.toList.take k)).utf8ByteSize
    let boundary (x : Nat) := ∃ k, k ≤ input.length ∧ x = offset k
    m.startByte ≤ m.endByte ∧ m.endByte ≤ input.utf8ByteSize ∧
    m.endRune ≤ input.length ∧ m.endByte = offset m.endRune ∧
    offset start ≤ m.startByte ∧ boundary m.startByte ∧
    m.slots.size = 2 * (r.numSubexp + 1) ∧
    m.captureSpan 0 = some (m.startByte, m.endByte) ∧
    ∀ i, i ≤ r.numSubexp →
      (m.slots[2*i]? = some (-1) ∧ m.slots[2*i + 1]? = some (-1)) ∨
      ∃ a b, m.captureSpan i = some (a, b) ∧ m.startByte ≤ a ∧ a ≤ b ∧ b ≤ m.endByte ∧
        boundary a ∧ boundary b := by
  exact Proofs.pikevm_captures_well_formed r input start m hStart h

/-- Rewriting exact-zero repeats anywhere preserves compiled metadata and search results. -/
theorem zero_count_rewrite_sound (r : Regexp) (input : String) (start : Nat) :
    let orig := compile r
    let rewritten := compile r.rewriteZeroCounts
    orig.subexpNames = rewritten.subexpNames ∧ orig.numSubexp = rewritten.numSubexp ∧
      (pikeSearch orig input start).result = (pikeSearch rewritten input start).result := by
  exact Proofs.zero_count_rewrite_sound r input start

theorem expand_no_dollar_identity (template input : String) (names : Array String) (slots : Array Int)
    (h : '$' ∉ template.toList) : expand template input names slots = template := by
  exact Proofs.expand_no_dollar_identity template input names slots h

/-- After literal text, an escaped dollar adds one text token and no capture query. -/
theorem expand_double_dollar_sound (pfx tail input : String) (names : Array String) (slots : Array Int)
    (h : '$' ∉ pfx.toList) :
    expandPieces (pfx ++ "$$" ++ tail) = pfx.toList.map .text ++ (.text '$' :: expandPieces tail) ∧
    expand (pfx ++ "$$" ++ tail) input names slots = pfx ++ "$" ++ expand tail input names slots := by
  exact Proofs.expand_double_dollar_sound pfx tail input names slots h

end GoRegexSpec
