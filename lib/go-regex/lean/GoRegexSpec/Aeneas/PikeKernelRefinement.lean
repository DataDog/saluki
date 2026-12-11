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

#print axioms pike_record_span
#print axioms pike_kernel_empty_accept_witness

end GoRegexSpec.Aeneas
