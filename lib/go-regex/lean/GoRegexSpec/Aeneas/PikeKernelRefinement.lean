import GoRegexSpec.Aeneas.RustMirRefinement
import Batteries.Tactic.OpenPrivate

open Aeneas Aeneas.Std Aeneas.Std.Result Aeneas.Std.WP GoRegexMIR
open private String.toBitVec_getElem_utf8EncodeChar_zero_of_utf8Size_eq_one
  String.toBitVec_getElem_utf8EncodeChar_zero_of_utf8Size_eq_two
  String.toBitVec_getElem_utf8EncodeChar_one_of_utf8Size_eq_two
  String.toBitVec_getElem_utf8EncodeChar_zero_of_utf8Size_eq_three
  String.toBitVec_getElem_utf8EncodeChar_one_of_utf8Size_eq_three
  String.toBitVec_getElem_utf8EncodeChar_two_of_utf8Size_eq_three
  String.toBitVec_getElem_utf8EncodeChar_zero_of_utf8Size_eq_four
  String.toBitVec_getElem_utf8EncodeChar_one_of_utf8Size_eq_four
  String.toBitVec_getElem_utf8EncodeChar_two_of_utf8Size_eq_four
  String.toBitVec_getElem_utf8EncodeChar_three_of_utf8Size_eq_four from Init.Data.String.Decode

open private assertion Cursor Cursor.mk from GoRegexSpec.PikeVM

namespace GoRegexSpec.Aeneas

private theorem loop_done {α β : Type} {body : α → Result (ControlFlow α β)}
    {state : α} {out : β} (h : body state = .ok (.done out)) : loop body state = .ok out := by
  rw [loop.eq_1, h, bind_ok]

private theorem loop_next {α β : Type} {body : α → Result (ControlFlow α β)}
    {state next : α} (h : body state = .ok (.cont next)) : loop body state = loop body next := by
  rw [loop.eq_1, h, bind_ok]

private theorem add_eq (x y z : Usize) (hz : z.val = x.val + y.val) :
    (x + y : Result Usize) = .ok z := by
  have h := Usize.add_spec (x := x) (y := y) (by rw [← hz]; scalar_tac)
  generalize (x + y : Result Usize) = res at h ⊢
  induction res using Result.cases with
  | ret v => exact congrArg Result.ok (UScalar.eq_of_val_eq ((spec_ok v).mp h |>.trans hz.symm))
  | vis e k => exact ((spec_vis e k).mp h).elim
  | div => exact (spec_div.mp h).elim

private abbrev runeByte (b : U8) : UInt8 := UInt8.ofBitVec b.bv
private abbrev runeCode (c : Char) : U32 := ⟨c.val.toBitVec⟩
private abbrev wideByte (b : UInt8) : U32 := ⟨b.toBitVec.setWidth 32⟩
@[local simp] private theorem wide_byte (b : UInt8) :
    core.convert.num.FromU32U8.from ⟨b.toBitVec⟩ = wideByte b := rfl

private theorem rune_read (bytes : Slice U8) (pos offset : Usize) (raw rest : List UInt8)
    (encoded : (bytes.val.drop pos.val).map runeByte = raw ++ rest)
    (within : offset.val < raw.length) :
    ∃ i : Usize, (pos + offset : Result Usize) = .ok i ∧
      bytes.index_usize i = .ok (⟨raw[offset.val].toBitVec⟩ : U8) := by
  have size := congrArg List.length encoded
  simp only [List.length_map, List.length_drop, List.length_append] at size
  have hidx : pos.val + offset.val < bytes.length := by
    change pos.val + offset.val < bytes.val.length
    omega
  let i := Usize.ofNatCore (pos.val + offset.val) (by
    have := bytes.length_ineq
    scalar_tac)
  have hi : i.val = pos.val + offset.val := Usize.ofNatCore_val_eq _
  refine ⟨i, add_eq _ _ _ hi, ?_⟩
  have read := congrArg (fun xs : List UInt8 => xs[offset.val]?) encoded
  simp only [List.getElem?_map, List.getElem?_drop, List.getElem?_append_left within,
    List.getElem?_eq_getElem within, ← hi] at read
  have bound : i.val < bytes.val.length := by rw [hi]; exact hidx
  rw [List.getElem?_eq_getElem bound, Option.map_some, Option.some.injEq] at read
  simp only [Slice.index_usize, show bytes[i]? = bytes.val[i.val]? from rfl,
    List.getElem?_eq_getElem bound]
  exact congrArg Result.ok (U8.bv_eq_imp_eq _ _ (congrArg UInt8.toBitVec read))

