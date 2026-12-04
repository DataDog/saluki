import Batteries.Tactic.OpenPrivate
import GoRegexSpec.Aeneas.GoRegex
import GoRegexSpec.PikeVM

open Aeneas Aeneas.Std Aeneas.Std.Result Aeneas.Std.WP
private def findAllStep (pos : Nat) (prevEnd : Option Nat) (m : GoRegexSpec.Match) : Nat × Bool :=
  let emptyHere := m.endRune == pos
  let accept := !(emptyHere && prevEnd == some m.startByte)
  let next := if emptyHere then pos + 1 else m.endRune
  (next, accept)
open private Char.utf8ByteSize_getElem_utf8EncodeChar from Init.Data.String.Decode

namespace GoRegexSpec.Aeneas

private def seenFlags (stamps : Slice Usize) (stamp : Usize) : Array Bool :=
  (stamps.val.map (· == stamp)).toArray

/-- At an in-bounds PC, the first thread marks the PC and a duplicate changes nothing.
    The Boolean view is the test and update used by `PikeVM.advance`. -/
theorem visit_pc_pikevm (stamps : Slice Usize) (pc stamp : Usize) (hpc : pc.val < stamps.length) :
    let seen := seenFlags stamps stamp
    let duplicate := seen[pc.val]? == some true
    ∃ updated, GoRegexMIR.exec.visit_pc stamps pc stamp = .ok (!duplicate, updated) ∧
      seenFlags updated stamp = if duplicate then seen else seen.set! pc.val true := by
  have hindex : stamps.index_mut_usize pc = .ok (stamps.val[pc.val], stamps.set pc) := by
    simp [Slice.index_mut_usize, Slice.index_usize, List.getElem?_eq_getElem hpc]
  have hseen : (seenFlags stamps stamp)[pc.val]? = some (stamps.val[pc.val] == stamp) := by
    simp [seenFlags, List.getElem?_eq_getElem hpc]
  have hs : stamps.set pc stamps.val[pc.val] = stamps := by
    exact Slice.update_index_eq Usize stamps pc hpc
  dsimp only
  rw [hseen]
  by_cases heq : stamps.val[pc.val] = stamp
  · have hs' : stamps.set pc stamp = stamps := heq ▸ hs
    refine ⟨stamps, ?_, ?_⟩ <;> simp [GoRegexMIR.exec.visit_pc, hindex, heq, hs']
  · refine ⟨stamps.set pc stamp, ?_, ?_⟩
    · simp [GoRegexMIR.exec.visit_pc, hindex, heq]
    · simp [seenFlags, heq, Bool.beq_eq_decide_eq, List.map_set]

theorem visit_pc_total (stamps : Slice Usize) (pc stamp : Usize) (hpc : pc.val < stamps.length) :
    ∃ result, GoRegexMIR.exec.visit_pc stamps pc stamp = .ok result := by
  obtain ⟨updated, hrun, _⟩ := visit_pc_pikevm stamps pc stamp hpc
  exact ⟨_, hrun⟩

private def leanByte (b : U8) : UInt8 := UInt8.ofBitVec b.bv

private def leadWidth (b : UInt8) : Nat :=
  if b < 0x80 then 1 else if b < 0xe0 then 2 else if b < 0xf0 then 3 else 4

private def byteWidth (bytes : Slice U8) (pos : Nat) : Nat :=
  (bytes.val[pos]?.map (leadWidth ∘ leanByte)).getD 1

private theorem byteWidth_bounds (bytes : Slice U8) (pos : Nat) :
    0 < byteWidth bytes pos ∧ byteWidth bytes pos ≤ 4 := by
  cases h : bytes.val[pos]? with
  | none => simp [byteWidth, h]
  | some b =>
    simp only [byteWidth, h, Option.map_some, Option.getD_some, Function.comp_def, leadWidth]
    split <;> (try split) <;> (try split) <;> omega

private theorem next_match_cursor_eval (bytes : Slice U8) (start stop prev : Usize)
    (hfit : start = stop → stop.val + byteWidth bytes stop.val ≤ Usize.max) :
    ∃ next, GoRegexMIR.exec.next_match_cursor bytes start stop prev =
        .ok (next, start != stop || stop != prev) ∧
      next.val = if start = stop then stop.val + byteWidth bytes stop.val else stop.val := by
  by_cases he : start = stop
  · subst start
    have hadd (w : Usize) (hw : w.val = byteWidth bytes stop.val) :
        ∃ next : Usize, (stop + w : Result Usize) = .ok next ∧
          next.val = stop.val + byteWidth bytes stop.val := by
      have hsum : stop.val + w.val ≤ Usize.max := hw ▸ hfit rfl
      have ha := Usize.add_spec (x := stop) (y := w) hsum
      generalize (stop + w : Result Usize) = r at ha ⊢
      induction r using Result.cases with
      | ret x => exact ⟨x, rfl, by simpa [hw] using (spec_ok x).mp ha⟩
      | vis e k => exact ((spec_vis e k).mp ha).elim
      | div => exact (spec_div.mp ha).elim
    have hwidth : ∃ w : Usize,
        (if stop < bytes.len then do
          let b ← bytes.index_usize stop
          if b < 128#u8 then Result.ok 1#usize
          else if b < 224#u8 then Result.ok 2#usize
          else if b < 240#u8 then Result.ok 3#usize else Result.ok 4#usize
        else Result.ok 1#usize) = .ok w ∧ w.val = byteWidth bytes stop.val := by
      by_cases h : stop < bytes.len
      · have hi : stop.val < bytes.length := h
        have e : bytes.index_usize stop = .ok bytes.val[stop.val] := by
          simp [Slice.index_usize, List.getElem?_eq_getElem hi]
        simp only [ite_eq_left h, e, bind_ok, byteWidth, List.getElem?_eq_getElem hi,
          Option.map_some, Option.getD_some, Function.comp_def, leadWidth]
        have l (b t : U8) : leanByte b < leanByte t ↔ b < t := Iff.rfl
        rw [show (0x80 : UInt8) = leanByte 128#u8 from rfl,
          show (0xe0 : UInt8) = leanByte 224#u8 from rfl,
          show (0xf0 : UInt8) = leanByte 240#u8 from rfl]
        simp only [l]
        by_cases ha : bytes.val[stop.val] < 128#u8
        · exact ⟨1#usize, by rw [ite_eq_left ha], by rw [ite_eq_left ha]; rfl⟩
        · by_cases hc : bytes.val[stop.val] < 224#u8
          · exact ⟨2#usize, by rw [ite_eq_right ha, ite_eq_left hc],
              by rw [ite_eq_right ha, ite_eq_left hc]; rfl⟩
          · by_cases hd : bytes.val[stop.val] < 240#u8
            · exact ⟨3#usize, by rw [ite_eq_right ha, ite_eq_right hc, ite_eq_left hd],
                by rw [ite_eq_right ha, ite_eq_right hc, ite_eq_left hd]; rfl⟩
            · exact ⟨4#usize, by rw [ite_eq_right ha, ite_eq_right hc, ite_eq_right hd],
                by rw [ite_eq_right ha, ite_eq_right hc, ite_eq_right hd]; rfl⟩
      · have hi : bytes.val[stop.val]? = none := List.getElem?_eq_none (Nat.le_of_not_lt h)
        exact ⟨1#usize, ite_eq_right h, by simp [byteWidth, hi]⟩
    obtain ⟨w, hw, hval⟩ := hwidth
    obtain ⟨next, hn, hnext⟩ := hadd w hval
    refine ⟨next, ?_, by simp [hnext]⟩
    simp only [GoRegexMIR.exec.next_match_cursor, bne, beq_self_eq_true, Bool.not_true,
      Bool.false_eq_true, ite_false, hw, bind_ok, hn, Bool.false_or]
  · exact ⟨stop, by simp [GoRegexMIR.exec.next_match_cursor, he, bne, Bool.beq_eq_decide_eq], by simp [he]⟩

/-- The four-byte headroom holds for Rust `str`, whose size cannot exceed `isize::MAX`. -/
theorem next_match_cursor_total (bytes : Slice U8) (start stop prev : Usize)
    (hstop : stop.val ≤ bytes.length) (hsize : bytes.length + 4 ≤ Usize.max) :
    ∃ result, GoRegexMIR.exec.next_match_cursor bytes start stop prev = .ok result := by
  obtain ⟨next, hrun, _⟩ := next_match_cursor_eval bytes start stop prev fun _ =>
    Nat.le_trans (Nat.add_le_add hstop (byteWidth_bounds bytes stop.val).2) hsize
  exact ⟨_, hrun⟩

/-- Every successful search step, including a suppressed or EOF empty match,
    strictly decreases the remaining number of candidate byte positions. -/
theorem next_match_cursor_decreases (bytes : Slice U8) (cursor start stop prev : Usize)
    (hcursor : cursor.val ≤ start.val) (hspan : start.val ≤ stop.val) (hstop : stop.val ≤ bytes.length)
    (hsize : bytes.length + 4 ≤ Usize.max) :
    ∃ next accept, GoRegexMIR.exec.next_match_cursor bytes start stop prev = .ok (next, accept) ∧
      cursor.val < next.val ∧ bytes.length + 1 - next.val < bytes.length + 1 - cursor.val := by
  obtain ⟨next, hrun, hnext⟩ := next_match_cursor_eval bytes start stop prev fun _ =>
    Nat.le_trans (Nat.add_le_add hstop (byteWidth_bounds bytes stop.val).2) hsize
  refine ⟨next, _, hrun, ?_⟩
  by_cases h : start = stop
  · have := (byteWidth_bounds bytes stop.val).1
    simp only [h, ite_true] at hnext
    omega
  · have : start.val ≠ stop.val := fun he => h (UScalar.eq_of_val_eq he)
    simp only [h, ite_false] at hnext
    omega

private theorem leadWidth_valid (b : UInt8) (hb : b.IsUTF8FirstByte) :
    leadWidth b = b.utf8ByteSize hb := by
  have checked : ∀ n : Fin 256, let c := UInt8.ofNat n.val
      if h : c.IsUTF8FirstByte then leadWidth c = c.utf8ByteSize h else True := by decide +kernel
  simpa [hb] using checked b.toFin

/-- Project a rune cursor to a byte offset, including the first position past EOF. -/
private noncomputable def byteAt (text : List Char) (pos : Nat) : Nat :=
  (text.take pos).utf8Encode.size + (pos - text.length)

private theorem byteAt_succ (text : List Char) (pos : Nat) :
    byteAt text (pos + 1) = byteAt text pos + (text[pos]?.map Char.utf8Size).getD 1 := by
  by_cases h : pos < text.length
  · rw [byteAt, byteAt, List.take_succ_eq_append_getElem h, List.utf8Encode_append,
      ByteArray.size_append, List.utf8Encode_singleton, List.getElem?_eq_getElem h]
    simp only [Option.map_some, Option.getD_some, List.size_toByteArray, String.length_utf8EncodeChar]
    omega
  · have hn := Nat.le_of_not_lt h
    rw [byteAt, byteAt, List.take_of_length_le hn, List.take_of_length_le (by omega),
      List.getElem?_eq_none hn]
    simp; omega

private theorem byteAt_strict (text : List Char) : StrictMono (byteAt text) := by
  apply strictMono_nat_of_lt_succ
  intro i
  rw [byteAt_succ]
  cases text[i]? with
  | none => simp
  | some c => simpa using c.utf8Size_pos

private theorem byteWidth_utf8 (bytes : Slice U8) (text : List Char) (pos : Nat)
    (hbytes : bytes.val.map leanByte = text.utf8Encode.data.toList) (hpos : pos ≤ text.length) :
    byteWidth bytes (byteAt text pos) = (text[pos]?.map Char.utf8Size).getD 1 := by
  have hoff : byteAt text pos = (text.take pos).utf8Encode.size := by simp [byteAt, hpos]
  have hs := congrArg (fun t : List Char => t.utf8Encode.data.toList) (List.take_append_drop pos text)
  have hget : (bytes.val[byteAt text pos]?.map leanByte) = (text.drop pos).utf8Encode.data.toList[0]? := by
    rw [← List.getElem?_map, hbytes, ← hs, List.utf8Encode_append, ByteArray.toList_data_append, hoff,
      List.getElem?_append_right (by simp)]
    simp
  rw [byteWidth, ← Option.map_map, hget]
  have hhead : (text.drop pos)[0]? = text[pos]? := by simp [List.getElem?_drop]
  rw [← hhead]
  cases text.drop pos with
  | nil => simp
  | cons c rest =>
    have h0 : 0 < (String.utf8EncodeChar c).length := by simpa using c.utf8Size_pos
    rw [List.utf8Encode_cons, ByteArray.toList_data_append, List.utf8Encode_singleton]
    simp only [List.toList_data_toByteArray, List.getElem?_append_left h0, List.getElem?_eq_getElem h0,
      Option.map_some, Option.getD_some, List.getElem?_cons_zero]
    rw [leadWidth_valid _ UInt8.isUTF8FirstByte_getElem_zero_utf8EncodeChar,
      Char.utf8ByteSize_getElem_utf8EncodeChar]

private def previousEnd (prev : Usize) : Option Nat := if prev.val = Usize.max then none else some prev.val

/-- Refine the cursor operation in `findAll`. When an empty match is first found ahead
    of the cursor, Rust combines the model's step to its end with the cursor step for
    its suppressed duplicate (the same empty match at that boundary). -/
theorem next_match_cursor_pikevm (bytes : Slice U8) (text : List Char) (pos : Nat)
    (m : Match) (start stop prev : Usize)
    (hbytes : bytes.val.map leanByte = text.utf8Encode.data.toList)
    (hsize : bytes.length < Usize.max)
    (hpos : pos ≤ m.endRune) (hrune : m.endRune ≤ text.length)
    (hstart : start.val = m.startByte) (hstop : stop.val = m.endByte)
    (hend : m.endByte = byteAt text m.endRune)
    (hstarts : byteAt text pos ≤ m.startByte) (hspan : m.startByte ≤ m.endByte)
    (hprev : ∀ p, previousEnd prev = some p → p ≤ byteAt text pos) :
    let first := findAllStep pos (previousEnd prev) m
    let repeated := m.startByte = m.endByte ∧ pos < m.endRune
    let last := if repeated then findAllStep first.1 (some m.endByte) m else first
    ∃ next, GoRegexMIR.exec.next_match_cursor bytes start stop prev = .ok (next, first.2) ∧
      next.val = byteAt text last.1 ∧ (repeated → last.2 = false) := by
  have hlength : bytes.length = text.utf8Encode.size := by
    simpa [Slice.length] using congrArg List.length hbytes
  have hbound : byteAt text (m.endRune + 1) ≤ Usize.max := by
    have h := (byteAt_strict text).monotone (show m.endRune + 1 ≤ text.length + 1 by omega)
    have hh : byteAt text (text.length + 1) = bytes.length + 1 := by
      simp [byteAt, List.take_of_length_le (show text.length ≤ text.length + 1 by omega), hlength]
    omega
  have hw : stop.val + byteWidth bytes stop.val = byteAt text (m.endRune + 1) := by
    rw [hstop, hend, byteWidth_utf8 bytes text m.endRune hbytes hrune, byteAt_succ]
  obtain ⟨next, hrun, hnext⟩ := next_match_cursor_eval bytes start stop prev fun _ => hw ▸ hbound
  dsimp only
  refine ⟨next, ?_⟩
  rw [hrun, hnext]
  have hstopMax : stop.val < Usize.max := by
    rw [hstop, hend]
    exact lt_of_lt_of_le ((byteAt_strict text) (show m.endRune < m.endRune + 1 by omega)) hbound
  by_cases hempty : m.startByte = m.endByte
  · have he : start = stop := UScalar.eq_of_val_eq (hstart.trans (hempty.trans hstop.symm))
    by_cases hp : m.endRune = pos
    · have hprior : previousEnd prev = some m.endByte ↔ stop = prev := by
        by_cases heq : prev.val = Usize.max
        · have hne : stop ≠ prev := fun e => by have := congrArg UScalar.val e; omega
          simp [previousEnd, heq, hne]
        · simp only [previousEnd, heq, ite_false, Option.some.injEq]
          exact ⟨fun h => UScalar.eq_of_val_eq (hstop.trans h.symm),
            fun h => (congrArg UScalar.val h).symm.trans hstop⟩
      simp [findAllStep, hp, hempty, he, hw, hprior, bne, Bool.beq_eq_decide_eq]
    · have hlt : pos < m.endRune := by omega
      have hne : stop ≠ prev := by
        intro heq
        have ha := hprev prev.val (by simp [previousEnd, Nat.ne_of_lt (heq ▸ hstopMax)])
        have hb := (byteAt_strict text) hlt
        rw [← heq] at ha
        omega
      simp [findAllStep, hp, hempty, he, hlt, hne, hw, bne, Bool.beq_eq_decide_eq]
  · have he : start ≠ stop := fun e => hempty (by simpa [hstart, hstop] using congrArg UScalar.val e)
    have hp : m.endRune ≠ pos := by
      intro h
      rw [h] at hend
      omega
    simp [findAllStep, hp, hempty, he, hstop, ← hend, bne, Bool.beq_eq_decide_eq]

#print axioms visit_pc_pikevm
#print axioms visit_pc_total
#print axioms next_match_cursor_total
#print axioms next_match_cursor_decreases
#print axioms next_match_cursor_pikevm

end GoRegexSpec.Aeneas
