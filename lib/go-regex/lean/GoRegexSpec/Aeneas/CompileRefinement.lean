import GoRegexSpec.Aeneas.InstRefinement

open Aeneas Aeneas.Std GoRegexMIR
open private success from GoRegexSpec.Aeneas.InstRefinement

namespace GoRegexSpec.Aeneas.Compiler

/-- An intrusive address uses its low bit to select Arg rather than Out. -/
def linkIndex (e : U32) : Nat := e.val / 2
def linkArg (e : U32) : Bool := e.val % 2 != 0

private def field (i : prog.Inst) (arg : Bool) : U32 := if arg then i.arg else i.out
private def setField (i : prog.Inst) (arg : Bool) (value : U32) : prog.Inst :=
  if arg then { i with arg := value } else { i with out := value }

/-- Reads both patch slots and ordinary instruction fields, for framing. -/
def readLink (code : List prog.Inst) (e : U32) : Option U32 :=
  code[linkIndex e]?.map (fun i => field i (linkArg e))

private def instData (i : prog.Inst) := (i.op, i.rune_start, i.inline)

def CodeFrame (before after : List prog.Inst) : Prop :=
  after.length = before.length ∧ after.map instData = before.map instData

private def jumpField (op : prog.InstOp) (arg : Bool) : Prop :=
  match op with
  | .Fail | .Match => False
  | .Alt => True
  | _ => arg = false

/-- Slot zero is reserved for Fail; Arg is a jump slot only on Alt. -/
def ValidEntry (code : List prog.Inst) (e : U32) : Prop :=
  linkIndex e ≠ 0 ∧ ∃ op, code[linkIndex e]?.map prog.Inst.op = some op ∧ jumpField op (linkArg e)

/-- Follow concrete mutable slots in order, then reach the specified terminator. -/
def Follows (code : List prog.Inst) (stop : U32) : List U32 → Prop
  | [] => True
  | e :: rest => ValidEntry code e ∧ readLink code e = some (rest.headD stop) ∧ Follows code stop rest

def OpenList (code : List prog.Inst) (head tail : U32) (entries : List U32) : Prop :=
  head = entries.headD 0#u32 ∧ tail = entries.getLastD 0#u32 ∧ entries.Nodup ∧ Follows code 0#u32 entries

/-- Ignore the specified open slots: they hold links, not jump targets. -/
def BoundedJumps (code : List prog.Inst) (openEntries : List U32) : Prop :=
  ∀ e value, e ∉ openEntries → ValidEntry code e → readLink code e = some value → value.val < code.length

private theorem CodeFrame.trans {a b c : List prog.Inst} (hab : CodeFrame a b) (hbc : CodeFrame b c) :
    CodeFrame a c := ⟨hbc.1.trans hab.1, hbc.2.trans hab.2⟩

private theorem CodeFrame.valid {a b : List prog.Inst} (h : CodeFrame a b) (e : U32) :
    ValidEntry b e ↔ ValidEntry a e := by
  have hm := congrArg (fun code => code.map Prod.fst) h.2
  have ho : b.map prog.Inst.op = a.map prog.Inst.op := by
    simpa [List.map_map, Function.comp_def, instData] using hm
  have he := congrArg (fun (ops : List prog.InstOp) => ops[linkIndex e]?) ho
  simp only [ValidEntry, ← List.getElem?_map, he]

private theorem valid_lookup {code : List prog.Inst} {e : U32} (h : ValidEntry code e) :
    ∃ i, code[linkIndex e]? = some i := by
  obtain ⟨_, _, h, _⟩ := h
  cases he : code[linkIndex e]? with
  | none => simp [he] at h
  | some i => exact ⟨i, rfl⟩

private theorem valid_ne_zero {code : List prog.Inst} {e : U32} (h : ValidEntry code e) : e ≠ 0#u32 := by
  rintro rfl
  exact h.1 rfl

private theorem follows_congr {a b : List prog.Inst} {stop : U32} {entries : List U32}
    (frame : CodeFrame a b) (unchanged : ∀ e ∈ entries, readLink b e = readLink a e)
    (h : Follows a stop entries) : Follows b stop entries := by
  induction entries with
  | nil => trivial
  | cons e rest ih =>
    obtain ⟨hv, hr, ht⟩ := h
    exact ⟨(frame.valid e).mpr hv, (unchanged e (by simp)).trans hr,
      ih (fun f hf => unchanged f (by simp [hf])) ht⟩

