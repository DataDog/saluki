import Lean
import GoRegexSpec.Aeneas.InstRefinement
import GoRegexSpec.PikeVM

open Aeneas Aeneas.Std Aeneas.Std.WP GoRegexMIR
open private packInline from GoRegexSpec.Aeneas.InstRefinement
-- Open the frozen definition names without changing PikeVM’s exports.
open Lean Elab Command in
local elab "open_pike_internals" : command => do
  let ns := Name.str (Name.num `_private.GoRegexSpec.PikeVM 0) "GoRegexSpec"
  modifyScope fun scope => { scope with openDecls := .simple ns [] :: scope.openDecls }

open_pike_internals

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

/-- A capture-free view of the Pike boundary: dequeue in priority order, visit
    each PC once, and preserve only the destinations preceding the first accept. -/
inductive PikeBoundaryAction where
  | reject
  | accept
  | epsilon (targets : List U16)
  | consume (target : U16)

/-- The instruction interpretation is shared with Pike; context classes have
    already been reduced to the representatives accepted by `match_empty_width`. -/
noncomputable def pikeBoundaryAction (runes : Slice U32) (previous next : Option U8)
    (rune : U32) (inst : prog.Inst) : Result PikeBoundaryAction := do
  let target := UScalar.cast .U16 inst.out
  match inst.op with
  | prog.InstOp.Fail => .ok .reject
  | prog.InstOp.Match => .ok .accept
  | prog.InstOp.Nop => .ok (.epsilon [target])
  | prog.InstOp.Capture => .ok (.epsilon [target])
  | .Alt => pure (.epsilon [target, UScalar.cast .U16 inst.arg])
  | .EmptyWidth =>
      let allowed ← exec.match_empty_width previous next (UScalar.cast .U8 inst.arg)
      pure (if allowed then .epsilon [target] else .reject)
  | op =>
      if rune = prog.END_OF_INPUT then pure .reject else
        let matched ← prog.Inst.matches inst op rune runes
        pure (if matched then .consume target else .reject)

inductive PikeBoundary (code : List prog.Inst) (action : prog.Inst → Result PikeBoundaryAction) :
    List U16 → (Nat → Bool) → (Nat → Bool) → List U16 → List U16 → Bool → Prop where
  | exhausted : PikeBoundary code action [] seen emitted seeds seeds false
  | skip (h : pc = 0#u16 ∨ seen pc.val = true)
      (rest : PikeBoundary code action pending seen emitted seeds result accept) :
      PikeBoundary code action (pc :: pending) seen emitted seeds result accept
  | accept (fresh : pc ≠ 0#u16 ∧ seen pc.val = false) (atPc : code[pc.val]? = some inst)
      (op : action inst = .ok .accept) :
      PikeBoundary code action (pc :: pending) seen emitted seeds seeds true
  | reject (fresh : pc ≠ 0#u16 ∧ seen pc.val = false) (atPc : code[pc.val]? = some inst)
      (op : action inst = .ok .reject)
      (rest : PikeBoundary code action pending (Function.update seen pc.val true) emitted
        seeds result accept) :
      PikeBoundary code action (pc :: pending) seen emitted seeds result accept
  | epsilon (fresh : pc ≠ 0#u16 ∧ seen pc.val = false) (atPc : code[pc.val]? = some inst)
      (op : action inst = .ok (.epsilon targets))
      (rest : PikeBoundary code action (targets ++ pending) (Function.update seen pc.val true)
        emitted seeds result accept) :
      PikeBoundary code action (pc :: pending) seen emitted seeds result accept
  | consume {target : U16} (fresh : pc ≠ 0#u16 ∧ seen pc.val = false)
      (atPc : code[pc.val]? = some inst)
      (op : action inst = .ok (.consume target))
      (rest : PikeBoundary code action pending (Function.update seen pc.val true)
        (if target = 0#u16 ∨ emitted target.val = true then emitted else Function.update emitted target.val true)
        (if target = 0#u16 ∨ emitted target.val = true then seeds else seeds ++ [target])
        result accept) :
      PikeBoundary code action (pc :: pending) seen emitted seeds result accept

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

private abbrev DfaState := Usize × Slice U16 × Slice U64 × Slice U64 × Slice U16 × Usize × Usize × U16
private abbrev DfaResult := Option (Usize × Bool) × Slice U16

private structure DfaView where
  pending : List U16
  seen : Nat → Bool
  emitted : Nat → Bool
  seeds : List U16

private def dfaView (root : U16) (seeds : Slice U16) (restart : Bool) : DfaState → DfaView
  | (index, output, seen, emitted, stack, depth, len, pc) =>
      ⟨pendingList pc root seeds.val stack.val restart depth.val index.val,
        pcBit seen, pcBit emitted, output.val.take len.val⟩

private def dfaBounds : DfaState → Prop
  | (_, output, _, emitted, stack, depth, len, _) =>
      depth.val ≤ stack.val.length ∧ len.val ≤ output.val.length ∧ emitted.val.length ≤ 256

private def DfaView.result (insts : Slice prog.Inst) (action : prog.Inst → Result PikeBoundaryAction)
    (s : DfaView) : DfaResult → Prop
  | (none, _) => True
  | (some (len, accept), output) => len.val ≤ output.val.length ∧
      PikeBoundary insts.val action s.pending s.seen s.emitted s.seeds (output.val.take len.val) accept

private def dfaFlow (insts : Slice prog.Inst) (action : prog.Inst → Result PikeBoundaryAction)
    (root : U16) (seeds : Slice U16) (restart : Bool) (before : DfaView) :
    ControlFlow DfaState DfaResult → Prop
  | .done result => before.result insts action result
  | .cont state => dfaBounds state ∧ ∀ result,
      (dfaView root seeds restart state).result insts action result → before.result insts action result

private theorem dfa_flow_cont (insts : Slice prog.Inst) (action : prog.Inst → Result PikeBoundaryAction)
    (root : U16) (seeds : Slice U16) (restart : Bool) (before : DfaView) (state : DfaState)
    (hb : dfaBounds state)
    (hs : ∀ seeds' accept,
      PikeBoundary insts.val action (dfaView root seeds restart state).pending
        (dfaView root seeds restart state).seen (dfaView root seeds restart state).emitted
        (dfaView root seeds restart state).seeds seeds' accept →
      PikeBoundary insts.val action before.pending before.seen before.emitted before.seeds seeds' accept) :
    dfaFlow insts action root seeds restart before (.cont state) := by
  refine ⟨hb, ?_⟩
  rintro ⟨(_ | ⟨len, accept⟩), output⟩ h
  · trivial
  · exact ⟨h.1, hs _ _ h.2⟩

private theorem push_pending_list (pc arg root : U16) (seeds stack : List U16)
    (restart : Bool) (depth index : Nat) (hdepth : depth < stack.length) :
    pendingList pc root seeds (stack.set depth arg) restart (depth + 1) index =
    withPc pc (arg :: pendingList 0#u16 root seeds stack restart depth index) := by
  simp [pendingList, take_set_append _ _ _ hdepth, List.reverse_append, List.append_assoc, withPc]

private theorem pike_prepend_pc (code : List prog.Inst) (action : prog.Inst → Result PikeBoundaryAction)
    (pc : U16) (pending : List U16) (seen emitted : Nat → Bool) (seeds result : List U16) (accept : Bool)
    (h : PikeBoundary code action (withPc pc pending) seen emitted seeds result accept) :
    PikeBoundary code action (pc :: pending) seen emitted seeds result accept := by
  by_cases hpc : pc = 0#u16
  · exact .skip (Or.inl hpc) (by simpa [withPc, hpc] using h)
  · simpa [withPc, hpc] using h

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

private def dfaEmit (target : Usize) (index : Usize) (output : Slice U16)
    (seen emitted : Slice U64) (stack : Slice U16) (depth len : Usize) :
    Result (ControlFlow DfaState DfaResult) := do
  let (word, bit, back) ← dfaProbe emitted target
  if target = 0#usize ∨ word &&& bit ≠ 0#u64 then
    .ok (.cont (index, output, seen, back word, stack, depth, len, 0#u16))
  else if len = Slice.len output then
    .ok (.done (none, output))
  else
    let out ← Slice.update output len (UScalar.cast .U16 target)
    let len' ← len + 1#usize
    .ok (.cont (index, out, seen, back (word ||| bit), stack, depth, len', 0#u16))

private theorem cast_val_of_le {ty : UScalarTy} (dest : UScalarTy) (x : UScalar ty)
    (h : x.val ≤ UScalar.max dest) : (UScalar.cast dest x).val = x.val := by
  have hc := UScalar.cast_inBounds_spec dest x h
  rw [lift, spec_ok] at hc
  exact hc

private theorem dfa_emit_refines (insts : Slice prog.Inst) (action : prog.Inst → Result PikeBoundaryAction)
    (root : U16) (seeds : Slice U16) (restart : Bool) (index : Usize) (output : Slice U16)
    (seen marked emitted : Slice U64) (stack : Slice U16) (depth len : Usize)
    (current : U16) (inst : prog.Inst) (flow : ControlFlow DfaState DfaResult)
    (bounds : dfaBounds (index, output, seen, emitted, stack, depth, len, 0#u16))
    (fresh : current ≠ 0#u16 ∧ pcBit seen current.val = false)
    (atPc : insts.val[current.val]? = some inst)
    (op : action inst = .ok (.consume (UScalar.cast .U16 inst.out)))
    (hMarked : pcBit marked = Function.update (pcBit seen) current.val true)
    (h : dfaEmit (UScalar.cast .Usize inst.out) index output marked emitted stack depth len = .ok flow) :
    dfaFlow insts action root seeds restart
      ⟨current :: pendingList 0#u16 root seeds.val stack.val restart depth.val index.val,
        pcBit seen, pcBit emitted, output.val.take len.val⟩ flow := by
  rcases bounds with ⟨hdepth, hlen, hemit⟩
  let dest : Usize := UScalar.cast .Usize inst.out
  let dst : U16 := UScalar.cast .U16 inst.out
  change dfaEmit dest index output marked emitted stack depth len = .ok flow at h
  unfold dfaEmit at h
  obtain ⟨⟨word, bit, back⟩, hp, h⟩ := bind_ok_inv (x := dfaProbe emitted dest) h
  change (if dest = 0#usize ∨ word &&& bit ≠ 0#u64 then _ else _) = Result.ok flow at h
  obtain ⟨same, test, set, stays, hd⟩ := dfa_probe_ok _ _ _ _ _ hp
  have hcast : dest.val = inst.out.val := cast_val_of_le .Usize _ (by scalar_tac)
  have hd' : inst.out.val ≤ UScalar.max .U16 := by
    rw [UScalar.max_UScalarTy_U16_eq, U16.max_eq, ← hcast]
    omega
  have hv : dst.val = dest.val := (cast_val_of_le .U16 _ hd').trans hcast.symm
  have hzero : (dest = 0#usize) ↔ dst = 0#u16 := by
    constructor <;> intro h <;> apply UScalar.eq_of_val_eq
    · rw [hv, h]
      rfl
    · rw [← hv, h]
      rfl
  have hguard : (dest = 0#usize ∨ word &&& bit ≠ 0#u64) ↔
      (dst = 0#u16 ∨ pcBit emitted dst.val = true) := by
    simp only [hzero, hv, ne_eq, test, Bool.not_eq_false]
  split at h <;> rename_i guard
  · have hf := Result.ok_injective h
    subst flow
    rw [same]
    apply dfa_flow_cont _ _ _ _ _ _ _ ⟨hdepth, hlen, hemit⟩
    intro seeds' accept rest
    refine .consume fresh atPc op ?_
    have hg := hguard.mp guard
    simpa only [dfaView, hMarked, show UScalar.cast .U16 inst.out = dst from rfl, hg, ite_true]
      using rest
  · split at h <;> rename_i full
    · have hf := Result.ok_injective h
      subst flow
      trivial
    · have hlen' : len.val < output.val.length := by scalar_tac
      obtain ⟨out, eout, hout⟩ := spec_success (Slice.update_spec output len (UScalar.cast .U16 dest) hlen')
      have hmax := output.property
      obtain ⟨len', elen, hl⟩ := spec_success (Usize.add_spec (x := len) (y := 1#usize) (by scalar_tac))
      rw [eout, bind_ok, elen, bind_ok] at h
      have hf := Result.ok_injective h
      subst flow
      rw [hout]
      have he : UScalar.cast .U16 dest = dst := by
        apply UScalar.eq_of_val_eq
        rw [hv, cast_val_of_le]
        omega
      rw [he]
      have hl' : len'.val = len.val + 1 := by simpa using hl
      apply dfa_flow_cont
      · exact ⟨hdepth, by simpa [Slice.set_val_eq, hl'] using (show len.val + 1 ≤ output.val.length by omega),
          stays.trans_le hemit⟩
      · intro seeds' accept rest
        refine .consume fresh atPc op ?_
        have hg := mt hguard.mpr guard
        simpa only [dfaView, hMarked, show UScalar.cast .U16 inst.out = dst from rfl, hg, ite_false,
          set, ← hv, Slice.set_val_eq, hl', take_set_append _ _ _ hlen'] using rest

private noncomputable def dfaVisit (insts : Slice prog.Inst) (runes : Slice U32)
    (previous next : Option U8) (rune : U32) (index : Usize) (output : Slice U16)
    (seen emitted : Slice U64) (stack : Slice U16) (depth len : Usize) (current : U16) :
    Result (ControlFlow DfaState DfaResult) := do
  if current = 0#u16 then
    .ok (.cont (index, output, seen, emitted, stack, depth, len, 0#u16))
  else
    let atPc := core.convert.num.FromUsizeU16.from current
    let (word, bit, back) ← dfaProbe seen atPc
    if word &&& bit ≠ 0#u64 then
      .ok (.cont (index, output, back word, emitted, stack, depth, len, 0#u16))
    else
      let inst ← Slice.index_usize insts atPc
      let marked := back (word ||| bit)
      let target := UScalar.cast .U16 inst.out
      let advance : U16 → Result (ControlFlow DfaState DfaResult) :=
        fun pc => .ok (.cont (index, output, marked, emitted, stack, depth, len, pc))
      match inst.op with
      | prog.InstOp.Fail => advance 0#u16
      | prog.InstOp.Match => .ok (.done (some (len, true), output))
      | prog.InstOp.Nop => advance target
      | prog.InstOp.Capture => advance target
      | prog.InstOp.Alt =>
          if depth = Slice.len stack then .ok (.done (none, output)) else
            let stack' ← Slice.update stack depth (UScalar.cast .U16 inst.arg)
            let depth' ← depth + 1#usize
            .ok (.cont (index, output, marked, emitted, stack', depth', len, target))
      | prog.InstOp.EmptyWidth =>
          let allowed ← exec.match_empty_width previous next (UScalar.cast .U8 inst.arg)
          advance (if allowed then target else 0#u16)
      | op =>
          if rune = prog.END_OF_INPUT then advance 0#u16 else
            let matched ← prog.Inst.matches inst op rune runes
            if matched then dfaEmit (UScalar.cast .Usize inst.out) index output marked emitted stack depth len
            else advance 0#u16

private theorem dfa_body_eq_visit (insts : Slice prog.Inst) (runes : Slice U32) (root : U16)
    (seeds : Slice U16) (restart : Bool) (previous next : Option U8) (rune : U32)
    (index : Usize) (output : Slice U16) (seen emitted : Slice U64) (stack : Slice U16)
    (depth len : Usize) (pc : U16) :
    dfa.determinize_step_loop.body insts runes root seeds restart previous next rune
      index output seen emitted stack depth len pc = (do
        let (current, depth', index') ← dfa.pending_pc pc seeds root restart stack depth index
        match current with
        | none => .ok (.done (some (len, false), output))
        | some p => dfaVisit insts runes previous next rune index' output seen emitted stack depth' len p) := by
  unfold dfa.determinize_step_loop.body
  apply congrArg (Bind.bind (dfa.pending_pc pc seeds root restart stack depth index))
  funext pending
  rcases pending with ⟨current, depth', index'⟩
  cases current with
  | none => rfl
  | some p =>
    unfold dfaVisit
    by_cases h : p = 0#u16
    · subst p
      rfl
    · change (if p = 0#u16 then _ else _) = (if p = 0#u16 then _ else _)
      simp only [ite_eq_right h, dfaProbe, lift, Std.bind_assoc, bind_ok]
      congr 1
      funext off
      congr 1
      funext bit
      congr 1
      funext addr
      congr 1
      funext pair
      rcases pair with ⟨word, back⟩
      conv_rhs =>
        arg 1
        change Result.ok (word, bit, back)
      rw [bind_ok]
      change (if (word &&& bit != 0#u64) = true then _ else _) =
        (if word &&& bit ≠ 0#u64 then _ else _)
      by_cases mark : word &&& bit ≠ 0#u64
      · have hb : (word &&& bit != 0#u64) = true := bne_iff_ne.mpr mark
        simp only [ite_eq_left hb, ite_eq_left mark]
      · have hb : ¬ (word &&& bit != 0#u64) = true := mt bne_iff_ne.mp mark
        simp only [ite_eq_right hb, ite_eq_right mark]
        congr 1
        funext inst
        simp only [prog.Inst.impl.op, prog.Inst.impl.out, prog.Inst.impl.arg, bind_ok]
        cases inst.op <;> try rfl
        · apply congrArg (Std.bind (exec.match_empty_width previous next (UScalar.cast .U8 inst.arg)))
          funext allowed
          cases allowed <;> rfl
        all_goals
          change (if (rune != prog.END_OF_INPUT) = true then _ else _) =
            (if rune = prog.END_OF_INPUT then _ else _)
          by_cases eof : rune = prog.END_OF_INPUT
          · have hb : ¬ (rune != prog.END_OF_INPUT) = true := fun h => bne_iff_ne.mp h eof
            simp only [ite_eq_right hb, ite_eq_left eof]
          · have hb : (rune != prog.END_OF_INPUT) = true := bne_iff_ne.mpr eof
            simp only [ite_eq_left hb, ite_eq_right eof]
            congr 1
            funext matched
            cases matched <;> try rfl
            change _ = dfaEmit _ _ _ _ _ _ _ _
            simp only [eq_self, ite_true, dfaEmit, dfaProbe, Std.bind_assoc]
            congr 1
            funext off'
            congr 1
            funext bit'
            congr 1
            funext index'
            congr 1
            funext pair'
            rcases pair' with ⟨word', back'⟩
            conv_rhs =>
              arg 1
              change Result.ok (word', bit', back')
            rw [bind_ok]
            let dst := UScalar.cast .Usize inst.out
            change (if (dst != 0#usize) = true then _ else _) =
              (if dst = 0#usize ∨ word' &&& bit' ≠ 0#u64 then _ else _)
            by_cases z : dst = 0#usize
            · have hzero : ¬ (dst != 0#usize) = true := fun h => bne_iff_ne.mp h z
              simp only [ite_eq_right hzero, ite_eq_left (Or.inl z)]
            · have hzero : (dst != 0#usize) = true := bne_iff_ne.mpr z
              by_cases hit : word' &&& bit' = 0#u64
              · have hg : ¬ (dst = 0#usize ∨ word' &&& bit' ≠ 0#u64) := fun h => h.elim z (fun h => h hit)
                simp only [ite_eq_left hzero, ite_eq_left hit, ite_eq_right hg]
              · simp only [ite_eq_left hzero, ite_eq_right hit, ite_eq_left (Or.inr hit)]

private theorem dfa_visit_refines (insts : Slice prog.Inst) (runes : Slice U32) (root : U16)
    (seeds : Slice U16) (restart : Bool) (previous next : Option U8) (rune : U32)
    (index : Usize) (output : Slice U16) (seen emitted : Slice U64) (stack : Slice U16)
    (depth len : Usize) (current : U16) (flow : ControlFlow DfaState DfaResult)
    (bounds : dfaBounds (index, output, seen, emitted, stack, depth, len, 0#u16))
    (h : dfaVisit insts runes previous next rune index output seen emitted stack depth len current =
      .ok flow) :
    dfaFlow insts (pikeBoundaryAction runes previous next rune) root seeds restart
      ⟨current :: pendingList 0#u16 root seeds.val stack.val restart depth.val index.val,
        pcBit seen, pcBit emitted, output.val.take len.val⟩ flow := by
  unfold dfaVisit at h
  by_cases hz : current = 0#u16
  · rw [ite_eq_left hz] at h
    have e := Result.ok_injective h
    subst flow
    apply dfa_flow_cont _ _ _ _ _ _ _ bounds
    exact fun _ _ rest => .skip (.inl hz) rest
  · rw [ite_eq_right hz] at h
    let addr := core.convert.num.FromUsizeU16.from current
    obtain ⟨⟨word, bit, back⟩, hp, h⟩ := bind_ok_inv (x := dfaProbe seen addr) h
    change (if word &&& bit ≠ 0#u64 then _ else _) = Result.ok flow at h
    have ha : addr.val = current.val := cast_val_of_le .Usize current (by scalar_tac)
    obtain ⟨same, test, marked, _, _⟩ := dfa_probe_ok _ _ _ _ _ hp
    rw [ha] at test marked
    by_cases hit : word &&& bit = 0#u64
    · rw [ite_eq_right (not_not_intro hit)] at h
      obtain ⟨inst, hi, h⟩ := bind_ok_inv h
      have atPc : insts.val[current.val]? = some inst := by
        rw [← ha]
        unfold Slice.index_usize at hi
        split at hi <;> simp_all
      have fresh := And.intro hz (test.mp hit)
      let target := UScalar.cast .U16 inst.out
      let action := pikeBoundaryAction runes previous next rune
      let pending := pendingList 0#u16 root seeds.val stack.val restart depth.val index.val
      let before : DfaView := ⟨current :: pending, pcBit seen, pcBit emitted, output.val.take len.val⟩
      change dfaFlow insts action root seeds restart before flow
      have reject (op : action inst = .ok .reject)
          (he : Result.ok (.cont (index, output, back (word ||| bit), emitted, stack, depth, len, 0#u16)) =
            Result.ok flow) : dfaFlow insts action root seeds restart before flow := by
        have ef := Result.ok_injective he
        subst flow
        apply dfa_flow_cont _ _ _ _ _ _ _ ⟨bounds.1, bounds.2⟩
        intro _ _ rest
        exact .reject fresh atPc op (by simpa only [dfaView, marked] using rest)
      have epsilon (op : action inst = .ok (.epsilon [target]))
          (he : Result.ok (.cont (index, output, back (word ||| bit), emitted, stack, depth, len, target)) =
            Result.ok flow) : dfaFlow insts action root seeds restart before flow := by
        have ef := Result.ok_injective he
        subst flow
        apply dfa_flow_cont _ _ _ _ _ _ _ ⟨bounds.1, bounds.2⟩
        intro _ _ rest
        refine .epsilon fresh atPc op (pike_prepend_pc _ _ target pending _ _ _ _ _ ?_)
        simpa only [dfaView, marked, pendingList, pending, withPc, ite_true] using rest
      cases hop : inst.op <;> simp only [hop] at h
      · exact reject (by simp [action, pikeBoundaryAction, hop]) h
      · have ef := Result.ok_injective h
        subst flow
        refine ⟨bounds.2.1, .accept fresh atPc ?_⟩
        simp [action, pikeBoundaryAction, hop]
      · exact epsilon (by simp [action, pikeBoundaryAction, hop, target]) h
      · by_cases full : depth = stack.len
        · simp only [full, ite_true] at h
          have ef := Result.ok_injective h
          subst flow
          trivial
        · rw [ite_eq_right full] at h
          have hlt : depth.val < stack.val.length := by have := bounds.1; scalar_tac
          obtain ⟨stack', hs, hstack⟩ := spec_success (Slice.update_spec stack depth
            (UScalar.cast .U16 inst.arg) hlt)
          have hmax := stack.property
          obtain ⟨depth', hd, hdepth⟩ := spec_success
            (Usize.add_spec (x := depth) (y := 1#usize) (by scalar_tac))
          rw [hs, bind_ok, hd, bind_ok] at h
          have ef := Result.ok_injective h
          subst flow
          have hn : depth'.val = depth.val + 1 := by simpa using hdepth
          apply dfa_flow_cont
          · exact ⟨by rw [hstack, Slice.set_val_eq, List.length_set, hn]; omega, bounds.2⟩
          · intro _ _ rest
            refine .epsilon fresh atPc (targets := [target, UScalar.cast .U16 inst.arg]) ?_ ?_
            · simp [action, pikeBoundaryAction, hop, target, pure_tc_eq]
            · change PikeBoundary _ _ (target :: UScalar.cast .U16 inst.arg :: pending) _ _ _ _ _
              apply pike_prepend_pc
              simpa only [dfaView, hstack, Slice.set_val_eq, hn, push_pending_list _ _ _ _ _ _ _ _ hlt,
                marked, pending, before, target]
                using rest
      · exact epsilon (by simp [action, pikeBoundaryAction, hop, target]) h
      · obtain ⟨allowed, ha, h⟩ := bind_ok_inv h
        cases allowed
        · exact reject (by simp [action, pikeBoundaryAction, hop, ha, pure_tc_eq]) h
        · exact epsilon (by simp [action, pikeBoundaryAction, hop, ha, target, pure_tc_eq]) h
      all_goals
        by_cases eof : rune = prog.END_OF_INPUT
        · exact reject (by simp [action, pikeBoundaryAction, hop, eof, pure_tc_eq]) (by simpa only [eof, ite_true] using h)
        · rw [ite_eq_right eof] at h
          obtain ⟨matched, hm, h⟩ := bind_ok_inv h
          cases matched
          · exact reject (by simp [action, pikeBoundaryAction, hop, eof, hm, pure_tc_eq]) h
          · exact dfa_emit_refines insts action root seeds restart index output seen (back (word ||| bit))
              emitted stack depth len current inst flow bounds fresh atPc
              (by simp [action, pikeBoundaryAction, hop, eof, hm, pure_tc_eq]) marked h
    · rw [ite_eq_left hit] at h
      have ef := Result.ok_injective h
      subst flow
      rw [same]
      apply dfa_flow_cont _ _ _ _ _ _ _ bounds
      have visited : pcBit seen current.val = true := by
        cases e : pcBit seen current.val
        · exact False.elim (hit (test.mpr e))
        · rfl
      exact fun _ _ rest => .skip (.inr visited) rest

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

private theorem pending_pc_bounds (pc root : U16) (seeds stack : List U16) (restart : Bool)
    (depth index : Nat) (hd : depth ≤ stack.length) :
    let (current, depth', _) := pendingPcSpec pc root seeds stack restart depth index
    depth' ≤ depth ∧ (current = none → pendingList pc root seeds stack restart depth index = []) := by
  by_cases hp : pc = 0#u16
  · by_cases hz : depth = 0
    · by_cases hi : index < seeds.length
      · simp [pendingPcSpec, hp, hz, hi]
      · by_cases hr : restart = true ∧ index = seeds.length
        · simp [pendingPcSpec, hp, hz, hr]
        · have hd' : seeds.length ≤ index := by omega
          have hn : ¬(restart = true ∧ index ≤ seeds.length) := fun h => hr ⟨h.1, by omega⟩
          simp [pendingPcSpec, hp, hz, hi, hr, pendingList, withPc, List.drop_of_length_le hd', hn]
    · have hi : depth - 1 < stack.length := by omega
      simp [pendingPcSpec, hp, hz, List.getElem?_eq_getElem hi]
  · simp [pendingPcSpec, hp]

private theorem dfa_body_refines (insts : Slice prog.Inst) (runes : Slice U32) (root : U16)
    (seeds : Slice U16) (restart : Bool) (previous next : Option U8) (rune : U32)
    (index : Usize) (output : Slice U16) (seen emitted : Slice U64) (stack : Slice U16)
    (depth len : Usize) (pc : U16) (flow : ControlFlow DfaState DfaResult)
    (hseeds : seeds.val.length < Usize.max)
    (bounds : dfaBounds (index, output, seen, emitted, stack, depth, len, pc))
    (h : dfa.determinize_step_loop.body insts runes root seeds restart previous next rune
      index output seen emitted stack depth len pc = .ok flow) :
    dfaFlow insts (pikeBoundaryAction runes previous next rune) root seeds restart
      (dfaView root seeds restart (index, output, seen, emitted, stack, depth, len, pc)) flow := by
  rw [dfa_body_eq_visit] at h
  obtain ⟨⟨current, depth', index'⟩, hp, h⟩ := bind_ok_inv h
  obtain ⟨other, ho, hspec⟩ := spec_success (pending_pc_refines pc root seeds stack restart
    depth index bounds.1 hseeds)
  have he := Result.ok_injective (ho.symm.trans hp)
  subst other
  have hb := pending_pc_bounds pc root seeds.val stack.val restart depth.val index.val bounds.1
  have hw := pending_pc_list pc root seeds.val stack.val restart depth.val index.val bounds.1
  rw [hspec] at hb hw
  change depth'.val ≤ depth.val ∧ _ at hb
  cases current with
  | none =>
    change Result.ok (.done (some (len, false), output)) = Result.ok flow at h
    have he := Result.ok_injective h
    subst flow
    refine ⟨bounds.2.1, ?_⟩
    simp only [dfaView, hb.2 rfl]
    exact .exhausted
  | some current =>
    change pendingList pc root seeds.val stack.val restart depth.val index.val =
      current :: pendingList 0#u16 root seeds.val stack.val restart depth'.val index'.val at hw
    simp only [dfaView, hw]
    exact dfa_visit_refines insts runes root seeds restart previous next rune index' output seen emitted
      stack depth' len current flow ⟨hb.1.trans bounds.1, bounds.2⟩ h

private theorem dfa_loop_refines (insts : Slice prog.Inst) (runes : Slice U32) (root : U16)
    (seeds : Slice U16) (restart : Bool) (previous next : Option U8) (rune : U32)
    (state : DfaState) (result : DfaResult) (hseeds : seeds.val.length < Usize.max)
    (bounds : dfaBounds state)
    (h : LoopReturns (fun (index, output, seen, emitted, stack, depth, len, pc) =>
      dfa.determinize_step_loop.body insts runes root seeds restart previous next rune index output
        seen emitted stack depth len pc) state result) :
    (dfaView root seeds restart state).result insts (pikeBoundaryAction runes previous next rune) result := by
  induction h with
  | @done state result step =>
    rcases state with ⟨index, output, seen, emitted, stack, depth, len, pc⟩
    exact dfa_body_refines insts runes root seeds restart previous next rune index output seen emitted
      stack depth len pc (.done result) hseeds bounds step
  | @more state nextState result step _ ih =>
    rcases state with ⟨index, output, seen, emitted, stack, depth, len, pc⟩
    have hs := dfa_body_refines insts runes root seeds restart previous next rune index output seen
      emitted stack depth len pc (.cont nextState) hseeds bounds step
    exact hs.2 _ (ih hs.1)

private theorem zeroBit (n : Usize) : pcBit (Array.repeat n 0#u64).to_slice = fun _ => false := by
  funext pc
  unfold pcBit
  rw [Array.val_to_slice, Array.repeat_val]
  rw [List.getElem?_replicate]
  split <;> simp

/-- A successful bounded transition drains the ordered, capture-free worklist.
    Zero targets and repeated output targets are omitted; the first accept
    retains the consuming targets from its higher-priority predecessors. -/
theorem determinize_step_refines (insts : Slice prog.Inst) (runes : Slice U32) (root : U16)
    (seeds : Slice U16) (restart : Bool) (previous next : Option U8) (rune : U32)
    (output output' : Slice U16) (len : Usize) (matched : Bool)
    (hseeds : seeds.val.length < Usize.max)
    (h : dfa.determinize_step insts runes root seeds restart previous next rune output =
      .ok (some (len, matched), output')) :
    len.val ≤ output'.val.length ∧ PikeBoundary insts.val (pikeBoundaryAction runes previous next rune)
      (seeds.val ++ if restart then [root] else []) (fun _ => false) (fun _ => false) []
      (output'.val.take len.val) matched := by
  let bits := (Array.repeat 256#usize 0#u64).to_slice
  let stack := (Array.repeat 256#usize 0#u16).to_slice
  have run : dfa.determinize_step_loop 0#usize insts runes root seeds restart previous next rune
      output bits bits stack 0#usize 0#usize 0#u16 = .ok (some (len, matched), output') := by
    unfold dfa.determinize_step at h
    simp only [Array.to_slice_mut, lift, bind_ok] at h
    change dfa.determinize_step_loop 0#usize insts runes root seeds restart previous next rune
      output bits bits stack 0#usize 0#usize 0#u16 = .ok (some (len, matched), output') at h
    exact h
  unfold dfa.determinize_step_loop at run
  have bounds : dfaBounds (0#usize, output, bits, bits, stack, 0#usize, 0#usize, 0#u16) := by
    have hz : (0#usize : Usize).val = 0 := by scalar_tac
    have hl : bits.val.length = 256 := by
      rw [show bits = (Array.repeat 256#usize 0#u64).to_slice from rfl, Array.val_to_slice, Array.length_eq]
      scalar_tac
    exact ⟨by rw [hz]; omega, by rw [hz]; omega, hl.le⟩
  have hr := dfa_loop_refines insts runes root seeds restart previous next rune _ _ hseeds bounds
    (loop_returns _ _ _ run)
  have hz : (0#usize : Usize).val = 0 := by scalar_tac
  simpa [DfaView.result, dfaView, pendingList, withPc, hz, bits, zeroBit] using hr

/-- At the current rune boundary, the instruction has the given action after
    erasing captures. Edges are compared as full addresses, not truncated PCs. -/
private inductive PikeActionAt (here : Cursor) : Inst → PikeBoundaryAction → Prop where
  | fail : PikeActionAt here .fail .reject
  | accept : PikeActionAt here .accept .accept
  | split : PikeActionAt here (.split a.val b.val) (.epsilon [a, b])
  | save : PikeActionAt here (.save slot pc.val) (.epsilon [pc])
  | pass (h : assertion kind here = true) :
      PikeActionAt here (.emptyWidth kind pc.val) (.epsilon [pc])
  | blocked (h : assertion kind here = false) :
      PikeActionAt here (.emptyWidth kind pc) .reject
  | hit (h : (Cursor.nextRune here).any (fun c => CharClass.contains c.val rs) = true) :
      PikeActionAt here (.charClass rs pc.val) (.consume pc)
  | miss (h : (Cursor.nextRune here).any (fun c => CharClass.contains c.val rs) = false) :
      PikeActionAt here (.charClass rs pc) .reject

private def pikeCodeAgrees (p : Program) (here : Cursor) (code : List prog.Inst)
    (action : prog.Inst → Result PikeBoundaryAction) : Prop :=
  p.code[0]? = some .fail ∧
    ∀ (pc : U16) (inst : prog.Inst) (act : PikeBoundaryAction), pc ≠ 0#u16 →
      code[pc.val]? = some inst → action inst = .ok act →
      ∃ semantic, p.code[pc.val]? = some semantic ∧ PikeActionAt here semantic act

/-- Relates the packed instruction observations at this rune boundary to the
    independently specified Pike program. PC zero denotes failure. -/
def PikeCodeAgrees (p : Program) (prev next : Option Char) (code : List prog.Inst)
    (action : prog.Inst → Result PikeBoundaryAction) : Prop :=
  pikeCodeAgrees p (Cursor.mk prev next 0 0) code action

/-- Structural encodings for the supported Pike instructions. The edge fields
    hold full addresses; the DFA's casts do not truncate these edges. -/
inductive PikeInstEncoding (runes : Slice U32) : prog.Inst → Inst → Prop where
  | fail (op : i.op = .Fail) : PikeInstEncoding runes i .fail
  | accept (op : i.op = .Match) : PikeInstEncoding runes i .accept
  | split {a b : U16} (op : i.op = .Alt) (out : i.out.val = a.val) (arg : i.arg.val = b.val) :
      PikeInstEncoding runes i (.split a.val b.val)
  | save {pc : U16} (op : i.op = .Capture) (out : i.out.val = pc.val) :
      PikeInstEncoding runes i (.save i.arg.val pc.val)
  | literal {pc : U16} (op : i.op = .Rune1) (out : i.out.val = pc.val) :
      PikeInstEncoding runes i (.charClass (CharClass.singleton (UInt32.ofBitVec i.arg.bv)) pc.val)
  | runeClass {pc : U16} (op : i.op = .Rune) (out : i.out.val = pc.val) (bounds : InstRuneRangeValid i runes)
      (enc : runes.val.slice i.rune_start.val (i.rune_start.val + (instInlineValue i).val) =
        rs.flatMap (fun p => [⟨p.1.toBitVec⟩, ⟨p.2.toBitVec⟩]))
      (valid : ∀ p ∈ rs, p.1 ≤ p.2) (ordered : rs.Pairwise (fun a b => a.2 < b.1)) :
      PikeInstEncoding runes i (.charClass rs pc.val)

/-- Encode the next scalar (or EOF) supplied to the DFA. -/
def pikeBoundaryRune : Option Char → U32
  | none => prog.END_OF_INPUT
  | some c => ⟨c.val.toBitVec⟩

private theorem pikeBoundaryRune_not_eof (c : Char) : pikeBoundaryRune (some c) ≠ prog.END_OF_INPUT := by
  intro h
  have he := congrArg UScalar.val h
  rw [prog.END_OF_INPUT] at he
  change c.toNat = 4294967295 at he
  have hc := c.valid
  simp [UInt32.isValidChar, UInt32.lt_iff_toNat_lt] at hc
  omega

private theorem pike_target_cast (field : U32) (pc : U16) (h : field.val = pc.val) :
    UScalar.cast .U16 field = pc := by
  apply UScalar.eq_of_val_eq
  rw [cast_val_of_le _ _ (by rw [h]; scalar_tac), h]

private theorem pike_consuming_action (runes : Slice U32) (previous next : Option U8)
    (here : Cursor) (i : prog.Inst) (rs : CharClass) (pc : U16) (out : i.out.val = pc.val)
    (hop : i.op = .Rune1 ∨ i.op = .Rune)
    (matchRune : ∀ c : Char, prog.Inst.matches i i.op (pikeBoundaryRune (some c)) runes =
      .ok (CharClass.contains c.val rs)) (act : PikeBoundaryAction)
    (h : pikeBoundaryAction runes previous next (pikeBoundaryRune (Cursor.nextRune here)) i = .ok act) :
    PikeActionAt here (.charClass rs pc.val) act := by
  cases hn : Cursor.nextRune here with
  | none =>
    have hAction : pikeBoundaryAction runes previous next (pikeBoundaryRune (Cursor.nextRune here)) i = .ok .reject := by
      rcases hop with hop | hop <;> simp [hn, pikeBoundaryRune, pikeBoundaryAction, hop] <;> rfl
    have he := Result.ok_injective (h.symm.trans hAction)
    subst act
    exact .miss (by simp [hn])
  | some c =>
    have hcast := pike_target_cast i.out pc out
    have hAction : pikeBoundaryAction runes previous next (pikeBoundaryRune (Cursor.nextRune here)) i =
        .ok (if CharClass.contains c.val rs then .consume pc else .reject) := by
      rw [hn]
      have hm := matchRune c
      rcases hop with hop | hop <;> rw [hop] at hm <;>
        simp [pikeBoundaryAction, hop, pikeBoundaryRune_not_eof, hcast, hm] <;> rfl
    have eq := Result.ok_injective (h.symm.trans hAction)
    cases hb : CharClass.contains c.val rs <;> simp only [hb, Bool.false_eq_true, ite_false, ite_true] at eq
    · subst act; exact .miss (by simpa [hn] using hb)
    · subst act; exact .hit (by simpa [hn] using hb)

private theorem PikeInstEncoding.action {runes : Slice U32} {i : prog.Inst} {semantic : Inst}
    (enc : PikeInstEncoding runes i semantic) (here : Cursor) (previous next : Option U8)
    (act : PikeBoundaryAction)
    (h : pikeBoundaryAction runes previous next (pikeBoundaryRune (Cursor.nextRune here)) i = .ok act) :
    PikeActionAt here semantic act := by
  cases enc with
  | fail op =>
    have e : PikeBoundaryAction.reject = act := Result.ok_injective (by simpa [pikeBoundaryAction, op] using h)
    subst act; exact .fail
  | accept op =>
    have e : PikeBoundaryAction.accept = act := Result.ok_injective (by simpa [pikeBoundaryAction, op] using h)
    subst act; exact .accept
  | @split a b op out arg =>
    simp only [pikeBoundaryAction, op, pike_target_cast _ _ out, pike_target_cast _ _ arg] at h
    have e : PikeBoundaryAction.epsilon [a, b] = act := Result.ok_injective h
    subst act; exact .split
  | @save pc op out =>
    have e : PikeBoundaryAction.epsilon [pc] = act := Result.ok_injective (by
      simpa [pikeBoundaryAction, op, pike_target_cast _ _ out] using h)
    subst act; exact .save
  | literal op out =>
    refine pike_consuming_action runes previous next here i _ _ out (.inl op) (fun c => ?_) act h
    rw [op, prog.Inst.matches, matches_basic_refines]
    rfl
  | runeClass op out bounds er valid ordered =>
    refine pike_consuming_action runes previous next here i _ _ out (.inr op) (fun c => ?_) act h
    obtain ⟨rs', hr, hv⟩ := inst_runes_refines i runes bounds
    simp only [op, prog.Inst.matches, hr, bind_ok]
    rw [matches_class_refines _ _ _ (hv.trans er) valid ordered]
    rfl

private theorem pike_encoding_at {runes : Slice U32} {code : List prog.Inst} {spec : List Inst}
    (enc : List.Forall₂ (PikeInstEncoding runes) code spec) (pc : Nat) (i : prog.Inst)
    (h : code[pc]? = some i) :
    ∃ semantic, spec[pc]? = some semantic ∧ PikeInstEncoding runes i semantic := by
  induction enc generalizing pc with
  | nil => simp at h
  | cons head _ ih =>
    cases pc with
    | zero => simp at h; subst i; exact ⟨_, rfl, head⟩
    | succ n => exact ih n h

/-- Structural packed-code correspondence is sufficient: callers do not have
    to assume equivalence of the actions at each rune boundary. -/
theorem pike_code_agrees_of_encoding (p : Program) (prev nextRune : Option Char)
    (code : List prog.Inst) (runes : Slice U32) (previous next : Option U8)
    (zero : p.code[0]? = some .fail)
    (enc : List.Forall₂ (PikeInstEncoding runes) code p.code.toList) :
    PikeCodeAgrees p prev nextRune code (pikeBoundaryAction runes previous next (pikeBoundaryRune nextRune)) := by
  refine ⟨zero, fun pc inst act _ hi ha => ?_⟩
  obtain ⟨semantic, hsem, henc⟩ := pike_encoding_at enc pc.val inst hi
  exact ⟨semantic, by simpa using hsem, henc.action (Cursor.mk prev nextRune 0 0) previous next act ha⟩

/-- Earlier destinations win after capture erasure; a zero target cannot
    contribute to future acceptance because the Pike program has Fail there. -/
private def normalizePikeNext (emitted : Nat → Bool) : List Nat → List Nat
  | [] => []
  | pc :: rest =>
    if pc = 0 ∨ emitted pc = true then normalizePikeNext emitted rest
    else pc :: normalizePikeNext (Function.update emitted pc true) rest

/-- Run the actual Pike transition and observe only acceptance and the ordered
    PC set after erasing captures, Fail targets at zero, and duplicate targets. -/
def pikeAdvancePCs (p : Program) (prev next : Option Char) (fuel : Nat) (seeds : List U16) :
    Except VmError (Bool × List Nat) :=
  let here := Cursor.mk prev next 0 0
  let pending := seeds.map fun seed => Thread.mk seed.val 0 #[]
  let result := PositionReport.result (advance p here fuel pending (Array.replicate p.code.size false) [] 0)
  result.map fun (m, threads) => (m.isSome, normalizePikeNext (fun _ => false) (threads.map Thread.pc))

private def pikeSeen (flags : Array Bool) (seen : Nat → Bool) : Prop :=
  ∀ pc, pc ≠ 0 → (flags[pc]?).getD false = seen pc

private theorem pikeSeen_zero (flags : Array Bool) (seen : Nat → Bool) (h : pikeSeen flags seen) :
    pikeSeen (flags.set! 0 true) seen := by
  intro pc hpc
  simpa [hpc] using h pc hpc

private theorem pikeSeen_set (flags : Array Bool) (seen : Nat → Bool) (h : pikeSeen flags seen)
    (pc : Nat) (hlt : pc < flags.size) :
    pikeSeen (flags.set! pc true) (Function.update seen pc true) := by
  intro q hq
  by_cases e : q = pc
  · subst q
    simp [Array.getElem?_setIfInBounds_self_of_lt hlt]
  · simpa only [Array.set!_eq_setIfInBounds, Array.getElem?_setIfInBounds_ne (Ne.symm e),
      Function.update_of_ne e] using h q hq

private theorem pike_pc_zero (pc : U16) : pc = 0#u16 ↔ pc.val = 0 := by
  simpa only [show (0#u16 : U16).val = 0 by scalar_tac] using
    (show pc = 0#u16 ↔ pc.val = (0#u16 : U16).val from
      ⟨congrArg UScalar.val, UScalar.eq_of_val_eq⟩)

private theorem pike_seen_lookup (flags : Array Bool) (seen : Nat → Bool) (h : pikeSeen flags seen)
    (pc : U16) (hn : pc ≠ 0#u16) : flags[pc.val]? = some true ↔ seen pc.val = true := by
  have he := h pc.val (mt (pike_pc_zero pc).mpr hn)
  cases hflag : flags[pc.val]? <;> simp_all

private theorem pike_size_lookup {p : Program} {pc : Nat} {inst : Inst}
    (h : p.code[pc]? = some inst) : pc < p.code.size := by
  by_contra hn
  simp [Array.getElem?_eq_none (Nat.le_of_not_gt hn)] at h

private theorem pike_pending_cons (pending : List Thread) (pc : U16) (work : List U16)
    (h : pending.map Thread.pc = (pc :: work).map UScalar.val) :
    ∃ t tail, pending = t :: tail ∧ (Thread.pc t) = pc.val ∧ tail.map Thread.pc = work.map UScalar.val := by
  cases pending with
  | nil => simp at h
  | cons t tail =>
    simp only [List.map_cons, List.cons.injEq] at h
    exact ⟨t, tail, rfl, h.1, h.2⟩

private theorem pike_boundary_advance (p : Program) (here : Cursor) (code : List prog.Inst)
    (action : prog.Inst → Result PikeBoundaryAction) (agree : pikeCodeAgrees p here code action)
    {work : List U16} {seen emitted : Nat → Bool} {seeds output : List U16} {matched : Bool}
    (h : PikeBoundary code action work seen emitted seeds output matched)
    (flags : Array Bool) (pending revNext : List Thread) (steps : Nat)
    (hflags : flags.size = p.code.size) (hseen : pikeSeen flags seen)
    (hwork : pending.map Thread.pc = work.map UScalar.val) :
    ∃ fuel m tail, PositionReport.result (advance p here fuel pending flags revNext steps) =
        .ok (m, revNext.reverse ++ tail) ∧ m.isSome = matched ∧
      output.map UScalar.val = seeds.map UScalar.val ++ normalizePikeNext emitted (tail.map Thread.pc) := by
  induction h generalizing flags pending revNext steps with
  | exhausted =>
    have hp : pending = [] := by simpa using hwork
    subst pending
    exact ⟨0, none, [], by simp [advance.eq_1], rfl, by simp [normalizePikeNext]⟩
  | @skip pc seen work emitted seeds output matched skipped rest ih =>
    obtain ⟨t, tail, rfl, hp, ht⟩ := pike_pending_cons pending pc work hwork
    by_cases prev : flags[(Thread.pc t)]? = some true
    · obtain ⟨fuel, m, more, r, hm, ho⟩ := ih flags tail revNext (steps + 1) hflags hseen ht
      exact ⟨fuel + 1, m, more, by simpa only [advance.eq_3, beq_iff_eq, prev, ite_true] using r, hm, ho⟩
    · have hzero : pc = 0#u16 := by
        by_contra hn
        have hvisit := (pike_seen_lookup flags seen hseen pc hn).mpr (skipped.resolve_left hn)
        exact prev (by simpa only [hp] using hvisit)
      have hz : Thread.pc t = 0 := hp.trans ((pike_pc_zero pc).mp hzero)
      rw [hz] at prev
      obtain ⟨fuel, m, more, r, hm, ho⟩ := ih (flags.set! 0 true) tail revNext (steps + 1)
        (by simpa using hflags) (pikeSeen_zero _ _ hseen) ht
      exact ⟨fuel + 1, m, more,
        by simpa only [advance.eq_3, beq_iff_eq, prev, ite_false, hz, agree.1] using r, hm, ho⟩
  | @accept pc seen inst work emitted seeds fresh looked op =>
    obtain ⟨t, tail, rfl, hp, ht⟩ := pike_pending_cons pending pc work hwork
    obtain ⟨i, hi, ha⟩ := agree.2 pc inst .accept fresh.1 looked op
    have hf : ¬flags[pc.val]? = some true := by
      rw [pike_seen_lookup flags seen hseen pc fresh.1, fresh.2]
      decide
    cases ha
    let m : Match := ⟨Thread.startByte t, Cursor.byteIndex here, Cursor.runeIndex here,
      ((Thread.slots t).set! 0 (Int.ofNat (Thread.startByte t))).set! 1 (Int.ofNat (Cursor.byteIndex here))⟩
    refine ⟨1, some m, [], ?_, rfl, by simp [normalizePikeNext]⟩
    simp only [advance.eq_3, beq_iff_eq, hf, ite_false, hp, hi, List.append_nil, m]
  | @reject pc seen inst work emitted seeds output matched fresh looked op rest ih =>
    obtain ⟨t, tail, rfl, hp, ht⟩ := pike_pending_cons pending pc work hwork
    obtain ⟨i, hi, ha⟩ := agree.2 pc inst .reject fresh.1 looked op
    have hf : ¬flags[pc.val]? = some true := by
      rw [pike_seen_lookup flags seen hseen pc fresh.1, fresh.2]
      decide
    have hb : Thread.pc t < flags.size := by simpa only [hp, hflags] using pike_size_lookup hi
    have hs : pikeSeen (flags.set! (Thread.pc t) true) (Function.update seen pc.val true) := by
      simpa only [hp] using pikeSeen_set flags seen hseen (Thread.pc t) hb
    obtain ⟨fuel, m, more, r, hm, ho⟩ := ih (flags.set! (Thread.pc t) true) tail revNext (steps + 1)
      (by simpa using hflags) hs ht
    refine ⟨fuel + 1, m, more, ?_, hm, ho⟩
    cases ha <;> rename_i ha <;> simp_all [advance.eq_3]
  | @epsilon pc seen inst targets work emitted seeds output matched fresh looked op rest ih =>
    obtain ⟨t, tail, rfl, hp, ht⟩ := pike_pending_cons pending pc work hwork
    obtain ⟨i, hi, ha⟩ := agree.2 pc inst (.epsilon targets) fresh.1 looked op
    have hf : ¬flags[pc.val]? = some true := by
      rw [pike_seen_lookup flags seen hseen pc fresh.1, fresh.2]
      decide
    have hb : Thread.pc t < flags.size := by simpa only [hp, hflags] using pike_size_lookup hi
    have hs : pikeSeen (flags.set! (Thread.pc t) true) (Function.update seen pc.val true) := by
      simpa only [hp] using pikeSeen_set flags seen hseen (Thread.pc t) hb
    have cont (todo : List Thread) (hstate : todo.map Thread.pc = (targets ++ work).map UScalar.val)
        (hstep : ∀ fuel, PositionReport.result (advance p here (fuel + 1) (t :: tail) flags revNext steps) =
          PositionReport.result (advance p here fuel todo (flags.set! (Thread.pc t) true) revNext (steps + 1))) :
        ∃ fuel m more, PositionReport.result (advance p here fuel (t :: tail) flags revNext steps) =
            .ok (m, revNext.reverse ++ more) ∧ m.isSome = matched ∧
          output.map UScalar.val = seeds.map UScalar.val ++ normalizePikeNext emitted (more.map Thread.pc) := by
      obtain ⟨fuel, m, more, r, hm, ho⟩ := ih (flags.set! (Thread.pc t) true) todo revNext (steps + 1)
        (by simpa using hflags) hs hstate
      exact ⟨fuel + 1, m, more, (hstep fuel).trans r, hm, ho⟩
    cases ha with
    | split =>
      rename_i a b
      apply cont (Thread.mk a.val (Thread.startByte t) (Thread.slots t) :: Thread.mk b.val (Thread.startByte t) (Thread.slots t) :: tail)
      · simp [ht]
      · intro fuel; simp [advance.eq_3, beq_iff_eq, hf, hp, hi]
    | save =>
      rename_i slot target
      apply cont (Thread.mk target.val (Thread.startByte t) ((Thread.slots t).set! slot (Int.ofNat (Cursor.byteIndex here))) :: tail)
      · simp [ht]
      · intro fuel; simp [advance.eq_3, beq_iff_eq, hf, hp, hi]
    | pass ok =>
      rename_i kind target
      apply cont (Thread.mk target.val (Thread.startByte t) (Thread.slots t) :: tail)
      · simp [ht]
      · intro fuel; simp [advance.eq_3, beq_iff_eq, hf, hp, hi, ok]
  | @consume pc seen inst work emitted seeds output matched target fresh looked op rest ih =>
    obtain ⟨t, tail, rfl, hp, ht⟩ := pike_pending_cons pending pc work hwork
    obtain ⟨i, hi, ha⟩ := agree.2 pc inst (.consume target) fresh.1 looked op
    have hf : ¬flags[pc.val]? = some true := by
      rw [pike_seen_lookup flags seen hseen pc fresh.1, fresh.2]
      decide
    have hb : Thread.pc t < flags.size := by simpa only [hp, hflags] using pike_size_lookup hi
    have hs : pikeSeen (flags.set! (Thread.pc t) true) (Function.update seen pc.val true) := by
      simpa only [hp] using pikeSeen_set flags seen hseen (Thread.pc t) hb
    cases ha with
    | hit ok =>
      let dest := Thread.mk target.val (Thread.startByte t) (Thread.slots t)
      obtain ⟨fuel, m, more, r, hm, ho⟩ := ih (flags.set! (Thread.pc t) true) tail (dest :: revNext) (steps + 1)
        (by simpa using hflags) hs ht
      refine ⟨fuel + 1, m, dest :: more, ?_, hm, ?_⟩
      · simpa [advance.eq_3, beq_iff_eq, hf, hp, hi, ok, dest, List.reverse_cons, List.append_assoc] using r
      · change output.map UScalar.val = seeds.map UScalar.val ++ normalizePikeNext emitted
          (target.val :: more.map Thread.pc)
        by_cases skip : target = 0#u16 ∨ emitted target.val = true
        · simpa only [normalizePikeNext, ← pike_pc_zero target, skip, ite_true] using ho
        · simpa only [normalizePikeNext, ← pike_pc_zero target, skip, ite_false, List.map_append,
            List.map_cons, List.map_nil, List.append_assoc, List.singleton_append] using ho

/-- On packed code with matching Pike instruction effects, a successful DFA
    transition gives exactly the successful Pike boundary's acceptance and
    ordered capture-free next PCs. The witness fuel drains that boundary. -/
theorem determinize_step_refines_pikevm (p : Program) (prev nextRune : Option Char)
    (insts : Slice prog.Inst) (runes : Slice U32) (root : U16) (seeds : Slice U16)
    (restart : Bool) (previous next : Option U8) (rune : U32) (output output' : Slice U16)
    (len : Usize) (matched : Bool) (hseeds : seeds.val.length < Usize.max)
    (agree : PikeCodeAgrees p prev nextRune insts.val (pikeBoundaryAction runes previous next rune))
    (h : dfa.determinize_step insts runes root seeds restart previous next rune output =
      .ok (some (len, matched), output')) :
    ∃ fuel, pikeAdvancePCs p prev nextRune fuel (seeds.val ++ if restart then [root] else []) =
      .ok (matched, (output'.val.take len.val).map UScalar.val) := by
  obtain ⟨_, boundary⟩ := determinize_step_refines insts runes root seeds restart previous next rune
    output output' len matched hseeds h
  let work := seeds.val ++ if restart then [root] else []
  let flags := Array.replicate p.code.size false
  let pending := work.map fun seed : U16 => Thread.mk seed.val 0 #[]
  have hseen : pikeSeen flags (fun _ => false) := by
    intro pc _
    simp only [flags, Array.getElem?_replicate]
    split <;> rfl
  obtain ⟨fuel, m, more, he, hm, out⟩ := pike_boundary_advance p (Cursor.mk prev nextRune 0 0)
    insts.val (pikeBoundaryAction runes previous next rune) agree boundary flags pending [] 0
    (by simp [flags]) hseen (by simp [pending, work, List.map_map, Function.comp_def])
  refine ⟨fuel, ?_⟩
  unfold pikeAdvancePCs
  change (PositionReport.result (advance p (Cursor.mk prev nextRune 0 0) fuel pending flags [] 0)).map _ = _
  rw [he]
  simp only [Except.map, List.reverse_nil, List.nil_append, hm, out, List.map_nil]

/-- DFA/Pike agreement for successful transitions on structurally encoded
    programs. Unlike `determinize_step_refines_pikevm`, no action relation is a premise. -/
theorem determinize_step_refines_encoded_pikevm (p : Program) (prev nextRune : Option Char)
    (insts : Slice prog.Inst) (runes : Slice U32) (root : U16) (seeds : Slice U16)
    (restart : Bool) (previous next : Option U8) (output output' : Slice U16)
    (len : Usize) (matched : Bool) (hseeds : seeds.val.length < Usize.max)
    (zero : p.code[0]? = some .fail)
    (enc : List.Forall₂ (PikeInstEncoding runes) insts.val p.code.toList)
    (h : dfa.determinize_step insts runes root seeds restart previous next (pikeBoundaryRune nextRune) output =
      .ok (some (len, matched), output')) :
    ∃ fuel, pikeAdvancePCs p prev nextRune fuel (seeds.val ++ if restart then [root] else []) =
      .ok (matched, (output'.val.take len.val).map UScalar.val) :=
  determinize_step_refines_pikevm p prev nextRune insts runes root seeds restart previous next _
    output output' len matched hseeds (pike_code_agrees_of_encoding p prev nextRune insts.val runes previous next zero enc) h

private def packedLiteralCode : Result (Slice prog.Inst) := do
  let failInst ← prog.Inst.new .Fail 0#u32 0#u32 0#u32
  let literal ← prog.Inst.new .Rune1 97#u32 0#u32 0#u32
  let literal ← prog.Inst.set_branches literal 2#u32 97#u32
  let accept ← prog.Inst.new .Match 0#u32 0#u32 0#u32
  .ok ((Array.make 3#usize [failInst, literal, accept]).to_slice)

private def literalCode : Slice prog.Inst :=
  (Array.make 3#usize [⟨0#u32, 0#u32, 0#u32, .Fail, packInline 0#u32⟩,
    ⟨2#u32, 97#u32, 0#u32, .Rune1, packInline 0#u32⟩,
    ⟨0#u32, 0#u32, 0#u32, .Match, packInline 0#u32⟩]).to_slice

private def literalProgram : Program :=
  ⟨#[.fail, .charClass (CharClass.singleton 'a'.val) 2, .accept], 1, #[""]⟩

private def onePC (pc : U16) : Slice U16 := (Array.make 1#usize [pc]).to_slice

private theorem literal_dfa_step :
    dfa.determinize_step literalCode (emptySlice U32) 1#u16 (emptySlice U16) true none (some 97#u8)
      (pikeBoundaryRune (some 'a')) (onePC 0#u16) = .ok (some (1#usize, false), onePC 2#u16) := by
  let bits := (Array.repeat 256#usize 0#u64).to_slice
  let stack := (Array.repeat 256#usize 0#u16).to_slice
  let marked := bits.set 0#usize 2#u64
  let emitted := bits.set 0#usize 4#u64
  have add : (0#usize + 1#usize : Result Usize) = .ok 1#usize := by
    obtain ⟨n, h, eq⟩ := spec_success (Usize.add_spec (x := 0#usize) (y := 1#usize) (by scalar_tac))
    exact h.trans (congrArg Result.ok (UScalar.eq_of_val_eq eq))
  unfold dfa.determinize_step
  simp only [Array.to_slice_mut, lift, bind_ok]
  change dfa.determinize_step_loop 0#usize literalCode (emptySlice U32) 1#u16 (emptySlice U16) true
    none (some 97#u8) (pikeBoundaryRune (some 'a')) (onePC 0#u16) bits bits stack 0#usize 0#usize 0#u16 = _
  unfold dfa.determinize_step_loop
  rw [loop.eq_1]
  try dsimp only
  have first : dfa.determinize_step_loop.body literalCode (emptySlice U32) 1#u16 (emptySlice U16) true
      none (some 97#u8) (pikeBoundaryRune (some 'a')) 0#usize (onePC 0#u16) bits bits stack
      0#usize 0#usize 0#u16 = .ok (.cont (1#usize, onePC 2#u16, marked, emitted, stack, 0#usize, 1#usize, 0#u16)) := by
    have pending : dfa.pending_pc 0#u16 (emptySlice U16) 1#u16 true stack 0#usize 0#usize =
        .ok (some 1#u16, 0#usize, 1#usize) := by
      simp [dfa.pending_pc, show (emptySlice U16).len = 0#usize by rfl, add]
    have probe (pc : Usize) (mask : U64) (rem : pc % 64#usize = Result.ok pc)
        (shift : 1#u64 <<< pc = Result.ok mask) (div : pc / 64#usize = Result.ok 0#usize) :
        dfaProbe bits pc = .ok (0#u64, mask, bits.set 0#usize) := by
      have lookup : bits.val[0]? = some 0#u64 := by
        simp only [bits, Array.val_to_slice, Array.repeat_val, List.getElem?_replicate]
        rfl
      have word : bits.index_usize 0#usize = .ok 0#u64 := by
        simp [Slice.index_usize, lookup]
      simp [dfaProbe, rem, shift, div, Slice.index_mut_usize, word]
    have probe1 := probe 1#usize 2#u64 (by rfl) (by rfl) (by rfl)
    have probe2 := probe 2#usize 4#u64 (by rfl) (by rfl) (by rfl)
    let inst : prog.Inst := ⟨2#u32, 97#u32, 0#u32, .Rune1, packInline 0#u32⟩
    have found : literalCode.index_usize 1#usize = .ok inst := by rfl
    have matched : prog.Inst.matches inst .Rune1 (pikeBoundaryRune (some 'a')) (emptySlice U32) = .ok true := by rfl
    have addr : core.convert.num.FromUsizeU16.from 1#u16 = 1#usize := by
      apply UScalar.eq_of_val_eq
      change (UScalar.cast .Usize (1#u16)).val = _
      rw [cast_val_of_le _ _ (by scalar_tac)]
      rfl
    have target : UScalar.cast .Usize inst.out = 2#usize := by
      apply UScalar.eq_of_val_eq
      rw [cast_val_of_le _ _ (by scalar_tac)]
      rfl
    rw [dfa_body_eq_visit, pending, bind_ok]
    change dfaVisit literalCode (emptySlice U32) none (some 97#u8) (pikeBoundaryRune (some 'a'))
      1#usize (onePC 0#u16) bits bits stack 0#usize 0#usize 1#u16 = _
    simp only [dfaVisit, show (1#u16 : U16) ≠ 0#u16 by decide, ite_false, addr, probe1, bind_ok,
      found, show inst.op = .Rune1 by rfl, pikeBoundaryRune_not_eof, matched, eq_self, ite_true, target, dfaEmit, probe2]
    have dst : UScalar.cast .U16 (2#usize) = 2#u16 := by
      apply UScalar.eq_of_val_eq
      rw [cast_val_of_le _ _ (by scalar_tac)]
      rfl
    have update : (onePC 0#u16).update 0#usize 2#u16 = .ok (onePC 2#u16) := by rfl
    simp only [show (0#u64 &&& 2#u64) = 0#u64 by rfl, show (0#u64 &&& 4#u64) = 0#u64 by rfl,
      ne_self_iff_false, show (2#usize : Usize) ≠ 0#usize by decide, false_or, ite_false,
      show (onePC 0#u16).len = 1#usize by rfl, show (0#usize : Usize) ≠ 1#usize by decide,
      dst, update, add, bind_ok]
    try rfl
  rw [first, bind_ok]
  dsimp only
  rw [loop.eq_1]
  try dsimp only
  have last : dfa.determinize_step_loop.body literalCode (emptySlice U32) 1#u16 (emptySlice U16) true
      none (some 97#u8) (pikeBoundaryRune (some 'a')) 1#usize (onePC 2#u16) marked emitted stack
      0#usize 1#usize 0#u16 = .ok (.done (some (1#usize, false), onePC 2#u16)) := by
    simp [dfa_body_eq_visit, dfa.pending_pc, emptySlice]
  rw [last, bind_ok]

/-- The actual MIR packing and branch update produce a `Fail; Rune1 'a'; Match`
    program. At the first boundary both transitions advance to the accept PC
    without accepting before the rune has been consumed. -/
theorem packed_literal_step_witness :
    ∃ fuel, packedLiteralCode = .ok literalCode ∧
      dfa.determinize_step literalCode (emptySlice U32) 1#u16 (emptySlice U16) true none (some 97#u8)
        (pikeBoundaryRune (some 'a')) (onePC 0#u16) = .ok (some (1#usize, false), onePC 2#u16) ∧
      pikeAdvancePCs literalProgram none (some 'a') fuel [1#u16] = .ok (false, [2]) := by
  have packed : packedLiteralCode = .ok literalCode := by
    simp only [packedLiteralCode, inst_new_refines _ _ _ _ (by decide : (0#u32 : U32).val < 2 ^ 24),
      prog.Inst.set_branches, bind_ok, literalCode]
  have enc : List.Forall₂ (PikeInstEncoding (emptySlice U32)) literalCode.val literalProgram.code.toList :=
    .cons (.fail rfl) (.cons (.literal (pc := 2#u16) rfl rfl) (.cons (.accept rfl) .nil))
  obtain ⟨fuel, agreed⟩ := determinize_step_refines_encoded_pikevm literalProgram none (some 'a')
    literalCode (emptySlice U32) 1#u16 (emptySlice U16) true none (some 97#u8) (onePC 0#u16)
    (onePC 2#u16) 1#usize false (by change 0 < Usize.max; scalar_tac) (by rfl) enc literal_dfa_step
  exact ⟨fuel, packed, literal_dfa_step, agreed⟩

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

/-- The leading scan follows only single-successor epsilon instructions,
    stopping at the first split. Its incomplete flag records whether an
    assertion or capture occurred on that path. -/
inductive PrefilterEntry (code : List prog.Inst) : U32 → Bool → U32 → Bool → Prop where
  | split (atPc : code[pc.val]? = some inst) (op : inst.op = .Alt) :
      PrefilterEntry code pc incomplete pc incomplete
  | nop (atPc : code[pc.val]? = some inst) (op : inst.op = .Nop)
      (tail : PrefilterEntry code inst.out incomplete entry final) :
      PrefilterEntry code pc incomplete entry final
  | capture (atPc : code[pc.val]? = some inst) (op : inst.op = .Capture)
      (tail : PrefilterEntry code inst.out true entry final) :
      PrefilterEntry code pc incomplete entry final
  | assertion (atPc : code[pc.val]? = some inst) (op : inst.op = .EmptyWidth)
      (tail : PrefilterEntry code inst.out true entry final) :
      PrefilterEntry code pc incomplete entry final

private theorem entry_alt_body_refines (insts : Slice prog.Inst) (steps : Usize) (pc : U32)
    (incomplete : Bool) (flow : ControlFlow (Usize × U32 × Bool) (Option (U32 × Usize × Bool)))
    (h : prefilter.entry_alt_loop.body insts steps pc incomplete = .ok flow) :
    match flow with
    | .done none => True
    | .done (some (entry, _, final)) => PrefilterEntry insts.val pc incomplete entry final
    | .cont (_, next, nextIncomplete) => ∀ entry final, PrefilterEntry insts.val next nextIncomplete entry final →
        PrefilterEntry insts.val pc incomplete entry final := by
  unfold prefilter.entry_alt_loop.body at h
  split at h
  · obtain ⟨steps', _, h⟩ := bind_ok_inv h
    simp only [lift, bind_ok, core.slice.Slice.get, core.slice.index.Usize.get,
      Slice.getElem?_Usize_eq] at h
    have hc : (UScalar.cast .Usize pc).val = pc.val := cast_val_of_le .Usize _ (by scalar_tac)
    rw [hc] at h
    cases he : insts.val[pc.val]? with
    | none =>
      rw [he] at h
      have eq := Result.ok_injective h
      subst flow
      trivial
    | some inst =>
      rw [he] at h
      simp only [prog.Inst.impl.op, prog.Inst.impl.out, bind_ok] at h
      cases op : inst.op <;> simp only [op] at h <;>
        have eq := Result.ok_injective h <;> subst flow
      all_goals first | trivial | exact .split he op | exact fun _ _ tail => .nop he op tail |
        exact fun _ _ tail => .capture he op tail | exact fun _ _ tail => .assertion he op tail
  · have eq := Result.ok_injective h
    subst flow
    trivial

private theorem entry_alt_loop_refines (insts : Slice prog.Inst) (state : Usize × U32 × Bool)
    (result : Option (U32 × Usize × Bool))
    (h : LoopReturns (fun (steps, pc, incomplete) => prefilter.entry_alt_loop.body insts steps pc incomplete)
      state result) :
    match result with
    | none => True
    | some (entry, _, final) => PrefilterEntry insts.val state.2.1 state.2.2 entry final := by
  induction h with
  | @done state result h =>
    rcases state with ⟨steps, pc, incomplete⟩
    cases result with
    | none => trivial
    | some data =>
      rcases data with ⟨entry, count, final⟩
      exact entry_alt_body_refines insts steps pc incomplete (.done (some (entry, count, final))) h
  | @more state next result h _ ih =>
    rcases state with ⟨steps, pc, incomplete⟩
    rcases next with ⟨steps', pc', incomplete'⟩
    cases result with
    | none => trivial
    | some data =>
      rcases data with ⟨entry, _, final⟩
      exact entry_alt_body_refines insts steps pc incomplete _ h entry final ih

/-- A successful prefilter entry scan reaches a split without reading any input. -/
theorem entry_alt_refines (insts : Slice prog.Inst) (start entry : U32) (steps : Usize) (final : Bool)
    (h : prefilter.entry_alt insts start = .ok (some (entry, steps, final))) :
    PrefilterEntry insts.val start false entry final := by
  unfold prefilter.entry_alt prefilter.entry_alt_loop at h
  exact entry_alt_loop_refines insts _ _ (loop_returns _ _ _ h)

/-- Starting from a simple-fold successor, collect runes up to (but not
    including) the first return to the orbit root. -/
inductive FoldOrbitTail (root : U32) : U32 → List U32 → Prop where
  | finished : FoldOrbitTail root root []
  | visit (fresh : rune ≠ root) (fold : unicode_tables.simple_fold rune = .ok next)
      (rest : FoldOrbitTail root next suffix) : FoldOrbitTail root rune (rune :: suffix)

private abbrev FoldOrbitState := Slice U32 × Usize × U32
private abbrev FoldOrbitResult := Option Usize × Slice U32

private def FoldOrbitPost (rune : U32) : FoldOrbitState → FoldOrbitResult → Prop
  | (_, _, _), (none, _) => True
  | (before, count, variant), (some len, after) =>
      len.val ≤ after.val.length ∧ ∃ suffix, FoldOrbitTail rune variant suffix ∧
        after.val.take len.val = before.val.take count.val ++ suffix

private theorem fold_orbit_loop_refines (rune : U32) (state : FoldOrbitState) (result : FoldOrbitResult)
    (h : LoopReturns (fun (orbit, count, variant) => prefilter.fold_orbit_loop.body rune orbit count variant)
      state result) (bound : state.2.1.val ≤ state.1.val.length) : FoldOrbitPost rune state result := by
  induction h with
  | @done state result h =>
    rcases state with ⟨orbit, count, variant⟩
    change count.val ≤ orbit.val.length at bound
    change prefilter.fold_orbit_loop.body rune orbit count variant = .ok (.done result) at h
    unfold prefilter.fold_orbit_loop.body at h
    split at h
    · change (if count = orbit.len then _ else _) =
        (Result.ok (.done result) : Result (ControlFlow FoldOrbitState FoldOrbitResult)) at h
      split at h
      · have eq := Result.ok_injective h
        cases eq
        trivial
      · obtain ⟨updated, _, h⟩ := bind_ok_inv h
        obtain ⟨inc, _, h⟩ := bind_ok_inv h
        obtain ⟨next, _, h⟩ := bind_ok_inv h
        exact nomatch Result.ok_injective h
    · rename_i guard
      have eq := Result.ok_injective h
      cases eq
      have hv : variant = rune := by
        by_contra ne
        exact guard (bne_iff_ne.mpr ne)
      subst variant
      exact ⟨bound, [], .finished, by simp⟩
  | @more state nextState result h _ ih =>
    rcases state with ⟨orbit, count, variant⟩
    change count.val ≤ orbit.val.length at bound
    change prefilter.fold_orbit_loop.body rune orbit count variant = .ok (.cont nextState) at h
    unfold prefilter.fold_orbit_loop.body at h
    split at h
    · rename_i guard
      change (if count = orbit.len then _ else _) =
        (Result.ok (.cont nextState) : Result (ControlFlow FoldOrbitState FoldOrbitResult)) at h
      split at h
      · exact nomatch Result.ok_injective h
      · rename_i notFull
        have hcount : count.val < orbit.val.length := by scalar_tac
        obtain ⟨newOrbit, eOrbit, hOrbit⟩ := spec_success (Slice.update_spec orbit count variant hcount)
        have hmax := orbit.property
        obtain ⟨inc, eInc, hInc⟩ := spec_success
          (Usize.add_spec (x := count) (y := 1#usize) (by scalar_tac))
        rw [eOrbit, bind_ok, eInc, bind_ok] at h
        obtain ⟨nextVariant, hFold, h⟩ := bind_ok_inv h
        have eq := Result.ok_injective h
        cases eq
        have hv : inc.val = count.val + 1 := by simpa using hInc
        have hb : inc.val ≤ newOrbit.val.length := by
          rw [hOrbit, Slice.set_val_eq, List.length_set, hv]
          omega
        specialize ih hb
        rcases result with ⟨(_ | len), out⟩
        · trivial
        · rcases ih with ⟨hbound, suffix, hs, hout⟩
          refine ⟨hbound, variant :: suffix, .visit (bne_iff_ne.mp guard) hFold hs, ?_⟩
          rw [hout, hOrbit, Slice.set_val_eq, hv, take_set_append _ _ _ hcount]
          simp only [List.append_assoc, List.singleton_append]
    · exact nomatch Result.ok_injective h

/-- A successful orbit extraction records the starting rune and its successive
    simple-fold partners in order, with no extra cells from the caller's slice. -/
theorem fold_orbit_refines (rune : U32) (orbit after : Slice U32) (len : Usize)
    (h : prefilter.fold_orbit rune orbit = .ok (some len, after)) :
    len.val ≤ after.val.length ∧ ∃ first suffix,
      unicode_tables.simple_fold rune = .ok first ∧ FoldOrbitTail rune first suffix ∧
        after.val.take len.val = rune :: suffix := by
  unfold prefilter.fold_orbit at h
  obtain ⟨initial, hInit, h⟩ := bind_ok_inv h
  obtain ⟨first, hFirst, h⟩ := bind_ok_inv h
  have hlen : (0#usize : Usize).val < orbit.val.length := by
    by_contra hn
    have no := List.getElem?_eq_none (l := orbit.val) (Nat.le_of_not_gt hn)
    simp only [Slice.update, no, fail_not_ok] at hInit
  obtain ⟨initial', hInit', hSet⟩ := spec_success (Slice.update_spec orbit 0#usize rune hlen)
  have eq := Result.ok_injective (hInit.symm.trans hInit')
  subst initial'
  unfold prefilter.fold_orbit_loop at h
  have hCount : (1#usize : Usize).val ≤ initial.val.length := by
    rw [eq, Slice.set_val_eq, List.length_set]
    scalar_tac
  obtain ⟨hb, suffix, hSuffix, hout⟩ := fold_orbit_loop_refines rune _ _ (loop_returns _ _ _ h) hCount
  refine ⟨hb, first, suffix, hFirst, hSuffix, ?_⟩
  have one : (1#usize : Usize).val = (0#usize : Usize).val + 1 := by scalar_tac
  rw [hout, eq, Slice.set_val_eq, one, take_set_append _ _ _ hlen]
  simp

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

/-- Returning literals entails that extraction entered at a split reached
    from the requested start by an input-preserving epsilon path. -/
theorem extract_kernel_entry (insts : Slice prog.Inst) (start : U32) (result : prefilter.LiteralSet)
    (h : prefilter.extract_kernel insts start = .ok (some result)) :
    ∃ entry final, PrefilterEntry insts.val start false entry final := by
  unfold prefilter.extract_kernel at h
  obtain ⟨found, hFound, h⟩ := bind_ok_inv h
  cases found with
  | none => simp at h
  | some data =>
    rcases data with ⟨entry, steps, final⟩
    exact ⟨entry, final, entry_alt_refines insts start entry steps final hFound⟩

#print axioms fast_context_refines
#print axioms is_match_state_eq_determinize_eof
#print axioms pending_pc_refines
#print axioms pending_pc_refines_worklist
#print axioms dfa_probe_ok
#print axioms determinize_step_refines
#print axioms determinize_step_refines_pikevm
#print axioms pike_code_agrees_of_encoding
#print axioms determinize_step_refines_encoded_pikevm
#print axioms packed_literal_step_witness
#print axioms determinize_step_empty_worklist
#print axioms entry_alt_refines
#print axioms fold_orbit_refines
#print axioms extract_kernel_returns_multiple
#print axioms extract_kernel_entry

end GoRegexSpec.Aeneas
