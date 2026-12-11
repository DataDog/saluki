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

private def prefixByte (folded : Bool) (b : U8) : U8 :=
  if folded && decide (65#u8 ≤ b ∧ b ≤ 90#u8) then b ||| 32#u8 else b

@[local simp] private theorem prefixByte_false : prefixByte false = id := by
  funext b
  rfl

private def BytePrefix (folded : Bool) (literal bytes : List U8) : Prop :=
  ∃ suffix, bytes.map (prefixByte folded) = literal.map (prefixByte folded) ++ suffix

/-- Some literal starts at this byte position, comparing only ASCII letters
    case-insensitively when folding is enabled. -/
def MatchesPrefixAt (lits : List (List U8)) (asciiCaseInsensitive : Bool) (bs : List U8) : Prop :=
  ∃ literal ∈ lits, BytePrefix asciiCaseInsensitive literal bs

private theorem prefix_map_mono {f g : Bool} (hf : f = true → g = true)
    {xs ys : List U8} (h : xs.map (prefixByte f) = ys.map (prefixByte f)) :
    xs.map (prefixByte g) = ys.map (prefixByte g) := by
  cases f <;> cases g <;> simp_all

private theorem bytePrefix_mono {f g : Bool} (hf : f = true → g = true)
    {literal bytes : List U8} (h : BytePrefix f literal bytes) : BytePrefix g literal bytes := by
  cases f <;> cases g <;> simp_all [BytePrefix]
  obtain ⟨suffix, e⟩ := h
  exact ⟨suffix.map (prefixByte true), by rw [e, List.map_append]⟩

private theorem bytePrefix_append {f : Bool} {literal bytes : List U8}
    (h : BytePrefix f literal bytes) (suffix : List U8) : BytePrefix f literal (bytes ++ suffix) := by
  obtain ⟨rest, e⟩ := h
  exact ⟨rest ++ suffix.map (prefixByte f), by simp [e, List.append_assoc]⟩

private def utf8Lead (tag : U8) (rune : U32) (shift : Nat) : U8 :=
  tag ||| UScalar.cast .U8 (⟨rune.bv >>> shift⟩ : U32)

private def utf8Trail (rune : U32) (shift : Nat) : U8 :=
  128#u8 ||| UScalar.cast .U8 ((⟨rune.bv >>> shift⟩ : U32) &&& 63#u32)

/-- Canonical UTF-8 bytes. The trace admits only Unicode scalars; the value of
    this encoding outside that domain is immaterial. -/
def prefilterUtf8 (rune : U32) : List U8 :=
  if rune ≤ 127#u32 then [UScalar.cast .U8 rune]
  else if rune ≤ 2047#u32 then [utf8Lead 192#u8 rune 6, utf8Trail rune 0]
  else if rune ≤ 65535#u32 then [utf8Lead 224#u8 rune 12, utf8Trail rune 6, utf8Trail rune 0]
  else [utf8Lead 240#u8 rune 18, utf8Trail rune 12, utf8Trail rune 6, utf8Trail rune 0]

def PrefilterScalar (rune : U32) : Prop :=
  rune.val ≤ 1114111 ∧ (rune.val ≤ 55295 ∨ 57344 ≤ rune.val)

/-- Finite accepting paths of the packed program. Empty-width assertions are
    relaxed to epsilon edges, so the coverage claim also applies to paths
    whose assertions hold in the actual surrounding input. The index is the
    bytes consumed by the path, not including any unconsumed input. -/
inductive PrefilterTrace (code : List prog.Inst) (pool : Slice U32) : U32 → List U8 → Prop where
  | accept (atPc : code[pc.val]? = some inst) (op : inst.op = .Match) :
      PrefilterTrace code pool pc []
  | epsilon (atPc : code[pc.val]? = some inst)
      (op : inst.op = .Nop ∨ inst.op = .Capture ∨ inst.op = .EmptyWidth)
      (tail : PrefilterTrace code pool inst.out bytes) : PrefilterTrace code pool pc bytes
  | alt (atPc : code[pc.val]? = some inst) (op : inst.op = .Alt)
      (edge : next = inst.out ∨ next = inst.arg)
      (tail : PrefilterTrace code pool next bytes) : PrefilterTrace code pool pc bytes
  | consume (atPc : code[pc.val]? = some inst)
      (op : inst.op = .Rune ∨ inst.op = .Rune1 ∨ inst.op = .RuneFold ∨
        inst.op = .RuneAny ∨ inst.op = .RuneAnyNotNL)
      (scalar : PrefilterScalar rune) (matched : inst.matches inst.op rune pool = .ok true)
      (tail : PrefilterTrace code pool inst.out bytes) :
      PrefilterTrace code pool pc (prefilterUtf8 rune ++ bytes)

private theorem entry_trace {code pool start flag entry final bytes}
    (h : PrefilterEntry code start flag entry final) (trace : PrefilterTrace code pool start bytes) :
    PrefilterTrace code pool entry bytes := by
  have peel {pc : U32} {inst : prog.Inst} (atPc : code[pc.val]? = some inst)
      (op : inst.op = .Nop ∨ inst.op = .Capture ∨ inst.op = .EmptyWidth)
      (tr : PrefilterTrace code pool pc bytes) : PrefilterTrace code pool inst.out bytes := by
    cases tr <;> rcases op with op | op | op <;> simp_all
  induction h with
  | split => exact trace
  | nop atPc op _ ih => exact ih (peel atPc (Or.inl op) trace)
  | capture atPc op _ ih => exact ih (peel atPc (Or.inr (Or.inl op)) trace)
  | assertion atPc op _ ih => exact ih (peel atPc (Or.inr (Or.inr op)) trace)

private theorem vec_push_val {α : Type} {v v' : alloc.vec.Vec α} {x : α}
    (h : v.push x = .ok v') : v'.val = v.val ++ [x] := by
  unfold alloc.vec.Vec.push at h
  dsimp only at h
  split at h
  · cases Result.ok_injective h
    simp [List.concat_eq_append]
  · simp at h

private theorem shift_rune (rune : U32) (shift : Usize) (h : shift.val < 32) :
    (rune >>> shift) = .ok (⟨rune.bv >>> shift.val⟩ : U32) := by
  obtain ⟨_, e, _, bits⟩ := spec_success (U32.ShiftRight_spec rune shift h)
  have eq : _ = (⟨rune.bv >>> shift.val⟩ : U32) := UScalar.eq_of_val_eq (congrArg BitVec.toNat bits)
  rw [eq] at e
  exact e

private theorem append_trail_loop (rune : U32) (buf out : alloc.vec.Vec U8) (n : Usize)
    (bound : n.val ≤ 3) (h : prefilter.append_rune_loop0 buf rune n = .ok out) :
    out.val = buf.val ++ ((List.range n.val).reverse.map fun i => utf8Trail rune (i * 6)) := by
  suffices all : ∀ (state : alloc.vec.Vec U8 × Usize) (out : alloc.vec.Vec U8),
      LoopReturns (fun (buf, n) => prefilter.append_rune_loop0.body rune buf n) state out →
      state.2.val ≤ 3 →
      out.val = state.1.val ++ ((List.range state.2.val).reverse.map fun i => utf8Trail rune (i * 6)) by
    exact all (buf, n) out (loop_returns _ _ _ h) bound
  intro state out run bound
  induction run with
  | @done state out step =>
    rcases state with ⟨buf, n⟩
    change n.val ≤ 3 at bound
    change prefilter.append_rune_loop0.body rune buf n = .ok (.done out) at step
    unfold prefilter.append_rune_loop0.body at step
    split at step
    · obtain ⟨_, _, step⟩ := bind_ok_inv step
      obtain ⟨_, _, step⟩ := bind_ok_inv step
      obtain ⟨_, _, step⟩ := bind_ok_inv step
      simp only [lift, bind_ok] at step
      obtain ⟨_, _, step⟩ := bind_ok_inv step
      exact nomatch Result.ok_injective step
    · rename_i hn
      cases Result.ok_injective step
      have : n.val = 0 := by scalar_tac
      simp [this]
  | @more state state' out step _ ih =>
    rcases state with ⟨buf, n⟩
    change n.val ≤ 3 at bound
    change prefilter.append_rune_loop0.body rune buf n = .ok (.cont state') at step
    unfold prefilter.append_rune_loop0.body at step
    split at step
    · obtain ⟨n', en, hn⟩ := spec_success (Usize.sub_spec (x := n) (y := 1#usize) (by scalar_tac))
      obtain ⟨shift, es, hs⟩ := spec_success
        (Usize.mul_spec (x := n') (y := 6#usize) (by scalar_tac))
      have shiftBound : shift.val < 32 := by scalar_tac
      simp only [en, es, shift_rune _ _ shiftBound, lift, bind_ok] at step
      obtain ⟨out', push, step⟩ := bind_ok_inv step
      cases Result.ok_injective step
      have hshift : shift.val = n'.val * 6 := by scalar_tac
      have hn' : n.val = n'.val + 1 := by scalar_tac
      rw [ih (by change n'.val ≤ 3; omega), vec_push_val push, hshift]
      simp [hn', List.range_succ, List.reverse_append, List.append_assoc, utf8Trail]
    · exact nomatch Result.ok_injective step

private theorem append_rune_refines {buf out : alloc.vec.Vec U8} {rune : U32} {ok : Bool}
    (h : prefilter.append_rune buf rune = .ok (ok, out)) (bound : buf.val.length ≤ 256) :
    out.val = buf.val ++ (if ok then prefilterUtf8 rune else []) ∧ out.val.length ≤ 256 := by
  have finish (out : alloc.vec.Vec U8) (n i : Usize)
      (add : (buf.len + n : Result Usize) = .ok i) (cap : ¬ prefilter.MAX_LITERAL_BYTES < i)
      (bytes : out.val = buf.val ++ prefilterUtf8 rune) (len : (prefilterUtf8 rune).length = n.val) :
      out.val = buf.val ++ (if true then prefilterUtf8 rune else []) ∧ out.val.length ≤ 256 := by
    have sum := UScalar.add_equiv buf.len n
    rw [add] at sum
    have val : i.val = buf.len.val + n.val := by simpa using sum.2.1
    have bound' : i.val ≤ 256 := by
      unfold prefilter.MAX_LITERAL_BYTES at cap
      scalar_tac
    refine ⟨bytes, ?_⟩
    rw [bytes, List.length_append, len]
    change buf.len.val + n.val ≤ 256
    rwa [← val]
  have zero : 0#u32 ≤ rune := by scalar_tac
  have a1 : (1#usize : Usize) = 1#usize := rfl
  have a2 : (2#usize : Usize) ≠ 1#usize := by decide
  have a3 : (3#usize : Usize) ≠ 1#usize := by decide
  have a4 : (4#usize : Usize) ≠ 1#usize := by decide
  have a32 : (3#usize : Usize) ≠ 2#usize := by decide
  have a42 : (4#usize : Usize) ≠ 2#usize := by decide
  have a43 : (4#usize : Usize) ≠ 3#usize := by decide
  have sub (n k : Usize) (hk : k.val = n.val - 1) (hn : 1 ≤ n.val) :
      (n - 1#usize : Result Usize) = .ok k := by
    obtain ⟨v, e, hv⟩ := spec_success (Usize.sub_spec (x := n) (y := 1#usize) (by scalar_tac))
    exact e.trans (congrArg Result.ok (UScalar.eq_of_val_eq (hv.1.trans hk.symm)))
  have mul (n k : Usize) (hk : k.val = n.val * 6) (hn : k.val ≤ Usize.max) :
      (n * 6#usize : Result Usize) = .ok k := by
    obtain ⟨v, e, hv⟩ := spec_success (Usize.mul_spec (x := n) (y := 6#usize) (by scalar_tac))
    exact e.trans (congrArg Result.ok (UScalar.eq_of_val_eq (by simpa [hk] using hv)))
  have r2 := sub 2#usize 1#usize (by decide) (by decide)
  have r3 := sub 3#usize 2#usize (by decide) (by decide)
  have r4 := sub 4#usize 3#usize (by decide) (by decide)
  have s1 := mul 1#usize 6#usize (by decide) (by scalar_tac)
  have s2 := mul 2#usize 12#usize (by decide) (by scalar_tac)
  have s3 := mul 3#usize 18#usize (by decide) (by scalar_tac)
  have l1 : prefilter.append_rune_loop1 = prefilter.append_rune_loop0 := rfl
  have l2 : prefilter.append_rune_loop2 = prefilter.append_rune_loop0 := rfl
  have l3 : prefilter.append_rune_loop3 = prefilter.append_rune_loop0 := rfl
  have l4 : prefilter.append_rune_loop4 = prefilter.append_rune_loop0 := rfl
  unfold prefilter.append_rune at h
  rw [ite_eq_left zero] at h
  by_cases h1 : rune ≤ 127#u32
  · rw [ite_eq_left h1] at h
    obtain ⟨i, add, h⟩ := bind_ok_inv h
    split at h
    · cases Result.ok_injective h
      simpa using bound
    · rename_i cap
      simp only [a1, lift, bind_ok] at h
      obtain ⟨_, push, h⟩ := bind_ok_inv h
      cases Result.ok_injective h
      exact finish _ 1#usize i add cap (by simpa [prefilterUtf8, h1] using vec_push_val push)
        (by simp [prefilterUtf8, h1])
  · rw [ite_eq_right h1, ite_eq_left (show 128#u32 ≤ rune by scalar_tac)] at h
    by_cases h2 : rune ≤ 2047#u32
    · rw [ite_eq_left h2] at h
      obtain ⟨i, add, h⟩ := bind_ok_inv h
      split at h
      · cases Result.ok_injective h
        simpa using bound
      · rename_i cap
        simp only [a2, ite_false, ite_true, bind_ok, r2, s1, shift_rune rune 6#usize (by decide), lift, l1] at h
        obtain ⟨_, push, h⟩ := bind_ok_inv h
        obtain ⟨_, trail, h⟩ := bind_ok_inv h
        cases Result.ok_injective h
        apply finish _ 2#usize i add cap
        · rw [append_trail_loop _ _ _ _ (by decide) trail, vec_push_val push]
          simp [prefilterUtf8, h1, h2, utf8Lead, List.append_assoc, List.range_succ]
        · simp [prefilterUtf8, h1, h2]
    · rw [ite_eq_right h2, ite_eq_left (show 2048#u32 ≤ rune by scalar_tac)] at h
      by_cases h3 : rune ≤ 55295#u32
      · rw [ite_eq_left h3] at h
        obtain ⟨i, add, h⟩ := bind_ok_inv h
        split at h
        · cases Result.ok_injective h
          simpa using bound
        · rename_i cap
          simp only [a3, a32, ite_false, ite_true, bind_ok, r3, s2, shift_rune rune 12#usize (by decide), lift, l2] at h
          obtain ⟨_, push, h⟩ := bind_ok_inv h
          obtain ⟨_, trail, h⟩ := bind_ok_inv h
          cases Result.ok_injective h
          apply finish _ 3#usize i add cap
          · rw [append_trail_loop _ _ _ _ (by decide) trail, vec_push_val push]
            simp [prefilterUtf8, h1, h2, show rune ≤ 65535#u32 by scalar_tac, utf8Lead,
              List.append_assoc, List.range_succ]
          · simp [prefilterUtf8, h1, h2, show rune ≤ 65535#u32 by scalar_tac]
      · rw [ite_eq_right h3] at h
        by_cases hs : 57344#u32 ≤ rune
        · rw [ite_eq_left hs] at h
          by_cases h4 : rune ≤ 65535#u32
          · rw [ite_eq_left h4] at h
            obtain ⟨i, add, h⟩ := bind_ok_inv h
            split at h
            · cases Result.ok_injective h
              simpa using bound
            · rename_i cap
              simp only [a3, a32, ite_false, ite_true, bind_ok, r3, s2, shift_rune rune 12#usize (by decide), lift, l3] at h
              obtain ⟨_, push, h⟩ := bind_ok_inv h
              obtain ⟨_, trail, h⟩ := bind_ok_inv h
              cases Result.ok_injective h
              apply finish _ 3#usize i add cap
              · rw [append_trail_loop _ _ _ _ (by decide) trail, vec_push_val push]
                simp [prefilterUtf8, h1, h2, h4, utf8Lead, List.append_assoc, List.range_succ]
              · simp [prefilterUtf8, h1, h2, h4]
          · rw [ite_eq_right h4, ite_eq_left (show 65536#u32 ≤ rune by scalar_tac)] at h
            split at h
            · obtain ⟨i, add, h⟩ := bind_ok_inv h
              split at h
              · cases Result.ok_injective h
                simpa using bound
              · rename_i cap
                simp only [a4, a42, a43, ite_false, bind_ok, r4, s3, shift_rune rune 18#usize (by decide), lift, l4] at h
                obtain ⟨_, push, h⟩ := bind_ok_inv h
                obtain ⟨_, trail, h⟩ := bind_ok_inv h
                cases Result.ok_injective h
                apply finish _ 4#usize i add cap
                · rw [append_trail_loop _ _ _ _ (by decide) trail, vec_push_val push]
                  simp [prefilterUtf8, h1, h2, h4, utf8Lead, List.append_assoc, List.range_succ]
                · simp [prefilterUtf8, h1, h2, h4]
            · cases Result.ok_injective h
              simpa using bound
        · rw [ite_eq_right hs, ite_eq_right (show ¬ 65536#u32 ≤ rune by scalar_tac)] at h
          cases Result.ok_injective h
          simpa using bound

/-- The inline fold slots must be members of the same closed orbit as `arg`,
    including the optional successor of the third slot. Its ASCII members
    must have the same spelling under ASCII byte normalization. -/
def PackedPrefilterFolds (code : List prog.Inst) : Prop :=
  ∀ inst ∈ code, inst.op = .RuneFold → ∃ first tail,
    unicode_tables.simple_fold inst.arg = .ok first ∧ FoldOrbitTail inst.arg first tail ∧
    let orbit := inst.arg :: tail
    let packed := instInlineValue inst
    let third := packed &&& ~~~(2097152#u32 : U32)
    inst.rune_start ∈ orbit ∧ third ∈ orbit ∧
    ((packed &&& 2097152#u32) ≠ 0#u32 → ∀ fourth,
      unicode_tables.simple_fold third = .ok fourth → fourth ∈ orbit) ∧
    (∀ a ∈ orbit, ∀ b ∈ orbit, a < 128#u32 → b < 128#u32 →
      prefixByte true (UScalar.cast .U8 a) = prefixByte true (UScalar.cast .U8 b))

private theorem fold_tail_unique {root rune : U32} {a b : List U32}
    (left : FoldOrbitTail root rune a) (right : FoldOrbitTail root rune b) : a = b := by
  induction left generalizing b with
  | finished => cases right <;> simp_all
  | visit fresh edge _ ih =>
    cases right with
    | finished => exact (fresh rfl).elim
    | visit _ edge' tail =>
      cases Result.ok_injective (edge.symm.trans edge')
      rw [ih tail]

private theorem fold_members {code : List prog.Inst} (wf : PackedPrefilterFolds code)
    {inst : prog.Inst} (mem : inst ∈ code) (op : inst.op = .RuneFold)
    {first : U32} {tail : List U32} (edge : unicode_tables.simple_fold inst.arg = .ok first)
    (cycle : FoldOrbitTail inst.arg first tail) :
    (∀ rune pool, inst.matches inst.op rune pool = .ok true → rune ∈ inst.arg :: tail) ∧
    (∀ a ∈ inst.arg :: tail, ∀ b ∈ inst.arg :: tail, a < 128#u32 → b < 128#u32 →
      (prefilterUtf8 a).map (prefixByte true) = (prefilterUtf8 b).map (prefixByte true)) := by
  obtain ⟨first', tail', e, orbit, second, third, fourth, ascii⟩ := wf inst mem op
  cases Result.ok_injective (e.symm.trans edge)
  cases fold_tail_unique orbit cycle
  constructor
  · intro rune pool matched
    have flag : prog.LONG_FOLD = .ok 2097152#u32 := by unfold prog.LONG_FOLD; rfl
    simp only [op, prog.Inst.matches, inst_inline_refines, prog.matches_fold, flag, lift, bind_ok] at matched
    split at matched
    · rename_i eq
      simp [eq]
    · split at matched
      · rename_i eq
        simpa [eq] using second
      · split at matched
        · rename_i eq
          simpa [eq] using third
        · split at matched
          · rename_i long
            split at matched
            · change (do let x ← unicode_tables.simple_fold _; _) = _ at matched
              obtain ⟨x, edge, matched⟩ := bind_ok_inv matched
              have eq : x = rune := by simpa using Result.ok_injective matched
              subst x
              exact fourth (bne_iff_ne.mp long) _ edge
            · simp at matched
          · simp at matched
  · intro a ma b mb ha hb
    simpa [prefilterUtf8, show a ≤ 127#u32 by scalar_tac, show b ≤ 127#u32 by scalar_tac] using
      ascii a ma b mb ha hb

private theorem iter_next_remaining {α : Type} (it it' : core.slice.iter.Iter α) (head : Option α)
    (h : core.slice.iter.IteratorSliceIter.next it = .ok (head, it')) :
    it.slice.val.drop it.i = head.toList ++ it'.slice.val.drop it'.i ∧
      (head = none → it.slice.val.drop it.i = []) := by
  unfold core.slice.iter.IteratorSliceIter.next at h
  split at h
  · rename_i bound
    cases Result.ok_injective h
    have hi : it.i < it.slice.val.length := by scalar_tac
    constructor
    · exact List.drop_eq_getElem_cons hi
    · simp
  · rename_i bound
    cases Result.ok_injective h
    have hi : it.slice.val.length ≤ it.i := by scalar_tac
    simp [List.drop_of_length_le hi]

private theorem find_ascii_refines (it : core.slice.iter.Iter U32) (a : U32)
    (h : prefilter.walk_loop0_loop0 it none = .ok (some a)) : a ∈ it.slice.val.drop it.i ∧ a < 128#u32 := by
  suffices visit : ∀ (state : core.slice.iter.Iter U32 × Option U32) (res : Option U32),
      LoopReturns (fun (iter, ascii) => prefilter.walk_loop0_loop0.body iter ascii) state res →
      res = some a → (state.2 = some a ∨ a ∈ state.1.slice.val.drop state.1.i) ∧
      (state.2 = some a ∨ a < 128#u32) by
    simpa using visit (it, none) (some a) (loop_returns _ _ _ h) rfl
  intro state result run
  induction run with
  | @done state result step =>
    intro resultEq
    rcases state with ⟨it, old⟩
    change prefilter.walk_loop0_loop0.body it old = .ok (.done result) at step
    unfold prefilter.walk_loop0_loop0.body at step
    obtain ⟨⟨head, rest⟩, _, step⟩ := bind_ok_inv step
    cases head with
    | none =>
      cases Result.ok_injective step
      exact ⟨Or.inl resultEq, Or.inl resultEq⟩
    | some r =>
      change (if r < 128#u32 then
        if core.option.Option.is_none old then .ok (.cont (rest, some r)) else .ok (.cont (rest, old))
        else .ok (.cont (rest, old))) = (Result.ok (.done result) : Result (ControlFlow _ _)) at step
      split at step
      · split at step <;> exact nomatch Result.ok_injective step
      · exact nomatch Result.ok_injective step
  | @more state state' result step _ ih =>
    intro resultEq
    specialize ih resultEq
    rcases state with ⟨it, old⟩
    change prefilter.walk_loop0_loop0.body it old = .ok (.cont state') at step
    unfold prefilter.walk_loop0_loop0.body at step
    obtain ⟨⟨head, rest⟩, en, step⟩ := bind_ok_inv step
    obtain ⟨remaining, _⟩ := iter_next_remaining it rest head en
    cases head with
    | none => exact nomatch Result.ok_injective step
    | some r =>
      have keep (ih : (old = some a ∨ a ∈ rest.slice.val.drop rest.i) ∧
          (old = some a ∨ a < 128#u32)) :
          (old = some a ∨ a ∈ it.slice.val.drop it.i) ∧ (old = some a ∨ a < 128#u32) := by
        rw [remaining]
        exact ⟨ih.1.imp_right (by simp +contextual), ih.2⟩
      change (if r < 128#u32 then
        if core.option.Option.is_none old then .ok (.cont (rest, some r)) else .ok (.cont (rest, old))
        else .ok (.cont (rest, old))) = (Result.ok (.cont state') : Result (ControlFlow _ _)) at step
      split at step
      · rename_i ascii
        split at step
        · cases Result.ok_injective step
          obtain ⟨mem, bound⟩ := ih
          refine ⟨Or.inr ?_, Or.inr ?_⟩
          · rw [remaining]
            rcases mem with e | m
            · cases Option.some.inj e; simp
            · simp [m]
          · rcases bound with e | bound
            · cases Option.some.inj e; exact ascii
            · exact bound
        · cases Result.ok_injective step
          exact keep ih
      · cases Result.ok_injective step
        exact keep ih

private def partnerTask (incomplete : Bool) (len rune : U32) : prefilter.Task :=
  { pc := prefilter.END_PC, len, rune, incomplete }

private theorem push_partners_refines (it : core.slice.iter.Iter U32)
    (stack out : alloc.vec.Vec prefilter.Task) (incomplete : Bool) (len : U32)
    (h : prefilter.walk_loop0_loop2 it stack incomplete len = .ok out) :
    out.val = stack.val ++ ((it.slice.val.drop it.i).filter fun r => decide (128#u32 ≤ r)).map
      (partnerTask incomplete len) := by
  suffices visit : ∀ (state : core.slice.iter.Iter U32 × alloc.vec.Vec prefilter.Task),
      LoopReturns (fun (iter, stack) => prefilter.walk_loop0_loop2.body incomplete len iter stack) state out →
      out.val = state.2.val ++ ((state.1.slice.val.drop state.1.i).filter fun r => decide (128#u32 ≤ r)).map
        (partnerTask incomplete len) by
    exact visit (it, stack) (loop_returns _ _ _ h)
  intro state run
  induction run with
  | @done state result step =>
    rcases state with ⟨it, stack⟩
    change prefilter.walk_loop0_loop2.body incomplete len it stack = .ok (.done result) at step
    unfold prefilter.walk_loop0_loop2.body at step
    obtain ⟨⟨head, rest⟩, en, step⟩ := bind_ok_inv step
    cases head with
    | none =>
      cases Result.ok_injective step
      rw [(iter_next_remaining it rest none en).2 rfl]
      simp
    | some r =>
      change (if 128#u32 ≤ r then do
        let s ← stack.push (partnerTask incomplete len r)
        .ok (.cont (rest, s))
        else .ok (.cont (rest, stack))) = (Result.ok (.done result) : Result (ControlFlow _ _)) at step
      split at step
      · obtain ⟨_, _, step⟩ := bind_ok_inv step
        exact nomatch Result.ok_injective step
      · exact nomatch Result.ok_injective step
  | @more state state' result step _ ih =>
    rcases state with ⟨it, stack⟩
    change prefilter.walk_loop0_loop2.body incomplete len it stack = .ok (.cont state') at step
    unfold prefilter.walk_loop0_loop2.body at step
    obtain ⟨⟨head, rest⟩, en, step⟩ := bind_ok_inv step
    cases head with
    | none => exact nomatch Result.ok_injective step
    | some r =>
      have remaining := (iter_next_remaining it rest (some r) en).1
      change (if 128#u32 ≤ r then do
        let s ← stack.push (partnerTask incomplete len r)
        .ok (.cont (rest, s))
        else .ok (.cont (rest, stack))) = (Result.ok (.cont state') : Result (ControlFlow _ _)) at step
      split at step
      · rename_i large
        obtain ⟨_, push, step⟩ := bind_ok_inv step
        cases Result.ok_injective step
        rw [remaining, ih h, vec_push_val push]
        simp only [Option.toList_some, List.singleton_append, List.filter_cons, decide_eq_true large,
          ite_true, List.map_cons, List.append_assoc]
      · rename_i small
        cases Result.ok_injective step
        rw [remaining, ih h]
        simp only [Option.toList_some, List.singleton_append, List.filter_cons, decide_eq_false small,
          Bool.false_eq_true, ite_false]

private def AtPrefilterPc (code : List prog.Inst) (pool : Slice U32) (folded : Bool)
    (front : List U8) (pc : U32) (bytes : List U8) : Prop :=
  ∃ before remaining, bytes = before ++ remaining ∧
    front.map (prefixByte folded) = before.map (prefixByte folded) ∧
    PrefilterTrace code pool pc remaining

private theorem at_pc_fold {code pool f g front pc bytes} (mono : f = true → g = true)
    (h : AtPrefilterPc code pool f front pc bytes) : AtPrefilterPc code pool g front pc bytes := by
  obtain ⟨before, rest, e, align, tail⟩ := h
  exact ⟨before, rest, e, prefix_map_mono mono align, tail⟩

private theorem aligned_prefix {folded : Bool} {front before tail bytes : List U8}
    (eq : bytes = before ++ tail)
    (align : front.map (prefixByte folded) = before.map (prefixByte folded)) :
    BytePrefix folded front bytes :=
  ⟨tail.map (prefixByte folded), by rw [eq, List.map_append, align]⟩

private theorem at_pc_prefix {code pool folded front pc bytes}
    (h : AtPrefilterPc code pool folded front pc bytes) : BytePrefix folded front bytes := by
  obtain ⟨_, _, e, align, _⟩ := h
  exact aligned_prefix e align

private def TaskCovers (code : List prog.Inst) (pool : Slice U32) (folded : Bool)
    (buf : List U8) (task : prefilter.Task) (bytes : List U8) : Prop :=
  (task.rune = prefilter.NO_RUNE ∧ AtPrefilterPc code pool folded (buf.take task.len.val) task.pc bytes) ∨
  (task.rune ≠ prefilter.NO_RUNE ∧ task.pc = prefilter.END_PC ∧
    BytePrefix folded (buf.take task.len.val ++ prefilterUtf8 task.rune) bytes)

private def PendingCovers (code : List prog.Inst) (pool : Slice U32) (folded : Bool)
    (buf : List U8) (stack : List prefilter.Task) (bytes : List U8) : Prop :=
  ∃ task ∈ stack, TaskCovers code pool folded buf task bytes

private theorem pending_transport {code pool f g buf buf' stack stack' bytes}
    (fold : f = true → g = true) (keep : ∀ t ∈ stack, t ∈ stack')
    (preserve : ∀ t ∈ stack, buf'.take (prefilter.Task.len t).val = buf.take t.len.val)
    (h : PendingCovers code pool f buf stack bytes) : PendingCovers code pool g buf' stack' bytes := by
  obtain ⟨task, mem, h⟩ := h
  refine ⟨task, keep task mem, ?_⟩
  unfold TaskCovers at h ⊢
  rw [preserve task mem]
  rcases h with ⟨noRune, h⟩ | ⟨rune, stop, h⟩
  · exact Or.inl ⟨noRune, at_pc_fold fold h⟩
  · exact Or.inr ⟨rune, stop, bytePrefix_mono fold h⟩

/-- Tasks are stored from oldest to newest, with nondecreasing saved prefix
    lengths. Thus popping and truncating to the newest task's prefix cannot
    change the bytes represented by any older task. -/
private structure PrefilterStack (buf : List U8) (stack : List prefilter.Task) : Prop where
  cap : buf.length ≤ 256
  fits : ∀ t ∈ stack, (prefilter.Task.len t).val ≤ buf.length
  sorted : stack.Pairwise (fun a b => a.len.val ≤ b.len.val)

private theorem PrefilterStack.push {buf stack extra}
    (h : PrefilterStack buf stack) (lengths : ∀ t ∈ extra, (prefilter.Task.len t).val = buf.length) :
    PrefilterStack buf (stack ++ extra) := by
  refine ⟨h.cap, ?_, List.pairwise_append.mpr ⟨h.sorted, ?_, ?_⟩⟩
  · intro t ht
    rcases List.mem_append.mp ht with ht | ht
    · exact h.fits t ht
    · exact (lengths t ht).le
  · apply List.pairwise_of_forall_mem_list
    intro a ma b mb
    rw [lengths a ma, lengths b mb]
  · intro a ma b mb
    rw [lengths b mb]
    exact h.fits a ma

private theorem PrefilterStack.grow {buf rest stack} (h : PrefilterStack buf stack)
    (cap : (buf ++ rest).length ≤ 256) : PrefilterStack (buf ++ rest) stack :=
  ⟨cap, fun t mem => (h.fits t mem).trans (by simp), h.sorted⟩

private theorem PrefilterStack.pop {buf stack top} (h : PrefilterStack buf (stack ++ [top])) :
    PrefilterStack (buf.take top.len.val) stack := by
  have sorted := List.pairwise_append.mp h.sorted
  have htop := h.fits top (by simp)
  have len : (buf.take top.len.val).length = top.len.val := by simp [Nat.min_eq_left htop]
  refine ⟨by rw [len]; exact htop.trans h.cap, ?_, sorted.1⟩
  intro t mem
  rw [len]
  exact sorted.2.2 t mem top (by simp)

private def LiteralCovers (folded exact : Bool) (lit bytes : List U8) : Prop :=
  BytePrefix folded lit bytes ∧ (exact = true → lit.length = bytes.length)

private def EmittedCovers (folded exact : Bool) (lits : List (Slice U8)) (bytes : List U8) : Prop :=
  ∃ lit ∈ lits, LiteralCovers folded exact lit.val bytes

private theorem pref_len_cast (buf : alloc.vec.Vec U8) (cap : buf.val.length ≤ 256) :
    (UScalar.cast .U32 buf.len).val = buf.val.length := by
  rw [cast_val_of_le .U32 _ (by scalar_tac), alloc.vec.Vec.len_val]

private theorem slice_index_hit {α : Type} {s : Slice α} {i : Usize} {x : α}
    (h : Slice.index_usize s i = .ok x) : s.val[i.val]? = some x := by
  unfold Slice.index_usize at h
  split at h
  · simp at h
  · cases Result.ok_injective h
    assumption

private theorem trace_pc_epsilon {code pool pc bytes inst} (atPc : code[pc.val]? = some inst)
    (op : inst.op = .Nop ∨ inst.op = .Capture ∨ inst.op = .EmptyWidth)
    (tr : PrefilterTrace code pool pc bytes) : PrefilterTrace code pool inst.out bytes := by
  cases tr <;> rcases op with op | op | op <;> simp_all

private theorem trace_pc_split {code pool pc bytes inst} (atPc : code[pc.val]? = some inst)
    (op : inst.op = .Alt) (tr : PrefilterTrace code pool pc bytes) :
    PrefilterTrace code pool inst.out bytes ∨ PrefilterTrace code pool inst.arg bytes := by
  cases tr with
  | alt lookup _ edge tail =>
    have eq := Option.some.inj (lookup.symm.trans atPc)
    cases eq
    rcases edge with h | h
    · exact Or.inl (h ▸ tail)
    · exact Or.inr (h ▸ tail)
  | accept | epsilon | consume => simp_all

private theorem trace_pc_read {code pool pc bytes inst} (atPc : code[pc.val]? = some inst)
    (op : inst.op = .Rune1 ∨ inst.op = .RuneFold) (tr : PrefilterTrace code pool pc bytes) :
    ∃ rune rest, bytes = prefilterUtf8 rune ++ rest ∧ PrefilterScalar rune ∧
      inst.matches inst.op rune pool = .ok true ∧ PrefilterTrace code pool inst.out rest := by
  cases tr <;> rcases op with op | op <;> simp_all
  all_goals exact ⟨_, _, rfl, by assumption, by assumption, by assumption⟩

private abbrev WalkState := alloc.vec.Vec prefilter.Task × alloc.vec.Vec U8 × Usize × Bool × U32 × Bool × I32
private abbrev WalkResult := prefilter.Walk × alloc.vec.Vec prefilter.Task × alloc.vec.Vec U8 × Usize × Bool

private def WalkInvariant (code : List prog.Inst) (pool : Slice U32) (bs : List U8) (initialFold : Bool)
    (track : Prop) : WalkState → Prop
  | (stack, buf, _, folded, pc, _, _) =>
    PrefilterStack buf.val stack.val ∧ (initialFold = true → folded = true) ∧
      (track → PendingCovers code pool folded buf.val stack.val bs ∨ AtPrefilterPc code pool folded buf.val pc bs)

private def WalkPost (code : List prog.Inst) (pool : Slice U32) (bs : List U8) (initialFold : Bool)
    (track : Prop) : WalkResult → Prop
  | (mode, stack, buf, _, folded) =>
    PrefilterStack buf.val stack.val ∧ (initialFold = true → folded = true) ∧
      (track → PendingCovers code pool folded buf.val stack.val bs ∨
        match mode with
        | .Pruned => False
        | .Emit exact => LiteralCovers folded exact buf.val bs)

private def WalkFlow (code : List prog.Inst) (pool : Slice U32) (bs : List U8) (initialFold : Bool)
    (track : Prop) : ControlFlow WalkState WalkResult → Prop
  | .cont state => WalkInvariant code pool bs initialFold track state
  | .done result => WalkPost code pool bs initialFold track result

private theorem walk_emit {code pool bs initialFold track stack buf steps folded pc incomplete positions}
    (inv : WalkInvariant code pool bs initialFold track (stack, buf, steps, folded, pc, incomplete, positions))
    (steps' : Usize) : WalkPost code pool bs initialFold track (.Emit false, stack, buf, steps', folded) := by
  refine ⟨inv.1, inv.2.1, fun ht => (inv.2.2 ht).imp_right ?_⟩
  exact fun active => ⟨at_pc_prefix active, by simp⟩

private theorem walk_epsilon {code pool bs initialFold track stack buf steps folded pc incomplete positions inst}
    (inv : WalkInvariant code pool bs initialFold track (stack, buf, steps, folded, pc, incomplete, positions))
    (atPc : code[pc.val]? = some inst) (op : inst.op = .Nop ∨ inst.op = .Capture ∨ inst.op = .EmptyWidth)
    (steps' : Usize) (incomplete' : Bool) :
    WalkInvariant code pool bs initialFold track (stack, buf, steps', folded, inst.out, incomplete', positions) := by
  refine ⟨inv.1, inv.2.1, fun ht => (inv.2.2 ht).imp_right ?_⟩
  rintro ⟨before, rest, e, align, tail⟩
  exact ⟨before, rest, e, align, trace_pc_epsilon atPc op tail⟩

private theorem walk_split {code pool bs initialFold track stack buf steps folded pc incomplete positions inst stack'}
    (inv : WalkInvariant code pool bs initialFold track (stack, buf, steps, folded, pc, incomplete, positions))
    (atPc : code[pc.val]? = some inst) (op : inst.op = .Alt)
    (pushed : stack'.val = stack.val ++
      [{ pc := inst.arg, len := UScalar.cast .U32 buf.len, rune := prefilter.NO_RUNE, incomplete }])
    (steps' : Usize) :
    WalkInvariant code pool bs initialFold track (stack', buf, steps', folded, inst.out, incomplete, positions) := by
  have len := pref_len_cast buf inv.1.cap
  refine ⟨?_, inv.2.1, ?_⟩
  · rw [pushed]
    apply inv.1.push
    simp [len]
  · intro ht
    rcases inv.2.2 ht with pending | ⟨before, rest, e, align, tail⟩
    · exact Or.inl (pending_transport id (fun t m => by rw [pushed]; exact List.mem_append_left _ m)
        (fun _ _ => rfl) pending)
    · rcases trace_pc_split atPc op tail with tail | tail
      · exact Or.inr ⟨before, rest, e, align, tail⟩
      · refine Or.inl ⟨_, by rw [pushed]; exact List.mem_append_right _ (List.mem_singleton_self _), ?_⟩
        change TaskCovers code pool folded buf.val _ bs
        exact Or.inl ⟨rfl, by simpa [len] using
          (show AtPrefilterPc code pool folded buf.val inst.arg bs from ⟨before, rest, e, align, tail⟩)⟩

private theorem walk_read_literal {code pool bs initialFold track stack buf steps folded pc incomplete positions inst buf'}
    (inv : WalkInvariant code pool bs initialFold track (stack, buf, steps, folded, pc, incomplete, positions))
    (atPc : code[pc.val]? = some inst) (op : inst.op = .Rune1)
    (pushed : buf'.val = buf.val ++ prefilterUtf8 inst.arg) (cap : buf'.val.length ≤ 256)
    (steps' : Usize) :
    WalkInvariant code pool bs initialFold track (stack, buf', steps', folded, inst.out, incomplete, positions) := by
  refine ⟨?_, inv.2.1, ?_⟩
  · rw [pushed] at cap ⊢
    exact inv.1.grow cap
  intro ht
  rcases inv.2.2 ht with pending | ⟨before, rest, e, align, tail⟩
  · exact Or.inl (pending_transport id (fun _ h => h)
      (fun t m => by rw [pushed, List.take_append_of_le_length (inv.1.fits t m)]) pending)
  · obtain ⟨rune, rest', er, _, matched, tail⟩ := trace_pc_read atPc (Or.inl op) tail
    have eq : rune = inst.arg := by simpa [op, prog.Inst.matches, prog.matches_basic] using matched
    subst rune
    exact Or.inr ⟨before ++ prefilterUtf8 inst.arg, rest', by simp [e, er, List.append_assoc],
      by simp [pushed, align], tail⟩

private theorem walk_read_fold {code pool bs initialFold track stack buf steps folded pc incomplete positions inst stack' buf'}
    (inv : WalkInvariant code pool bs initialFold track (stack, buf, steps, folded, pc, incomplete, positions))
    (atPc : code[pc.val]? = some inst) (op : inst.op = .RuneFold)
    (members : List U32) (ascii : U32) (ma : ascii ∈ members) (ha : ascii < 128#u32)
    (covers : ∀ rune, inst.matches inst.op rune pool = .ok true → rune ∈ members)
    (folds : ∀ a ∈ members, ∀ b ∈ members, a < 128#u32 → b < 128#u32 →
      (prefilterUtf8 a).map (prefixByte true) = (prefilterUtf8 b).map (prefixByte true))
    (pushed : stack'.val = stack.val ++ (members.filter fun r => decide (128#u32 ≤ r)).map
      (partnerTask incomplete (UScalar.cast .U32 buf.len)))
    (steps' : Usize) (positions' : I32) (success : Bool)
    (bytes : buf'.val = buf.val ++ (if success then prefilterUtf8 ascii else []))
    (cap : buf'.val.length ≤ 256) :
    WalkFlow code pool bs initialFold track (if success then
      .cont (stack', buf', steps', true, inst.out, incomplete, positions')
      else .done (.Emit false, stack', buf', steps', true)) := by
  have len := pref_len_cast buf inv.1.cap
  have shape : PrefilterStack buf.val stack'.val := by
    rw [pushed]
    apply inv.1.push
    intro t mt
    obtain ⟨r, _, rfl⟩ := List.mem_map.mp mt
    exact len
  have shape' : PrefilterStack buf'.val stack'.val := by
    rw [bytes] at cap ⊢
    exact shape.grow cap
  have propagate : PendingCovers code pool folded buf.val stack.val bs →
      PendingCovers code pool true buf'.val stack'.val bs :=
    pending_transport (fun _ => rfl) (fun t m => by rw [pushed]; exact List.mem_append_left _ m) (fun t m => by
      rw [bytes, List.take_append_of_le_length (inv.1.fits t m)])
  cases success
  · change WalkPost code pool bs initialFold track (.Emit false, stack', buf', steps', true)
    refine ⟨shape', by simp, fun ht => ?_⟩
    rcases inv.2.2 ht with pending | active
    · exact Or.inl (propagate pending)
    · have e : buf'.val = buf.val := by simpa using bytes
      exact Or.inr ⟨by rw [e]; exact bytePrefix_mono (fun _ => rfl) (at_pc_prefix active), by simp⟩
  · change WalkInvariant code pool bs initialFold track (stack', buf', steps', true, inst.out, incomplete, positions')
    refine ⟨shape', by simp, fun ht => ?_⟩
    rcases inv.2.2 ht with pending | ⟨before, rest, e, align, tail⟩
    · exact Or.inl (propagate pending)
    · obtain ⟨rune, rest', er, valid, matched, tail⟩ := trace_pc_read atPc (Or.inr op) tail
      have mr := covers rune matched
      have align' := prefix_map_mono (g := true) (by simp) align
      by_cases hr : rune < 128#u32
      · exact Or.inr ⟨before ++ prefilterUtf8 rune, rest', by simp [e, er, List.append_assoc],
          by simp [bytes, align', folds ascii ma rune mr ha hr], tail⟩
      · have large : 128#u32 ≤ rune := by scalar_tac
        have present : partnerTask incomplete (UScalar.cast .U32 buf.len) rune ∈ stack'.val := by
          rw [pushed]
          apply List.mem_append_right
          exact List.mem_map.mpr ⟨rune, List.mem_filter.mpr ⟨mr, decide_eq_true large⟩, rfl⟩
        refine Or.inl ⟨_, present, Or.inr ⟨?_, rfl, ?_⟩⟩
        · change rune ≠ prefilter.NO_RUNE
          unfold prefilter.NO_RUNE
          have limit := valid.1
          intro eq
          rw [eq] at limit
          have max : core.num.U32.MAX.val = 4294967295 := rfl
          omega
        · change BytePrefix true (buf'.val.take (UScalar.cast .U32 buf.len).val ++ prefilterUtf8 rune) bs
          simp only [len, bytes, List.take_append_length]
          exact aligned_prefix (by rw [e, er, List.append_assoc]) (by simp [align'])

private theorem walk_match {code pool bs initialFold track stack buf steps folded pc incomplete positions inst}
    (inv : WalkInvariant code pool bs initialFold track (stack, buf, steps, folded, pc, incomplete, positions))
    (atPc : code[pc.val]? = some inst) (op : inst.op = .Match) (steps' : Usize) :
    WalkPost code pool bs initialFold track (.Emit (!incomplete), stack, buf, steps', folded) := by
  refine ⟨inv.1, inv.2.1, fun ht => (inv.2.2 ht).imp_right ?_⟩
  rintro ⟨before, rest, e, align, tr⟩
  have empty : rest = [] := by cases tr <;> simp_all
  subst rest
  have size := congrArg List.length align
  exact ⟨aligned_prefix e align, fun _ => by simpa [e] using size⟩

set_option maxHeartbeats 1000000 in
private theorem walk_body_preserves (insts : Slice prog.Inst) (pool : Slice U32)
    (wf : PackedPrefilterFolds insts.val) (bs : List U8) (initialFold : Bool) (track : Prop) (literals : Usize)
    (state : WalkState) (flow : ControlFlow WalkState WalkResult)
    (inv : WalkInvariant insts.val pool bs initialFold track state)
    (h : (fun (stack, buf, steps, folded, pc, incomplete, positions) =>
      prefilter.walk_loop0.body insts literals stack buf steps folded pc incomplete positions) state = .ok flow) :
    WalkFlow insts.val pool bs initialFold track flow := by
  rcases state with ⟨stack, buf, steps, folded, pc, incomplete, positions⟩
  change prefilter.walk_loop0.body insts literals stack buf steps folded pc incomplete positions = .ok flow at h
  unfold prefilter.walk_loop0.body at h
  obtain ⟨steps', _, h⟩ := bind_ok_inv h
  have stop (h : .ok (.done (.Emit false, stack, buf, steps', folded)) =
      (Result.ok flow : Result (ControlFlow WalkState WalkResult))) :
      WalkFlow insts.val pool bs initialFold track flow := by
    cases Result.ok_injective h
    exact walk_emit inv steps'
  split at h
  · exact stop h
  · simp only [lift, bind_ok] at h
    obtain ⟨inst, index, h⟩ := bind_ok_inv h
    have atPc := slice_index_hit index
    rw [U32.cast_Usize_val_eq] at atPc
    simp only [prog.Inst.impl.op, bind_ok] at h
    cases op : inst.op <;> rw [op] at h
    case Fail =>
      cases Result.ok_injective h
      refine ⟨inv.1, inv.2.1, fun ht => (inv.2.2 ht).imp_right ?_⟩
      rintro ⟨_, _, _, _, tr⟩
      cases tr <;> simp_all
    case Match =>
      cases Result.ok_injective h
      exact walk_match inv atPc op steps'
    case Nop =>
      simp only [prog.Inst.impl.out, bind_ok] at h
      cases Result.ok_injective h
      exact walk_epsilon inv atPc (Or.inl op) steps' incomplete
    case Capture =>
      simp only [prog.Inst.impl.out, bind_ok] at h
      cases Result.ok_injective h
      exact walk_epsilon inv atPc (Or.inr (Or.inl op)) steps' true
    case EmptyWidth =>
      simp only [prog.Inst.impl.out, bind_ok] at h
      cases Result.ok_injective h
      exact walk_epsilon inv atPc (Or.inr (Or.inr op)) steps' true
    case Alt =>
      obtain ⟨empty, _, h⟩ := bind_ok_inv h
      cases empty
      · exact stop h
      · simp only [ite_true] at h
        obtain ⟨_, _, h⟩ := bind_ok_inv h
        obtain ⟨_, _, h⟩ := bind_ok_inv h
        obtain ⟨_, _, h⟩ := bind_ok_inv h
        split at h
        · exact stop h
        · simp only [prog.Inst.impl.arg, prog.Inst.impl.out, lift, bind_ok] at h
          obtain ⟨_, push, h⟩ := bind_ok_inv h
          cases Result.ok_injective h
          exact walk_split inv atPc op (vec_push_val push) steps'
    case Rune1 =>
      simp only [prog.Inst.impl.arg, bind_ok] at h
      obtain ⟨⟨success, buf'⟩, append, h⟩ := bind_ok_inv h
      obtain ⟨eq, cap⟩ := append_rune_refines append inv.1.cap
      cases success
      · have same : buf' = buf := (alloc.vec.Vec.eq_iff _ _).mpr (by simpa using eq)
        subst buf'
        exact stop h
      · simp only [ite_true, prog.Inst.impl.out, bind_ok] at h
        cases Result.ok_injective h
        exact walk_read_literal inv atPc op eq cap steps'
    case RuneFold =>
      simp only [prog.Inst.impl.arg, Array.to_slice_mut, lift, bind_ok] at h
      obtain ⟨⟨count?, orbit⟩, fold, h⟩ := bind_ok_inv h
      cases count? with
      | none => exact stop h
      | some count =>
        obtain ⟨bound, first, tail, edge, cycle, orbitEq⟩ := fold_orbit_refines _ _ _ _ fold
        obtain ⟨covers, folds⟩ := fold_members wf (List.mem_of_getElem? atPc) op edge cycle
        obtain ⟨orbit', sliceEq, view, _⟩ := spec_success
          (core.slice.index.SliceIndexRangeToUsizeSlice.index.step_spec ⟨count⟩ orbit (by scalar_tac))
        have eSlice : core.slice.index.Slice.index (core.slice.index.SliceIndexRangeToUsizeSlice U32)
            orbit ⟨count⟩ = .ok orbit' := sliceEq
        obtain ⟨s, getSlice, h⟩ := bind_ok_inv h
        have same : s = orbit' := Result.ok_injective (getSlice.symm.trans eSlice)
        subst s
        have iterOk : SharedSlice.Insts.CoreIterTraitsCollectIntoIteratorSharedIter.into_iter orbit' =
            .ok (⟨orbit', 0⟩ : core.slice.iter.Iter U32) := rfl
        obtain ⟨iter, getIter, h⟩ := bind_ok_inv h
        have same : iter = ⟨orbit', 0⟩ := Result.ok_injective (getIter.symm.trans iterOk)
        subst iter
        have members : orbit'.val = inst.arg :: tail := by simpa [orbitEq] using view
        obtain ⟨ascii?, find, h⟩ := bind_ok_inv h
        cases ascii? with
        | none => exact stop h
        | some ascii =>
          have found := find_ascii_refines _ _ find
          have ma : ascii ∈ inst.arg :: tail := by simpa [members] using found.1
          have finish (positions' : I32) (stack' : alloc.vec.Vec prefilter.Task)
              (push : prefilter.walk_loop0_loop2 ⟨orbit', 0⟩ stack incomplete
                (UScalar.cast .U32 buf.len) = .ok stack')
              (h : (do
                let (b, buf') ← prefilter.append_rune buf ascii
                if b then
                  let pc' ← prog.Inst.impl.out inst
                  .ok (.cont (stack', buf', steps', true, pc', incomplete, positions'))
                else .ok (.done (.Emit false, stack', buf', steps', true))) =
                (Result.ok flow : Result (ControlFlow WalkState WalkResult))) :
              WalkFlow insts.val pool bs initialFold track flow := by
            obtain ⟨⟨success, buf'⟩, append, h⟩ := bind_ok_inv h
            obtain ⟨eq, cap⟩ := append_rune_refines append inv.1.cap
            have padded := push_partners_refines _ _ _ _ _ push
            simp only [List.drop_zero, members] at padded
            have sound := walk_read_fold inv atPc op (inst.arg :: tail) ascii ma found.2
              (fun r matched => covers r pool matched) folds padded steps' positions' success eq cap
            cases success <;> simp only [Bool.false_eq_true, ite_false, ite_true, prog.Inst.impl.out, bind_ok] at h <;>
              cases Result.ok_injective h <;> exact sound
          obtain ⟨_, _, h⟩ := bind_ok_inv h
          obtain ⟨partners, _, h⟩ := bind_ok_inv h
          split at h
          · split at h
            · exact stop h
            · obtain ⟨_, _, h⟩ := bind_ok_inv h
              obtain ⟨_, _, h⟩ := bind_ok_inv h
              obtain ⟨_, _, h⟩ := bind_ok_inv h
              obtain ⟨_, _, h⟩ := bind_ok_inv h
              split at h
              · exact stop h
              · obtain ⟨pos', _, h⟩ := bind_ok_inv h
                try simp only [lift, bind_ok] at h
                obtain ⟨iter, getIter, h⟩ := bind_ok_inv h
                have same : iter = ⟨orbit', 0⟩ := Result.ok_injective (getIter.symm.trans iterOk)
                subst iter
                obtain ⟨stack', push, h⟩ := bind_ok_inv h
                exact finish pos' stack' push h
          · try simp only [lift, bind_ok] at h
            obtain ⟨iter, getIter, h⟩ := bind_ok_inv h
            have same : iter = ⟨orbit', 0⟩ := Result.ok_injective (getIter.symm.trans iterOk)
            subst iter
            obtain ⟨stack', push, h⟩ := bind_ok_inv h
            have same : prefilter.walk_loop0_loop3 = prefilter.walk_loop0_loop2 := rfl
            rw [same] at push
            exact finish positions stack' push h
    case Rune => exact stop h
    case RuneAny => exact stop h
    case RuneAnyNotNL => exact stop h

private theorem walk_loop_sound (insts : Slice prog.Inst) (pool : Slice U32)
    (wf : PackedPrefilterFolds insts.val) (bs : List U8) (initialFold : Bool) (track : Prop) (literals : Usize)
    (state : WalkState) (out : WalkResult)
    (run : LoopReturns (fun (stack, buf, steps, folded, pc, incomplete, positions) =>
      prefilter.walk_loop0.body insts literals stack buf steps folded pc incomplete positions) state out)
    (inv : WalkInvariant insts.val pool bs initialFold track state) : WalkPost insts.val pool bs initialFold track out := by
  induction run with
  | done h => exact walk_body_preserves insts pool wf bs initialFold track literals _ _ inv h
  | more h _ ih => exact ih (walk_body_preserves insts pool wf bs initialFold track literals _ _ inv h)

private theorem walk_sound (insts : Slice prog.Inst) (pool : Slice U32)
    (wf : PackedPrefilterFolds insts.val) (bs : List U8) (track : Prop)
    (search out : prefilter.Search) (task : prefilter.Task) (literals : Usize) (mode : prefilter.Walk)
    (shape : PrefilterStack search.buf.val search.stack.val)
    (len : search.buf.val.length = task.len.val)
    (cover : track → PendingCovers insts.val pool search.folded search.buf.val search.stack.val bs ∨
      TaskCovers insts.val pool search.folded search.buf.val task bs)
    (h : prefilter.walk insts search task literals = .ok (mode, out)) :
    WalkPost insts.val pool bs search.folded track (mode, out.stack, out.buf, out.steps, out.folded) := by
  unfold prefilter.walk at h
  have peel (track' : track) := cover track'
  have taskPrefix : search.buf.val.take task.len.val = search.buf.val := by rw [← len, List.take_length]
  split at h
  · rename_i rune
    obtain ⟨⟨ok, buf⟩, append, h⟩ := bind_ok_inv h
    obtain ⟨bytes, cap⟩ := append_rune_refines append shape.cap
    have shape' : PrefilterStack buf.val search.stack.val := by
      rw [bytes] at cap ⊢
      exact shape.grow cap
    have keep : PendingCovers insts.val pool search.folded search.buf.val search.stack.val bs →
        PendingCovers insts.val pool search.folded buf.val search.stack.val bs :=
      pending_transport id (fun _ ht => ht) (fun t ht => by
        rw [bytes, List.take_append_of_le_length (shape.fits t ht)])
    have terminal {ht : track} : PendingCovers insts.val pool search.folded buf.val search.stack.val bs ∨
        LiteralCovers search.folded false buf.val bs := by
      rcases peel ht with pending | ⟨noRune, _⟩ | ⟨_, _, matched⟩
      · exact Or.inl (keep pending)
      · exact (bne_iff_ne.mp rune noRune).elim
      · refine Or.inr ⟨?_, by simp⟩
        rw [taskPrefix] at matched
        cases ok
        · obtain ⟨suffix, e⟩ := matched
          exact ⟨(prefilterUtf8 task.rune).map (prefixByte search.folded) ++ suffix,
            by simp [bytes, e, List.append_assoc]⟩
        · simpa [bytes] using matched
    cases ok
    · cases Result.ok_injective h
      exact ⟨shape', id, fun ht => terminal (ht := ht)⟩
    · split at h
      · cases Result.ok_injective h
        exact ⟨shape', id, fun ht => terminal (ht := ht)⟩
      · rename_i notEnd
        obtain ⟨⟨w, stack', buf', steps', folded'⟩, run, h⟩ := bind_ok_inv h
        cases Result.ok_injective h
        refine walk_loop_sound insts pool wf bs search.folded track literals _ _ (loop_returns _ _ _ run)
          ⟨shape', id, fun ht => ?_⟩
        rcases peel ht with pending | ⟨noRune, _⟩ | ⟨_, stop, _⟩
        · exact Or.inl (keep pending)
        · exact (bne_iff_ne.mp rune noRune).elim
        · exact (notEnd stop).elim
  · rename_i noRune
    obtain ⟨⟨w, stack', buf', steps', folded'⟩, run, h⟩ := bind_ok_inv h
    cases Result.ok_injective h
    have same : prefilter.walk_loop1 = prefilter.walk_loop0 := rfl
    rw [same] at run
    refine walk_loop_sound insts pool wf bs search.folded track literals _ _ (loop_returns _ _ _ run)
      ⟨shape, id, fun ht => ?_⟩
    rcases peel ht with pending | ⟨_, active⟩ | ⟨rune, _, _⟩
    · exact Or.inl pending
    · exact Or.inr (by rwa [taskPrefix] at active)
    · exact (noRune (bne_iff_ne.mpr rune)).elim

private abbrev ExtractState := prefilter.Search × alloc.vec.Vec (Slice U8) × Bool

/-- Every accepting trace is covered either by a literal already emitted or
    by a task still on the stack. The stack frame identifies the shared byte
    prefixes that survive each pop. -/
private def ExtractInvariant (code : List prog.Inst) (pool : Slice U32) (bs : List U8) :
    ExtractState → Prop
  | (search, lits, exact) =>
      PrefilterStack search.buf.val search.stack.val ∧
        (PendingCovers code pool search.folded search.buf.val search.stack.val bs ∨
          EmittedCovers search.folded exact lits.val bs)

private theorem emitted_transport {f f' exact exact' lits lits' bytes}
    (mono : f = true → f' = true) (keep : ∀ lit ∈ lits, lit ∈ lits') (less : exact' = true → exact = true)
    (h : EmittedCovers f exact lits bytes) : EmittedCovers f' exact' lits' bytes := by
  obtain ⟨lit, mem, pre, size⟩ := h
  exact ⟨lit, keep lit mem, bytePrefix_mono mono pre, fun h => size (less h)⟩

private theorem resize_is_take {α : Type} (clone : core.clone.Clone α) (v : alloc.vec.Vec α)
    (n : Usize) (x : α) (copy : clone.clone x = .ok x) (bound : n.val ≤ v.val.length) :
    ∃ out, alloc.vec.Vec.resize clone v n x = .ok out ∧ out.val = v.val.take n.val := by
  obtain ⟨out, h, e⟩ := spec_success (alloc.vec.Vec.resize_spec clone v n x copy)
  exact ⟨out, h, by simp [e, List.resize, Nat.sub_eq_zero_of_le bound]⟩

private theorem literal_copy (buf out : alloc.vec.Vec U8)
    (h : alloc.vec.Vec.extend_from_slice core.clone.CloneU8
      (alloc.vec.Vec.with_capacity U8 buf.len) (alloc.vec.Vec.deref buf) = .ok out) :
    out.val = buf.val := by
  unfold alloc.vec.Vec.extend_from_slice at h
  split at h
  · obtain ⟨bytes, eb, value⟩ := spec_success
      (List.clone_spec (clone := core.clone.CloneU8.clone) (l := (alloc.vec.Vec.deref buf).val)
        (by intros; rfl))
    obtain ⟨copied, copy, h⟩ := bind_ok_inv h
    have eq := Result.ok_injective (copy.symm.trans eb)
    subst copied
    cases Result.ok_injective h
    simpa [alloc.vec.Vec.with_capacity, alloc.vec.Vec.deref] using value.1
  · simp at h

private def ExtractFlow (code : List prog.Inst) (pool : Slice U32) (bs : List U8) :
    ControlFlow ExtractState (Option prefilter.LiteralSet) → Prop
  | .cont state => ExtractInvariant code pool bs state
  | .done none => True
  | .done (some result) => EmittedCovers result.ascii_case_insensitive result.complete result.literals.val bs

set_option maxHeartbeats 1000000 in
private theorem extract_body_preserves (insts : Slice prog.Inst) (pool : Slice U32)
    (wf : PackedPrefilterFolds insts.val) (bs : List U8) (state : ExtractState)
    (flow : ControlFlow ExtractState (Option prefilter.LiteralSet))
    (inv : ExtractInvariant insts.val pool bs state)
    (h : (fun (search, lits, exact) => prefilter.extract_kernel_loop.body insts search lits exact)
      state = .ok flow) : ExtractFlow insts.val pool bs flow := by
  rcases state with ⟨search, lits, exact⟩
  change prefilter.extract_kernel_loop.body insts search lits exact = .ok flow at h
  unfold prefilter.extract_kernel_loop.body at h
  simp only [alloc.vec.Vec.is_empty, bind_ok, decide_eq_true_eq] at h
  have abort (h : .ok (.done none) = (Result.ok flow : Result (ControlFlow ExtractState _))) :
      ExtractFlow insts.val pool bs flow := by cases Result.ok_injective h; trivial
  split at h
  · rename_i empty
    have empty : search.stack.val = [] := List.length_eq_zero_iff.mp empty
    have emitted : EmittedCovers search.folded exact lits.val bs :=
      inv.2.resolve_left (by rintro ⟨t, mem, _⟩; simp [empty] at mem)
    split at h
    · exact abort h
    · cases exact <;> cases Result.ok_injective h
      · exact emitted
      · exact emitted_transport id (fun _ m => m) (fun _ => rfl) emitted
  · rename_i nonempty
    change ¬ search.stack.val.length = 0 at nonempty
    have pos : 0 < search.stack.val.length := Nat.pos_of_ne_zero nonempty
    obtain ⟨last, sub, loc, _⟩ := spec_success
      (Usize.sub_spec (x := search.stack.len) (y := 1#usize) (by scalar_tac))
    have bound : last.val < search.stack.val.length := by scalar_tac
    have endIndex : search.stack.val.length ≤ last.val + 1 := by scalar_tac
    obtain ⟨task, index, taskEq⟩ := spec_success (alloc.vec.Vec.index_usize_spec search.stack last bound)
    obtain ⟨stack, resize, stackEq⟩ := resize_is_take prefilter.Task.Insts.CoreCloneClone
      search.stack last task rfl bound.le
    have parts : search.stack.val = stack.val ++ [task] := by
      rw [stackEq, taskEq]
      have drop := List.drop_eq_getElem_cons bound
      rw [List.drop_of_length_le endIndex] at drop
      exact (List.take_append_drop _ _).symm.trans (by rw [drop])
    have taken := parts ▸ inv.1
    have topBound := taken.fits task (by simp)
    have splitShape := taken.pop
    simp only [sub, alloc.vec.Vec.index_slice_index, index, resize, lift, bind_ok] at h
    obtain ⟨buf, resizeBuf, h⟩ := bind_ok_inv h
    have bufEq : buf.val = search.buf.val.take task.len.val := by
      by_cases lt : UScalar.cast .Usize task.len < search.buf.len
      · rw [ite_eq_left lt] at resizeBuf
        obtain ⟨out, res, eq⟩ := resize_is_take core.clone.CloneU8 search.buf
          (UScalar.cast .Usize task.len) 0#u8 rfl
          (Nat.le_of_lt (show (UScalar.cast .Usize task.len).val < search.buf.len.val from lt))
        cases Result.ok_injective (resizeBuf.symm.trans res)
        rwa [U32.cast_Usize_val_eq] at eq
      · rw [ite_eq_right lt] at resizeBuf
        cases Result.ok_injective resizeBuf
        have le : search.buf.val.length ≤ task.len.val := by
          change ¬ (UScalar.cast .Usize task.len).val < search.buf.val.length at lt
          rw [U32.cast_Usize_val_eq] at lt
          exact Nat.le_of_not_gt lt
        rw [List.take_of_length_le le]
    have newShape : PrefilterStack buf.val stack.val := by rwa [bufEq]
    have len : buf.val.length = task.len.val := by simp [bufEq, Nat.min_eq_left topBound]
    have cover : ¬ EmittedCovers search.folded exact lits.val bs →
        PendingCovers insts.val pool search.folded buf.val stack.val bs ∨
          TaskCovers insts.val pool search.folded buf.val task bs := by
      intro track
      obtain ⟨t, mem, active⟩ := inv.2.resolve_right track
      rw [parts, List.mem_append, List.mem_singleton] at mem
      have preserve (n : Nat) (bound : n ≤ task.len.val) : buf.val.take n = search.buf.val.take n := by
        rw [bufEq, List.take_take, Nat.min_eq_left bound]
      rcases mem with mem | rfl
      · have tBound := (List.pairwise_append.mp taken.sorted).2.2 t mem task (by simp)
        exact Or.inl ⟨t, mem, by simpa only [TaskCovers, preserve _ tBound] using active⟩
      · exact Or.inr (by simpa only [TaskCovers, preserve _ (Nat.le_refl _)] using active)
    obtain ⟨⟨mode, next⟩, walk, h⟩ := bind_ok_inv h
    have post := walk_sound insts pool wf bs _ _ _ task lits.len mode newShape len cover walk
    cases mode with
    | Pruned =>
      cases Result.ok_injective h
      refine ⟨post.1, ?_⟩
      by_cases emitted : EmittedCovers search.folded exact lits.val bs
      · exact Or.inr (emitted_transport post.2.1 (fun _ m => m) id emitted)
      · exact Or.inl ((post.2.2 emitted).resolve_right id)
    | Emit isExact =>
      change (if next.buf.length = 0 then .ok (.done none) else
        if next.steps > prefilter.MAX_STEPS then .ok (.done none) else do
          let n ← prefilter.MAX_LITERALS
          massert (lits.len < n)
          let literal ← alloc.vec.Vec.extend_from_slice core.clone.CloneU8
            (alloc.vec.Vec.with_capacity U8 next.buf.len) (alloc.vec.Vec.deref next.buf)
          let slice ← alloc.vec.FromBoxSliceVec.from literal
          let lits' ← lits.push slice
          .ok (.cont (next, lits', exact && isExact))) =
          (Result.ok flow : Result (ControlFlow ExtractState _)) at h
      split at h
      · exact abort h
      · split at h
        · exact abort h
        · obtain ⟨_, _, h⟩ := bind_ok_inv h
          obtain ⟨⟨⟩, _, h⟩ := bind_ok_inv h
          obtain ⟨literal, copy, h⟩ := bind_ok_inv h
          obtain ⟨slice, boxed, h⟩ := bind_ok_inv h
          obtain ⟨lits', push, h⟩ := bind_ok_inv h
          cases Result.ok_injective h
          have sliceBytes : slice.val = next.buf.val := by
            unfold alloc.vec.FromBoxSliceVec.from at boxed
            cases Result.ok_injective boxed
            exact literal_copy _ _ copy
          have ls := vec_push_val push
          refine ⟨post.1, ?_⟩
          by_cases emitted : EmittedCovers search.folded exact lits.val bs
          · exact Or.inr (emitted_transport post.2.1 (fun x m => by rw [ls]; exact List.mem_append_left _ m)
              (fun ok => (Bool.and_eq_true_iff.mp ok).1) emitted)
          · exact (post.2.2 emitted).imp_right (fun ⟨pre, size⟩ =>
              ⟨slice, by rw [ls]; simp, by rwa [sliceBytes], fun ok => by
                rw [sliceBytes]; exact size (Bool.and_eq_true_iff.mp ok).2⟩)

private theorem extract_loop_sound (insts : Slice prog.Inst) (pool : Slice U32)
    (wf : PackedPrefilterFolds insts.val) (bs : List U8) (state : ExtractState)
    (out : Option prefilter.LiteralSet)
    (run : LoopReturns (fun (search, lits, exact) => prefilter.extract_kernel_loop.body insts search lits exact)
      state out) (inv : ExtractInvariant insts.val pool bs state) :
    ExtractFlow insts.val pool bs (.done out) := by
  induction run with
  | done h => exact extract_body_preserves insts pool wf bs _ _ inv h
  | more h _ ih => exact ih (extract_body_preserves insts pool wf bs _ _ inv h)

private theorem extract_consumed_sound (insts : Slice prog.Inst) (pool : Slice U32) (start : U32)
    (result : prefilter.LiteralSet) (wf : PackedPrefilterFolds insts.val)
    (h : prefilter.extract_kernel insts start = .ok (some result))
    {consumed : List U8} (trace : PrefilterTrace insts.val pool start consumed) :
    EmittedCovers result.ascii_case_insensitive result.complete result.literals.val consumed := by
  unfold prefilter.extract_kernel at h
  obtain ⟨entry?, entry, h⟩ := bind_ok_inv h
  cases entry? with
  | none => simp at h
  | some data =>
    rcases data with ⟨pc, steps, incomplete⟩
    have atEntry := entry_trace (entry_alt_refines insts start pc steps incomplete entry) trace
    obtain ⟨stack, push, h⟩ := bind_ok_inv h
    obtain ⟨fuel, _, h⟩ := bind_ok_inv h
    have stackEq : stack.val = [{ pc, len := 0#u32, rune := prefilter.NO_RUNE, incomplete }] :=
      vec_push_val push
    apply extract_loop_sound insts pool wf consumed _ _ (loop_returns _ _ _ h)
    refine ⟨?_, Or.inl ?_⟩
    · rw [stackEq]
      exact ⟨by change 0 ≤ 256; omega, by simp, by simp⟩
    · let task : prefilter.Task := { pc, len := 0#u32, rune := prefilter.NO_RUNE, incomplete }
      refine ⟨task, ?_, Or.inl ⟨rfl, ?_⟩⟩
      · change task ∈ stack.val
        rw [stackEq]
        exact List.mem_singleton_self task
      · exact ⟨[], consumed, rfl, rfl, atEntry⟩

/-- Every accepting trace on valid UTF-8 at `start` is covered by a literal
    returned by successful extraction, even when input follows the match. -/
theorem extract_kernel_sound (insts : Slice prog.Inst) (pool : Slice U32) (start : U32)
    (result : prefilter.LiteralSet) (wf : PackedPrefilterFolds insts.val)
    (h : prefilter.extract_kernel insts start = .ok (some result))
    {bs consumed suffix : List U8} (input : bs = consumed ++ suffix)
    (trace : PrefilterTrace insts.val pool start consumed) :
    MatchesPrefixAt (result.literals.val.map Slice.val) result.ascii_case_insensitive bs := by
  obtain ⟨literal, mem, pre, _⟩ := extract_consumed_sound insts pool start result wf h trace
  exact ⟨literal.val, List.mem_map.mpr ⟨literal, mem, rfl⟩, input ▸ bytePrefix_append pre suffix⟩

/-- When extraction marks the set complete, a matching literal covers the
    entire consumed span, with no unmatched bytes inside that span. -/
theorem extract_kernel_complete_span (insts : Slice prog.Inst) (pool : Slice U32) (start : U32)
    (result : prefilter.LiteralSet) (wf : PackedPrefilterFolds insts.val)
    (h : prefilter.extract_kernel insts start = .ok (some result)) (complete : result.complete = true)
    {consumed : List U8} (trace : PrefilterTrace insts.val pool start consumed) :
    ∃ literal ∈ result.literals.val, BytePrefix result.ascii_case_insensitive literal.val consumed ∧
      literal.val.length = consumed.length := by
  obtain ⟨literal, mem, pre, size⟩ := extract_consumed_sound insts pool start result wf h trace
  exact ⟨literal, mem, pre, size complete⟩

#print axioms extract_kernel_sound
#print axioms extract_kernel_complete_span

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
