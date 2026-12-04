import GoRegexSpec.Aeneas.RustMirRefinement

open Aeneas Aeneas.Std Result

namespace GoRegexSpec.Aeneas

open GoRegexMIR

private theorem scalarEq {ty : UScalarTy} {a b : UScalar ty} (h : a.bv = b.bv) : a = b := by
  cases a; cases b; cases h; rfl

private theorem success {α : Type} {r : Result α} {p : α → Prop} (h : r ⦃ p ⦄) :
    ∃ x, r = ok x ∧ p x := by
  induction r using Result.cases with
  | ret x => exact ⟨x, rfl, (WP.spec_ok x).mp h⟩
  | vis e k => exact ((WP.spec_vis e k).mp h).elim
  | div => exact (WP.spec_div.mp h).elim

private def packInline (n : U32) : Std.Array U8 3#usize :=
  Std.Array.make 3#usize [⟨n.bv.extractLsb' 0 8⟩, ⟨n.bv.extractLsb' 8 8⟩, ⟨n.bv.extractLsb' 16 8⟩]

/-- The instruction stores three little-endian bytes, with the top byte implicitly zero. -/
def instInlineValue (i : prog.Inst) : U32 :=
  ⟨0#8 ++ i.inline.val[2]!.bv ++ i.inline.val[1]!.bv ++ i.inline.val[0]!.bv⟩