@[local simp] private theorem shift6 (n : U32) : (n <<< 6#i32 : Result U32) = .ok ⟨n.bv <<< 6⟩ := rfl
@[local simp] private theorem shift12 (n : U32) : (n <<< 12#i32 : Result U32) = .ok ⟨n.bv <<< 12⟩ := rfl
@[local simp] private theorem shift18 (n : U32) : (n <<< 18#i32 : Result U32) = .ok ⟨n.bv <<< 18⟩ := rfl

private theorem offset0 : (0#usize : Usize).val = 0 := rfl
private theorem offset1 : (1#usize : Usize).val = 1 := rfl
private theorem offset2 : (2#usize : Usize).val = 2 := rfl
private theorem offset3 : (3#usize : Usize).val = 3 := rfl

private theorem highBitsZero (x : BitVec 32) (n : Nat) (hn : n < 32) (h : x.toNat < 2^n) :
    ∀ i, n ≤ i → x.getLsbD i = false := by
  intro i hi
  simpa only [Nat.add_sub_of_le hi] using
    (BitVec.toNat_lt_iff_getLsbD_eq_false n hn).mp h (i - n)

private theorem concatNat {m n : Nat} (x : BitVec m) (y : BitVec n) :
    (x ++ y).toNat = x.toNat * 2^n + y.toNat := by
  rw [BitVec.toNat_append, ← Nat.shiftLeft_add_eq_or_of_lt y.isLt, Nat.shiftLeft_eq]

local macro "lead_bound" : tactic => `(tactic|
  simp only [BitVec.lt_def, BitVec.toNat_setWidth_of_le (by decide : 8 ≤ 32), concatNat,
    BitVec.toNat_ofNat, Nat.reducePow, Nat.reduceMod, Nat.reduceMul,
    show (128 : BitVec 32).toNat = 128 from rfl, show (224 : BitVec 32).toNat = 224 from rfl,
    show (240 : BitVec 32).toNat = 240 from rfl] <;> omega)

local macro "assemble_rune" hi:term : tactic => `(tactic| (
  apply BitVec.eq_of_getLsbD_eq
  intro i hidx
  have casesI : i = 0 ∨ i = 1 ∨ i = 2 ∨ i = 3 ∨ i = 4 ∨ i = 5 ∨ i = 6 ∨ i = 7 ∨
      i = 8 ∨ i = 9 ∨ i = 10 ∨ i = 11 ∨ i = 12 ∨ i = 13 ∨ i = 14 ∨ i = 15 ∨
      i = 16 ∨ i = 17 ∨ i = 18 ∨ i = 19 ∨ i = 20 ∨ i = 21 ∨ i = 22 ∨ i = 23 ∨
      i = 24 ∨ i = 25 ∨ i = 26 ∨ i = 27 ∨ i = 28 ∨ i = 29 ∨ i = 30 ∨ i = 31 := by omega
  rcases casesI with rfl | rfl | rfl | rfl | rfl | rfl | rfl | rfl | rfl | rfl | rfl | rfl |
    rfl | rfl | rfl | rfl | rfl | rfl | rfl | rfl | rfl | rfl | rfl | rfl | rfl | rfl | rfl |
    rfl | rfl | rfl | rfl | rfl <;> subst i <;>
    simp only [BitVec.getLsbD_setWidth, BitVec.getLsbD_append, BitVec.getLsbD_extractLsb',
      BitVec.getLsbD_shiftLeft, BitVec.getLsbD_and, BitVec.getLsbD_or,
      BitVec.getLsbD_ofNat] <;> simp [Nat.testBit, ($hi)] <;>
    rw [← BitVec.getLsbD_eq_getElem] <;> exact ($hi) _ (by decide)))

/-- At a UTF-8 boundary, decode exactly the next scalar of the model input.
    The arbitrary trailing bytes are not read. The width is the span used by
    the model's byte-offset table. -/
theorem pike_rune_refines (bytes : Slice U8) (pos : Usize) (c : Char) (rest : List UInt8)
    (encoded : (bytes.val.drop pos.val).map runeByte = String.utf8EncodeChar c ++ rest) :
    ∃ width : Usize, exec.pike_rune bytes pos = .ok (runeCode c, width) ∧
      width.val = c.utf8Size := by
  let raw := String.utf8EncodeChar c
  have rawLength : raw.length = c.utf8Size := String.length_utf8EncodeChar _
  obtain ⟨i0, add0, read0⟩ := rune_read bytes pos 0#usize raw rest encoded
    (by simpa [raw] using c.utf8Size_pos)
  rw [add_eq pos 0#usize pos (by simp)] at add0
  have e := Result.ok_injective add0
  subst i0
  simp only [offset0] at read0
  have widthCases : c.utf8Size = 1 ∨ c.utf8Size = 2 ∨ c.utf8Size = 3 ∨ c.utf8Size = 4 := by
    have := c.utf8Size_pos
    have := c.utf8Size_le_four
    omega
  simp only [exec.pike_rune, read0, lift, bind_ok, wide_byte]
  rcases widthCases with w | w | w | w
  · have b0 := String.toBitVec_getElem_utf8EncodeChar_zero_of_utf8Size_eq_one w
    have h := Char.utf8Size_eq_one_iff.mp w
    change c.val.toBitVec ≤ (127 : BitVec 32) at h
    have b : wideByte raw[0] = runeCode c := by
      apply U32.bv_eq_imp_eq
      change raw[0].toBitVec.setWidth 32 = c.val.toBitVec
      rw [b0]
      have high := highBitsZero c.val.toBitVec 7 (by decide) (by simpa [BitVec.le_def, Nat.lt_succ_iff] using h)
      assemble_rune high
    have ascii : runeCode c < 128#u32 := by
      change c.val.toBitVec < (128 : BitVec 32)
      simpa [BitVec.lt_def, BitVec.le_def, Nat.lt_succ_iff] using h
    exact ⟨1#usize, by simp only [b, ascii, ite_true], w.symm⟩
  · obtain ⟨i1, add1, read1⟩ := rune_read bytes pos 1#usize raw rest encoded (by simp [raw, w])
    simp only [offset1] at read1
    have b0 := String.toBitVec_getElem_utf8EncodeChar_zero_of_utf8Size_eq_two w
    have b1 := String.toBitVec_getElem_utf8EncodeChar_one_of_utf8Size_eq_two w
    have h := (Char.utf8Size_eq_two_iff.mp w).2
    change c.val.toBitVec ≤ (0x7ff : BitVec 32) at h
    refine ⟨2#usize, ?_, w.symm⟩
    have notAscii : ¬ wideByte raw[0] < 128#u32 := by
      change ¬ raw[0].toBitVec.setWidth 32 < (128 : BitVec 32)
      rw [b0]; lead_bound
    have below : wideByte raw[0] < 224#u32 := by
      change raw[0].toBitVec.setWidth 32 < (224 : BitVec 32)
      rw [b0]; lead_bound
    simp only [notAscii, below, ite_false, ite_true, add1, read1, bind_ok, wide_byte, shift6]
    rw [Result.ok.injEq, Prod.mk.injEq]
    refine ⟨?_, rfl⟩
    apply U32.bv_eq_imp_eq
    change ((raw[0].toBitVec.setWidth 32 &&& 31#32) <<< 6 |||
      (raw[1].toBitVec.setWidth 32 &&& 63#32)) = c.val.toBitVec
    rw [b0, b1]
    have high := highBitsZero c.val.toBitVec 11 (by decide) (by simpa [BitVec.le_def, Nat.lt_succ_iff] using h)
    assemble_rune high
  · obtain ⟨i1, add1, read1⟩ := rune_read bytes pos 1#usize raw rest encoded (by simp [raw, w])
    obtain ⟨i2, add2, read2⟩ := rune_read bytes pos 2#usize raw rest encoded (by simp [raw, w])
    simp only [offset1] at read1
    simp only [offset2] at read2
    have b0 := String.toBitVec_getElem_utf8EncodeChar_zero_of_utf8Size_eq_three w
    have b1 := String.toBitVec_getElem_utf8EncodeChar_one_of_utf8Size_eq_three w
    have b2 := String.toBitVec_getElem_utf8EncodeChar_two_of_utf8Size_eq_three w
    have h := (Char.utf8Size_eq_three_iff.mp w).2
    change c.val.toBitVec ≤ (0xffff : BitVec 32) at h
    refine ⟨3#usize, ?_, w.symm⟩
    have notAscii : ¬ wideByte raw[0] < 128#u32 := by
      change ¬ raw[0].toBitVec.setWidth 32 < (128 : BitVec 32)
      rw [b0]; lead_bound
    have notTwo : ¬ wideByte raw[0] < 224#u32 := by
      change ¬ raw[0].toBitVec.setWidth 32 < (224 : BitVec 32)
      rw [b0]; lead_bound
    have below : wideByte raw[0] < 240#u32 := by
      change raw[0].toBitVec.setWidth 32 < (240 : BitVec 32)
      rw [b0]; lead_bound
    simp only [notAscii, notTwo, below, ite_false, ite_true, add1, add2, read1, read2,
      bind_ok, wide_byte, shift6, shift12]
    rw [Result.ok.injEq, Prod.mk.injEq]
    refine ⟨?_, rfl⟩
    apply U32.bv_eq_imp_eq
    change ((raw[0].toBitVec.setWidth 32 &&& 15#32) <<< 12 |||
      ((raw[1].toBitVec.setWidth 32 &&& 63#32) <<< 6) |||
      (raw[2].toBitVec.setWidth 32 &&& 63#32)) = c.val.toBitVec
    rw [b0, b1, b2]
    have high := highBitsZero c.val.toBitVec 16 (by decide) (by simpa [BitVec.le_def, Nat.lt_succ_iff] using h)
    assemble_rune high
  · obtain ⟨i1, add1, read1⟩ := rune_read bytes pos 1#usize raw rest encoded (by simp [raw, w])
    obtain ⟨i2, add2, read2⟩ := rune_read bytes pos 2#usize raw rest encoded (by simp [raw, w])
    obtain ⟨i3, add3, read3⟩ := rune_read bytes pos 3#usize raw rest encoded (by simp [raw, w])
    simp only [offset1] at read1
    simp only [offset2] at read2
    simp only [offset3] at read3
    have b0 := String.toBitVec_getElem_utf8EncodeChar_zero_of_utf8Size_eq_four w
    have b1 := String.toBitVec_getElem_utf8EncodeChar_one_of_utf8Size_eq_four w
    have b2 := String.toBitVec_getElem_utf8EncodeChar_two_of_utf8Size_eq_four w
    have b3 := String.toBitVec_getElem_utf8EncodeChar_three_of_utf8Size_eq_four w
    have h : c.val.toBitVec ≤ (0x1fffff : BitVec 32) := by
      have hv := c.valid
      simp [UInt32.isValidChar, UInt32.lt_iff_toNat_lt] at hv
      change c.toNat ≤ 0x1fffff
      omega
    refine ⟨4#usize, ?_, w.symm⟩
    have notAscii : ¬ wideByte raw[0] < 128#u32 := by
      change ¬ raw[0].toBitVec.setWidth 32 < (128 : BitVec 32)
      rw [b0]; lead_bound
    have notTwo : ¬ wideByte raw[0] < 224#u32 := by
      change ¬ raw[0].toBitVec.setWidth 32 < (224 : BitVec 32)
      rw [b0]; lead_bound
    have notThree : ¬ wideByte raw[0] < 240#u32 := by
      change ¬ raw[0].toBitVec.setWidth 32 < (240 : BitVec 32)
      rw [b0]; lead_bound
    simp only [notAscii, notTwo, notThree, ite_false, add1, add2, add3, read1, read2, read3,
      bind_ok, wide_byte, shift6, shift12, shift18]
    rw [Result.ok.injEq, Prod.mk.injEq]
    refine ⟨?_, rfl⟩
    apply U32.bv_eq_imp_eq
    change ((raw[0].toBitVec.setWidth 32 &&& 7#32) <<< 18 |||
      ((raw[1].toBitVec.setWidth 32 &&& 63#32) <<< 12) |||
      ((raw[2].toBitVec.setWidth 32 &&& 63#32) <<< 6) |||
      (raw[3].toBitVec.setWidth 32 &&& 63#32)) = c.val.toBitVec
    rw [b0, b1, b2, b3]
    have high := highBitsZero c.val.toBitVec 21 (by decide) (by simpa [BitVec.le_def, Nat.lt_succ_iff] using h)
    assemble_rune high

theorem replace_decode_rune_refines (bytes : Slice U8) (pos : Usize) (c : Char) (rest : List UInt8)
    (encoded : (bytes.val.drop pos.val).map runeByte = String.utf8EncodeChar c ++ rest) :
    ∃ width : Usize, replace.decode_rune bytes pos = .ok (runeCode c, width) ∧
      width.val = c.utf8Size :=
  pike_rune_refines bytes pos c rest encoded

theorem pike_input_refines (bytes : Slice U8) (pos : Usize) (c : Char) (rest : List UInt8)
    (encoded : (bytes.val.drop pos.val).map runeByte = String.utf8EncodeChar c ++ rest) :
    ∃ width : Usize, exec.pike_input bytes pos bytes.len = .ok (runeCode c, width) ∧
      width.val = c.utf8Size ∧ pos.val + width.val ≤ bytes.length := by
  have size := congrArg List.length encoded
  simp only [List.length_map, List.length_drop, List.length_append, String.length_utf8EncodeChar] at size
  have positive := c.utf8Size_pos
  have bound : pos.val + c.utf8Size ≤ bytes.length := by
    change pos.val + c.utf8Size ≤ bytes.val.length
    omega
  obtain ⟨width, eval, hw⟩ := pike_rune_refines bytes pos c rest encoded
  have ne : pos ≠ bytes.len := by
    intro eq
    rw [eq, Slice.len_val] at bound
    omega
  exact ⟨width, by simp [exec.pike_input, ne, eval], hw, hw ▸ bound⟩

theorem pike_input_eof_refines (bytes : Slice U8) :
    exec.pike_input bytes bytes.len bytes.len = .ok (prog.END_OF_INPUT, 0#usize) := by
  simp [exec.pike_input]

#print axioms pike_rune_refines
#print axioms pike_input_refines

@[local simp] private theorem add00 : (0#usize + 0#usize : Result Usize) = .ok 0#usize := add_eq _ _ _ rfl
@[local simp] private theorem add01 : (0#usize + 1#usize : Result Usize) = .ok 1#usize := add_eq _ _ _ rfl
@[local simp] private theorem add02 : (0#usize + 2#usize : Result Usize) = .ok 2#usize := add_eq _ _ _ rfl
@[local simp] private theorem add10 : (1#usize + 0#usize : Result Usize) = .ok 1#usize := add_eq _ _ _ rfl
@[local simp] private theorem add11 : (1#usize + 1#usize : Result Usize) = .ok 2#usize := add_eq _ _ _ rfl

@[local simp] private theorem castOne : lift (UScalar.cast .Usize (1#u32)) = (.ok 1#usize : Result Usize) := by
  have h : UScalar.cast .Usize (1#u32) = (1#usize : Usize) := by
    apply UScalar.eq_of_val_eq
    scalar_tac
  rw [h, lift]

/-- Span-only Pike rows carry just the start slot. The row's start and the
    live cursor supply the model's group-zero slots; other slots are unchanged. -/
theorem pike_record_span (rows slots : Slice Usize) (spill : alloc.vec.Vec Usize)
    (row next start pos : Usize) (hrow : (row + 1#usize : Result Usize) = .ok next)
    (hstart : exec.pike_load rows spill next = .ok start) (hslots : 2 ≤ slots.length) :
    exec.pike_record rows spill row 1#usize pos slots =
      .ok ((slots.set 0#usize start).set 1#usize pos) := by
  have endCopy (out : Slice Usize) : exec.pike_record_loop rows spill row 1#usize out 2#usize = .ok out := by
    unfold exec.pike_record_loop
    apply loop_done
    simp [exec.pike_record_loop.body, show ¬ (2#usize : Usize) < 1#usize by decide]
  have hn : (1#usize : Usize) ≠ 0#usize := by decide
  simp [exec.pike_record, hn, hrow, hstart, record_match_refines, hslots, endCopy]

private def emptySlice (α : Type) : Slice α := (Std.Array.empty α).to_slice
private def one (x : Usize) : Slice Usize := (Std.Array.repeat 1#usize x).to_slice
private def pair (a b : α) : Slice α := Slice.from [a, b] (by simp; scalar_tac)

@[local simp] private theorem pair_len (a b : α) : (pair a b).len = 2#usize := by
  apply UScalar.eq_of_val_eq
  simp [pair]

@[local simp] private theorem pair_set_zero (a b x : α) : (pair a b).set 0#usize x = pair x b := by
  apply Slice.ext
  simp [pair, Slice.set_val_eq]

@[local simp] private theorem pair_set_one (a b x : α) : (pair a b).set 1#usize x = pair a x := by
  apply Slice.ext
  simp [pair, Slice.set_val_eq]

private theorem pair_update_zero (a b x : α) : (pair a b).update 0#usize x = .ok (pair x b) := by
  simp [pair, Slice.update]

private theorem pair_update_one (a b x : α) : (pair a b).update 1#usize x = .ok (pair a x) := by
  simp [pair, Slice.update]

private def noSpill := alloc.vec.Vec.new Usize
private def ready := pair 1#usize 0#usize
private def zeros := pair 0#usize 0#usize
private def marks := pair 0#usize 1#usize
private def acceptInst : prog.Inst := ⟨0#u32, 0#u32, 0#u32, .Match, Std.Array.repeat 3#usize 0#u8⟩
private def failInst : prog.Inst := { acceptInst with op := .Fail }
private def insts := pair failInst acceptInst
private def acceptProgram : Program := ⟨#[.fail, .accept], 1, #[""]⟩

private theorem enqueue_accept (a b : Usize) :
    exec.pike_enqueue (pair a b) noSpill 0#usize 1#u32 (one 0#usize) noSpill 0#usize 1#usize =
      .ok (2#usize, ready, noSpill) := by
  have first : exec.pike_store (pair a b) noSpill 0#usize 1#usize = .ok (pair 1#usize b, noSpill) := by
    simp [exec.pike_store, pair_update_zero, show (0#usize : Usize) < 2#usize by decide]
  have second : exec.pike_store (pair 1#usize b) noSpill 1#usize 0#usize = .ok (ready, noSpill) := by
    simp [exec.pike_store, ready, pair_update_one, show (1#usize : Usize) < 2#usize by decide]
  have load : exec.pike_load (one 0#usize) noSpill 0#usize = .ok 0#usize := by rfl
  have copy : exec.pike_enqueue_loop (pair 1#usize b) noSpill 1#usize (one 0#usize) noSpill
      0#usize 1#usize 0#usize = .ok (2#usize, ready, noSpill) := by
    unfold exec.pike_enqueue_loop
    rw [loop_next (next := (ready, noSpill, 2#usize, 1#usize)) (by
      simp [exec.pike_enqueue_loop.body, second, load, show (0#usize : Usize) < 1#usize by decide])]
    apply loop_done
    simp [exec.pike_enqueue_loop.body]
  simp [exec.pike_enqueue, first, copy]

private theorem add_accept (a b : Usize) (jobs : Slice exec.Job) :
    exec.pike_add_thread insts (pair a b) noSpill 0#usize zeros 1#usize jobs 1#u32 none none 0#usize
      (one 0#usize) noSpill 0#usize 1#usize = .ok (2#usize, ready, noSpill, marks, jobs, one 0#usize, noSpill) := by
  unfold exec.pike_add_thread exec.pike_add_thread_loop
  rw [loop_next (next := (ready, noSpill, 2#usize, marks, jobs, 0#u32, one 0#usize, noSpill, 0#usize)) (by
    have visit : exec.visit_pc zeros 1#usize 1#usize = .ok (true, marks) := by
      have load : zeros.index_usize 1#usize = .ok 0#usize := by rfl
      have index : zeros.index_mut_usize 1#usize = .ok (0#usize, zeros.set 1#usize) := by
        simp [Slice.index_mut_usize, load]
      unfold exec.visit_pc
      rw [index]
      simp [zeros, marks, show (0#usize : Usize) ≠ 1#usize by decide]
    have code : insts.index_usize 1#usize = .ok acceptInst := by rfl
    simp [exec.pike_add_thread_loop.body, show (1#u32 : U32) ≠ 0#u32 by decide, visit, code,
      prog.Inst.impl.op, prog.Inst.impl.out, acceptInst, enqueue_accept])]
  apply loop_done
  simp [exec.pike_add_thread_loop.body]

private theorem step_accept (a b first s e : Usize) (jobs : Slice exec.Job) (other : Slice Usize)
    (spill : alloc.vec.Vec Usize) :
    exec.pike_step insts (emptySlice U32) 1#u32 (emptySlice U8) none 0#usize 0#usize 0#usize 1#usize
      zeros jobs (one first) (pair a b) noSpill other spill 0#usize false (pair s e) =
      .ok ((0#usize, true, true, 0#usize), marks, jobs, one 0#usize, ready, noSpill, other, spill, zeros) := by
  have consume : exec.pike_step_loop insts (emptySlice U32) (emptySlice U8) 0#usize 1#usize marks jobs
      ready noSpill other spill 2#usize false (pair s e) 1#usize 2#usize prog.END_OF_INPUT 0#usize
      0#usize false 0#usize = .ok (marks, jobs, ready, noSpill, other, spill, true, zeros, 0#usize, true) := by
    unfold exec.pike_step_loop
    rw [loop_next (next := (marks, jobs, ready, noSpill, other, spill, true, zeros, 0#usize, true, 2#usize)) (by
      have pc : exec.pike_load ready noSpill 0#usize = .ok 1#usize := by rfl
      have code : insts.index_usize 1#usize = .ok acceptInst := by rfl
      have op : prog.InstOp.Insts.CoreCmpPartialEqInstOp.eq .Match .Match = .ok true := by rfl
      have record : exec.pike_record ready noSpill 0#usize 1#usize 0#usize (pair s e) = .ok zeros := by
        simpa [zeros] using pike_record_span ready (pair s e) noSpill 0#usize 1#usize 0#usize 0#usize
          add01 (by rfl) (by simp [pair])
      simp [exec.pike_step_loop.body, pc, code, acceptInst, prog.Inst.impl.op, op, record,
        show (0#usize : Usize) < 2#usize by decide])]
    apply loop_done
    simp [exec.pike_step_loop.body]
  have init_len : (one first).len = 1#usize := by rfl
  have ctx : exec.pike_context (emptySlice U8) 0#usize = .ok (none, none) := by
    simp [exec.pike_context, emptySlice, show (Std.Array.empty U8).to_slice.len = 0#usize by rfl]
  have init : (one first).update 0#usize 0#usize = .ok (one 0#usize) := by rfl
  have seed := add_accept a b jobs
  simp only [noSpill] at seed consume
  simp [exec.pike_step, init_len, ctx, init, exec.pike_input, exec.pike_prefix_allows_start,
    seed, noSpill, consume, show (1#usize : Usize) ≠ 0#usize by decide]

/-- Concrete empty-input witness for the two-instruction `Fail; Match` program.
    At EOF both engines report a match with a zero-length span; the initial
    inactive queue contents and capture values do not affect this run. -/
theorem pike_kernel_empty_accept_witness (a b first s e : Usize) (jobs : Slice exec.Job)
    (other : Slice Usize) (spill : alloc.vec.Vec Usize) :
    exec.pike_kernel insts (emptySlice U32) 1#u32 (emptySlice U8) none 0#usize 0#usize 0#usize 1#usize
      zeros jobs (one first) (pair a b) noSpill other spill (pair s e) =
      .ok (.Done true, marks, jobs, one 0#usize, ready, noSpill, other, spill, zeros) ∧
    (pikeSearch acceptProgram "").result = .ok (some ⟨0, 0, 0, #[0, 0]⟩) := by
  constructor
  · unfold exec.pike_kernel exec.pike_kernel_loop
    rw [loop_next (next := (marks, jobs, one 0#usize, ready, noSpill, other, spill, zeros,
        0#usize, true, 0#usize, false, true, false)) (by
      simp [exec.pike_kernel_loop.body, step_accept])]
    rw [loop_done (out := (marks, jobs, one 0#usize, ready, noSpill, other, spill, zeros,
      0#usize, true, false)) (by simp [exec.pike_kernel_loop.body])]
    simp
  · rfl

private theorem pikeBindOk {α β : Type} {x : Result α} {f : α → Result β} {y : β}
    (h : (x >>= f) = .ok y) : ∃ a, x = .ok a ∧ f a = .ok y := by
  cases x using Result.cases with
  | ret a => exact ⟨a, rfl, by simpa using h⟩
  | vis e k => simp at h
  | div => simp at h

private inductive PikeReturns {α β : Type} (body : α → Result (ControlFlow α β)) :
    α → β → Prop where
  | done (h : body x = .ok (.done y)) : PikeReturns body x y
  | more (h : body x = .ok (.cont x')) (rest : PikeReturns body x' y) : PikeReturns body x y

section
unseal Result

open Lean.Order Data.Coinductive in
private theorem pikeReturns {α β : Type} (body : α → Result (ControlFlow α β))
    (x : α) (y : β) (h : loop body x = .ok y) : PikeReturns body x y := by
  revert x y h
  apply loop.fixpoint_induct body
    (motive := fun run => ∀ x y, run x = .ok y → PikeReturns body x y)
  · apply admissible_pi
    intro x
    apply admissible_pi
    intro y
    apply admissible_apply (fun _ r => r = Result.ok y → PikeReturns body x y)
    intro c hc hall h
    exact hall _ (ITree.csup_ret_mem hc h) rfl
  · intro run ih x y h
    obtain ⟨flow, hb, hr⟩ := pikeBindOk h
    cases flow with
    | done value =>
      have e : value = y := Result.ok_injective hr
      subst value
      exact .done hb
    | cont next => exact .more hb (ih next y hr)

end

private def cells (inline : Slice Usize) (spill : alloc.vec.Vec Usize) : List Usize :=
  inline.val ++ spill.val

private theorem pikeSub {a b : Usize} (h : b ≤ a) :
    ∃ c : Usize, (a - b : Result Usize) = .ok c ∧ c.val = a.val - b.val := by
  have q := Usize.sub_spec (x := a) (y := b) (by scalar_tac)
  generalize (a - b : Result Usize) = res at q ⊢
  cases res using Result.cases with
  | ret c => exact ⟨c, rfl, ((spec_ok c).mp q).1⟩
  | vis e k => exact ((spec_vis e k).mp q).elim
  | div => exact (spec_div.mp q).elim

private theorem pikeIndex {α : Type} (s : Slice α) (i : Usize) (x : α)
    (h : s.index_usize i = .ok x) : s.val[i.val]? = some x := by
  simp only [Slice.index_usize, Slice.getElem?_Usize_eq] at h
  split at h <;> simp_all

private theorem pikeIndexEq {α : Type} (s : Slice α) (i : Usize) (x : α)
    (h : s.val[i.val]? = some x) : s.index_usize i = .ok x := by
  simp [Slice.index_usize, h]

private theorem pikeLoad (inline : Slice Usize) (spill : alloc.vec.Vec Usize) (i x : Usize)
    (h : exec.pike_load inline spill i = .ok x) : (cells inline spill)[i.val]? = some x := by
  simp only [exec.pike_load] at h
  split at h
  · rename_i hi
    rw [cells, List.getElem?_append_left (by scalar_tac : i.val < inline.val.length)]
    exact pikeIndex _ _ _ h
  · rename_i hi
    obtain ⟨j, hj, q⟩ := pikeSub (by scalar_tac : inline.len ≤ i)
    simp only [hj, bind_ok] at h
    have hv : inline.len.val = inline.val.length := by scalar_tac
    rw [cells, List.getElem?_append_right (by scalar_tac : inline.val.length ≤ i.val), ← hv, ← q]
    exact pikeIndex spill.slice j x h

private theorem pikeStore (inline inline' : Slice Usize) (spill spill' : alloc.vec.Vec Usize)
    (i x : Usize) (h : exec.pike_store inline spill i x = .ok (inline', spill')) :
    let a := cells inline spill
    i.val ≤ a.length ∧ cells inline' spill' = if i.val = a.length then a ++ [x] else a.set i.val x := by
  simp only [exec.pike_store] at h
  split at h
  · rename_i hi
    have q : i.val < inline.val.length := by scalar_tac
    have up : inline.update i x = .ok (inline.set i x) := by
      simp [Slice.update, Slice.set, Slice.setAtNat, List.getElem?_eq_getElem q]
    rw [up, bind_ok, Result.ok.injEq, Prod.mk.injEq] at h
    rcases h with ⟨rfl, rfl⟩
    simp [cells, Slice.set_val_eq, List.set_append_left _ _ q, show i.val ≠ inline.val.length + spill.val.length by omega]
    omega
  · rename_i hi
    have q : inline.val.length ≤ i.val := by scalar_tac
    obtain ⟨j, hj, hjv⟩ := pikeSub (by scalar_tac : inline.len ≤ i)
    simp only [hj, bind_ok] at h
    split at h
    · rename_i he
      obtain ⟨s, hs, e⟩ := pikeBindOk h
      rw [Result.ok.injEq, Prod.mk.injEq] at e
      rcases e with ⟨rfl, rfl⟩
      have jn : j.val = spill.val.length := by scalar_tac
      have ie : i.val = inline.val.length + spill.val.length := by
        have hl : inline.len.val = inline.val.length := by scalar_tac
        omega
      have se : s.val = spill.val ++ [x] := by
        simp only [alloc.vec.Vec.push] at hs
        split at hs <;> simp_all
        rw [← hs]
        simp [alloc.vec.Vec.from_val]
      simp [cells, ie, se, List.append_assoc]
    · rename_i he
      simp only [alloc.vec.Vec.index_mut, Slice.index_mut_usize, Slice.index_usize,
        Slice.getElem?_Usize_eq] at h
      have hlk : spill.slice.val = spill.val := rfl
      rw [hlk] at h
      cases hp : spill.val[j.val]? with
      | none =>
        simp only [hp, bind_tc_fail, bind_fail, fail_not_ok] at h
      | some old =>
        simp only [hp, bind_tc_ok, pure_tc_eq, bind_ok] at h
        have e := Result.ok_injective h
        rw [Prod.mk.injEq] at e
        rcases e with ⟨rfl, rfl⟩
        have jl : j.val < spill.val.length := List.getElem?_eq_some_iff.mp hp |>.choose
        have hl : inline.len.val = inline.val.length := by scalar_tac
        have ie : i.val < inline.val.length + spill.val.length := by omega
        simp only [cells, List.length_append, Nat.ne_of_lt ie, ite_false, List.set_append_right _ _ q, ie.le, true_and]
        congr 1
        change (spill.slice.set j x).val = _
        rw [Slice.set_val_eq, hlk, hjv, hl]

private theorem pikeStoreAt (inline inline' : Slice Usize) (spill spill' : alloc.vec.Vec Usize)
    (i x : Usize) (h : exec.pike_store inline spill i x = .ok (inline', spill'))
    (hi : i.val < (cells inline spill).length) :
    cells inline' spill' = (cells inline spill).set i.val x := by
  simpa [Nat.ne_of_lt hi] using (pikeStore inline inline' spill spill' i x h).2

private theorem pikeAddVal {a b c : Usize} (h : (a + b : Result Usize) = .ok c) :
    c.val = a.val + b.val := by
  have hs := UScalar.add_equiv a b
  rw [h] at hs
  exact hs.2.1

private theorem pikeWritePrefix (inline inline' : Slice Usize) (spill spill' : alloc.vec.Vec Usize)
    (i x : Usize) (h : exec.pike_store inline spill i x = .ok (inline', spill')) :
    (cells inline' spill').take (i.val + 1) = (cells inline spill).take i.val ++ [x] := by
  obtain ⟨hb, he⟩ := pikeStore inline inline' spill spill' i x h
  rw [he]
  generalize eq : cells inline spill = a at hb ⊢
  generalize eqn : i.val = n at hb ⊢
  clear eq eqn h he
  induction a generalizing n with
  | nil => obtain rfl : n = 0 := Nat.eq_zero_of_le_zero hb; rfl
  | cons v a ih =>
    cases n with
    | zero => simp
    | succ n =>
      have hn : n ≤ a.length := by simpa using hb
      have q := ih n hn
      by_cases e : n = a.length
      · have en : n + 1 = (v :: a).length := congrArg Nat.succ e
        simp only [if_pos e] at q
        simpa only [if_pos en, List.cons_append, List.take_succ_cons] using congrArg (List.cons v) q
      · have en : n + 1 ≠ (v :: a).length := by simpa using e
        simp only [if_neg e] at q
        simpa only [if_neg en, List.set_cons_succ, List.take_succ_cons, List.cons_append] using
          congrArg (List.cons v) q

private theorem pikeEnqueueCopy (caps : Slice Usize) (capSpill : alloc.vec.Vec Usize)
    (start width : Usize) {x y}
    (h : PikeReturns (fun (ready, spill, len, i) =>
      exec.pike_enqueue_loop.body caps capSpill start width ready spill len i) x y) :
    let (ready, spill, len, i) := x
    let (len', ready', spill') := y
    i.val ≤ width.val →
    len'.val = len.val + (width.val - i.val) ∧
    (cells ready' spill').take len'.val = (cells ready spill).take len.val ++
      ((cells caps capSpill).drop (start.val + i.val)).take (width.val - i.val) := by
  induction h with
  | @done x y h =>
    rcases x with ⟨ready, spill, len, i⟩
    simp only [exec.pike_enqueue_loop.body] at h
    split at h
    · obtain ⟨_, _, h⟩ := pikeBindOk h
      obtain ⟨_, _, h⟩ := pikeBindOk h
      obtain ⟨_, _, h⟩ := pikeBindOk h
      obtain ⟨_, _, h⟩ := pikeBindOk h
      obtain ⟨_, _, h⟩ := pikeBindOk h
      simp at h
    · rename_i hi
      have he : (len, ready, spill) = y := ControlFlow.done.inj (Result.ok_injective h)
      subst y
      intro hi'
      have hn : width.val - i.val = 0 := by scalar_tac
      simp [hn]
  | @more x x' y h _ ih =>
    rcases x with ⟨ready, spill, len, i⟩
    rcases y with ⟨len', ready', spill'⟩
    simp only [exec.pike_enqueue_loop.body] at h
    split at h
    · rename_i hi
      obtain ⟨j, hj, h⟩ := pikeBindOk h
      obtain ⟨v, hv, h⟩ := pikeBindOk h
      obtain ⟨⟨r, s⟩, hrs, h⟩ := pikeBindOk h
      obtain ⟨k, hk, h⟩ := pikeBindOk h
      obtain ⟨i', hi', h⟩ := pikeBindOk h
      have he : (r, s, k, i') = x' := ControlFlow.cont.inj (Result.ok_injective h)
      subst x'
      have jn := pikeAddVal hj
      have kn := pikeAddVal hk
      have in' := pikeAddVal hi'
      simp only [offset1] at kn in'
      have bound : i'.val ≤ width.val := by scalar_tac
      obtain ⟨hn, hp⟩ := ih bound
      have pre := pikeWritePrefix ready r spill s len v hrs
      rw [← kn] at pre
      have read := pikeLoad caps capSpill j v hv
      have hd : (cells caps capSpill).drop j.val = v :: (cells caps capSpill).drop (j.val + 1) := by
        simpa only [read, Option.toList_some, List.singleton_append] using
          (List.drop_eq_getElem?_toList_append (l := cells caps capSpill) (i := j.val))
      have diff : width.val - i.val = width.val - i'.val + 1 := by scalar_tac
      have hj' : start.val + i'.val = j.val + 1 := by omega
      intro _
      constructor
      · omega
      · change (cells ready' spill').take len'.val = _
        rw [hp, pre, ← jn, hd, diff, List.take_succ_cons, hj', List.append_assoc]
        simp
    · simp at h

private theorem pikeEnqueue (ready ready' caps : Slice Usize)
    (spill spill' capSpill : alloc.vec.Vec Usize) (len len' start width : Usize) (pc : U32)
    (h : exec.pike_enqueue ready spill len pc caps capSpill start width = .ok (len', ready', spill')) :
    len'.val = len.val + 1 + width.val ∧ (cells ready' spill').take len'.val =
      (cells ready spill).take len.val ++ [UScalar.cast .Usize pc] ++
        ((cells caps capSpill).drop start.val).take width.val := by
  simp only [exec.pike_enqueue, lift, bind_ok] at h
  obtain ⟨⟨r, s⟩, hrs, h⟩ := pikeBindOk h
  obtain ⟨k, hk, h⟩ := pikeBindOk h
  have kn := pikeAddVal hk
  simp only [offset1] at kn
  have pre := pikeWritePrefix ready r spill s len (UScalar.cast .Usize pc) hrs
  rw [← kn] at pre
  have trace := pikeReturns _ _ _ h
  obtain ⟨a, b⟩ := pikeEnqueueCopy caps capSpill start width trace (by simp)
  exact ⟨by simpa [kn] using a, by simpa only [offset0, Nat.add_zero, Nat.sub_zero, pre] using b⟩

/-- Instruction observations during the epsilon phase. Runnable rows retain their
    original PC so the subsequent phase can test the character class. -/
inductive PikeEpsilon where
  | reject | ready
  | branch (preferred fallback : Nat)
  | jump (target : Nat)
  | save (slot target : Nat)
  deriving DecidableEq

private def modelEpsilon (here : Cursor) : Inst → PikeEpsilon
  | .fail => .reject
  | .accept | .charClass .. => .ready
  | .split a b => .branch a b
  | .save slot target => .save slot target
  | .emptyWidth kind target => if assertion kind here then .jump target else .reject

private def packedEpsilon (prev next : Option U8) (inst : prog.Inst) : Result PikeEpsilon := do
  match inst.op with
  | .Fail => .ok .reject
  | .Alt => .ok (.branch inst.out.val inst.arg.val)
  | .Nop => .ok (.jump inst.out.val)
  | .Capture => .ok (.save inst.arg.val inst.out.val)
  | .EmptyWidth =>
    let pass ← exec.match_empty_width prev next (UScalar.cast .U8 inst.arg)
    .ok (if pass then .jump inst.out.val else .reject)
  | _ => .ok .ready

/-- Capture-aware agreement, unlike the capture-erasing DFA agreement. Packed
    epsilon instructions agree with the actual model at every nonzero PC. -/
def PikeClosureCodeAgrees (p : Program) (prevRune nextRune : Option Char)
    (prev next : Option U8) (code : List prog.Inst) : Prop :=
  p.code[0]? = some .fail ∧
    ∀ pc inst, pc ≠ 0 → code[pc]? = some inst →
      ∃ sem, p.code[pc]? = some sem ∧
        packedEpsilon prev next inst = .ok (modelEpsilon (Cursor.mk prevRune nextRune 0 0) sem)

/-- Logical work items, with restoration separate from following an edge. -/
inductive PikeWork where
  | visit (pc : U32)
  | restore (slot : U32) (previous : Usize)

private def restoreFlag : U32 := 2147483648#u32

@[local simp] private theorem pikeRestoreFlag : exec.RESTORE = .ok restoreFlag := by
  unfold exec.RESTORE
  rfl

private def decodeJob (job : exec.Job) : PikeWork :=
  if job.pc &&& restoreFlag = 0#u32 then .visit job.pc
  else .restore (job.pc &&& ~~~restoreFlag) job.pos

private def workStack (jobs : Slice exec.Job) (pending : Usize) : List PikeWork :=
  ((jobs.val.take pending.val).map decodeJob).reverse

private def stampSeen (stamps : Slice Usize) (stamp : Usize) (pc : Nat) : Bool :=
  stamps.val[pc]? == some stamp

private def capWindow (start width : Usize) (caps : List Usize) : List Usize :=
  (caps.drop start.val).take width.val

private def setCell (a : List Usize) (i : Nat) (v : Usize) : List Usize :=
  if i = a.length then a ++ [v] else a.set i v

private abbrev PikeVisit := U32 × List PikeWork × (Nat → Bool) × List Usize × List Usize

/-- One DFS transition on immutable lists. `work` is LIFO; branches process
    the preferred edge immediately, and a capture saves its old value until
    the descendant path is finished. Ready rows accumulate in priority order. -/
inductive PikeCloseTick (code : Nat → Option PikeEpsilon) (pos start width : Usize) :
    PikeVisit → PikeVisit → Prop where
  | resume {output : List Usize} : PikeCloseTick code pos start width
      (0#u32, .visit pc :: work, seen, caps, output) (pc, work, seen, caps, output)
  | restore {output : List Usize} : PikeCloseTick code pos start width
      (0#u32, .restore slot old :: work, seen, caps, output)
      (0#u32, work, seen, setCell caps (start.val + slot.val) old, output)
  | visited {output : List Usize} (nonzero : pc ≠ 0#u32) (already : seen pc.val = true) :
      PikeCloseTick code pos start width (pc, work, seen, caps, output)
        (0#u32, work, seen, caps, output)
  | reject {output : List Usize} (nonzero : pc ≠ 0#u32) (fresh : seen pc.val = false)
      (inst : code pc.val = some .reject) :
      PikeCloseTick code pos start width (pc, work, seen, caps, output)
        (0#u32, work, Function.update seen pc.val true, caps, output)
  | ready (nonzero : pc ≠ 0#u32) (fresh : seen pc.val = false) (inst : code pc.val = some .ready) :
      PikeCloseTick code pos start width (pc, work, seen, caps, output)
        (0#u32, work, Function.update seen pc.val true, caps,
          output ++ [UScalar.cast .Usize pc] ++ capWindow start width caps)
  | branch {output : List Usize} (nonzero : pc ≠ 0#u32) (fresh : seen pc.val = false)
      (inst : code pc.val = some (.branch left.val right.val)) :
      PikeCloseTick code pos start width (pc, work, seen, caps, output)
        (left, if right = 0#u32 then work else .visit right :: work,
          Function.update seen pc.val true, caps, output)
  | jump {target : U32} {output : List Usize} (nonzero : pc ≠ 0#u32) (fresh : seen pc.val = false)
      (inst : code pc.val = some (.jump target.val)) :
      PikeCloseTick code pos start width (pc, work, seen, caps, output)
        (target, work, Function.update seen pc.val true, caps, output)
  | save {slot target : U32} {output : List Usize} (nonzero : pc ≠ 0#u32) (fresh : seen pc.val = false)
      (inst : code pc.val = some (.save slot.val target.val)) (tracked : slot.val < width.val)
      (old : caps[start.val + slot.val]? = some previous) :
      PikeCloseTick code pos start width (pc, work, seen, caps, output)
        (target, .restore slot previous :: work, Function.update seen pc.val true,
          caps.set (start.val + slot.val) pos, output)
  | ignoreSave {slot target : U32} {output : List Usize} (nonzero : pc ≠ 0#u32) (fresh : seen pc.val = false)
      (inst : code pc.val = some (.save slot.val target.val)) (untracked : width.val ≤ slot.val) :
      PikeCloseTick code pos start width (pc, work, seen, caps, output)
        (target, work, Function.update seen pc.val true, caps, output)

/-- An epsilon-closure run ends after all postponed branches and restorations. -/
inductive PikeClosure (code : Nat → Option PikeEpsilon) (pos start width : Usize) :
    PikeVisit → (Nat → Bool) → List Usize → List Usize → Prop where
  | done : PikeClosure code pos start width (0#u32, [], seen, caps, output) seen caps output
  | next (tick : PikeCloseTick code pos start width x y)
      (rest : PikeClosure code pos start width y seen caps output) :
      PikeClosure code pos start width x seen caps output

private theorem usizeCast32 (pc : U32) : (UScalar.cast .Usize pc).val = pc.val := by
  change (pc.bv.setWidth UScalarTy.Usize.numBits).toNat = pc.bv.toNat
  exact BitVec.toNat_setWidth_of_le System.Platform.le_numBits

private theorem pcNonzero {pc : U32} (h : pc ≠ 0#u32) : pc.val ≠ 0 := by
  intro e
  exact h (UScalar.eq_of_val_eq e)

private theorem pikeUpdate {α : Type} (s s' : Slice α) (i : Usize) (v : α)
    (h : s.update i v = .ok s') : i.val < s.val.length ∧ s'.val = s.val.set i.val v := by
  simp only [Slice.update] at h
  split at h
  · simp at h
  · rename_i old found
    exact ⟨(List.getElem?_eq_some_iff.mp found).choose, by simpa [← Result.ok_injective h]⟩

private theorem stampVisit (stamps stamps' : Slice Usize) (pc stamp : Usize) (fresh : Bool)
    (h : exec.visit_pc stamps pc stamp = .ok (fresh, stamps')) :
    (fresh = false ∧ stampSeen stamps stamp pc.val = true ∧ stamps' = stamps) ∨
    (fresh = true ∧ stampSeen stamps stamp pc.val = false ∧
      stampSeen stamps' stamp = Function.update (stampSeen stamps stamp) pc.val true) := by
  simp only [exec.visit_pc, Slice.index_mut_usize] at h
  obtain ⟨⟨old, k⟩, read, h⟩ := pikeBindOk h
  obtain ⟨v, hv, e⟩ := pikeBindOk read
  obtain ⟨rfl, rfl⟩ := Prod.mk.inj (Result.ok_injective e)
  have read := pikeIndex _ _ _ hv
  change (if v = stamp then Result.ok (false, stamps.set pc v) else .ok (true, stamps.set pc stamp)) =
    .ok (fresh, stamps') at h
  split at h
  · rename_i e
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj (Result.ok_injective h)
    left
    refine ⟨rfl, by simp [stampSeen, read, e], ?_⟩
    apply Slice.ext
    simp only [Slice.set_val_eq]
    obtain ⟨bound, val⟩ := List.getElem?_eq_some_iff.mp read
    rw [← val, List.set_getElem_self bound]
  · rename_i e
    obtain ⟨rfl, rfl⟩ := Prod.mk.inj (Result.ok_injective h)
    right
    refine ⟨rfl, by simp [stampSeen, read, e], ?_⟩
    funext j
    by_cases same : j = pc.val
    · subst j
      have hd := (List.getElem?_eq_some_iff.mp read).choose
      simp [stampSeen, Slice.set_val_eq, List.getElem?_set_self hd]
    · simp [stampSeen, Slice.set_val_eq, List.getElem?_set_ne (Ne.symm same), Function.update_of_ne same]

private theorem stackPush (jobs jobs' : Slice exec.Job) (n n' : Usize) (job : exec.Job)
    (h : jobs.update n job = .ok jobs') (add : (n + 1#usize : Result Usize) = .ok n') :
    workStack jobs' n' = decodeJob job :: workStack jobs n := by
  obtain ⟨bound, eq⟩ := pikeUpdate _ _ _ _ h
  have en := pikeAddVal add
  simp only [offset1] at en
  have q : (jobs.val.set n.val job).take (n.val + 1) = jobs.val.take n.val ++ [job] := by
    generalize e : jobs.val = a at bound ⊢
    generalize f : n.val = m at bound ⊢
    clear e f h eq
    induction a generalizing m with
    | nil => simp at bound
    | cons v vs ih =>
      cases m with
      | zero => rfl
      | succ m => simpa using congrArg (List.cons v) (ih m (by simpa using bound))
  simp [workStack, eq, en, q]

private theorem stackPop (jobs : Slice exec.Job) (n n' : Usize) (job : exec.Job)
    (sub : (n - 1#usize : Result Usize) = .ok n') (hne : n ≠ 0#usize)
    (h : jobs.index_usize n' = .ok job) : workStack jobs n = decodeJob job :: workStack jobs n' := by
  have hn : (1#usize : Usize) ≤ n := by
    have h0 : n.val ≠ 0 := fun e => hne (UScalar.eq_of_val_eq e)
    scalar_tac
  obtain ⟨q, e, hv⟩ := pikeSub hn
  rw [sub] at e
  have eq := Result.ok_injective e
  subst q
  have hn' : n.val = n'.val + 1 := by scalar_tac
  have hj := pikeIndex _ _ _ h
  have take : jobs.val.take (n'.val + 1) = jobs.val.take n'.val ++ [job] := by
    rw [List.take_succ, hj]
    rfl
  simp [workStack, hn', take]

private theorem decodeBranch (pc : U32) (h : pc &&& restoreFlag = 0#u32) :
    decodeJob ⟨pc, 0#usize⟩ = .visit pc := by simp [decodeJob, h]

private theorem decodeRestore (slot : U32) (old : Usize) (h : slot &&& restoreFlag = 0#u32) :
    decodeJob ⟨restoreFlag ||| slot, old⟩ = .restore slot old := by
  have hb : slot.bv &&& 2147483648#32 = 0#32 := congrArg UScalar.bv h
  have hf : (restoreFlag ||| slot) &&& restoreFlag ≠ 0#u32 := by
    intro e
    have he : (2147483648#32 ||| slot.bv) &&& 2147483648#32 = 0#32 := congrArg UScalar.bv e
    rw [BitVec.and_or_distrib_right, BitVec.and_self, hb, BitVec.or_zero] at he
    exact (by decide : (2147483648#32 : BitVec 32) ≠ 0#32) he
  have hs : (restoreFlag ||| slot) &&& ~~~restoreFlag = slot := by
    apply U32.bv_eq_imp_eq
    change (2147483648#32 ||| slot.bv) &&& ~~~2147483648#32 = slot.bv
    rw [BitVec.and_or_distrib_right, BitVec.and_not_self]
    change (0#32 ||| (slot.bv &&& ~~~2147483648#32)) = slot.bv
    rw [BitVec.zero_or]
    have e := congrArg (fun x : BitVec 32 => x ||| (slot.bv &&& ~~~2147483648#32)) hb
    simpa [← BitVec.and_or_distrib_left] using e.symm
  simp [decodeJob, hf, hs]

private abbrev CloseState := Slice Usize × alloc.vec.Vec Usize × Usize × Slice Usize ×
  Slice exec.Job × U32 × Slice Usize × alloc.vec.Vec Usize × Usize

private abbrev CloseOut := Usize × Slice Usize × alloc.vec.Vec Usize × Slice Usize ×
  Slice exec.Job × Slice Usize × alloc.vec.Vec Usize

private def closeView (stamp : Usize) (x : CloseState) : PikeVisit :=
  let (q, qs, len, seen, jobs, pc, cap, cs, n) := x
  (pc, workStack jobs n, stampSeen seen stamp, cells cap cs, (cells q qs).take len.val)

private def closeResult (stamp : Usize) (y : CloseOut) : PikeVisit :=
  let (len, q, qs, seen, _, cap, cs) := y
  (0#u32, [], stampSeen seen stamp, cells cap cs, (cells q qs).take len.val)

private def epsilonAt (p : Program) (prev next : Option Char) (pc : Nat) : Option PikeEpsilon :=
  p.code[pc]?.map (modelEpsilon (Cursor.mk prev next 0 0))

private theorem epsilonLookup (p : Program) (prevRune nextRune : Option Char) (prev next : Option U8)
    (code : List prog.Inst) (a : PikeClosureCodeAgrees p prevRune nextRune prev next code)
    (pc : U32) (inst : prog.Inst) (hn : pc ≠ 0#u32) (loaded : code[pc.val]? = some inst)
    (op : PikeEpsilon) (h : packedEpsilon prev next inst = .ok op) :
    epsilonAt p prevRune nextRune pc.val = some op := by
  obtain ⟨sem, hs, he⟩ := a.2 pc.val inst (pcNonzero hn) loaded
  simp [epsilonAt, hs, ← Result.ok_injective (h.symm.trans he)]

private def closeBody (insts : Slice prog.Inst) (stamp : Usize) (prev next : Option U8)
    (pos start width : Usize) (x : CloseState) : Result (ControlFlow CloseState CloseOut) :=
  let (q, qs, len, seen, jobs, pc, cap, cs, n) := x
  exec.pike_add_thread_loop.body insts stamp prev next pos start width q qs len seen jobs pc cap cs n

private theorem closeBody_refines (insts : Slice prog.Inst) (stamp : Usize) (prev next : Option U8)
    (pos start width : Usize) (p : Program) (prevRune nextRune : Option Char)
    (agree : PikeClosureCodeAgrees p prevRune nextRune prev next insts.val)
    (tag : ∀ i ∈ insts.val, i.arg &&& restoreFlag = 0#u32)
    (x : CloseState) (flow : ControlFlow CloseState CloseOut)
    (run : closeBody insts stamp prev next pos start width x = .ok flow) :
    match flow with
    | .done o => closeView stamp x = closeResult stamp o
    | .cont y => PikeCloseTick (epsilonAt p prevRune nextRune) pos start width
        (closeView stamp x) (closeView stamp y) := by
  rcases x with ⟨q, qs, len, seen, jobs, pc, cap, cs, n⟩
  by_cases hz : pc = 0#u32
  · subst pc
    by_cases hn : n = 0#usize
    · subst n
      simp [closeBody, exec.pike_add_thread_loop.body] at run
      subst flow
      simp [closeView, closeResult, workStack, offset0]
    · simp [closeBody, exec.pike_add_thread_loop.body, hn, pikeRestoreFlag, lift] at run
      obtain ⟨n', hsub, run⟩ := pikeBindOk run
      obtain ⟨j, hj, run⟩ := pikeBindOk run
      have stack := stackPop jobs n n' j hsub hn hj
      by_cases hr : j.pc &&& restoreFlag = 0#u32
      · simp only [hr, ite_true] at run
        have hf := Result.ok_injective run
        subst flow
        simp only [closeView, stack, decodeJob, hr, ite_true]
        exact .resume
      · simp only [hr, ite_false] at run
        obtain ⟨k, hk, run⟩ := pikeBindOk run
        obtain ⟨⟨c, s⟩, hs, run⟩ := pikeBindOk run
        have hf := Result.ok_injective run
        subst flow
        have eq := (pikeStore _ _ _ _ _ _ hs).2
        have kv := pikeAddVal hk
        simp only [usizeCast32] at kv
        simp only [closeView, stack, decodeJob, hr, ite_false, eq, kv, setCell]
        exact .restore
  · simp only [closeBody, exec.pike_add_thread_loop.body, bne_iff_ne, if_pos hz, if_neg hz,
      lift, bind_ok] at run
    obtain ⟨⟨fresh, stamps⟩, hvisit, run⟩ :=
      pikeBindOk (x := exec.visit_pc seen (UScalar.cast .Usize pc) stamp) run
    rcases stampVisit seen stamps (UScalar.cast .Usize pc) stamp fresh hvisit with h | h
    · rcases h with ⟨bf, hseen, he⟩
      subst fresh
      subst stamps
      change Result.ok (ControlFlow.cont (q, qs, len, seen, jobs, 0#u32, cap, cs, n)) = .ok flow at run
      have hf := Result.ok_injective run
      subst flow
      exact .visited hz (by simpa only [usizeCast32] using hseen)
    · rcases h with ⟨rfl, hseen, hstamps⟩
      obtain ⟨inst, hi, run⟩ := pikeBindOk (x := insts.index_usize (UScalar.cast .Usize pc)) run
      have loaded : insts.val[pc.val]? = some inst := by
        simpa only [usizeCast32] using pikeIndex _ _ _ hi
      have observe := epsilonLookup p prevRune nextRune prev next insts.val agree pc inst hz loaded
      have tagged := tag inst (List.mem_of_getElem? loaded)
      simp only [prog.Inst.impl.out, prog.Inst.impl.op, lift, bind_ok] at run
      simp only [usizeCast32] at hseen hstamps
      cases hop : inst.op <;> simp only [hop] at run
      case Fail =>
        have hf := Result.ok_injective run
        subst flow
        simp only [closeView, hstamps]
        exact .reject hz hseen (observe .reject (by simp [packedEpsilon, hop]))
      case Nop =>
        have hf := Result.ok_injective run
        subst flow
        simp only [closeView, hstamps]
        exact .jump hz hseen (observe _ (by simp [packedEpsilon, hop]))
      case Alt =>
        simp only [prog.Inst.impl.arg, lift, bind_ok] at run
        by_cases ha : inst.arg = 0#u32
        · simp [ha] at run
          subst flow
          simp only [closeView, hstamps]
          simpa only [ha, ite_true] using
            (.branch (left := inst.out) (right := inst.arg) hz hseen (observe _ (by simp [packedEpsilon, hop])) :
              PikeCloseTick (epsilonAt p prevRune nextRune) pos start width _ _)
        · simp only [bne_iff_ne, if_pos ha] at run
          obtain ⟨jobs', hj, run⟩ := pikeBindOk run
          obtain ⟨n', hn, run⟩ := pikeBindOk run
          have hf := Result.ok_injective run
          subst flow
          have stack := (stackPush _ _ _ _ _ hj hn).trans (by rw [decodeBranch _ tagged])
          simp only [closeView, hstamps, stack]
          simpa only [ha, ite_false] using
            (.branch (left := inst.out) (right := inst.arg) hz hseen (observe _ (by simp [packedEpsilon, hop])) :
              PikeCloseTick (epsilonAt p prevRune nextRune) pos start width _ _)
      case Capture =>
        simp only [prog.Inst.impl.arg, lift, bind_ok] at run
        by_cases track : UScalar.cast .Usize inst.arg < width
        · simp only [track, ite_true] at run
          obtain ⟨k, hk, run⟩ := pikeBindOk run
          obtain ⟨old, hold, run⟩ := pikeBindOk run
          obtain ⟨⟨c, s⟩, hs, run⟩ := pikeBindOk run
          simp only [pikeRestoreFlag, bind_ok, lift] at run
          obtain ⟨jobs', hj, run⟩ := pikeBindOk run
          obtain ⟨n', hn, run⟩ := pikeBindOk run
          have hf := Result.ok_injective run
          subst flow
          have kv := pikeAddVal hk
          simp only [usizeCast32] at kv
          have read := pikeLoad _ _ _ _ hold
          have eq := pikeStoreAt _ _ _ _ _ _ hs (List.getElem?_eq_some_iff.mp read).choose
          have stack := (stackPush _ _ _ _ _ hj hn).trans (by rw [decodeRestore _ _ tagged])
          simp only [closeView, hstamps, eq, kv, stack]
          have bound : (UScalar.cast .Usize inst.arg).val < width.val := by scalar_tac
          rw [usizeCast32] at bound
          exact .save (slot := inst.arg) hz hseen (observe _ (by simp [packedEpsilon, hop]))
            bound (by simpa only [kv] using read)
        · simp only [track, ite_false] at run
          have hf := Result.ok_injective run
          subst flow
          simp only [closeView, hstamps]
          apply PikeCloseTick.ignoreSave (slot := inst.arg) hz hseen (observe _ (by simp [packedEpsilon, hop]))
          have bound : width.val ≤ (UScalar.cast .Usize inst.arg).val := by scalar_tac
          simpa only [usizeCast32] using bound
      case EmptyWidth =>
        simp only [prog.Inst.impl.arg, lift, bind_ok] at run
        obtain ⟨pass, hp, run⟩ := pikeBindOk run
        cases pass <;> simp at run <;> subst flow <;> simp only [closeView, hstamps]
        · exact .reject hz hseen (observe _ (by simp [packedEpsilon, hop, hp]))
        · exact .jump hz hseen (observe _ (by simp [packedEpsilon, hop, hp]))
      all_goals
        obtain ⟨⟨n', q', s'⟩, he, run⟩ := pikeBindOk run
        have hf := Result.ok_injective run
        subst flow
        have out := (pikeEnqueue _ _ _ _ _ _ _ _ _ _ _ he).2
        simp only [closeView, hstamps, out, capWindow]
        exact .ready hz hseen (observe _ (by simp [packedEpsilon, hop]))

private theorem closeTrace_refines (insts : Slice prog.Inst) (stamp : Usize) (prev next : Option U8)
    (pos start width : Usize) (p : Program) (prevRune nextRune : Option Char)
    (agree : PikeClosureCodeAgrees p prevRune nextRune prev next insts.val)
    (tag : ∀ i ∈ insts.val, i.arg &&& restoreFlag = 0#u32)
    (x : CloseState) (o : CloseOut)
    (h : PikeReturns (closeBody insts stamp prev next pos start width) x o) :
    let v := closeResult stamp o
    PikeClosure (epsilonAt p prevRune nextRune) pos start width (closeView stamp x) v.2.2.1 v.2.2.2.1 v.2.2.2.2 := by
  induction h with
  | done run =>
    have eq := closeBody_refines insts stamp prev next pos start width p prevRune nextRune agree tag _ _ run
    change closeView stamp _ = closeResult stamp _ at eq
    rw [eq]
    rcases o with ⟨_, _, _, _, _, _, _⟩
    exact .done
  | more run _ ih =>
    exact .next (closeBody_refines insts stamp prev next pos start width p prevRune nextRune agree tag _ _ run) ih

/-- A successful extracted thread addition computes the model's priority-ordered
    epsilon closure. The input and output queues are their live flat row prefixes;
    stamps are interpreted at the current boundary only. -/
theorem pike_add_thread_refines (p : Program) (insts : Slice prog.Inst)
    (prevRune nextRune : Option Char) (prev next : Option U8)
    (agree : PikeClosureCodeAgrees p prevRune nextRune prev next insts.val)
    (tag : ∀ i ∈ insts.val, i.arg &&& restoreFlag = 0#u32)
    (q q' caps caps' : Slice Usize) (qs qs' cs cs' : alloc.vec.Vec Usize)
    (len len' stamp pos start width : Usize) (seen seen' : Slice Usize) (jobs jobs' : Slice exec.Job)
    (pc : U32)
    (run : exec.pike_add_thread insts q qs len seen stamp jobs pc prev next pos caps cs start width =
      .ok (len', q', qs', seen', jobs', caps', cs')) :
    PikeClosure (epsilonAt p prevRune nextRune) pos start width
      (pc, [], stampSeen seen stamp, cells caps cs, (cells q qs).take len.val)
      (stampSeen seen' stamp) (cells caps' cs') ((cells q' qs').take len'.val) := by
  have trace : PikeReturns (closeBody insts stamp prev next pos start width)
      (q, qs, len, seen, jobs, pc, caps, cs, 0#usize) (len', q', qs', seen', jobs', caps', cs') :=
    pikeReturns _ _ _ run
  simpa [closeView, closeResult, workStack, offset0] using
    closeTrace_refines insts stamp prev next pos start width p prevRune nextRune agree tag _ _ trace

private def unwindCaptures (start : Usize) : List PikeWork → List Usize → List Usize
  | [], caps => caps
  | .visit _ :: tail, caps => unwindCaptures start tail caps
  | .restore slot old :: tail, caps => unwindCaptures start tail (setCell caps (start.val + slot.val) old)

private def originalCaptures (start : Usize) (x : PikeVisit) : List Usize :=
  unwindCaptures start x.2.1 x.2.2.2.1

private theorem closeTick_frame {code pos start width x y}
    (tick : PikeCloseTick code pos start width x y) :
    originalCaptures start x = originalCaptures start y := by
  cases tick with
  | branch _ _ _ =>
    simp only [originalCaptures]
    split <;> rfl
  | save _ _ _ _ old =>
    obtain ⟨bound, eq⟩ := List.getElem?_eq_some_iff.mp old
    simp only [originalCaptures, unwindCaptures, setCell, List.length_set, Nat.ne_of_lt bound,
      ite_false, List.set_set]
    rw [← eq, List.set_getElem_self bound]
  | _ => rfl

theorem PikeClosure.captures {code pos start width x seen caps output}
    (h : PikeClosure code pos start width x seen caps output) : originalCaptures start x = caps := by
  induction h with
  | done => rfl
  | next tick _ ih => exact (closeTick_frame tick).trans ih

private def copyCaptureView (current slots : List Usize) (row width first j : Nat) : Option Usize :=
  if first ≤ j ∧ j < width then current[row + 1 + j]? else slots[j]?

private theorem pikeRecordCopy (current : Slice Usize) (spill : alloc.vec.Vec Usize) (row width : Usize)
    {x : Slice Usize × Usize} {out : Slice Usize}
    (h : PikeReturns (fun (slots, i) => exec.pike_record_loop.body current spill row width slots i) x out) :
    out.val.length = x.1.val.length ∧ ∀ j,
      out.val[j]? = copyCaptureView (cells current spill) x.1.val row.val width.val x.2.val j := by
  induction h with
  | @done x y h =>
    rcases x with ⟨slots, i⟩
    simp only [exec.pike_record_loop.body] at h
    split at h
    · obtain ⟨_, _, h⟩ := pikeBindOk (x := row + 1#usize) h
      obtain ⟨_, _, h⟩ := pikeBindOk h
      obtain ⟨_, _, h⟩ := pikeBindOk h
      obtain ⟨_, _, h⟩ := pikeBindOk h
      obtain ⟨_, _, h⟩ := pikeBindOk h
      simp at h
    · rename_i none
      have he : slots = y := ControlFlow.done.inj (Result.ok_injective h)
      subst y
      refine ⟨rfl, fun j => ?_⟩
      have no : ¬(i.val ≤ j ∧ j < width.val) := by scalar_tac
      simp [copyCaptureView, no]
  | @more x y o h _ ih =>
    rcases x with ⟨slots, i⟩
    simp only [exec.pike_record_loop.body] at h
    split at h
    · rename_i hd
      obtain ⟨n, hn, h⟩ := pikeBindOk (x := row + 1#usize) h
      obtain ⟨k, hk, h⟩ := pikeBindOk (x := n + i) h
      obtain ⟨x, hx, h⟩ := pikeBindOk (x := exec.pike_load current spill k) h
      obtain ⟨s, hs, h⟩ := pikeBindOk (x := slots.update i x) h
      obtain ⟨i', hi, h⟩ := pikeBindOk (x := i + 1#usize) h
      have e : (s, i') = y := ControlFlow.cont.inj (Result.ok_injective h)
      subst y
      obtain ⟨bound, upd⟩ := pikeUpdate _ _ _ _ hs
      have idx : k.val = row.val + 1 + i.val := by rw [pikeAddVal hk, pikeAddVal hn, offset1]
      have next : i'.val = i.val + 1 := by rw [pikeAddVal hi, offset1]
      have looked := pikeLoad _ _ _ _ hx
      rw [idx] at looked
      refine ⟨by simpa [upd] using ih.1, fun j => ?_⟩
      have on := ih.2 j
      simp only [copyCaptureView, next, upd] at on ⊢
      rw [on]
      by_cases same : j = i.val
      · subst j
        have here : i.val ≤ i.val ∧ i.val < width.val := ⟨Nat.le_refl _, by scalar_tac⟩
        simp [here, looked, List.getElem?_set_self bound]
      · have equivalent : (i.val + 1 ≤ j ∧ j < width.val) ↔ (i.val ≤ j ∧ j < width.val) := by omega
        simp only [equivalent, List.getElem?_set_ne (Ne.symm same)]
    · simp at h

/-- Match reporting writes the group-zero span and then copies every tracked
    subcapture from the winning row. Untracked output slots are unchanged. -/
def PikeRecorded (current : List Usize) (row width pos : Usize) (slots out : List Usize) : Prop :=
  if width = 0#usize then out = slots
  else ∃ start, current[row.val + 1]? = some start ∧
    let groupZero := if 2 ≤ slots.length then (slots.set 0 start).set 1 pos else slots
    out.length = slots.length ∧ ∀ j, out[j]? = copyCaptureView current groupZero row.val width.val 2 j

private theorem pikeRecord (current slots out : Slice Usize) (spill : alloc.vec.Vec Usize)
    (row width pos : Usize) (h : exec.pike_record current spill row width pos slots = .ok out) :
    PikeRecorded (cells current spill) row width pos slots.val out.val := by
  by_cases hw : width = 0#usize
  · simp [exec.pike_record, hw] at h
    simp [PikeRecorded, hw, h]
  · simp only [exec.pike_record, bne_iff_ne, ite_eq_left hw] at h
    obtain ⟨k, hk, h⟩ := pikeBindOk (x := row + 1#usize) h
    obtain ⟨start, hs, h⟩ := pikeBindOk (x := exec.pike_load current spill k) h
    rw [record_match_refines, bind_ok] at h
    have hs' := pikeLoad _ _ _ _ hs
    rw [pikeAddVal hk, offset1] at hs'
    simp only [PikeRecorded, ite_eq_right hw]
    refine ⟨start, hs', ?_⟩
    split at h <;> rename_i hb <;> simp only [hb, ite_true, ite_false]
    · have trace := pikeReturns _ _ _ h
      simpa [Slice.set_val_eq] using pikeRecordCopy current spill row width trace
    · exact pikeRecordCopy current spill row width (pikeReturns _ _ _ h)

/-- The consuming phase observes a ready instruction as a miss, a rune
    transition with a full destination PC, or a priority cutoff. -/
inductive PikeScanAction where
  | skip | accept | consume (target : Nat)

private def modelScan (nextRune : Option Char) : Inst → PikeScanAction
  | .accept => .accept
  | .charClass rs pc => if nextRune.any (fun c => CharClass.contains c.val rs) then .consume pc else .skip
  | _ => .skip

private def isMatchOp : prog.InstOp → Bool
  | .Match => true
  | _ => false

private theorem isMatchOp_eq (op : prog.InstOp) :
    prog.InstOp.Insts.CoreCmpPartialEqInstOp.eq op .Match = .ok (isMatchOp op) := by
  cases op <;> rfl

private noncomputable def packedScan (runes : Slice U32) (rune : U32) (read : Usize)
    (inst : prog.Inst) : Result PikeScanAction := do
  if isMatchOp inst.op then .ok .accept
  else if read = 0#usize then .ok .skip
  else
    let hit ← prog.Inst.matches inst inst.op rune runes
    .ok (if hit then .consume inst.out.val else .skip)

/-- Agreement of ready instructions with the frozen Pike model's acceptance
    and character-class tests. The rune and byte width describe the same input. -/
def PikeScanCodeAgrees (p : Program) (nextRune : Option Char) (code : List prog.Inst)
    (runes : Slice U32) (rune : U32) (read : Usize) : Prop :=
  (match nextRune with
    | none => rune = prog.END_OF_INPUT ∧ read.val = 0
    | some c => rune = runeCode c ∧ read.val = c.utf8Size) ∧
  ∀ (pc : Nat) inst, code[pc]? = some inst →
    ∃ sem, p.code[pc]? = some sem ∧ packedScan runes rune read inst = .ok (modelScan nextRune sem)

private def scanAt (p : Program) (next : Option Char) (pc : Nat) : Option PikeScanAction :=
  p.code[pc]?.map (modelScan next)

private theorem scanLookup (p : Program) (nextRune : Option Char) (code : List prog.Inst)
    (runes : Slice U32) (rune : U32) (read : Usize)
    (agree : PikeScanCodeAgrees p nextRune code runes rune read) (pc : Nat) (inst : prog.Inst)
    (loaded : code[pc]? = some inst) (a : PikeScanAction) (h : packedScan runes rune read inst = .ok a) :
    scanAt p nextRune pc = some a := by
  obtain ⟨sem, hs, eq⟩ := agree.2 pc inst loaded
  simp [scanAt, hs, Result.ok_injective (eq.symm.trans h)]

/-- Observable state of the scan at a boundary. Stamps are tested at the
    destination boundary, and the next queue includes only its live rows. -/
structure PikeScanView where
  row : Usize
  current : List Usize
  seen : Nat → Bool
  next : List Usize
  matched : Bool
  slots : List Usize
  cutoff : Bool

/-- Advance one ready row. An accept sets the cutoff and preserves exactly
    the next rows already gathered from higher-priority threads. -/
inductive PikeScanTick (code : Nat → Option PikeScanAction) (nextCode : Nat → Option PikeEpsilon)
    (len width pos dest : Usize) : PikeScanView → PikeScanView → Prop where
  | skip (openRow : v.row.val < len.val) (uncut : v.cutoff = false)
      (read : v.current[v.row.val]? = some pc) (op : code pc.val = some .skip)
      (advance : row'.val = v.row.val + (width.val + 1)) :
      PikeScanTick code nextCode len width pos dest v { v with row := row' }
  | accept (openRow : v.row.val < len.val) (uncut : v.cutoff = false)
      (read : v.current[v.row.val]? = some pc) (op : code pc.val = some .accept)
      (record : PikeRecorded v.current v.row width pos v.slots slots')
      (advance : row'.val = v.row.val + (width.val + 1)) :
      PikeScanTick code nextCode len width pos dest v
        { v with row := row', matched := true, cutoff := true, slots := slots' }
  | consume {target : U32} (openRow : v.row.val < len.val) (uncut : v.cutoff = false)
      (read : v.current[v.row.val]? = some pc) (op : code pc.val = some (.consume target.val))
      (capStart : start.val = v.row.val + 1)
      (close : PikeClosure nextCode dest start width (target, [], v.seen, v.current, v.next)
        seen' v.current next')
      (advance : row'.val = v.row.val + (width.val + 1)) :
      PikeScanTick code nextCode len width pos dest v
        { v with row := row', seen := seen', next := next' }

/-- Scan the active rows in priority order, stopping at the first accept or
    exhaustion. The only match record is the one selected by `accept`. -/
inductive PikeScan (code : Nat → Option PikeScanAction) (nextCode : Nat → Option PikeEpsilon)
    (len width pos dest : Usize) : PikeScanView → PikeScanView → Prop where
  | done (stopped : len.val ≤ v.row.val ∨ v.cutoff = true) : PikeScan code nextCode len width pos dest v v
  | more (step : PikeScanTick code nextCode len width pos dest x y)
      (rest : PikeScan code nextCode len width pos dest y z) : PikeScan code nextCode len width pos dest x z

private abbrev StepOut := Slice Usize × Slice exec.Job × Slice Usize × alloc.vec.Vec Usize × Slice Usize ×
  alloc.vec.Vec Usize × Bool × Slice Usize × Usize × Bool

private abbrev StepState := Slice Usize × Slice exec.Job × Slice Usize × alloc.vec.Vec Usize × Slice Usize ×
  alloc.vec.Vec Usize × Bool × Slice Usize × Usize × Bool × Usize

private def scanView (stamp : Usize) (x : StepState) : PikeScanView :=
  let (seen, _, current, cs, next, ns, matched, slots, nextLen, final, row) := x
  ⟨row, cells current cs, stampSeen seen stamp, (cells next ns).take nextLen.val,
    matched, slots.val, final⟩

private def scanResult (stamp row : Usize) (x : StepOut) : PikeScanView :=
  let (seen, _, current, cs, next, ns, matched, slots, nextLen, final) := x
  ⟨row, cells current cs, stampSeen seen stamp, (cells next ns).take nextLen.val,
    matched, slots.val, final⟩

private structure StepConfig where
  insts : Slice prog.Inst
  runes : Slice U32
  bytes : Slice U8
  pos : Usize
  base : Usize
  len : Usize
  width : Usize
  stride : Usize
  rune : U32
  read : Usize

private noncomputable def scanBody (cfg : StepConfig) (x : StepState) : Result (ControlFlow StepState StepOut) :=
  let (stamps, jobs, current, cs, next, ns, matched, slots, nextLen, final, row) := x
  exec.pike_step_loop.body cfg.insts cfg.runes cfg.bytes cfg.pos cfg.base cfg.len cfg.width cfg.stride
    cfg.rune cfg.read stamps jobs current cs next ns matched slots nextLen final row

private def scanCont (row stride : Usize) (s : StepOut) : Result (ControlFlow StepState StepOut) := do
  let (stamps, jobs, current, cs, next, ns, matched, slots, nextLen, final) := s
  let row' ← row + stride
  .ok (.cont (stamps, jobs, current, cs, next, ns, matched, slots, nextLen, final, row'))

private theorem scanCont_refines (row stride width : Usize) (s : StepOut)
    (flow : ControlFlow StepState StepOut) (hs : stride.val = width.val + 1)
    (h : scanCont row stride s = .ok flow) :
    ∃ row', row'.val = row.val + (width.val + 1) ∧
      flow = .cont (s.1, s.2.1, s.2.2.1, s.2.2.2.1, s.2.2.2.2.1, s.2.2.2.2.2.1,
        s.2.2.2.2.2.2.1, s.2.2.2.2.2.2.2.1, s.2.2.2.2.2.2.2.2.1,
        s.2.2.2.2.2.2.2.2.2, row') := by
  rcases s with ⟨_, _, _, _, _, _, _, _, _, _⟩
  simp only [scanCont] at h
  obtain ⟨row', ha, he⟩ := pikeBindOk (x := row + stride) h
  exact ⟨row', by rw [pikeAddVal ha, hs], (Result.ok_injective he).symm⟩

private theorem scanBody_refines (cfg : StepConfig) (p : Program)
    (currentRune followingRune : Option Char) (afterByte nextByte : Option U8) (dest stamp : Usize)
    (strideEq : cfg.stride.val = cfg.width.val + 1)
    (targetEq : (cfg.pos + cfg.read : Result Usize) = .ok dest)
    (targetContext : exec.pike_context cfg.bytes dest = .ok (afterByte, nextByte))
    (targetStamp : (cfg.base + dest : Result Usize) = .ok stamp)
    (code : PikeScanCodeAgrees p currentRune cfg.insts.val cfg.runes cfg.rune cfg.read)
    (nextCode : PikeClosureCodeAgrees p currentRune followingRune afterByte nextByte cfg.insts.val)
    (tag : ∀ i ∈ cfg.insts.val, i.arg &&& restoreFlag = 0#u32)
    (x : StepState) (flow : ControlFlow StepState StepOut)
    (h : scanBody cfg x = .ok flow) :
    match flow with
    | .done o => scanView stamp x = scanResult stamp (scanView stamp x).row o ∧
        (cfg.len.val ≤ (scanView stamp x).row.val ∨ (scanView stamp x).cutoff = true)
    | .cont y => PikeScanTick (scanAt p currentRune) (epsilonAt p currentRune followingRune)
        cfg.len cfg.width cfg.pos dest (scanView stamp x) (scanView stamp y) := by
  rcases x with ⟨stamps, jobs, current, cs, next, ns, matched, slots, nextLen, final, row⟩
  unfold scanBody at h
  simp only [exec.pike_step_loop.body] at h
  by_cases hr : row < cfg.len
  · rw [ite_eq_left hr] at h
    cases final with
    | true =>
      simp at h
      subst flow
      exact ⟨rfl, .inr rfl⟩
    | false =>
      simp only [Bool.false_eq_true, ite_false] at h
      obtain ⟨pc, hp, h⟩ := pikeBindOk (x := exec.pike_load current cs row) h
      obtain ⟨inst, hi, h⟩ := pikeBindOk (x := cfg.insts.index_usize pc) h
      have pcRead := pikeLoad _ _ _ _ hp
      have lookup := scanLookup p currentRune cfg.insts.val cfg.runes cfg.rune cfg.read
        code pc.val inst (pikeIndex _ _ _ hi)
      have rowBound : row.val < cfg.len.val := by scalar_tac
      simp only [prog.Inst.impl.op, isMatchOp_eq, bind_ok] at h
      cases accept : isMatchOp inst.op with
      | true =>
        simp only [accept, ite_true] at h
        change (do
          let s ← (do let out ← exec.pike_record current cs row cfg.width cfg.pos slots
                      .ok (stamps, jobs, current, cs, next, ns, true, out, nextLen, true) : Result StepOut)
          scanCont row cfg.stride s) = .ok flow at h
        obtain ⟨s, hm, h⟩ := pikeBindOk h
        obtain ⟨out, hrecord, he⟩ := pikeBindOk (x := exec.pike_record current cs row cfg.width cfg.pos slots) hm
        have e := Result.ok_injective he
        subst s
        obtain ⟨row', advance, eq⟩ := scanCont_refines row cfg.stride cfg.width
          (stamps, jobs, current, cs, next, ns, true, out, nextLen, true) flow strideEq h
        subst flow
        exact .accept rowBound rfl pcRead (lookup _ (by simp [packedScan, accept]))
          (pikeRecord _ _ _ _ _ _ _ hrecord) advance
      | false =>
        simp only [accept, Bool.false_eq_true, ite_false] at h
        by_cases eof : cfg.read = 0#usize
        · simp only [bne_iff_ne, ite_eq_right (not_not_intro eof), bind_tc_ok, bind_ok] at h
          change (do
            let s ← Result.ok (stamps, jobs, current, cs, next, ns, matched, slots, nextLen, false)
            scanCont row cfg.stride s) = .ok flow at h
          rw [bind_tc_ok] at h
          obtain ⟨row', advance, eq⟩ := scanCont_refines row cfg.stride cfg.width
            (stamps, jobs, current, cs, next, ns, matched, slots, nextLen, false) flow strideEq h
          subst flow
          exact .skip rowBound rfl pcRead (lookup _ (by simp [packedScan, accept, eof])) advance
        · simp only [bne_iff_ne, ite_eq_left eof] at h
          let miss := (stamps, jobs, current, cs, next, ns, nextLen)
          let closeHit (hit : Bool) : Result (Slice Usize × Slice exec.Job × Slice Usize × alloc.vec.Vec Usize ×
              Slice Usize × alloc.vec.Vec Usize × Usize) := do
            if hit then
              let dest ← cfg.pos + cfg.read
              let (prev, nb) ← exec.pike_context cfg.bytes dest
              let t ← cfg.base + dest
              let out ← prog.Inst.impl.out inst
              let start ← row + 1#usize
              let (n, q, qs, seen, j, c, s) ←
                exec.pike_add_thread cfg.insts next ns nextLen stamps t jobs out prev nb dest current cs start cfg.width
              .ok (seen, j, c, s, q, qs, n)
            else .ok miss
          let commit (m : Slice Usize × Slice exec.Job × Slice Usize × alloc.vec.Vec Usize ×
              Slice Usize × alloc.vec.Vec Usize × Usize) : StepOut :=
            let (seen, j, c, s, q, qs, n) := m
            (seen, j, c, s, q, qs, matched, slots, n, false)
          change (do
            let s ← (do
              let q ← (do let hit ← prog.Inst.matches inst inst.op cfg.rune cfg.runes; closeHit hit)
              .ok (commit q))
            scanCont row cfg.stride s) = .ok flow at h
          obtain ⟨s, ha, h⟩ := pikeBindOk h
          obtain ⟨m, hb, ha⟩ := pikeBindOk ha
          have he := Result.ok_injective ha
          subst s
          obtain ⟨hit, hhit, hb⟩ := pikeBindOk (x := prog.Inst.matches inst inst.op cfg.rune cfg.runes) hb
          cases hit with
          | false =>
            have eq := Result.ok_injective (show Result.ok miss = .ok m from hb)
            subst m
            obtain ⟨row', advance, eq⟩ := scanCont_refines row cfg.stride cfg.width
              (commit miss) flow strideEq h
            subst flow
            exact .skip rowBound rfl pcRead (lookup _ (by simp [packedScan, accept, eof, hhit])) advance
          | true =>
            simp only [closeHit, ite_true, targetEq, targetContext, targetStamp, prog.Inst.impl.out, bind_tc_ok, bind_ok] at hb
            obtain ⟨start, hs, hb⟩ := pikeBindOk (x := row + 1#usize) hb
            obtain ⟨⟨nextLen', next', ns', stamps', jobs', current', cs'⟩, hclose, hb⟩ :=
              pikeBindOk (x := exec.pike_add_thread cfg.insts next ns nextLen stamps stamp jobs inst.out
                afterByte nextByte dest current cs start cfg.width) hb
            have eq := Result.ok_injective hb
            subst m
            have close := pike_add_thread_refines p cfg.insts currentRune followingRune afterByte nextByte
              nextCode tag next next' current current' ns ns' cs cs' nextLen nextLen' stamp dest start
              cfg.width stamps stamps' jobs jobs' inst.out hclose
            have frame : cells current cs = cells current' cs' := close.captures
            rw [← frame] at close
            obtain ⟨row', advance, eq⟩ := scanCont_refines row cfg.stride cfg.width
              (stamps', jobs', current', cs', next', ns', matched, slots, nextLen', false) flow strideEq h
            subst flow
            simp only [scanView, ← frame]
            exact .consume (target := inst.out) rowBound rfl pcRead
              (lookup _ (by simp [packedScan, accept, eof, hhit]))
              (by rw [pikeAddVal hs, offset1]) close advance
  · rw [ite_eq_right hr] at h
    have hf := Result.ok_injective h
    subst flow
    exact ⟨rfl, .inl (by dsimp [scanView]; scalar_tac)⟩

private theorem scanTrace_refines (cfg : StepConfig) (p : Program)
    (currentRune followingRune : Option Char) (afterByte nextByte : Option U8) (dest stamp : Usize)
    (strideEq : cfg.stride.val = cfg.width.val + 1)
    (targetEq : (cfg.pos + cfg.read : Result Usize) = .ok dest)
    (targetContext : exec.pike_context cfg.bytes dest = .ok (afterByte, nextByte))
    (targetStamp : (cfg.base + dest : Result Usize) = .ok stamp)
    (code : PikeScanCodeAgrees p currentRune cfg.insts.val cfg.runes cfg.rune cfg.read)
    (nextCode : PikeClosureCodeAgrees p currentRune followingRune afterByte nextByte cfg.insts.val)
    (tag : ∀ i ∈ cfg.insts.val, i.arg &&& restoreFlag = 0#u32)
    (x : StepState) (o : StepOut) (h : PikeReturns (scanBody cfg) x o) :
    ∃ endRow, PikeScan (scanAt p currentRune) (epsilonAt p currentRune followingRune)
      cfg.len cfg.width cfg.pos dest (scanView stamp x) (scanResult stamp endRow o) := by
  have step := scanBody_refines cfg p currentRune followingRune afterByte nextByte dest stamp
    strideEq targetEq targetContext targetStamp code nextCode tag
  induction h with
  | @done x y h =>
    obtain ⟨eq, stop⟩ := step _ _ h
    refine ⟨(scanView stamp x).row, ?_⟩
    rw [← eq]
    exact .done stop
  | more h _ ih =>
    obtain ⟨row, rest⟩ := ih
    exact ⟨row, .more (step _ _ h) rest⟩

private def mayStart (first next : Option U8) : Bool :=
  match first with
  | none => true
  | some b => match next with
    | none => false
    | some nb => decide (b = nb)

private theorem mayStart_refines (first next : Option U8) :
    exec.pike_prefix_allows_start first next = .ok (mayStart first next) := by
  cases first <;> cases next <;> rfl

private def seedGate (matched : Bool) (pos latest : Usize) (first next : Option U8) : Bool :=
  if matched then false else if pos ≤ latest then mayStart first next else false

private abbrev SeedOut := Slice Usize × Slice exec.Job × Slice Usize × Slice Usize × alloc.vec.Vec Usize × Usize

private def seedRows (insts : Slice prog.Inst) (root : U32) (first prev next : Option U8)
    (pos latest stamp : Usize) (stamps : Slice Usize) (jobs : Slice exec.Job)
    (initial current : Slice Usize) (cs : alloc.vec.Vec Usize) (len : Usize) (matched : Bool) : Result SeedOut := do
  if matched then .ok (stamps, jobs, initial, current, cs, len)
  else if pos ≤ latest then
    let allow ← exec.pike_prefix_allows_start first next
    if allow then
      let init ← if initial.len != 0#usize then initial.update 0#usize pos else .ok initial
      let (len', current', cs', stamps', jobs', init', _) ←
        exec.pike_add_thread insts current cs len stamps stamp jobs root prev next pos init noSpill 0#usize initial.len
      .ok (stamps', jobs', init', current', cs', len')
    else .ok (stamps, jobs, initial, current, cs, len)
  else .ok (stamps, jobs, initial, current, cs, len)

/-- A new start is appended after pre-existing threads, sharing their current
    stamp. When admission is disabled, the existing closure is unchanged. -/
def PikeSeeded (code : Nat → Option PikeEpsilon) (enabled : Bool) (pos width : Usize) (root : U32)
    (initial : List Usize) (seen seen' : Nat → Bool) (current current' : List Usize) : Prop :=
  if enabled then PikeClosure code pos 0#usize width
    (root, [], seen, initial.set 0 pos, current) seen' (initial.set 0 pos) current'
  else seen' = seen ∧ current' = current

private theorem seedRows_refines (p : Program) (insts : Slice prog.Inst) (root : U32)
    (prevRune currentRune : Option Char) (first prev next : Option U8)
    (pos latest stamp : Usize) (stamps stamps' : Slice Usize) (jobs jobs' : Slice exec.Job)
    (initial initial' current current' : Slice Usize) (cs cs' : alloc.vec.Vec Usize) (len len' : Usize)
    (matched : Bool) (code : PikeClosureCodeAgrees p prevRune currentRune prev next insts.val)
    (tag : ∀ i ∈ insts.val, i.arg &&& restoreFlag = 0#u32)
    (h : seedRows insts root first prev next pos latest stamp stamps jobs initial current cs len matched =
      .ok (stamps', jobs', initial', current', cs', len')) :
    PikeSeeded (epsilonAt p prevRune currentRune) (seedGate matched pos latest first next)
      pos initial.len root initial.val (stampSeen stamps stamp) (stampSeen stamps' stamp)
      ((cells current cs).take len.val) ((cells current' cs').take len'.val) := by
  cases matched with
  | true => simp_all [seedRows, seedGate, PikeSeeded]
  | false =>
    by_cases hl : pos ≤ latest
    · cases he : mayStart first next with
      | false => simp_all [seedRows, seedGate, PikeSeeded, mayStart_refines]
      | true =>
        simp only [seedRows, Bool.false_eq_true, ite_false, ite_eq_left hl, mayStart_refines, bind_ok,
          he, ite_true] at h
        obtain ⟨init, hi, h⟩ := pikeBindOk h
        obtain ⟨⟨n, q, qs, seen, j, i, spill⟩, run, h⟩ := pikeBindOk
          (x := exec.pike_add_thread insts current cs len stamps stamp jobs root prev next pos init noSpill 0#usize initial.len) h
        have ei : (seen, j, i, q, qs, n) = (stamps', jobs', initial', current', cs', len') :=
          Result.ok_injective h
        simp only [Prod.mk.injEq] at ei
        obtain ⟨_, _, _, _, _, _⟩ := ei
        subst seen j i q qs n
        have inVal : init.val = initial.val.set 0 pos := by
          by_cases zero : initial.len = 0#usize
          · have n : initial.val.length = 0 := by scalar_tac
            have el := List.length_eq_zero_iff.mp n
            simp [zero] at hi
            simp [← hi, el]
          · simp only [bne_iff_ne, ite_eq_left zero] at hi
            simpa only [offset0] using (pikeUpdate _ _ _ _ hi).2
        have close := pike_add_thread_refines p insts prevRune currentRune prev next code tag
          current current' init initial' cs cs' noSpill spill len len' stamp pos 0#usize initial.len
          stamps stamps' jobs jobs' root run
        have frame : cells init noSpill = cells initial' spill := close.captures
        rw [← frame] at close
        have flat : cells init noSpill = initial.val.set 0 pos := by simpa [cells, noSpill] using inVal
        simpa [PikeSeeded, seedGate, hl, he, flat] using close
    · simp_all [seedRows, seedGate, PikeSeeded]

/-- A successful extracted Pike step first adds the admitted start, then scans
    the ready rows at the decoded rune and closes only successors that outrank
    the first accept. At EOF, or when the accepted result cannot be displaced,
    the output status stops the kernel. -/
theorem pike_step_refines (p : Program) (insts : Slice prog.Inst) (runes : Slice U32) (root : U32)
    (bytes : Slice U8) (first prev next afterByte nextByte : Option U8)
    (prevRune currentRune followingRune : Option Char)
    (pos latest stop base stamp dest destStamp : Usize) (rune : U32) (read : Usize)
    (stamps stamps' : Slice Usize) (jobs jobs' : Slice exec.Job)
    (initial initial' current current' nextQ nextQ' slots slots' : Slice Usize)
    (cs cs' ns ns' : alloc.vec.Vec Usize) (len len' : Usize) (matched matched' done : Bool)
    (sourceContext : exec.pike_context bytes pos = .ok (prev, next))
    (sourceStamp : (base + pos : Result Usize) = .ok stamp)
    (input : exec.pike_input bytes pos stop = .ok (rune, read))
    (targetEq : (pos + read : Result Usize) = .ok dest)
    (targetContext : exec.pike_context bytes dest = .ok (afterByte, nextByte))
    (targetStamp : (base + dest : Result Usize) = .ok destStamp)
    (sourceCode : PikeClosureCodeAgrees p prevRune currentRune prev next insts.val)
    (scanCode : PikeScanCodeAgrees p currentRune insts.val runes rune read)
    (targetCode : PikeClosureCodeAgrees p currentRune followingRune afterByte nextByte insts.val)
    (tag : ∀ i ∈ insts.val, i.arg &&& restoreFlag = 0#u32)
    (h : exec.pike_step insts runes root bytes first pos latest stop base stamps jobs initial current cs
      nextQ ns len matched slots = .ok ((len', matched', done, read), stamps', jobs', initial',
        current', cs', nextQ', ns', slots')) :
    ∃ live seeded active row cutoff,
      PikeSeeded (epsilonAt p prevRune currentRune) (seedGate matched pos latest first next)
        pos initial.len root initial.val (stampSeen stamps stamp) (stampSeen seeded stamp)
        ((cells current cs).take len.val) (active.take live.val) ∧
      PikeScan (scanAt p currentRune) (epsilonAt p currentRune followingRune) live initial.len pos dest
        ⟨0#usize, active, stampSeen seeded destStamp, [], matched, slots.val, false⟩
        ⟨row, cells current' cs', stampSeen stamps' destStamp, (cells nextQ' ns').take len'.val,
          matched', slots'.val, cutoff⟩ ∧
      done = (decide (read = 0#usize) || cutoff && (decide (initial.len = 0#usize) || decide (len' = 0#usize))) := by
  simp only [exec.pike_step, sourceContext, sourceStamp, input, bind_ok] at h
  obtain ⟨stride, hs, h⟩ := pikeBindOk (x := initial.len + 1#usize) h
  obtain ⟨⟨seeded, seedJobs, init, active, activeSpill, live⟩, hseed, h⟩ := pikeBindOk
    (x := seedRows insts root first prev next pos latest stamp stamps jobs initial current cs len matched) h
  obtain ⟨⟨seen, js, curr, currSpill, q, qs, m, s, n, cutoff⟩, hloop, h⟩ := pikeBindOk
    (x := exec.pike_step_loop insts runes bytes pos base seeded seedJobs active activeSpill nextQ ns live matched slots
      initial.len stride rune read 0#usize false 0#usize) h
  have e : ((n, m, (decide (read = 0#usize) || cutoff && (decide (initial.len = 0#usize) || decide (n = 0#usize))), read),
      seen, js, init, curr, currSpill, q, qs, s) =
      ((len', matched', done, read), stamps', jobs', initial', current', cs', nextQ', ns', slots') := by
    by_cases eof : read = 0#usize <;> cases cutoff <;> by_cases zero : initial.len = 0#usize <;>
      simpa [eof, zero, beq_iff_eq] using h
  simp only [Prod.mk.injEq] at e
  obtain ⟨⟨_, _, hdone, -⟩, _, _, _, _, _, _, _, _⟩ := e
  subst n m seen js init curr currSpill q qs s
  have seed := seedRows_refines p insts root prevRune currentRune first prev next pos latest stamp
    stamps seeded jobs seedJobs initial initial' current active cs activeSpill len live matched sourceCode tag hseed
  let cfg : StepConfig := ⟨insts, runes, bytes, pos, base, live, initial.len, stride, rune, read⟩
  have trace : PikeReturns (scanBody cfg) (seeded, seedJobs, active, activeSpill, nextQ, ns, matched, slots, 0#usize, false, 0#usize)
      (stamps', jobs', current', cs', nextQ', ns', matched', slots', len', cutoff) := pikeReturns _ _ _ hloop
  obtain ⟨row, scan⟩ := scanTrace_refines cfg p currentRune followingRune afterByte nextByte dest destStamp
    (by simpa only [cfg, pikeAddVal hs, offset1]) targetEq targetContext targetStamp scanCode targetCode tag _ _ trace
  exact ⟨live, seeded, cells active activeSpill, row, cutoff, seed,
    by simpa [cfg, scanView, scanResult] using scan, hdone.symm⟩

#print axioms pike_step_refines

#print axioms pike_add_thread_refines
#print axioms PikeClosure.captures

#print axioms pikeLoad
#print axioms pikeStore

#print axioms pike_record_span
#print axioms pike_kernel_empty_accept_witness

end GoRegexSpec.Aeneas
