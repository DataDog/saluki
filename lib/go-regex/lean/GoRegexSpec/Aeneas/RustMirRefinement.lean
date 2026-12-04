import Batteries.Tactic.OpenPrivate
import GoRegexSpec.Aeneas.GoRegex
import GoRegexSpec.Aeneas.CharClassRefinement
import GoRegexSpec.Aeneas.GroupIndexRefinement
import GoRegexSpec.PikeVM
import GoRegexSpec.Expand

open Aeneas Aeneas.Std
open private assertion Cursor Cursor.mk from GoRegexSpec.PikeVM

namespace GoRegexSpec.Aeneas

private def rune (r : U32) : UInt32 := UInt32.ofBitVec r.bv
private def byteChar (b : U8) : Char := Char.ofUInt8 (UInt8.ofBitVec b.bv)

private theorem rune_nat (r : U32) : (rune r).toNat = r.val := by rfl

private theorem byteChar_nat (b : U8) : (byteChar b).toNat = b.val := by
  simp [byteChar, Char.ofUInt8]; scalar_tac

private def basicMatch (op : GoRegexMIR.prog.InstOp) (arg r : U32) : Bool :=
  match op with
  | .Rune1 => CharClass.contains (rune r) (CharClass.singleton (rune arg))
  | .RuneAny => r != GoRegexMIR.prog.END_OF_INPUT
  | .RuneAnyNotNL => rune r != 10 && r != GoRegexMIR.prog.END_OF_INPUT
  | _ => false

theorem matches_basic_refines (op : GoRegexMIR.prog.InstOp) (arg r : U32) :
    GoRegexMIR.prog.matches_basic op arg r = .ok (basicMatch op arg r) := by
  cases op <;> simp [basicMatch, GoRegexMIR.prog.matches_basic, CharClass.contains,
    CharClass.singleton, lift, UInt32.lt_iff_toNat_lt, UInt32.le_iff_toNat_le, rune_nat]
  · by_cases h : r = arg
    · simp [h]
    · have hn : r.val ≠ arg.val := fun e => h (UScalar.eq_of_val_eq e)
      by_cases hl : r.val < arg.val
      · simp [h, hl]
      · simp [h, hl]; omega
  · have h10 : rune r = 10 ↔ r.val = 10 := by
      rw [← UInt32.toNat_inj, rune_nat]; rfl
    by_cases h : r.val = 10 <;> simp [h, h10]

theorem matches_basic_total (op : GoRegexMIR.prog.InstOp) (arg r : U32) :
    ∃ b, GoRegexMIR.prog.matches_basic op arg r = .ok b :=
  ⟨_, matches_basic_refines op arg r⟩

private theorem setOpt_eq (l : List α) (i : Nat) (x : Option α) :
    l.set_opt i x = match x with | none => l | some a => l.set i a := by
  cases x <;> induction l generalizing i <;> cases i <;> simp_all [List.set_opt]

theorem write_capture_refines (slots : Slice Usize) (index pos : Usize) :
    GoRegexMIR.exec.write_capture slots index pos =
      .ok (slots.val[index.val]?, slots.set index pos) := by
  simp only [GoRegexMIR.exec.write_capture, core.slice.Slice.get_mut,
    core.slice.index.Usize.get_mut, Slice.getElem?_Usize_eq]
  cases h : slots.val[index.val]? with
  | none =>
    have ho := List.getElem?_eq_none_iff.mp h
    simp [Slice.set_opt, Slice.set, Slice.setAtNat, setOpt_eq, List.set_eq_of_length_le ho]
  | some old =>
    simp [Slice.set_opt, Slice.set, Slice.setAtNat, setOpt_eq]

theorem write_capture_total (slots : Slice Usize) (index pos : Usize) :
    ∃ r, GoRegexMIR.exec.write_capture slots index pos = .ok r :=
  ⟨_, write_capture_refines slots index pos⟩