private theorem link_refines (code : Slice prog.Inst) (e : U32) (i : prog.Inst)
    (hi : code.val[linkIndex e]? = some i) :
    compile.link code e = .ok (field i (linkArg e), fun value =>
      code.setAtNat (linkIndex e) (setField i (linkArg e) value)) := by
  have hib : linkIndex e < code.val.length := (List.getElem?_eq_some_iff.mp hi).choose
  unfold compile.link
  have hs := U32.ShiftRight_IScalar_spec e (1#i32) (by decide) (by decide)
  obtain ⟨idx32, hshift, hidx, _⟩ := success hs
  rw [hshift, bind_ok]
  have hv : idx32.val = linkIndex e := by
    simpa [linkIndex, Nat.shiftRight_eq_div_pow] using hidx
  have hc := UScalar.cast_inBounds_spec .Usize idx32 (by scalar_tac)
  obtain ⟨idx, hcast, hidx'⟩ := success hc
  rw [hcast, bind_ok]
  have hz : idx.val = linkIndex e := hidx'.trans hv
  have hm := Slice.index_mut_usize_spec code idx (by simpa [hz] using hib)
  obtain ⟨⟨old, back⟩, hmut, hold, hback⟩ := success hm
  rw [hmut]
  have hop : old = i := by
    have ho : code.val[idx.val]? = some old := List.getElem?_eq_some_iff.mpr ⟨_, hold.symm⟩
    rw [hz, hi] at ho
    exact (Option.some.inj ho).symm
  have hand : ((e &&& 1#u32) != 0#u32) = linkArg e := by
    have he : (e &&& 1#u32).val = e.val % 2 := by
      change ((e.bv : BitVec 32) &&& (1 : BitVec 32)).toNat = _
      rw [BitVec.toNat_and]
      exact Nat.and_one_is_mod _
    have hzero : (e &&& 1#u32) = 0#u32 ↔ e.val % 2 = 0 := by
      rw [← he]
      exact ⟨fun h => congrArg UScalar.val h, fun h => UScalar.eq_of_val_eq (by simpa using h)⟩
    apply Bool.eq_iff_iff.mpr
    simpa only [linkArg, bne_iff_ne] using not_congr hzero
  simp only [lift, bind_ok, hand, hop, hback, prog.Inst.link]
  cases linkArg e <;> simp [field, setField, Slice.set, hz]

private theorem set_frame (code : Slice prog.Inst) (e : U32) (i : prog.Inst) (value : U32)
    (hi : code.val[linkIndex e]? = some i) :
    let after := (code.setAtNat (linkIndex e) (setField i (linkArg e) value)).val
    CodeFrame code.val after ∧ ∀ q, readLink after q = if q = e then some value else readLink code.val q := by
  have hib : linkIndex e < code.val.length := (List.getElem?_eq_some_iff.mp hi).choose
  simp only [Slice.setAtNat, Slice.from_val]
  constructor
  · refine ⟨List.length_set, ?_⟩
    rw [List.map_set]
    have hdata : instData (setField i (linkArg e) value) = instData i := by
      cases linkArg e <;> rfl
    have hdataOpt : (code.val.map instData)[linkIndex e]? = some (instData i) := by simp [hi]
    obtain ⟨hbound, hget⟩ := List.getElem?_eq_some_iff.mp hdataOpt
    rw [hdata, ← hget, List.set_getElem_self]
  · intro q
    by_cases heq : q = e
    · subst q
      simp only [readLink, List.getElem?_set_self hib, Option.map_some]
      cases linkArg e <;> rfl
    · rw [ite_eq_right heq]
      by_cases hidx : linkIndex e = linkIndex q
      · have harg : linkArg e ≠ linkArg q := by
          intro ha
          apply heq
          apply UScalar.eq_of_val_eq
          have hi : e.val / 2 = q.val / 2 := hidx
          have hp : e.val % 2 = q.val % 2 := by
            have heqv : (e.val % 2 = 1) ↔ (q.val % 2 = 1) := by simpa [linkArg] using ha
            by_cases h : e.val % 2 = 1
            · have hq := heqv.mp h
              omega
            · have hq := mt heqv.mpr h
              omega
          omega
        simp only [readLink, ← hidx, List.getElem?_set_self hib, hi, Option.map_some]
        cases ha : linkArg e <;> cases hb : linkArg q <;> simp_all [setField, field]
      · simp [readLink, List.getElem?_set_ne hidx]

private theorem patch_path (code : Slice prog.Inst) (entries : List U32) (pc : U32)
    (hn : entries.Nodup) (hf : Follows code.val 0#u32 entries) :
    ∃ after, compile.patch code (entries.headD 0#u32) pc = .ok after ∧ CodeFrame code.val after.val ∧
      ∀ e, readLink after.val e = if e ∈ entries then some pc else readLink code.val e := by
  induction entries generalizing code with
  | nil =>
    refine ⟨code, ?_, ⟨rfl, rfl⟩, by simp⟩
    rw [compile.patch, compile.patch_loop, loop.eq_def]
    simp [compile.patch_loop.body]
  | cons e rest ih =>
    obtain ⟨hvalid, hread, hrest⟩ := hf
    obtain ⟨hnot, hnodup⟩ := List.nodup_cons.mp hn
    obtain ⟨i, hi⟩ := valid_lookup hvalid
    have hfield : field i (linkArg e) = rest.headD 0#u32 := by simpa [readLink, hi] using hread
    let updated := code.setAtNat (linkIndex e) (setField i (linkArg e) pc)
    obtain ⟨hframe, hfields⟩ := set_frame code e i pc hi
    change CodeFrame code.val updated.val at hframe
    have hrest' : Follows updated.val 0#u32 rest :=
      follows_congr hframe (fun q hq => by
        have hne : q ≠ e := fun h => hnot (h ▸ hq)
        simpa [hne] using hfields q) hrest
    obtain ⟨after, ha, hf', hfields'⟩ := ih updated hnodup hrest'
    refine ⟨after, ?_, hframe.trans hf', ?_⟩
    · change compile.patch_loop code e pc = .ok after
      change compile.patch_loop updated (rest.headD 0#u32) pc = .ok after at ha
      rw [compile.patch_loop] at ha
      rw [compile.patch_loop, loop.eq_def]
      simpa [compile.patch_loop.body, valid_ne_zero hvalid, link_refines code e i hi,
        hfield, core.mem.replace, updated] using ha
    · intro q
      rw [hfields', hfields]
      by_cases h : q ∈ rest <;> by_cases he : q = e <;> simp [h, he]

/-- Patches exactly the witnessed links and converts them into bounded jumps. -/
theorem patch_refines (code : Slice prog.Inst) (head tail pc : U32) (entries other : List U32)
    (chain : OpenList code.val head tail entries) (target : pc.val < code.val.length)
    (bounds : BoundedJumps code.val (entries ++ other)) :
    ∃ after, compile.patch code head pc = .ok after ∧ CodeFrame code.val after.val ∧
      (∀ e, readLink after.val e = if e ∈ entries then some pc else readLink code.val e) ∧
      BoundedJumps after.val other := by
  obtain ⟨rfl, _, hn, hchain⟩ := chain
  obtain ⟨after, he, hf, hr⟩ := patch_path code entries pc hn hchain
  refine ⟨after, he, hf, hr, ?_⟩
  intro e value hother valid hread
  rw [hr] at hread
  by_cases h : e ∈ entries
  · simp only [h, ite_true, Option.some.injEq] at hread
    simpa [← hread, hf.1] using target
  · rw [ite_eq_right h] at hread
    rw [hf.1]
    exact bounds e value (by simp [h, hother]) ((hf.valid e).mp valid) hread

private theorem follows_valid {code : List prog.Inst} {stop : U32} {entries : List U32}
    (h : Follows code stop entries) {e : U32} (he : e ∈ entries) : ValidEntry code e := by
  induction entries with
  | nil => simp at he
  | cons a rest ih =>
    rcases List.mem_cons.mp he with rfl | hr
    · exact h.1
    · exact ih h.2.2 hr

private theorem follows_snoc_change {before after : List prog.Inst} {last stop : U32}
    (pre : List U32) (frame : CodeFrame before after)
    (unchanged : ∀ e ∈ pre, readLink after e = readLink before e)
    (changed : readLink after last = some stop)
    (h : Follows before 0#u32 (pre ++ [last])) : Follows after stop (pre ++ [last]) := by
  induction pre with
  | nil => exact ⟨(frame.valid _).mpr h.1, changed, trivial⟩
  | cons e rest ih =>
    obtain ⟨hv, hr, ht⟩ := h
    refine ⟨(frame.valid _).mpr hv, ?_, ih (fun f hf => unchanged f (by simp [hf])) ht⟩
    rw [unchanged e (by simp), hr]
    cases rest <;> rfl

private theorem follows_append {code : List prog.Inst} {stop : U32} {xs ys : List U32}
    (hx : Follows code (ys.headD stop) xs) (hy : Follows code stop ys) :
    Follows code stop (xs ++ ys) := by
  induction xs with
  | nil => exact hy
  | cons e rest ih =>
    obtain ⟨hv, hr, ht⟩ := hx
    refine ⟨hv, ?_, ih ht⟩
    rw [hr]
    cases rest <;> rfl

/-- Append splices the two disjoint chains. Only the first tail can change. -/
theorem append_refines (code : Slice prog.Inst) (first second : compile.Frag)
    (xs ys other : List U32)
    (hfirst : OpenList code.val first.head first.tail xs)
    (hsecond : OpenList code.val second.head second.tail ys)
    (disjoint : ∀ e ∈ xs, e ∉ ys)
    (bounds : BoundedJumps code.val (xs ++ ys ++ other)) :
    ∃ result after, compile.append code first second = .ok (result, after) ∧
      result.pc = first.pc ∧ result.min_bytes = first.min_bytes ∧
      OpenList after.val result.head result.tail (xs ++ ys) ∧ CodeFrame code.val after.val ∧
      (∀ e, readLink after.val e =
        if xs ≠ [] ∧ ys ≠ [] ∧ e = first.tail then some second.head else readLink code.val e) ∧
      BoundedJumps after.val (xs ++ ys ++ other) := by
  obtain ⟨hx, tx, hnx, hfx⟩ := hfirst
  obtain ⟨hy, ty, hny, hfy⟩ := hsecond
  by_cases hex : xs = []
  · subst xs
    refine ⟨{ first with head := second.head, tail := second.tail }, code, ?_, rfl, rfl,
      ⟨hy, ty, hny, hfy⟩, ⟨rfl, rfl⟩, by simp, bounds⟩
    simp [compile.append, hx]
  by_cases hey : ys = []
  · subst ys
    refine ⟨first, code, ?_, rfl, rfl, ?_, ⟨rfl, rfl⟩, by simp, bounds⟩
    · have h0 : first.head ≠ 0#u32 := by
        cases xs with
        | nil => contradiction
        | cons e rest => simpa [hx] using valid_ne_zero hfx.1
      simp [compile.append, hy, h0]
    · simpa using (show OpenList code.val first.head first.tail xs from ⟨hx, tx, hnx, hfx⟩)
  have h0x : first.head ≠ 0#u32 := by
    cases xs with
    | nil => contradiction
    | cons e rest => simpa [hx] using valid_ne_zero hfx.1
  have h0y : second.head ≠ 0#u32 := by
    cases ys with
    | nil => contradiction
    | cons e rest => simpa [hy] using valid_ne_zero hfy.1
  have tailMem : first.tail ∈ xs := by
    rw [tx, List.getLastD_eq_getLast?, List.getLast?_eq_some_getLast hex, Option.getD_some]
    exact List.getLast_mem hex
  obtain ⟨i, hi⟩ := valid_lookup (follows_valid hfx tailMem)
  let updated := code.setAtNat (linkIndex first.tail) (setField i (linkArg first.tail) second.head)
  obtain ⟨frame, fields⟩ := set_frame code first.tail i second.head hi
  change CodeFrame code.val updated.val at frame
  change (∀ e, readLink updated.val e = if e = first.tail then some second.head else readLink code.val e) at fields
  refine ⟨{ first with tail := second.tail }, updated, ?_, rfl, rfl, ?_, frame, ?_, ?_⟩
  · simp [compile.append, h0x, h0y, link_refines code first.tail i hi, updated]
  · refine ⟨?_, ?_, List.nodup_append.mpr ⟨hnx, hny, ?_⟩, ?_⟩
    · cases xs <;> simp_all
    · rw [List.getLastD_eq_getLast?, List.getLast?_append, List.getLast?_eq_some_getLast hey]
      change second.tail = ys.getLast hey
      simpa only [List.getLastD_eq_getLast?, List.getLast?_eq_some_getLast hey, Option.getD_some] using ty
    · intro a ha b hb e
      exact disjoint a ha (e ▸ hb)
    · apply follows_append (xs := xs) (ys := ys)
      · obtain hnil | ⟨pre, last, hxs⟩ := List.eq_nil_or_concat xs
        · exact (hex hnil).elim
        rw [List.concat_eq_append] at hxs
        rw [hxs] at hnx hfx tx ⊢
        have hlast : first.tail = last := tx.trans List.getLastD_concat
        apply follows_snoc_change pre frame ?_ ?_ hfx
        · intro e he
          have hne : e ≠ first.tail := by
            rw [hlast]
            intro h
            exact (List.nodup_append.mp hnx).2.2 e he last (by simp) h
          simpa [hne] using fields e
        · rw [← hy, ← hlast]
          simpa using fields first.tail
      · apply follows_congr frame ?_ hfy
        intro e he
        have hne : e ≠ first.tail := fun h => disjoint first.tail tailMem (h ▸ he)
        simpa [hne] using fields e
  · intro e
    simpa [hex, hey] using fields e
  · intro e value he hv hr
    have hne : e ≠ first.tail := fun h => he (by simp [h, tailMem])
    have hread : readLink code.val e = some value := by
      simpa only [fields, ite_eq_right hne] using hr
    rw [frame.1]
    exact bounds e value he ((frame.valid e).mp hv) hread

private theorem construct_inst (op : prog.InstOp) (arg runeStart runeLen : U32)
    (hlen : runeLen.val < 2 ^ 24) :
    ∃ i, prog.Inst.new op arg runeStart runeLen = .ok i ∧
      i.out = 0#u32 ∧ i.arg = arg ∧ i.op = op ∧ i.rune_start = runeStart :=
  ⟨_, inst_new_refines op arg runeStart runeLen hlen, rfl, rfl, rfl, rfl⟩

private theorem lookup_snoc (code : List prog.Inst) (i : prog.Inst) (n : Nat) :
    (code ++ [i])[n]? = if n = code.length then some i else code[n]? := by
  by_cases h : n = code.length
  · subst n
    simp
  · rw [ite_eq_right h]
    by_cases hlt : n < code.length
    · exact List.getElem?_append_left hlt
    · have h1 : (code ++ [i]).length ≤ n := by simp; omega
      have h2 : code.length ≤ n := by omega
      rw [List.getElem?_eq_none_iff.mpr h1, List.getElem?_eq_none_iff.mpr h2]

private theorem linkArg_false (e : U32) : linkArg e = false ↔ e.val % 2 = 0 := by
  simp [linkArg]

/-- Byte debits return an ordinary Rust error exactly when the budget is too small. -/
theorem charge_refines (budget bytes : Usize) :
    (if bytes.val ≤ budget.val then
      ∃ remaining, compile.charge budget bytes = .ok (.Ok remaining) ∧
        remaining.val = budget.val - bytes.val
    else compile.charge budget bytes = .ok (.Err ())) := by
  have hs := Usize.checked_sub_bv_spec budget bytes
  cases hsub : Usize.checked_sub budget bytes with
  | none =>
    simp only [hsub] at hs
    simp [compile.charge, hsub, lift, core.option.Option.ok_or, show ¬ bytes.val ≤ budget.val by omega]
  | some remaining =>
    simp only [hsub] at hs
    exact ite_eq_left hs.1 ▸ ⟨remaining, by simp [compile.charge, hsub, lift, core.option.Option.ok_or], hs.2.1⟩

/-- Refusal leaves the code and budget unchanged, even if the proposed instruction is invalid. -/
theorem emit_budget_refused (code : alloc.vec.Vec prog.Inst) (budget : Usize) (op : prog.InstOp)
    (arg runeStart runeLen minBytes : U32) (hbudget : budget.val < 16) :
    compile.emit code budget op arg runeStart runeLen minBytes =
      .ok (.Err (), code, budget) := by
  have hcharge := charge_refines budget (16#usize)
  rw [ite_eq_right (Nat.not_le.mpr (show budget.val < (16#usize).val from hbudget))] at hcharge
  simp [compile.emit, compile.INST_BYTES, hcharge, core.result.Result.Insts.CoreOpsTry.branch,
    core.result.Result.Insts.CoreOpsTry_traitFromResidualResult.from_residual]

/-- Successful emission adds exactly one instruction and creates one open Out slot.
All previous instructions are unchanged, and all closed jumps stay in bounds. -/
theorem emit_refines (code : alloc.vec.Vec prog.Inst) (budget : Usize) (op : prog.InstOp)
    (arg runeStart runeLen minBytes : U32) (other : List U32)
    (hbudget : 16 ≤ budget.val) (hfirst : 0 < code.val.length) (hcap : code.val.length < 2 ^ 31)
    (hlen : runeLen.val < 2 ^ 24) (hop : jumpField op false)
    (harg : op = .Alt → arg.val < code.val.length + 1) (bounds : BoundedJumps code.val other) :
    ∃ frag output remaining i,
      compile.emit code budget op arg runeStart runeLen minBytes = .ok (.Ok frag, output, remaining) ∧
      output.val = code.val ++ [i] ∧ i.op = op ∧ i.arg = arg ∧ i.out = 0#u32 ∧ i.rune_start = runeStart ∧
      remaining.val = budget.val - 16 ∧ frag.pc.val = code.val.length ∧ frag.pc.val < output.val.length ∧
      frag.head.val = 2 * frag.pc.val ∧ frag.min_bytes = minBytes ∧
      OpenList output.val frag.head frag.tail [frag.head] ∧ BoundedJumps output.val (frag.head :: other) := by
  obtain ⟨i, hnew, hiout, hiarg, hiop, histart⟩ := construct_inst op arg runeStart runeLen hlen
  obtain ⟨remaining, hcharge, hremaining⟩ :=
    ite_eq_left (show (16#usize).val ≤ budget.val from hbudget) ▸ charge_refines budget (16#usize)
  have hcast := UScalar.cast_inBounds_spec .U32 code.len (by scalar_tac)
  obtain ⟨pc, hpc, hpcv⟩ := success hcast
  have hp : pc.val = code.val.length := hpcv.trans (alloc.vec.Vec.len_val code)
  obtain ⟨output, hpush, hout⟩ := success (alloc.vec.Vec.push_spec code i (by scalar_tac))
  obtain ⟨head, hshift, hshiftv, _⟩ := success (U32.ShiftLeft_IScalar_spec pc (1#i32) (by decide) (by decide))
  have hhead : head.val = 2 * pc.val := by
    rw [hshiftv]
    have hsize : U32.size = 4294967296 := by simp [U32.size, U32.numBits]
    have hone : (1#i32).toNat = 1 := rfl
    rw [hsize, hone]
    rw [show pc.val <<< 1 = 2 * pc.val by rw [Nat.shiftLeft_eq]; omega]
    exact Nat.mod_eq_of_lt (by omega)
  have hindex : linkIndex head = code.val.length := by unfold linkIndex; omega
  have hslot : linkArg head = false := linkArg_false head |>.mpr (by omega)
  let frag : compile.Frag := ⟨pc, head, head, minBytes⟩
  refine ⟨frag, output, remaining, i, ?_, hout, hiop, hiarg, hiout, histart,
    hremaining, hp, ?_, hhead, rfl, ?_, ?_⟩
  · have hpc' : UScalar.cast .U32 code.len = pc := by simpa only [lift, Result.ok.injEq] using hpc
    simp only [frag, compile.emit, compile.INST_BYTES, hcharge, lift, bind_ok,
      core.result.Result.Insts.CoreOpsTry.branch, hpc', hnew, hpush, hshift]
  · simp [frag, hp, hout]
  · refine ⟨rfl, rfl, by simp, ?_⟩
    change ValidEntry output.val head ∧ readLink output.val head = some 0#u32 ∧ True
    rw [hout]
    refine ⟨⟨by omega, op, ?_, by simpa [hslot] using hop⟩, ?_, trivial⟩
    · simp [hindex, hiop]
    · simp [readLink, hindex, hslot, field, hiout]
  · intro e value hmem hvalid hread
    rw [hout] at hvalid hread ⊢
    simp only [List.mem_cons, not_or] at hmem
    by_cases he : linkIndex e = code.val.length
    · have hs : linkArg e = true := by
        cases ha : linkArg e with
        | true => rfl
        | false =>
          have hpar := (linkArg_false e).mp ha
          have heq : e = head := UScalar.eq_of_val_eq (by unfold linkIndex at he; omega)
          exact (hmem.1 heq).elim
      obtain ⟨_, o, hı, hj⟩ := hvalid
      have ho : op = o := by simpa [lookup_snoc, he, hiop] using hı
      have halt : op = .Alt := by
        subst o
        cases op <;> simp_all [jumpField]
      have hv : arg = value := by simpa [readLink, lookup_snoc, he, hs, field, hiarg] using hread
      simpa [← hv] using harg halt
    · have hv : ValidEntry code.val e := by simpa [ValidEntry, lookup_snoc, he] using hvalid
      have hr : readLink code.val e = some value := by simpa [readLink, lookup_snoc, he] using hread
      have hb := bounds e value hmem.2 hv hr
      simp; omega

/-- A fragment starts in the current program and owns a concrete chain of open slots. -/
def FragmentTargets (code : List prog.Inst) (frag : compile.Frag) (entries : List U32) : Prop :=
  frag.pc.val < code.length ∧ OpenList code frag.head frag.tail entries

private theorem follows_avoid {code : List prog.Inst} {entries : List U32}
    (h : Follows code 0#u32 entries) {e : U32} (hnew : code.length ≤ linkIndex e) : e ∉ entries := by
  intro he
  obtain ⟨i, hi⟩ := valid_lookup (follows_valid h he)
  have hlt := (List.getElem?_eq_some_iff.mp hi).choose
  omega

/-- The fail sentinel is absorbing for concatenation; no open slots are written. -/
theorem cat_fail_refines (code : Slice prog.Inst) (first second : compile.Frag)
    (h : first.pc = 0#u32 ∨ second.pc = 0#u32) (hne : 0 < code.val.length) :
    compile.cat code first second = .ok (compile.Frag.FAIL, code) ∧
      FragmentTargets code.val compile.Frag.FAIL [] := by
  constructor
  · rcases h with h | h
    · simp [compile.cat, h]
    · simp [compile.cat, h]
  · simpa [compile.Frag.FAIL, FragmentTargets, OpenList, Follows] using hne

private theorem saturating_add_val (a b : U32) :
    (core.num.U32.saturating_add a b).val = min U32.max (a.val + b.val) := by
  simp only [core.num.U32.saturating_add, UScalar.saturating_add, UScalar.val,
    UScalar.max_UScalarTy_U32_eq, BitVec.toNat_ofNat]
  exact Nat.mod_eq_of_lt (lt_of_le_of_lt (Nat.min_le_left ..) (by simp [U32.max, U32.numBits, UScalarTy.numBits]))

/-- Concatenation closes the first chain to the second entry pc without changing the second chain. -/
theorem cat_refines (code : Slice prog.Inst) (first second : compile.Frag) (xs ys other : List U32)
    (active : first.pc ≠ 0#u32 ∧ second.pc ≠ 0#u32)
    (hfirst : FragmentTargets code.val first xs) (hsecond : FragmentTargets code.val second ys)
    (disjoint : ∀ e ∈ xs, e ∉ ys) (bounds : BoundedJumps code.val (xs ++ ys ++ other)) :
    ∃ frag after, compile.cat code first second = .ok (frag, after) ∧
      frag.pc = first.pc ∧ frag.min_bytes.val = min U32.max (first.min_bytes.val + second.min_bytes.val) ∧
      FragmentTargets after.val frag ys ∧ CodeFrame code.val after.val ∧
      (∀ e, readLink after.val e = if e ∈ xs then some second.pc else readLink code.val e) ∧
      BoundedJumps after.val (ys ++ other) := by
  obtain ⟨after, hpatch, frame, fields, hb⟩ :=
    patch_refines code first.head first.tail second.pc xs (ys ++ other) hfirst.2 hsecond.1
      (by simpa only [List.append_assoc] using bounds)
  let frag := { second with pc := first.pc, min_bytes := core.num.U32.saturating_add first.min_bytes second.min_bytes }
  refine ⟨frag, after, ?_, rfl, saturating_add_val _ _, ?_, frame, fields, hb⟩
  · simp [compile.cat, active.1, active.2, hpatch, lift, frag]
  · refine ⟨by simpa [frag, frame.1] using hfirst.1, hsecond.2.1, hsecond.2.2.1, hsecond.2.2.2.1, ?_⟩
    apply follows_congr frame ?_ hsecond.2.2.2.2
    intro e he
    have hnot : e ∉ xs := fun hx => disjoint e hx he
    simp [fields, hnot]

private theorem open_snoc {code : List prog.Inst} {head tail : U32} {entries : List U32}
    (h : OpenList code head tail entries) (i : prog.Inst) :
    OpenList (code ++ [i]) head tail entries := by
  obtain ⟨hh, ht, hn, hf⟩ := h
  refine ⟨hh, ht, hn, ?_⟩
  clear hh ht hn
  induction entries with
  | nil => trivial
  | cons e rest ih =>
    have hn : linkIndex e ≠ code.length := fun he => follows_avoid hf (e := e) (by omega) (by simp)
    exact ⟨by simpa [ValidEntry, lookup_snoc, hn] using hf.1,
      by simpa [readLink, lookup_snoc, hn] using hf.2.1, ih hf.2.2⟩

private theorem bounded_snoc {code : List prog.Inst} {entries : List U32}
    (h : BoundedJumps code entries) (i : prog.Inst)
    (hout : i.out.val < code.length) (harg : i.arg.val < code.length) :
    BoundedJumps (code ++ [i]) entries := by
  intro e value hnot hv hr
  by_cases he : linkIndex e = code.length
  · cases ha : linkArg e
    · have heq : i.out = value := by simpa [readLink, lookup_snoc, he, ha, field] using hr
      simp [← heq]; omega
    · have heq : i.arg = value := by simpa [readLink, lookup_snoc, he, ha, field] using hr
      simp [← heq]; omega
  · have hv' : ValidEntry code e := by simpa [ValidEntry, lookup_snoc, he] using hv
    have hr' : readLink code e = some value := by simpa [readLink, lookup_snoc, he] using hr
    have hb := h e value hnot hv' hr'
    simp; omega

private theorem append_keeps_lookup (code : Slice prog.Inst) (first second result : compile.Frag)
    (after : Slice prog.Inst) (xs : List U32) (idx : Nat)
    (chain : OpenList code.val first.head first.tail xs)
    (hfresh : ∀ e ∈ xs, linkIndex e ≠ idx)
    (heval : compile.append code first second = .ok (result, after)) :
    after.val[idx]? = code.val[idx]? := by
  by_cases hfirst : first.head = 0#u32
  · simp only [compile.append, hfirst, ↓reduceIte, Result.ok.injEq] at heval
    have ha : code = after := congrArg Prod.snd heval
    rw [← ha]
  by_cases hsecond : second.head = 0#u32
  · simp [compile.append, hfirst, hsecond] at heval
    rw [← heval.2]
  have hxs : xs ≠ [] := fun h => hfirst (by simp [chain.1, h])
  have htail : first.tail ∈ xs := by
    rw [chain.2.1, List.getLastD_eq_getLast?, List.getLast?_eq_some_getLast hxs, Option.getD_some]
    exact List.getLast_mem hxs
  obtain ⟨i, hi⟩ := valid_lookup (follows_valid chain.2.2.2 htail)
  simp [compile.append, hfirst, hsecond, link_refines code first.tail i hi] at heval
  rw [← heval.2]
  simpa only [Slice.setAtNat, Slice.from_val] using
    List.getElem?_set_ne (l := code.val) (a := setField i (linkArg first.tail) second.head) (hfresh first.tail htail)

/-- A failed alternative is skipped even with no budget left. No instruction is added. -/
theorem alt_fail_refines (code : alloc.vec.Vec prog.Inst) (budget : Usize) (linear : Bool)
    (first second : compile.Frag) (h : first.pc = 0#u32 ∨ second.pc = 0#u32) :
    compile.alt code budget linear first second =
      .ok (.Ok (if first.pc = 0#u32 then second else first), code, budget, linear) := by
  rcases h with h | h
  · simp [compile.alt, h]
  · by_cases hf : first.pc = 0#u32 <;> simp [compile.alt, hf, h]

/-- Two live alternatives need one instruction. Refusal does not modify instructions or budget. -/
theorem alt_budget_refused (code : alloc.vec.Vec prog.Inst) (budget : Usize) (linear : Bool)
    (first second : compile.Frag) (active : first.pc ≠ 0#u32 ∧ second.pc ≠ 0#u32)
    (hbudget : budget.val < 16) :
    compile.alt code budget linear first second = .ok (.Err (), code, budget, false) := by
  simp [compile.alt, active.1, active.2, lift, emit_budget_refused _ _ _ _ _ _ _ hbudget,
    core.result.Result.Insts.CoreOpsTry.branch,
    core.result.Result.Insts.CoreOpsTry_traitFromResidualResult.from_residual]

/-- Alternation appends one Alt with the exact ordered input destinations and joins their open chains. -/
theorem alt_refines (code : alloc.vec.Vec prog.Inst) (budget : Usize) (linear : Bool)
    (first second : compile.Frag) (xs ys other : List U32)
    (active : first.pc ≠ 0#u32 ∧ second.pc ≠ 0#u32)
    (hfirst : FragmentTargets code.val first xs) (hsecond : FragmentTargets code.val second ys)
    (disjoint : ∀ e ∈ xs, e ∉ ys) (bounds : BoundedJumps code.val (xs ++ ys ++ other))
    (hbudget : 16 ≤ budget.val) (hcap : code.val.length < 2 ^ 31) :
    ∃ frag after remaining,
      compile.alt code budget linear first second = .ok (.Ok frag, after, remaining, false) ∧
      remaining.val = budget.val - 16 ∧ frag.pc.val = code.val.length ∧
      frag.min_bytes.val = min first.min_bytes.val second.min_bytes.val ∧
      after.val.length = code.val.length + 1 ∧
      after.val[frag.pc.val]?.map (fun i => (i.op, i.out, i.arg)) = some (.Alt, first.pc, second.pc) ∧
      FragmentTargets after.val frag (xs ++ ys) ∧ BoundedJumps after.val (xs ++ ys ++ other) ∧
      (∀ e, linkIndex e < code.val.length → readLink after.val e =
        if xs ≠ [] ∧ ys ≠ [] ∧ e = first.tail then some second.head else readLink code.val e) := by
  let minBytes := core.cmp.impls.OrdU32.min first.min_bytes second.min_bytes
  have hnonempty : 0 < code.val.length := Nat.zero_lt_of_lt hfirst.1
  obtain ⟨fresh, output, remaining, i, hemit, hout, hiop, _, _, _, hremaining, hpc,
    hpcBound, _, hmin, _, _⟩ :=
    emit_refines code budget .Alt 0#u32 0#u32 0#u32 minBytes (xs ++ ys ++ other) hbudget
      hnonempty hcap (by decide) trivial (fun _ => by simp) bounds
  let idx := UScalar.cast .Usize fresh.pc
  have hidx : idx.val = code.val.length := (U32.cast_Usize_val_eq fresh.pc).trans hpc
  obtain ⟨⟨old, back⟩, hindex, hold, hback⟩ :=
    success (alloc.vec.Vec.index_mut_usize_spec output idx (by simpa [hidx, ← hpc] using hpcBound))
  have hi : output.val[idx.val]? = some i := by simp [hout, hidx]
  have hold' : old = i := hold.trans (List.getElem?_eq_some_iff.mp hi).choose_spec
  let branch := { i with out := first.pc, arg := second.pc }
  let updated := (output.set idx branch).slice
  have hupdate : updated.val = code.val ++ [branch] := by
    change (output.set idx branch).val = _
    rw [alloc.vec.Vec.set_val_eq, hidx, hout, List.set_append_right _ _ (Nat.le_refl _)]
    simp
  have hx : OpenList updated.val first.head first.tail xs := hupdate ▸ open_snoc hfirst.2 branch
  have hy : OpenList updated.val second.head second.tail ys := hupdate ▸ open_snoc hsecond.2 branch
  have hb : BoundedJumps updated.val (xs ++ ys ++ other) :=
    hupdate ▸ bounded_snoc bounds branch hfirst.1 hsecond.1
  obtain ⟨links, after, happend, _, _, chain, frame, fields, hb'⟩ :=
    append_refines updated first second xs ys other hx hy disjoint hb
  let frag := { fresh with head := links.head, tail := links.tail }
  have hlen : after.val.length = code.val.length + 1 := by simp [frame.1, hupdate]
  refine ⟨frag, ⟨after⟩, remaining, ?_, hremaining, hpc, ?_, hlen, ?_, ?_, hb', ?_⟩
  · simp only [minBytes] at hemit
    simp only [idx] at hindex hback
    simp [compile.alt, active.1, active.2, lift, hemit, core.result.Result.Insts.CoreOpsTry.branch,
      hindex, hold', hback, prog.Inst.set_branches, alloc.vec.Vec.deref_mut]
    change (do
      let (links, after) ← compile.append updated first second
      Result.ok (core.result.Result.Ok { fresh with head := links.head, tail := links.tail },
        ({ slice := after } : alloc.vec.Vec prog.Inst), remaining, false)) = _
    simp only [happend, bind_tc_eq, bind_ok, frag]
  · simp [frag, hmin, minBytes]
  · have hlookup := append_keeps_lookup updated first second links after xs code.val.length hx
      (fun e hm he => follows_avoid hfirst.2.2.2.2 (le_of_eq he.symm) hm) happend
    change after.val[fresh.pc.val]?.map _ = _
    rw [hpc, hlookup, hupdate]
    simp [branch, hiop]
  · exact ⟨by change fresh.pc.val < after.val.length; rw [hpc, hlen]; omega, chain⟩
  · intro e he
    change readLink after.val e = _
    rw [fields]
    simp [readLink, hupdate, lookup_snoc, Nat.ne_of_lt he]

-- Both slots inhabit the same instruction: writing its Out must preserve its Arg.
private def witnessCode : Slice prog.Inst :=
  Slice.from [⟨0#u32, 0#u32, 0#u32, .Fail, Aeneas.Std.Array.make 3#usize [0#u8, 0#u8, 0#u8]⟩,
    ⟨0#u32, 0#u32, 0#u32, .Alt, Aeneas.Std.Array.make 3#usize [0#u8, 0#u8, 0#u8]⟩] (by scalar_tac)

private theorem witness_bound (e value : U32) (valid : ValidEntry witnessCode.val e)
    (read : readLink witnessCode.val e = some value) : value.val < witnessCode.val.length := by
  obtain ⟨i, hi⟩ := valid_lookup valid
  have hb := (List.getElem?_eq_some_iff.mp hi).choose
  have h : linkIndex e = 1 := by
    have h0 := valid.1
    change linkIndex e < 2 at hb
    omega
  have hv : value = 0#u32 := by
    cases ha : linkArg e <;> simpa [readLink, witnessCode, h, field, ha] using read.symm
  rw [hv]
  decide

example : ∃ middle after result,
    compile.append witnessCode ⟨1#u32, 2#u32, 2#u32, 0#u32⟩ ⟨1#u32, 3#u32, 3#u32, 0#u32⟩ =
      .ok (result, middle) ∧
    compile.patch middle result.head 1#u32 = .ok after ∧
    readLink middle.val 2#u32 = some 3#u32 ∧
    readLink after.val 2#u32 = some 1#u32 ∧ readLink after.val 3#u32 = some 1#u32 := by
  have h2 : OpenList witnessCode.val 2#u32 2#u32 [2#u32] := by
    refine ⟨rfl, rfl, by simp, ⟨by decide, .Alt, rfl, trivial⟩, ?_, trivial⟩
    rfl
  have h3 : OpenList witnessCode.val 3#u32 3#u32 [3#u32] := by
    refine ⟨rfl, rfl, by simp, ⟨by decide, .Alt, rfl, trivial⟩, ?_, trivial⟩
    rfl
  have hd : ∀ e ∈ [2#u32], e ∉ [3#u32] := by
    simp only [List.mem_singleton]
    rintro _ rfl
    decide
  obtain ⟨result, middle, happen, _, _, chain, frame, fields, bounds⟩ :=
    append_refines witnessCode ⟨1#u32, 2#u32, 2#u32, 0#u32⟩ ⟨1#u32, 3#u32, 3#u32, 0#u32⟩
      [2#u32] [3#u32] [] h2 h3 hd (fun e v _ => witness_bound e v)
  have hbound : (1#u32).val < middle.val.length := by rw [frame.1]; decide
  obtain ⟨after, hpatch, _, patched, _⟩ :=
    patch_refines middle result.head result.tail 1#u32 [2#u32, 3#u32] [] chain hbound bounds
  exact ⟨middle, after, result, happen, hpatch, by simpa using fields 2#u32,
    by simpa using patched 2#u32, by simpa using patched 3#u32⟩

#print axioms emit_budget_refused
#print axioms emit_refines

#print axioms patch_refines
#print axioms append_refines

-- Emit adjacent real operands, then exercise both compositions and the 15/16-byte boundary.
example : ∃ (code : alloc.vec.Vec prog.Inst) (first second joined : compile.Frag)
    (catCode : Slice prog.Inst) (choice : compile.Frag) (altCode : alloc.vec.Vec prog.Inst),
    compile.cat code.slice first second = .ok (joined, catCode) ∧
    readLink catCode.val 2#u32 = some 2#u32 ∧
    compile.alt code 15#usize true first second = .ok (.Err (), code, 15#usize, false) ∧
    compile.alt code 16#usize true first second = .ok (.Ok choice, altCode, 0#usize, false) ∧
    altCode.val[3]?.map (fun i => (i.op, i.out, i.arg)) = some (.Alt, 1#u32, 2#u32) := by
  let initial := alloc.vec.Vec.from
    [(⟨0#u32, 0#u32, 0#u32, .Fail, Aeneas.Std.Array.make 3#usize [0#u8, 0#u8, 0#u8]⟩ : prog.Inst)] (by scalar_tac)
  have hn : initial.val.length = 1 := by decide
  have hseed : BoundedJumps initial.val [] := by
    intro e _ _ hv _
    obtain ⟨_, hi⟩ := valid_lookup hv
    have hlt := (List.getElem?_eq_some_iff.mp hi).choose
    exact (hv.1 (by omega)).elim
  obtain ⟨first, mid, _, _, _, hmid, _, _, _, _, _, hp, _, hh, _, hfirst, hbounds⟩ :=
    emit_refines initial 48#usize .Rune1 97#u32 0#u32 0#u32 1#u32 []
      (by decide) (by rw [hn]; decide) (by rw [hn]; decide) (by decide) rfl (by simp) hseed
  have hmidLen : mid.val.length = 2 := by simp [hmid, hn]
  obtain ⟨second, code, _, i, _, hcode, _, _, _, _, _, hp', hpBound, hh', _, hsecond, hb⟩ :=
    emit_refines mid 32#usize .Rune1 98#u32 0#u32 0#u32 1#u32 [first.head]
      (by decide) (by rw [hmidLen]; decide) (by rw [hmidLen]; decide) (by decide) rfl (by simp) hbounds
  have hlen : code.val.length = 3 := by simp [hcode, hmidLen]
  have fpc : first.pc = 1#u32 := UScalar.eq_of_val_eq (by rw [hp, hn]; rfl)
  have spc : second.pc = 2#u32 := UScalar.eq_of_val_eq (by rw [hp', hmidLen]; rfl)
  have fhead : first.head = 2#u32 := UScalar.eq_of_val_eq (by rw [hh, hp, hn]; rfl)
  have shead : second.head = 4#u32 := UScalar.eq_of_val_eq (by rw [hh', hp', hmidLen]; rfl)
  have hx : FragmentTargets code.val first [first.head] :=
    ⟨by rw [hp, hn, hlen]; decide, hcode ▸ open_snoc hfirst i⟩
  have hy : FragmentTargets code.val second [second.head] := ⟨hpBound, hsecond⟩
  have active : first.pc ≠ 0#u32 ∧ second.pc ≠ 0#u32 := by rw [fpc, spc]; decide
  have hd : ∀ e ∈ [first.head], e ∉ [second.head] := by
    rw [fhead, shead]
    simp
  have hbound : BoundedJumps code.val ([first.head] ++ [second.head] ++ []) := by
    intro e v he
    apply hb e v
    simpa [or_comm] using he
  obtain ⟨joined, catCode, hcat, _, _, _, _, fields, _⟩ :=
    cat_refines code.slice first second [first.head] [second.head] [] active hx hy hd hbound
  obtain ⟨choice, altCode, remaining, halt, hbudget, hpc, _, _, hbranch, _, _, _⟩ :=
    alt_refines code 16#usize true first second [first.head] [second.head] [] active hx hy hd hbound
      (by decide) (by rw [hlen]; decide)
  have hzero : remaining = 0#usize := UScalar.eq_of_val_eq hbudget
  exact ⟨code, first, second, joined, catCode, choice, altCode, hcat, by simpa [fhead, spc] using fields 2#u32,
    alt_budget_refused _ _ _ _ _ active (by decide), by simpa only [hzero] using halt,
    by simpa only [hpc, hlen, fpc, spc] using hbranch⟩

#print axioms charge_refines
#print axioms cat_fail_refines
#print axioms cat_refines
#print axioms alt_fail_refines
#print axioms alt_budget_refused
#print axioms alt_refines

end GoRegexSpec.Aeneas.Compiler
