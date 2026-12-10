import GoRegexSpec.Aeneas.GoRegex
import GoRegexSpec.CharClass

open Aeneas Aeneas.Std Aeneas.Std.WP GoRegexMIR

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

private def emptySlice (α : Type) : Slice α := (Std.Array.empty α).to_slice

/-- At end of input the wrapper passes no rune pool or output storage to the
    bounded transition, and preserves both its acceptance and fallback. -/
theorem is_match_state_eq_determinize_eof (insts : Slice prog.Inst) (root : U16)
    (seeds : Slice U16) (restart : Bool) (previous : Option U8) :
    dfa.is_match_state insts root seeds restart previous = (do
      let (result, _) ← dfa.determinize_step insts (emptySlice U32) root seeds restart
        previous none prog.END_OF_INPUT (emptySlice U16)
      pure (result.map Prod.snd)) := by
  simp only [dfa.is_match_state, Array.to_slice_mut, lift, bind_ok, emptySlice]
  apply congrArg (Std.bind (dfa.determinize_step insts (emptySlice U32) root seeds restart
    previous none prog.END_OF_INPUT (emptySlice U16)))
  funext value
  rcases value with ⟨result, _⟩
  cases result <;> rfl

/-- The current continuation precedes deferred alternatives, ordered seeds,
    and finally the optional new search start. -/
private def pendingPcSpec (pc root : U16) (seeds stack : List U16) (restart : Bool)
    (depth index : Nat) : Option U16 × Nat × Nat :=
  if pc ≠ 0#u16 then (some pc, depth, index)
  else if depth ≠ 0 then (stack[depth - 1]?, depth - 1, index)
  else if index < seeds.length then (seeds[index]?, depth, index + 1)
  else if restart ∧ index = seeds.length then (some root, depth, index + 1)
  else (none, depth, index)

theorem pending_pc_refines (pc root : U16) (seeds stack : Slice U16) (restart : Bool)
    (depth index : Usize) (hdepth : depth.val ≤ stack.val.length)
    (hseeds : seeds.val.length < Usize.max) :
    dfa.pending_pc pc seeds root restart stack depth index ⦃ (current, depth', index') =>
      pendingPcSpec pc root seeds.val stack.val restart depth.val index.val =
        (current, depth'.val, index'.val) ⦄ := by
  unfold dfa.pending_pc pendingPcSpec
  simp only [bne_iff_ne]
  by_cases hpc : pc = 0#u16
  · subst pc
    simp only [ne_self_iff_false, ite_false]
    by_cases hzero : depth = 0#usize
    · subst depth
      have hz : (0#usize : Usize).val = 0 := by scalar_tac
      simp only [ne_self_iff_false, ite_false, hz]
      by_cases hi : index < Slice.len seeds
      · have hib : index.val < seeds.val.length := by scalar_tac
        rw [ite_eq_left hi, ite_eq_left hib]
        step as ⟨seed, hseed⟩
        step as ⟨index', hindex'⟩
        simp [hseed, hindex', List.getElem?_eq_getElem hib]
      · have hib : ¬ index.val < seeds.val.length := by scalar_tac
        rw [ite_eq_right hi, ite_eq_right hib]
        cases restart
        · simp
        · simp only [true_and, ite_true]
          by_cases he : index = Slice.len seeds
          · have heb : index.val = seeds.val.length := by scalar_tac
            rw [ite_eq_left he, ite_eq_left heb]
            step as ⟨index', hindex'⟩
            simp [hindex']
          · have heb : index.val ≠ seeds.val.length := by
              intro eq
              exact he (UScalar.eq_of_val_eq (by simpa using eq))
            rw [ite_eq_right he, ite_eq_right heb]
            simp
    · have hpos : depth.val ≠ 0 := by
        intro hz
        exact hzero (UScalar.eq_of_val_eq (by simpa using hz))
      rw [ite_eq_left hzero, ite_eq_left hpos]
      step as ⟨depth', hdepth', _⟩
      step as ⟨current, hcurrent⟩
      have hi : depth'.val < stack.val.length := by scalar_tac
      simp [← hdepth', hcurrent, List.getElem?_eq_getElem hi]
  · simp [hpc]

#print axioms fast_context_refines
#print axioms is_match_state_eq_determinize_eof
#print axioms pending_pc_refines

end GoRegexSpec.Aeneas
