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

private def withPc (pc : U16) (pending : List U16) : List U16 :=
  if pc = 0#u16 then pending else pc :: pending

private def pendingList (pc root : U16) (seeds stack : List U16) (restart : Bool)
    (depth index : Nat) : List U16 :=
  withPc pc ((stack.take depth).reverse ++ (seeds.drop index) ++
    if restart ∧ index ≤ seeds.length then [root] else [])

private theorem take_set_append {α : Type} (xs : List α) (i : Nat) (x : α)
    (hi : i < xs.length) : (xs.set i x).take (i + 1) = xs.take i ++ [x] := by
  rw [List.take_add_one, List.getElem?_set_self hi, List.take_set, List.set_eq_of_length_le (by simp)]
  rfl

private theorem pending_pc_list (pc root : U16) (seeds stack : List U16) (restart : Bool)
    (depth index : Nat) (hdepth : depth ≤ stack.length) :
    let (current, depth', index') := pendingPcSpec pc root seeds stack restart depth index
    pendingList pc root seeds stack restart depth index =
      current.toList ++ pendingList 0#u16 root seeds stack restart depth' index' := by
  by_cases hpc : pc = 0#u16
  · subst pc
    simp only [pendingPcSpec, pendingList, withPc, ne_self_iff_false, ite_false, ite_true]
    by_cases hd : depth = 0
    · subst depth
      simp only [ne_self_iff_false, ite_false, List.take_zero, List.reverse_nil, List.nil_append]
      by_cases hi : index < seeds.length
      · rw [ite_eq_left hi]
        have hr : index + 1 ≤ seeds.length := by omega
        have hir : index ≤ seeds.length := by omega
        simp only [List.take_zero, List.reverse_nil, List.nil_append,
          List.getElem?_eq_getElem hi, Option.toList_some, hir, hr, and_true, List.singleton_append]
        rw [List.drop_eq_getElem_cons hi]
        rfl
      · rw [ite_eq_right hi]
        have hle : seeds.length ≤ index := by omega
        by_cases hr : restart = true ∧ index = seeds.length
        · simp [hr]
        · have hn : ¬ (restart = true ∧ index ≤ seeds.length) := by
            intro ⟨r, h⟩
            exact hr ⟨r, by omega⟩
          simp [hr, List.drop_of_length_le hle, hn]
    · rw [ite_eq_left hd]
      have hd' : depth - 1 + 1 = depth := by omega
      conv_lhs => rw [← hd', List.take_add_one]
      cases stack[depth - 1]? <;> simp [List.reverse_append, List.append_assoc]
  · simp [pendingPcSpec, pendingList, withPc, hpc]

private def pcBit (words : Slice U64) (pc : Nat) : Bool :=
  (words.val[pc / 64]?.getD 0#u64).bv.getLsbD (pc % 64)

private theorem bit_mask_at (i j : Nat) (hj : j < 64) :
    ((1 : BitVec 64) <<< i).getLsbD j = decide (j = i) := by
  rw [BitVec.getLsbD_shiftLeft]
  by_cases h : j = i <;> simp [hj, h, BitVec.getLsbD_one] <;> omega

private theorem bit_mask_test (word bit : U64) (i : Nat) (hi : i < 64)
    (mask : bit.bv = (1 : BitVec 64) <<< i) :
    (word &&& bit = 0#u64) ↔ word.bv.getLsbD i = false := by
  constructor
  · intro h
    have h := congrArg (fun v : U64 => v.bv.getLsbD i) h
    simpa only [UScalar.bv_and, BitVec.getLsbD_and, mask, bit_mask_at i i hi, decide_true,
      Bool.and_true, show (0#u64 : U64).bv.getLsbD i = false by simp] using h
  · intro h
    have hb : word.bv &&& bit.bv = (0 : BitVec 64) := by
      apply BitVec.eq_of_getLsbD_eq
      intro j hj
      rw [BitVec.getLsbD_and, mask, bit_mask_at i j hj]
      by_cases e : j = i <;> simp [e, h]
    exact UScalar.eq_of_val_eq (congrArg BitVec.toNat hb)

private theorem pcBit_set (words : Slice U64) (index : Usize) (pc : Nat) (word bit : U64)
    (hi : index.val < words.val.length) (hindex : index.val = pc / 64)
    (hword : words.val[index.val]? = some word)
    (hbit : bit.bv = (1 : BitVec 64) <<< (pc % 64)) :
    pcBit (words.set index (word ||| bit)) = Function.update (pcBit words) pc true := by
  funext q
  have hq : q % 64 < 64 := Nat.mod_lt _ (by decide)
  by_cases e : q / 64 = index.val
  · have eq : (q % 64 = pc % 64) ↔ q = pc := by omega
    simp only [pcBit, Slice.set_val_eq, List.getElem?_set, e, hi, ite_true, Option.getD_some]
    change (word.bv ||| bit.bv).getLsbD (q % 64) = Function.update (pcBit words) pc true q
    simp only [BitVec.getLsbD_or, hbit, bit_mask_at _ _ hq, eq]
    by_cases h : q = pc
    · simp [h]
    · simp [h, Function.update_of_ne, pcBit, e, hword]
  · have ne : q ≠ pc := by omega
    simp [pcBit, Slice.set_val_eq, Ne.symm e, ne, Function.update_of_ne]

private theorem bind_ok_inv {α β : Type} {x : Result α} {f : α → Result β} {y : β}
    (h : (do let a ← x; f a) = .ok y) : ∃ a, x = .ok a ∧ f a = .ok y := by
  cases x using Result.cases with
  | ret a => exact ⟨a, rfl, by simpa using h⟩
  | vis e k => simp at h
  | div => simp at h

private inductive LoopReturns {α β : Type} (body : α → Result (ControlFlow α β)) :
    α → β → Prop where
  | done (h : body x = .ok (.done y)) : LoopReturns body x y
  | more (h : body x = .ok (.cont x')) (rest : LoopReturns body x' y) : LoopReturns body x y

section
unseal Result

open Lean.Order Data.Coinductive in
private theorem loop_returns {α β : Type} (body : α → Result (ControlFlow α β))
    (x : α) (y : β) (h : loop body x = .ok y) : LoopReturns body x y := by
  revert x y h
  apply loop.fixpoint_induct body
    (motive := fun run => ∀ x y, run x = .ok y → LoopReturns body x y)
  · apply admissible_pi
    intro x
    apply admissible_pi
    intro y
    apply admissible_apply (fun _ r => r = Result.ok y → LoopReturns body x y)
    intro c hc hall h
    exact hall _ (ITree.csup_ret_mem hc h) rfl
  · intro run ih x y h
    obtain ⟨flow, hBody, hRest⟩ := bind_ok_inv h
    cases flow with
    | done value =>
        have e : value = y := Result.ok_injective hRest
        subst value
        exact .done hBody
    | cont x' => exact .more hBody (ih x' y hRest)

end

private theorem spec_success {α : Type} {x : Result α} {post : α → Prop}
    (h : WP.spec x post) : ∃ a, x = .ok a ∧ post a := by
  cases x using Result.cases with
  | ret a => exact ⟨a, rfl, (spec_ok a).mp h⟩
  | vis e k => simp at h
  | div => simp at h

private theorem push_pending_list (pc arg root : U16) (seeds stack : List U16)
    (restart : Bool) (depth index : Nat) (hdepth : depth < stack.length) :
    pendingList pc root seeds (stack.set depth arg) restart (depth + 1) index =
    withPc pc (arg :: pendingList 0#u16 root seeds stack restart depth index) := by
  simp [pendingList, take_set_append _ _ _ hdepth, List.reverse_append, List.append_assoc, withPc]

private def dfaProbe (words : Slice U64) (pc : Usize) : Result (U64 × U64 × (U64 → Slice U64)) := do
  let off ← pc % 64#usize
  let bit ← 1#u64 <<< off
  let index ← pc / 64#usize
  let (word, back) ← Slice.index_mut_usize words index
  .ok (word, bit, back)

private theorem dfa_probe_ok (words : Slice U64) (pc : Usize) (word bit : U64)
    (back : U64 → Slice U64) (h : dfaProbe words pc = .ok (word, bit, back)) :
    back word = words ∧
    ((word &&& bit = 0#u64) ↔ pcBit words pc.val = false) ∧
    pcBit (back (word ||| bit)) = Function.update (pcBit words) pc.val true ∧
    (back (word ||| bit)).val.length = words.val.length ∧ pc.val < 64 * words.val.length := by
  obtain ⟨off, eoff, hoff⟩ := spec_success (Usize.rem_spec pc (y := 64#usize) (by decide))
  change off.val = pc.val % 64 at hoff
  have hlt : off.val < 64 := hoff ▸ Nat.mod_lt _ (by decide)
  obtain ⟨mask, emask, _, hmask⟩ := spec_success (U64.ShiftLeft_spec 1#u64 off hlt)
  obtain ⟨index, eindex, hindex⟩ := spec_success (Usize.div_spec pc (y := 64#usize) (by decide))
  change index.val = pc.val / 64 at hindex
  unfold dfaProbe at h
  rw [eoff, bind_ok, emask, bind_ok, eindex, bind_ok] at h
  by_cases hi : index.val < words.val.length
  · obtain ⟨pair, hr, hp⟩ := spec_success (Slice.index_mut_usize_spec words index hi)
    rcases pair with ⟨w, k⟩
    rcases hp with ⟨hw, hk⟩
    rw [hr, bind_ok] at h
    have he := Result.ok_injective h
    obtain ⟨heWord, hePair⟩ := Prod.mk.inj he
    obtain ⟨heBit, heBack⟩ := Prod.mk.inj hePair
    subst word bit back k w
    have hw := List.getElem?_eq_getElem hi
    have hm : mask.bv = (1 : BitVec 64) <<< (pc.val % 64) := by
      rw [hoff] at hmask
      exact hmask
    refine ⟨Slice.update_index_eq _ _ _ hi, ?_, pcBit_set _ _ _ _ _ hi hindex hw hm, ?_, by omega⟩
    · simp only [pcBit, ← hindex, hw, Option.getD_some]
      exact bit_mask_test _ _ _ (Nat.mod_lt _ (by decide)) hm
    · simp [Slice.set_val_eq]
  · have hn : words.val[index.val]? = none := List.getElem?_eq_none (by omega)
    simp [Slice.index_mut_usize, Slice.index_usize, hn] at h

/-- Pop the first PC from the ordered worklist represented by the native
    continuation, deferred alternatives, seeds, and optional restart. -/
theorem pending_pc_refines_worklist (pc root : U16) (seeds stack : Slice U16) (restart : Bool)
    (depth index : Usize) (hdepth : depth.val ≤ stack.val.length)
    (hseeds : seeds.val.length < Usize.max) :
    dfa.pending_pc pc seeds root restart stack depth index ⦃ (current, depth', index') =>
      pendingList pc root seeds.val stack.val restart depth.val index.val =
        current.toList ++ pendingList 0#u16 root seeds.val stack.val restart depth'.val index'.val ⦄ := by
  apply spec_mono (pending_pc_refines pc root seeds stack restart depth index hdepth hseeds)
  rintro ⟨current, depth', index'⟩ h
  have eq := pending_pc_list pc root seeds.val stack.val restart depth.val index.val hdepth
  rwa [h] at eq

/-- No seed and no restart is an exhausted Pike worklist, not a bounded-tier
    fallback. The transition leaves the caller's output storage untouched. -/
theorem determinize_step_empty_worklist (insts : Slice prog.Inst) (runes : Slice U32)
    (root : U16) (seeds : Slice U16) (previous next : Option U8) (rune : U32)
    (output : Slice U16) (hseeds : seeds.len = 0#usize) :
    dfa.determinize_step insts runes root seeds false previous next rune output =
      .ok (some (0#usize, false), output) := by
  have run (seen emitted : Slice U64) (stack : Slice U16) :
      dfa.determinize_step_loop 0#usize insts runes root seeds false previous next rune
        output seen emitted stack 0#usize 0#usize 0#u16 = .ok (some (0#usize, false), output) := by
    have h : dfa.pending_pc 0#u16 seeds root false stack 0#usize 0#usize = .ok (none, 0#usize, 0#usize) := by
      simp [dfa.pending_pc, hseeds]
    have hb : dfa.determinize_step_loop.body insts runes root seeds false previous next rune
        0#usize output seen emitted stack 0#usize 0#usize 0#u16 = .ok (.done (some (0#usize, false), output)) := by
      unfold dfa.determinize_step_loop.body
      rw [h, bind_ok]
      rfl
    unfold dfa.determinize_step_loop
    rw [loop.eq_1]
    dsimp only
    rw [hb, bind_ok]
  have init {n : Usize} (seen emitted : Std.Array U64 n) (stack : Std.Array U16 n) :
      (do let (seen, _) ← lift (Array.to_slice_mut seen)
          let (emitted, _) ← lift (Array.to_slice_mut emitted)
          let (stack, _) ← lift (Array.to_slice_mut stack)
          dfa.determinize_step_loop 0#usize insts runes root seeds false previous next rune
            output seen emitted stack 0#usize 0#usize 0#u16) = .ok (some (0#usize, false), output) := by
    simpa only [Array.to_slice_mut, lift, bind_ok, bind_tc_ok] using
      run seen.to_slice emitted.to_slice stack.to_slice
  exact init (Array.repeat 256#usize 0#u64) (Array.repeat 256#usize 0#u64) (Array.repeat 256#usize 0#u16)

private theorem loop_returns_done {α β : Type} {body : α → Result (ControlFlow α β)}
    {x : α} {y : β} (h : LoopReturns body x y) : ∃ last, body last = .ok (.done y) := by
  induction h with
  | done h => exact ⟨_, h⟩
  | more _ _ ih => exact ih

private theorem literal_done_count (insts : Slice prog.Inst) (search : prefilter.Search)
    (literals : alloc.vec.Vec (Slice U8)) (exact : Bool) (result : prefilter.LiteralSet)
    (h : prefilter.extract_kernel_loop.body insts search literals exact = .ok (.done (some result))) :
    2 ≤ result.literals.slice.val.length := by
  unfold prefilter.extract_kernel_loop.body at h
  obtain ⟨empty, _, h⟩ := bind_ok_inv h
  cases empty
  · dsimp only at h
    obtain ⟨last, _, h⟩ := bind_ok_inv h
    obtain ⟨task, _, h⟩ := bind_ok_inv h
    obtain ⟨stack', _, h⟩ := bind_ok_inv h
    obtain ⟨len, _, h⟩ := bind_ok_inv h
    obtain ⟨buf, _, h⟩ := bind_ok_inv h
    obtain ⟨walk, _, h⟩ := bind_ok_inv h
    rcases walk with ⟨mode, search'⟩
    cases mode with
    | Pruned => simp at h
    | Emit isExact =>
      obtain ⟨empty, _, h⟩ := bind_ok_inv h
      cases empty
      · simp only [Bool.false_eq_true, ite_false] at h
        split at h
        · simp at h
        · obtain ⟨maxLits, _, h⟩ := bind_ok_inv h
          obtain ⟨check, _, h⟩ := bind_ok_inv h
          cases check
          obtain ⟨bytes, _, h⟩ := bind_ok_inv h
          obtain ⟨slice, _, h⟩ := bind_ok_inv h
          obtain ⟨lits, _, h⟩ := bind_ok_inv h
          simp at h
      · simp at h
  · simp only [ite_true] at h
    by_cases count : literals.len < 2#usize
    · simp only [count, ite_true] at h
      simp at h
    · have enough : 2 ≤ literals.slice.val.length := by
        change ¬ literals.len.val < (2#usize : Usize).val at count
        rw [alloc.vec.Vec.len_val] at count
        exact Nat.le_of_not_gt count
      simp only [count, ite_false] at h
      cases exact <;> simp at h <;> subst result <;> exact enough

/-- A successful extraction returns at least two literals; a smaller set is
    reported as fallback instead. -/
theorem extract_kernel_returns_multiple (insts : Slice prog.Inst) (start : U32)
    (result : prefilter.LiteralSet) (h : prefilter.extract_kernel insts start = .ok (some result)) :
    2 ≤ result.literals.slice.val.length := by
  unfold prefilter.extract_kernel at h
  obtain ⟨entry, _, h⟩ := bind_ok_inv h
  cases entry with
  | none => simp at h
  | some value =>
    rcases value with ⟨pc, steps, incomplete⟩
    obtain ⟨stack, _, h⟩ := bind_ok_inv h
    obtain ⟨fuel, _, h⟩ := bind_ok_inv h
    unfold prefilter.extract_kernel_loop at h
    obtain ⟨last, hl⟩ := loop_returns_done (loop_returns _ _ _ h)
    rcases last with ⟨search, literals, exact⟩
    exact literal_done_count insts search literals exact result hl

#print axioms fast_context_refines
#print axioms is_match_state_eq_determinize_eof
#print axioms pending_pc_refines
#print axioms pending_pc_refines_worklist
#print axioms dfa_probe_ok
#print axioms determinize_step_empty_worklist
#print axioms extract_kernel_returns_multiple

end GoRegexSpec.Aeneas