private theorem unpackBytes (a b c : U8) :
    (core.num.U32.from_le_bytes (Std.Array.make 4#usize [a, b, c, 0#u8])).bv =
      0#8 ++ c.bv ++ b.bv ++ a.bv := by
  change BitVec.fromLEBytes [a.bv, b.bv, c.bv, 0#8] = _
  simp only [BitVec.fromLEBytes, List.length_cons, List.length_nil, Nat.reduceMul, Nat.reduceAdd]
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  rw [BitVec.getLsbD_append (x := 0#8 ++ c.bv ++ b.bv) (y := a.bv),
    BitVec.getLsbD_append (x := 0#8 ++ c.bv) (y := b.bv),
    BitVec.getLsbD_append (x := 0#8) (y := c.bv)]
  by_cases h0 : k < 8
  · simp (disch := omega) [h0]
  · by_cases h1 : k < 16
    · have hk0 : k - 8 < 8 := by omega
      simp (disch := omega) [h0, hk0]
    · have hk0 : ¬ k - 8 < 8 := by omega
      by_cases h2 : k < 24
      · have hk1 : k - 8 - 8 < 8 := by omega
        simp (disch := omega) [h0, hk0, hk1]
      · have hk1 : ¬ k - 8 - 8 < 8 := by omega
        simp (disch := omega) [h0, hk0, hk1]

private theorem packBytes (n : U32) :
    core.num.U32.to_le_bytes n = Std.Array.make 4#usize
      [⟨n.bv.extractLsb' 0 8⟩, ⟨n.bv.extractLsb' 8 8⟩,
       ⟨n.bv.extractLsb' 16 8⟩, ⟨n.bv.extractLsb' 24 8⟩] := by
  apply (Std.Array.eq_iff _ _).mpr
  simp [core.num.U32.to_le_bytes, BitVec.toLEBytes]
  repeat' apply And.intro
  all_goals
    apply BitVec.eq_of_getLsbD_eq
    intro k hk
    simp (disch := omega) [Nat.add_comm, Nat.add_left_comm]

private theorem casesInline (bytes : Std.Array U8 3#usize) :
    ∃ a b c, bytes = Std.Array.make 3#usize [a, b, c] := by
  have h : bytes.val.length = 3 := bytes.property
  refine ⟨bytes.val[0]'(by omega), bytes.val[1]'(by omega), bytes.val[2]'(by omega), ?_⟩
  exact (Std.Array.eq_iff _ _).mpr (List.eq_getElem_of_length_eq_three _ h)

/-- Packing preserves every input field and initializes the outgoing edge to zero. -/
theorem inst_new_refines (op : prog.InstOp) (arg start len : U32) (h : len.val < 2 ^ 24) :
    prog.Inst.new op arg start len = .ok ⟨0#u32, arg, start, op, packInline len⟩ := by
  have hlt : len < 16777216#u32 := h
  have hs : (1#u32 <<< 24#i32) = ok 16777216#u32 := rfl
  unfold prog.Inst.new
  simp only [hs, bind_ok, (massert_ok _).2 hlt, lift, packBytes]
  simp [Std.Array.index_usize, packInline]

/-- All three direct readers and the branch update are total, with the stated frame. -/
theorem inst_accessors_refine (i : prog.Inst) (out arg : U32) :
    prog.Inst.impl.op i = .ok i.op ∧ prog.Inst.impl.out i = .ok i.out ∧
    prog.Inst.impl.arg i = .ok i.arg ∧ prog.Inst.set_branches i out arg = .ok {i with out, arg} :=
  ⟨rfl, rfl, rfl, rfl⟩

theorem inst_inline_refines (i : prog.Inst) :
    prog.Inst.impl.inline i = .ok (instInlineValue i) := by
  obtain ⟨a, b, c, h⟩ := casesInline i.inline
  simp [prog.Inst.impl.inline, instInlineValue, h, Std.Array.index_usize]
  exact scalarEq (unpackBytes a b c)

private theorem inlineBound (i : prog.Inst) : (instInlineValue i).val < 2 ^ 24 := by
  change (0#8 ++ i.inline.val[2]!.bv ++ i.inline.val[1]!.bv ++ i.inline.val[0]!.bv).toNat < _
  rw [BitVec.toNat_lt_iff_getLsbD_eq_false 24 (by decide)]
  intro k
  simp only [BitVec.getLsbD_append]
  simp (disch := omega)

private theorem unpackPack (op : prog.InstOp) (out arg start len : U32) (h : len.val < 2 ^ 24) :
    instInlineValue ⟨out, arg, start, op, packInline len⟩ = len := by
  apply scalarEq
  change 0#8 ++ len.bv.extractLsb' 16 8 ++ len.bv.extractLsb' 8 8 ++ len.bv.extractLsb' 0 8 = len.bv
  apply BitVec.eq_of_getLsbD_eq
  intro k hk
  simp only [BitVec.getLsbD_append, BitVec.getLsbD_extractLsb']
  by_cases h0 : k < 8
  · simp (disch := omega) [h0]
  · by_cases h1 : k < 16
    · have hk0 : k - 8 < 8 := by omega
      simp [h0, hk0, show 8 + (k - 8) = k by omega]
    · have hk0 : ¬ k - 8 < 8 := by omega
      by_cases h2 : k < 24
      · have hk1 : k - 8 - 8 < 8 := by omega
        simp [h0, hk0, hk1, show 16 + (k - 8 - 8) = k by omega]
      · have hk1 : ¬ k - 8 - 8 < 8 := by omega
        have hz := (BitVec.toNat_lt_iff_getLsbD_eq_false 24 (by decide)).mp h (k - 24)
        rw [show 24 + (k - 24) = k by omega] at hz
        simp [h0, hk0, hk1, hz]

private theorem packUnpack (i : prog.Inst) : packInline (instInlineValue i) = i.inline := by
  obtain ⟨a, b, c, h⟩ := casesInline i.inline
  unfold packInline instInlineValue
  rw [h]
  apply (Std.Array.eq_iff _ _).mpr
  change [(⟨(0#8 ++ c.bv ++ b.bv ++ a.bv).extractLsb' 0 8⟩ : U8),
    ⟨(0#8 ++ c.bv ++ b.bv ++ a.bv).extractLsb' 8 8⟩,
    ⟨(0#8 ++ c.bv ++ b.bv ++ a.bv).extractLsb' 16 8⟩] = [a, b, c]
  rw [BitVec.extractLsb'_append_eq_right,
    BitVec.extractLsb'_append_eq_of_le (show 8 ≤ 8 by decide), BitVec.extractLsb'_append_eq_right,
    BitVec.extractLsb'_append_eq_of_le (show 8 ≤ 16 by decide),
    BitVec.extractLsb'_append_eq_of_le (show 8 ≤ 8 by decide), BitVec.extractLsb'_append_eq_right]

/-- Constructor and reader round trip every representable operand, including bit 23. -/
theorem inst_pack_round_trip (op : prog.InstOp) (arg start len : U32) (h : len.val < 2 ^ 24) :
    (do let i ← prog.Inst.new op arg start len
        let op' ← prog.Inst.impl.op i
        let out' ← prog.Inst.impl.out i
        let arg' ← prog.Inst.impl.arg i
        let len' ← prog.Inst.impl.inline i
        .ok (op', out', arg', i.rune_start, len')) = .ok (op, 0#u32, arg, start, len) := by
  simp only [inst_new_refines _ _ _ _ h, prog.Inst.impl.op, prog.Inst.impl.out, prog.Inst.impl.arg,
    bind_tc_eq, bind_ok, inst_inline_refines, unpackPack _ _ _ _ _ h]

/-- Decoding and reconstructing a packed instruction, including an already patched Out, is lossless. -/
theorem inst_unpack_round_trip (i : prog.Inst) :
    (do let op ← prog.Inst.impl.op i
        let out ← prog.Inst.impl.out i
        let arg ← prog.Inst.impl.arg i
        let len ← prog.Inst.impl.inline i
        let j ← prog.Inst.new op arg i.rune_start len
        prog.Inst.set_branches j out arg) = .ok i := by
  simp only [prog.Inst.impl.op, prog.Inst.impl.out, prog.Inst.impl.arg, inst_inline_refines,
    bind_tc_eq, bind_ok, inst_new_refines _ _ _ _ (inlineBound i), prog.Inst.set_branches, packUnpack]

def InstRuneRangeValid (i : prog.Inst) (pool : Slice U32) : Prop :=
  i.rune_start.val + (instInlineValue i).val ≤ pool.val.length

/-- The native slice operation returns exactly the packed half-open rune range. -/
theorem inst_runes_refines (i : prog.Inst) (pool : Slice U32) (h : InstRuneRangeValid i pool) :
    ∃ rs, prog.Inst.runes i pool = .ok rs ∧
      rs.val = pool.val.slice i.rune_start.val (i.rune_start.val + (instInlineValue i).val) := by
  unfold InstRuneRangeValid at h
  have hs := U32.cast_Usize_val_eq i.rune_start
  have hl := U32.cast_Usize_val_eq (instInlineValue i)
  unfold prog.Inst.runes
  simp only [inst_inline_refines, lift, bind_ok, Slice.index_SliceIndexRangeUsizeSliceInst]
  have hsum : (UScalar.cast .Usize i.rune_start).val +
      (UScalar.cast .Usize (instInlineValue i)).val ≤ Usize.max := by scalar_tac
  obtain ⟨stop, e, hn⟩ := success (UScalar.add_spec (ty := .Usize)
    (x := UScalar.cast .Usize i.rune_start) (y := UScalar.cast .Usize (instInlineValue i))
    (by simpa only [UScalar.max_USize_eq] using hsum))
  rw [e, bind_ok]
  have hstart : UScalar.cast .Usize i.rune_start ≤ stop := by scalar_tac
  have hstop : stop ≤ pool.length := by scalar_tac
  obtain ⟨rs, er, hv, _⟩ := success
    (core.slice.index.SliceIndexRangeUsizeSlice.index.step_spec
      ⟨UScalar.cast .Usize i.rune_start, stop⟩ pool hstart hstop)
  exact ⟨rs, er, by simpa only [hs, hl, hn] using hv⟩

#print axioms inst_new_refines
#print axioms inst_accessors_refine
#print axioms inst_inline_refines
#print axioms inst_pack_round_trip
#print axioms inst_unpack_round_trip
#print axioms inst_runes_refines

end GoRegexSpec.Aeneas
