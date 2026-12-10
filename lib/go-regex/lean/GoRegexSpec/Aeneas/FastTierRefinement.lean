import GoRegexSpec.Aeneas.GoRegex
import GoRegexSpec.CharClass

open Aeneas Aeneas.Std GoRegexMIR

namespace GoRegexSpec.Aeneas

/-- The DFA fast tier keeps only the context classes observed by empty-width
    assertions: end of input, newline, ASCII word, or other. -/
def fastContextSpec (rune : U32) : Option U8 :=
  if rune.val = 4294967295 then none
  else if rune.val = 10 then some 10#u8
  else if CharClass.asciiWord (UInt32.ofBitVec rune.bv) then some 97#u8
  else some 32#u8

theorem fast_context_refines (rune : U32) :
    GoRegexMIR.dfa.context rune = .ok (fastContextSpec rune) := by
  unfold GoRegexMIR.dfa.context
  split
  · rfl
  · rfl
  · rfl
  · rename_i x notEof notNL notUnder
    have hn : rune.val ≠ 4294967295 := UScalar.neq_to_neq_val.mp notEof
    have hl : rune.val ≠ 10 := UScalar.neq_to_neq_val.mp notNL
    have hu : rune.val ≠ 95 := UScalar.neq_to_neq_val.mp notUnder
    have word : CharClass.asciiWord (UInt32.ofBitVec rune.bv) = true ↔
        rune.val = 95 ∨ (48 ≤ rune.val ∧ rune.val ≤ 57) ∨
          (65 ≤ rune.val ∧ rune.val ≤ 90) ∨ (97 ≤ rune.val ∧ rune.val ≤ 122) := by
      simp only [CharClass.asciiWord, CharClass.asciiAlnum, Bool.or_eq_true, Bool.and_eq_true,
        decide_eq_true_eq, beq_iff_eq, UInt32.le_iff_toNat_le, ← UInt32.toNat_inj, or_assoc]
      rfl
    simp only [fastContextSpec, hn, hl, ite_false, word]
    split_ifs <;> first | rfl | (simp_all <;> omega)

#print axioms fast_context_refines

end GoRegexSpec.Aeneas