theorem record_match_refines (slots : Slice Usize) (start stop : Usize) :
    GoRegexMIR.exec.record_match slots start stop =
      .ok (if 2 ≤ slots.val.length then (slots.set 0#usize start).set 1#usize stop else slots) := by
  unfold GoRegexMIR.exec.record_match
  split
  · next h =>
    have h' : 2 ≤ slots.val.length := by scalar_tac
    have h0 : (0#usize).val < slots.length := by scalar_tac
    have h1 : (1#usize).val < (slots.set 0#usize start).length := by scalar_tac
    have e0 : slots.update 0#usize start = .ok (slots.set 0#usize start) := by
      unfold Slice.update
      rw [List.getElem?_eq_getElem h0]
      rfl
    have e1 : (slots.set 0#usize start).update 1#usize stop =
        .ok ((slots.set 0#usize start).set 1#usize stop) := by
      unfold Slice.update
      rw [List.getElem?_eq_getElem h1]
      rfl
    simp [h', e0, e1]
  · next h =>
    have h' : ¬ 2 ≤ slots.val.length := by scalar_tac
    simp [h']

theorem record_match_total (slots : Slice Usize) (start stop : Usize) :
    ∃ r, GoRegexMIR.exec.record_match slots start stop = .ok r :=
  ⟨_, record_match_refines slots start stop⟩

private def slotValue (v : Usize) : Int := if v.val = Usize.max then -1 else Int.ofNat v.val
private def slotArray (slots : Slice Usize) : Array Int := (slots.val.map slotValue).toArray

/-- The `.save` arm of `PikeVM.advance` updates the capture vector this way. -/
theorem write_capture_pikevm (slots : Slice Usize) (index pos : Usize) (h : pos.val ≠ Usize.max) :
    ∃ updated, GoRegexMIR.exec.write_capture slots index pos = .ok (slots.val[index.val]?, updated) ∧
      slotArray updated = (slotArray slots).set! index.val (Int.ofNat pos.val) := by
  refine ⟨slots.set index pos, write_capture_refines slots index pos, ?_⟩
  simp [slotArray, slotValue, h, List.map_set]

/-- The `.accept` arm of `PikeVM.advance` writes group zero when its slots are present. -/
theorem record_match_pikevm (slots : Slice Usize) (start stop : Usize)
    (hlen : 2 ≤ slots.val.length) (hs : start.val ≠ Usize.max) (he : stop.val ≠ Usize.max) :
    ∃ updated, GoRegexMIR.exec.record_match slots start stop = .ok updated ∧
      slotArray updated = ((slotArray slots).set! 0 (Int.ofNat start.val)).set! 1 (Int.ofNat stop.val) := by
  refine ⟨(slots.set 0#usize start).set 1#usize stop, ?_, ?_⟩
  · simp [record_match_refines, hlen]
  · simp [slotArray, slotValue, hs, he, List.map_set]

private def prefixSpec (next : Option Char) : GoRegexMIR.replace.DollarPrefix :=
  match next with
  | none => .Bare
  | some c => if c = '$' then .Escaped else if c = '{' then .Braced else .Bare

theorem dollar_prefix_refines (next : Option U8) :
    GoRegexMIR.replace.dollar_prefix next = .ok (prefixSpec (next.map byteChar)) := by
  cases next with
  | none => rfl
  | some b =>
    have h36 : byteChar b = '$' ↔ b.val = 36 := by
      rw [← Char.toNat_inj, byteChar_nat]; rfl
    have h123 : byteChar b = '{' ↔ b.val = 123 := by
      rw [← Char.toNat_inj, byteChar_nat]; rfl
    by_cases hd : b.val = 36
    · have hb : b = 36#u8 := UScalar.eq_of_val_eq hd
      subst b
      rfl
    by_cases hb : b.val = 123
    · have hb' : b = 123#u8 := UScalar.eq_of_val_eq hb
      subst b
      rfl
    simp only [GoRegexMIR.replace.dollar_prefix, Option.map_some, prefixSpec, h36, h123,
      hd, hb, ite_false]
    split
    · exact False.elim (hd rfl)
    · exact False.elim (hb rfl)
    · rfl

theorem dollar_prefix_total (next : Option U8) :
    ∃ r, GoRegexMIR.replace.dollar_prefix next = .ok r :=
  ⟨_, dollar_prefix_refines next⟩

private theorem byteChar_eq (b : U8) (c : Char) : byteChar b = c ↔ b.val = c.toNat := by
  rw [← Char.toNat_inj, byteChar_nat]

private theorem is_word_refines (b : U8) :
    GoRegexMIR.exec.is_word b = .ok (CharClass.asciiWord (byteChar b).val) := by
  have hv : (byteChar b).val.toNat = b.val := byteChar_nat b
  have heq : (byteChar b).val = 95 ↔ b.val = 95 := by
    rw [← UInt32.toNat_inj, hv]; rfl
  have heqb : ((byteChar b).val == 95) = decide (b.val = 95) := by
    exact Bool.eq_iff_iff.mpr (by simp [heq])
  by_cases h : b.val = 95
  · have hb : b = 95#u8 := UScalar.eq_of_val_eq h
    subst b
    rfl
  simp [GoRegexMIR.exec.is_word, CharClass.asciiWord, CharClass.asciiAlnum,
    UInt32.le_iff_toNat_le, hv, heqb, h]
  repeat' split
  all_goals (first | exact False.elim (h rfl) | simp_all)

private theorem beq_eq_decide {α : Type} [BEq α] [LawfulBEq α] [DecidableEq α] (a b : α) :
    (a == b) = decide (a = b) :=
  Bool.eq_iff_iff.mpr (by simp)

private theorem u8Eq (a b : U8) : a = b ↔ a.val = b.val :=
  ⟨congrArg UScalar.val, UScalar.eq_of_val_eq⟩

private def emptyWidthSpec (prev next : Option U8) (mask : U8) : Bool :=
  let cursor : Cursor := Cursor.mk (prev.map byteChar) (next.map byteChar) 0 0
  (mask &&& 4#u8 == 0#u8 || assertion .beginText cursor) &&
  (mask &&& 8#u8 == 0#u8 || assertion .endText cursor) &&
  (mask &&& 1#u8 == 0#u8 || assertion .beginLine cursor) &&
  (mask &&& 2#u8 == 0#u8 || assertion .endLine cursor) &&
  (mask &&& 48#u8 == 0#u8 ||
    if assertion .wordBoundary cursor then mask &&& 48#u8 == 16#u8
    else mask &&& 48#u8 == 32#u8)

set_option maxHeartbeats 1000000 in
theorem match_empty_width_refines (prev next : Option U8) (mask : U8) :
    GoRegexMIR.exec.match_empty_width prev next mask = .ok (emptyWidthSpec prev next mask) := by
  have ebt : GoRegexMIR.syntax.EmptyOp.BEGIN_TEXT = .ok 4#u8 := by unfold GoRegexMIR.syntax.EmptyOp.BEGIN_TEXT; rfl
  have eet : GoRegexMIR.syntax.EmptyOp.END_TEXT = .ok 8#u8 := by unfold GoRegexMIR.syntax.EmptyOp.END_TEXT; rfl
  have ebl : GoRegexMIR.syntax.EmptyOp.BEGIN_LINE = .ok 1#u8 := by unfold GoRegexMIR.syntax.EmptyOp.BEGIN_LINE; rfl
  have eel : GoRegexMIR.syntax.EmptyOp.END_LINE = .ok 2#u8 := by unfold GoRegexMIR.syntax.EmptyOp.END_LINE; rfl
  have ewb : GoRegexMIR.syntax.EmptyOp.WORD_BOUNDARY = .ok 16#u8 := by unfold GoRegexMIR.syntax.EmptyOp.WORD_BOUNDARY; rfl
  have enb : GoRegexMIR.syntax.EmptyOp.NO_WORD_BOUNDARY = .ok 32#u8 := by unfold GoRegexMIR.syntax.EmptyOp.NO_WORD_BOUNDARY; rfl
  have eb : (16#u8 ||| 32#u8) = 48#u8 := by decide
  cases prev <;> cases next <;> simp [GoRegexMIR.exec.match_empty_width,
    ebt, eet, ebl, eel, ewb, enb, eb, lift, core.option.Option.is_some,
    core.option.Option.is_some_and, GoRegexMIR.P.Insts.CoreOpsFunctionFnOnceTupleU8Bool.call_once,
    GoRegexMIR.exec.match_empty_width.closure.Insts.CoreOpsFunctionFnOnceTupleU8Bool.call_once,
    GoRegexMIR.exec.match_empty_width.closure_1.Insts.CoreOpsFunctionFnOnceTupleU8Bool.call_once,
    is_word_refines, emptyWidthSpec, assertion, beq_eq_decide, byteChar_eq]
  all_goals (split_ifs <;> simp_all [u8Eq])

theorem match_empty_width_total (prev next : Option U8) (mask : U8) :
    ∃ b, GoRegexMIR.exec.match_empty_width prev next mask = .ok b :=
  ⟨_, match_empty_width_refines prev next mask⟩

#print axioms rune_nat
#print axioms byteChar_nat
#print axioms matches_basic_refines
#print axioms matches_basic_total
#print axioms setOpt_eq
#print axioms write_capture_refines
#print axioms write_capture_total
#print axioms record_match_refines
#print axioms record_match_total
#print axioms write_capture_pikevm
#print axioms record_match_pikevm
#print axioms dollar_prefix_refines
#print axioms dollar_prefix_total
#print axioms byteChar_eq
#print axioms is_word_refines
#print axioms beq_eq_decide
#print axioms u8Eq
#print axioms match_empty_width_refines
#print axioms match_empty_width_total

end GoRegexSpec.Aeneas
