import GoRegexSpec.Aeneas.CompileRefinement
import GoRegexSpec.Aeneas.DecisionRefinement
import GoRegexSpec.Aeneas.InstRefinement
import GoRegexSpec.PikeVM

open Aeneas Aeneas.Std Aeneas.Std.Result Aeneas.Std.WP GoRegexMIR
open GoRegexSpec.Aeneas.Compiler
open private success from GoRegexSpec.Aeneas.InstRefinement
open Lean Elab Command in
local elab "open_pike_internals" : command => do
  let ns := Name.str (Name.num `_private.GoRegexSpec.PikeVM 0) "GoRegexSpec"
  modifyScope fun scope => { scope with openDecls := .simple ns [] :: scope.openDecls }

open_pike_internals

namespace GoRegexSpec.Aeneas

private abbrev Children := alloc.vec.Vec U32

private def emptyMask : syntax.Op → Option U8
  | .BeginLine => some 1#u8
  | .EndLine => some 2#u8
  | .BeginText => some 4#u8
  | .EndText => some 8#u8
  | .WordBoundary => some 16#u8
  | .NoWordBoundary => some 32#u8
  | _ => none

private theorem mask_shift (n : I32) (out : U8) (h0 : 0 ≤ n.val) (h8 : n.val < 8)
    (hval : ((1#u8).val <<< n.toNat) % U8.size = out.val) :
    (1#u8 <<< n) = .ok out := by
  obtain ⟨x, hx, hv, _⟩ := success (U8.ShiftLeft_IScalar_spec 1#u8 n h0 h8)
  rwa [UScalar.eq_of_val_eq (hv.trans hval)] at hx

private theorem empty_width_refines (op : syntax.Op) :
    syntax.Op.empty_width op = .ok (emptyMask op) := by
  cases op <;> first | rfl |
    simp only [syntax.Op.empty_width, emptyMask, syntax.EmptyOp.BEGIN_LINE, syntax.EmptyOp.END_LINE,
      syntax.EmptyOp.BEGIN_TEXT, syntax.EmptyOp.END_TEXT, syntax.EmptyOp.WORD_BOUNDARY,
      syntax.EmptyOp.NO_WORD_BOUNDARY]
    first
    | rw [mask_shift 0#i32 1#u8 (by decide) (by decide) (by simp [U8.size, U8.numBits, I32.toNat]), bind_ok]
    | rw [mask_shift 1#i32 2#u8 (by decide) (by decide) (by simp [U8.size, U8.numBits, I32.toNat]), bind_ok]
    | rw [mask_shift 2#i32 4#u8 (by decide) (by decide) (by simp [U8.size, U8.numBits, I32.toNat]), bind_ok]
    | rw [mask_shift 3#i32 8#u8 (by decide) (by decide) (by simp [U8.size, U8.numBits, I32.toNat]), bind_ok]
    | rw [mask_shift 4#i32 16#u8 (by decide) (by decide) (by simp [U8.size, U8.numBits, I32.toNat]), bind_ok]
    | rw [mask_shift 5#i32 32#u8 (by decide) (by decide) (by simp [U8.size, U8.numBits, I32.toNat]), bind_ok]

/-- Expected Thompson instruction for atomic AST operators, excluding the
constant-failure operator (which emits nothing) and arena-dependent operators. -/
def atomicInstruction : syntax.Op → Option (prog.InstOp × U32 × U32)
  | .EmptyMatch => some (.Nop, 0#u32, 0#u32)
  | .AnyCharNotNL => some (.RuneAnyNotNL, 0#u32, 1#u32)
  | .AnyChar => some (.RuneAny, 0#u32, 1#u32)
  | .BeginLine => some (.EmptyWidth, 1#u32, 0#u32)
  | .EndLine => some (.EmptyWidth, 2#u32, 0#u32)
  | .BeginText => some (.EmptyWidth, 4#u32, 0#u32)
  | .EndText => some (.EmptyWidth, 8#u32, 0#u32)
  | .WordBoundary => some (.EmptyWidth, 16#u32, 0#u32)
  | .NoWordBoundary => some (.EmptyWidth, 32#u32, 0#u32)
  | _ => none

/-- The executable lowering entry emits exactly the specified instruction for an
atomic operator. Its only unpatched target is the new instruction's Out slot. -/
theorem lower_kernel_atomic_refines (nodes : Slice syntax.Node) (children runes : Slice U32)
    (classes : Slice compile.ClassShape) (root : U32) (node : syntax.Node)
    (code : alloc.vec.Vec prog.Inst) (classIds classStarts : alloc.vec.Vec U32)
    (budget : Usize) (linear goShape : Bool) (op : prog.InstOp) (arg minBytes : U32)
    (other : List U32) (lookup : nodes.val[root.val]? = some node)
    (atomic : atomicInstruction node.op = some (op, arg, minBytes))
    (room : 16 ≤ budget.val) (nonempty : 0 < code.val.length) (cap : code.val.length < 2 ^ 31)
    (goCap : goShape = true → code.val.length + 2 < 1000) (bounds : BoundedJumps code.val other) :
    ∃ frag output remaining inst,
      compile.lower_kernel nodes children runes classes root code classIds classStarts budget linear goShape =
        .ok (.Ok frag, output, classIds, classStarts, remaining, linear) ∧
      output.val = code.val ++ [inst] ∧ inst.op = op ∧ inst.arg = arg ∧ inst.out = 0#u32 ∧
      inst.rune_start = 0#u32 ∧ remaining.val = budget.val - 16 ∧ frag.pc.val = code.val.length ∧
      frag.head.val = 2 * frag.pc.val ∧ frag.min_bytes = minBytes ∧
      FragmentTargets output.val frag [frag.head] ∧ BoundedJumps output.val (frag.head :: other) := by
  have opcode : op = .Nop ∨ op = .RuneAnyNotNL ∨ op = .RuneAny ∨ op = .EmptyWidth := by
    cases h : node.op <;> simp_all [atomicInstruction]
  obtain ⟨frag, output, remaining, inst, hem, hout, hiop, hiarg, hiout, histart, hremaining, hpc, hbound,
    hhead, hmin, hopen, hb⟩ :=
    emit_refines code budget op arg 0#u32 0#u32 minBytes other room nonempty cap (by decide)
      (by rcases opcode with h | h | h | h <;> subst op <;> exact rfl)
      (by rcases opcode with h | h | h | h <;> subst op <;> intro h <;> contradiction) bounds
  refine ⟨frag, output, remaining, inst, ?_, hout, hiop, hiarg, hiout, histart, hremaining,
    hpc, hhead, hmin, ⟨hbound, hopen⟩, hb⟩
  have hcast : root.val ≤ UScalar.max .Usize := by scalar_tac
  obtain ⟨ix, hix, hixv⟩ := success (UScalar.cast_inBounds_spec .Usize root hcast)
  have hidx : Slice.index_usize nodes ix = .ok node := by
    simp [Slice.index_usize, hixv, lookup]
  have hem' : compile.emit_lower code budget goShape op arg 0#u32 0#u32 minBytes =
      .ok (.Ok frag, output, remaining) := by
    cases goShape
    · simpa [compile.emit_lower] using hem
    · obtain ⟨n, hn, hnv⟩ := success (Usize.add_spec (x := code.len) (y := 2#usize) (by scalar_tac))
      have hlt : ¬ 1000 ≤ n.val := by
        have h := goCap rfl
        simp at hnv
        omega
      simpa [compile.emit_lower, compile.ONE_PASS_INST_LIMIT, hn, hlt, UScalar.le_equiv] using hem
  have hix' : UScalar.cast .Usize root = ix := by simpa only [lift, Result.ok.injEq] using hix
  have henter : compile.lower_enter nodes children runes classes root code classIds classStarts budget
      (alloc.vec.Vec.new compile.LowerFrame) goShape =
      .ok (.Ok (.Resume frag), output, classIds, classStarts, remaining, alloc.vec.Vec.new compile.LowerFrame) := by
    cases hop : node.op <;> simp only [hop, atomicInstruction, reduceCtorEq, Option.some.injEq,
      Prod.mk.injEq] at atomic
    all_goals
      rcases atomic with ⟨rfl, rfl, rfl⟩
      simp [compile.lower_enter, hix', hidx, hop, lift, empty_width_refines, emptyMask,
        dot_opcode_refines, core.result.Result.Insts.CoreOpsTry.branch, hem',
        show core.convert.num.FromU32U8.from 1#u8 = 1#u32 by rfl,
        show core.convert.num.FromU32U8.from 2#u8 = 2#u32 by rfl,
        show core.convert.num.FromU32U8.from 4#u8 = 4#u32 by rfl,
        show core.convert.num.FromU32U8.from 8#u8 = 8#u32 by rfl,
        show core.convert.num.FromU32U8.from 16#u8 = 16#u32 by rfl,
        show core.convert.num.FromU32U8.from 32#u8 = 32#u32 by rfl]
  simp only [compile.lower_kernel, henter, bind_ok]
  change compile.lower_kernel_loop nodes children runes classes output classIds classStarts remaining
    linear goShape (alloc.vec.Vec.new compile.LowerFrame) (.Ok (.Resume frag)) = _
  rw [compile.lower_kernel_loop, loop.eq_def]
  simp [compile.lower_kernel_loop.body, alloc.vec.Vec.is_empty, compile.finish_lower,
    core.result.Result.Insts.CoreOpsTry.branch]

/-- Constant failure preserves the code, class state, and budget, returning the
reserved Fail instruction with no open patch slots. -/
theorem lower_kernel_no_match_refines (nodes : Slice syntax.Node) (children runes : Slice U32)
    (classes : Slice compile.ClassShape) (root : U32) (node : syntax.Node)
    (code : alloc.vec.Vec prog.Inst) (classIds classStarts : alloc.vec.Vec U32)
    (budget : Usize) (linear goShape : Bool)
    (lookup : nodes.val[root.val]? = some node) (hop : node.op = .NoMatch)
    (nonempty : 0 < code.val.length) :
    compile.lower_kernel nodes children runes classes root code classIds classStarts budget linear goShape =
      .ok (.Ok compile.Frag.FAIL, code, classIds, classStarts, budget, linear) ∧
    FragmentTargets code.val compile.Frag.FAIL [] := by
  have hcast : root.val ≤ UScalar.max .Usize := by scalar_tac
  obtain ⟨ix, hix, hixv⟩ := success (UScalar.cast_inBounds_spec .Usize root hcast)
  have hidx : Slice.index_usize nodes ix = .ok node := by simp [Slice.index_usize, hixv, lookup]
  have hix' : UScalar.cast .Usize root = ix := by simpa only [lift, Result.ok.injEq] using hix
  constructor
  · rw [compile.lower_kernel]
    have henter : compile.lower_enter nodes children runes classes root code classIds classStarts budget
        (alloc.vec.Vec.new compile.LowerFrame) goShape =
        .ok (.Ok (.Resume compile.Frag.FAIL), code, classIds, classStarts, budget,
          alloc.vec.Vec.new compile.LowerFrame) := by
      simp [compile.lower_enter, hix', hidx, hop, lift]
    simp only [henter, bind_ok]
    change compile.lower_kernel_loop nodes children runes classes code classIds classStarts budget
      linear goShape (alloc.vec.Vec.new compile.LowerFrame) (.Ok (.Resume compile.Frag.FAIL)) = _
    rw [compile.lower_kernel_loop, loop.eq_def]
    simp [compile.lower_kernel_loop.body, alloc.vec.Vec.is_empty, compile.finish_lower,
      core.result.Result.Insts.CoreOpsTry.branch]
  · simpa [compile.Frag.FAIL, FragmentTargets, OpenList, Follows] using nonempty

/-- Once the new Out slot is patched to an existing instruction, the atomic root
has a valid entry and every jump in the resulting program is in bounds. -/
theorem lower_kernel_atomic_valid_targets (nodes : Slice syntax.Node) (children runes : Slice U32)
    (classes : Slice compile.ClassShape) (root : U32) (node : syntax.Node)
    (code : alloc.vec.Vec prog.Inst) (classIds classStarts : alloc.vec.Vec U32)
    (budget : Usize) (linear goShape : Bool) (op : prog.InstOp) (arg minBytes target : U32)
    (lookup : nodes.val[root.val]? = some node) (atomic : atomicInstruction node.op = some (op, arg, minBytes))
    (room : 16 ≤ budget.val) (targetInCode : target.val < code.val.length) (cap : code.val.length < 2 ^ 31)
    (goCap : goShape = true → code.val.length + 2 < 1000) (bounds : BoundedJumps code.val []) :
    ∃ frag lowered remaining after,
      compile.lower_kernel nodes children runes classes root code classIds classStarts budget linear goShape =
        .ok (.Ok frag, lowered, classIds, classStarts, remaining, linear) ∧
      compile.patch lowered.slice frag.head target = .ok after ∧
      frag.pc.val < after.val.length ∧ BoundedJumps after.val [] := by
  obtain ⟨frag, lowered, remaining, inst, hrun, hcode, _, _, _, _, _, _, _, _, hfrag, hb⟩ :=
    lower_kernel_atomic_refines nodes children runes classes root node code classIds classStarts budget linear
      goShape op arg minBytes [] lookup atomic room (by omega) cap goCap bounds
  have htarget : target.val < lowered.slice.val.length := by
    change target.val < lowered.val.length
    simp [hcode]
    omega
  obtain ⟨after, hpatch, frame, _, hb'⟩ :=
    patch_refines lowered.slice frag.head frag.tail target [frag.head] [] hfrag.2 htarget hb
  have hentry : frag.pc.val < lowered.slice.val.length := hfrag.1
  exact ⟨frag, lowered, remaining, after, hrun, hpatch, by simpa only [frame.1] using hentry, hb'⟩

private def nodeMask (nodes : Slice syntax.Node) (id : U32) : Option U8 :=
  nodes.val[id.val]?.bind (fun n => emptyMask n.op)

/-- Keep the first node in each run of equal empty-width assertions. Every other
node (including a capture or a consuming instruction) is retained and resets the run. -/
def coalesced (nodes : Slice syntax.Node) (previous : Option U8) : List U32 → List U32
  | [] => []
  | id :: rest =>
    let current := nodeMask nodes id
    if previous.isSome && previous == current then coalesced nodes current rest
    else id :: coalesced nodes current rest

private theorem vec_index_ok (v : Children) (i : Usize) (x : U32)
    (lookup : v.val[i.val]? = some x) :
    alloc.vec.Vec.index (core.slice.index.SliceIndexUsizeSlice U32) v i = .ok x := by
  rw [alloc.vec.Vec.index_slice_index]
  simp [alloc.vec.Vec.index_usize, lookup]

private theorem read_head (pre : List U32) (x : U32) (post : List U32)
    (v : Children) (i : Usize) (data : v.val = pre ++ x :: post) (index : i.val = pre.length) :
    alloc.vec.Vec.index (core.slice.index.SliceIndexUsizeSlice U32) v i = .ok x := by
  apply vec_index_ok
  simp [data, index]

private theorem copy_prefix_refines (segment : List U32) (pre post : List U32)
    (out : Children) (stop index : Usize)
    (hindex : index.val = pre.length) (hstop : stop.val = pre.length + segment.length)
    (data : out.val = pre ++ segment ++ post)
    (room : out.val.length + segment.length ≤ Usize.max) :
    syntax.coalesce_concat_loop0_loop0 out stop index ⦃ res => res.val = out.val ++ segment ⦄ := by
  induction segment generalizing pre post out index with
  | nil =>
    have h : ¬ index < stop := by rw [UScalar.lt_equiv, hindex, hstop]; simp
    rw [syntax.coalesce_concat_loop0_loop0, loop.eq_def]
    simp [syntax.coalesce_concat_loop0_loop0.body, h, spec_ok]
  | cons x rest ih =>
    have h : index < stop := by rw [UScalar.lt_equiv, hindex, hstop]; simp
    have hp : out.val.length < Usize.max := by simp at room; omega
    have hi : index.val + (1#usize).val ≤ Usize.max := by
      have hbound : stop.val ≤ Usize.max := by scalar_tac
      simp at hstop ⊢
      omega
    have hread := read_head pre x (rest ++ post) out index (by simpa using data) hindex
    obtain ⟨out', hpush, hout⟩ := success (alloc.vec.Vec.push_spec out x hp)
    obtain ⟨i', hadd, hi'⟩ := success (Usize.add_spec hi)
    have step : syntax.coalesce_concat_loop0_loop0.body stop out index = .ok (.cont (out', i')) := by
      simp [syntax.coalesce_concat_loop0_loop0.body, h, hread, hpush, hadd]
    rw [syntax.coalesce_concat_loop0_loop0, loop.eq_def]
    simp only [step, bind_ok]
    have ht := ih (pre ++ [x]) (post ++ [x]) out' i'
      (by simp [hi', hindex]) (by simp at hstop ⊢; omega)
      (by simp [hout, data, List.append_assoc]) (by simp [hout] at room ⊢; omega)
    simp only [syntax.coalesce_concat_loop0_loop0] at ht
    apply spec_mono ht
    intro res hr
    simpa [hout, List.append_assoc] using hr

private theorem loop_refines (nodes : Slice syntax.Node) (rest before scanned after : List U32)
    (source stop index : Usize) (previous : Option U8) (out : Children) (copied : Bool)
    (kept : List U32)
    (hsource : source.val = before.length) (hindex : index.val = before.length + scanned.length)
    (hstop : stop.val = index.val + rest.length)
    (data : out.val = before ++ scanned ++ rest ++ after ++ (if copied then kept else []))
    (notCopied : copied = false → kept = scanned)
    (valid : ∀ id ∈ rest, id.val < nodes.val.length)
    (room : before.length + scanned.length + rest.length + after.length + kept.length + rest.length ≤ Usize.max) :
    syntax.coalesce_concat_loop0 nodes out source stop index previous copied ⦃ res =>
      (res.2 = false → (kept ++ coalesced nodes previous rest) = scanned ++ rest) ∧
      res.1.val = before ++ scanned ++ rest ++ after ++
        (if res.2 then kept ++ coalesced nodes previous rest else []) ⦄ := by
  induction rest generalizing scanned index previous out copied kept with
  | nil =>
    have h : ¬ index < stop := by rw [UScalar.lt_equiv, hstop]; simp
    rw [syntax.coalesce_concat_loop0, loop.eq_def]
    simpa [syntax.coalesce_concat_loop0.body, h, spec_ok, coalesced, data] using notCopied
  | cons id rest ih =>
    have h : index < stop := by rw [UScalar.lt_equiv, hstop]; simp
    have hread := read_head (before ++ scanned) id
      (rest ++ after ++ (if copied then kept else [])) out index
      (by simp [data, List.append_assoc]) (by simpa using hindex)
    have hid := valid id (by simp)
    have hcast : id.val ≤ UScalar.max .Usize := by scalar_tac
    obtain ⟨nodeIndex, hi, hival⟩ := success (UScalar.cast_inBounds_spec .Usize id hcast)
    have hnode := Slice.index_usize_spec nodes nodeIndex (by simpa [Slice.length, hival] using hid)
    obtain ⟨node, hn, hnval⟩ := success hnode
    have hm : nodeMask nodes id = emptyMask node.op := by
      have hb : nodeIndex.val < nodes.val.length := by omega
      simp [nodeMask, ← hival, List.getElem?_eq_getElem hb, hnval]
    let current := nodeMask nodes id
    let skip := previous.isSome && previous == current
    let kept' := if skip then kept else kept ++ [id]
    let copied' := copied || skip
    have hinc : index.val + (1#usize).val ≤ Usize.max := by
      have hbound : stop.val ≤ Usize.max := by scalar_tac
      simp at hstop ⊢
      omega
    obtain ⟨index', hplus, hindex'⟩ := success (Usize.add_spec hinc)
    have next (out' : Children)
        (hout : out'.val = before ++ scanned ++ id :: rest ++ after ++ (if copied' then kept' else [])) :
        syntax.coalesce_concat_loop0 nodes out' source stop index' current copied' ⦃ res =>
          (res.2 = false → (kept ++ coalesced nodes previous (id :: rest)) = scanned ++ id :: rest) ∧
          res.1.val = before ++ scanned ++ id :: rest ++ after ++
            (if res.2 then kept ++ coalesced nodes previous (id :: rest) else []) ⦄ := by
      have hnot : copied' = false → kept' = scanned ++ [id] := by
        simp only [copied', Bool.or_eq_false_iff, kept']
        rintro ⟨hc, hs⟩
        simp [hs, notCopied hc]
      have hroom : before.length + (scanned ++ [id]).length + rest.length + after.length +
          kept'.length + rest.length ≤ Usize.max := by
        simp only [kept']
        split <;> simp at room ⊢ <;> omega
      have hn := ih (scanned ++ [id]) index' current out' copied' kept'
        (by simp [hindex', hindex]; omega) (by simp at hstop; simp [hindex']; omega)
        (by simpa [List.append_assoc] using hout) hnot (fun y hy => valid y (by simp [hy])) hroom
      apply spec_mono hn
      intro res hr
      have he : kept' ++ coalesced nodes current rest = kept ++ coalesced nodes previous (id :: rest) := by
        simp only [kept', skip, current, coalesced]
        split <;> simp
      simpa [he, List.append_assoc] using hr
    have hmask : syntax.Op.empty_width node.op = .ok current := by
      rw [empty_width_refines]
      exact congrArg Result.ok hm.symm
    have update : ∃ out',
        (if skip then
          if copied then .ok out else syntax.coalesce_concat_loop0_loop0 out index source
        else if copied then alloc.vec.Vec.push out id else .ok out) = .ok out' ∧
        out'.val = before ++ scanned ++ id :: rest ++ after ++ (if copied' then kept' else []) := by
      by_cases hs : skip = true <;> cases hc : copied
      · have hdata : out.val = before ++ scanned ++ (id :: rest ++ after) := by
          simp [data, hc, List.append_assoc]
        have hp : out.val.length + scanned.length ≤ Usize.max := by
          simp [data, hc, notCopied hc] at room ⊢; omega
        obtain ⟨out', hcopy, hout⟩ := success
          (copy_prefix_refines scanned before (id :: rest ++ after) out index source hsource hindex hdata hp)
        exact ⟨out', by simp [hs, hcopy], by
          simp [hout, data, copied', kept', hs, hc, notCopied hc, List.append_assoc]⟩
      · exact ⟨out, by simp [hs], by simpa [copied', kept', hs, hc] using data⟩
      · exact ⟨out, by simp [hs], by simpa [copied', kept', hs, hc] using data⟩
      · have hp : out.val.length < Usize.max := by simp [data, hc] at room ⊢; omega
        obtain ⟨out', hpush, hout⟩ := success (alloc.vec.Vec.push_spec out id hp)
        exact ⟨out', by simp [hs, hpush], by
          simp [hout, data, copied', kept', hs, hc, List.append_assoc]⟩
    obtain ⟨out', hupdate, hout⟩ := update
    have step : syntax.coalesce_concat_loop0.body nodes source stop out index previous copied =
        .ok (.cont (out', index', current, copied')) := by
      simp only [syntax.coalesce_concat_loop0.body, h, ite_true, hread, bind_ok, hi, hn, hmask,
        coalesce_empty_width_refines]
      change (if skip then _ else _) = _
      cases hs : skip <;> cases hc : copied <;>
        simp_all [copied', -List.append_assoc]
    rw [syntax.coalesce_concat_loop0, loop.eq_def]
    simp only [step, bind_ok]
    exact next out' hout

/-- Exact arena behavior: the old arena is unchanged or extended with exactly the
retained node IDs, and the returned span selects precisely those IDs. -/
theorem coalesce_concat_refines (nodes : Slice syntax.Node) (children : Children) (span : syntax.PoolSpan)
    (before source after : List U32) (data : children.val = before ++ source ++ after)
    (start : span.start.val = before.length) (len : span.len.val = source.length)
    (valid : ∀ id ∈ source, id.val < nodes.val.length)
    (room : children.val.length + source.length ≤ U32.max) :
    syntax.coalesce_concat nodes children span ⦃ result =>
      let retained := coalesced nodes none source
      (result.2.val.drop result.1.start.val).take result.1.len.val = retained ∧
      (result.2.val = children.val ∧ result.1 = span ∨
        result.2.val = children.val ++ retained ∧ result.1.start.val = children.val.length ∧
          result.1.len.val = retained.length) ⦄ := by
  have hspan : span.start.val + span.len.val ≤ U32.max := by
    simp [data, start, len] at room ⊢
    omega
  have hroom : children.val.length + source.length ≤ Usize.max := by scalar_tac
  have hstart : span.start.val ≤ UScalar.max .Usize := by scalar_tac
  unfold syntax.coalesce_concat
  apply spec_bind (UScalar.cast_inBounds_spec .Usize span.start hstart)
  intro src hsrc
  apply spec_bind (U32.add_spec hspan)
  intro last hlast
  have hlastBound : last.val ≤ UScalar.max .Usize := by scalar_tac
  apply spec_bind (UScalar.cast_inBounds_spec .Usize last hlastBound)
  intro stop hstop
  have hs := loop_refines nodes source before [] after src stop src none children false []
    (by omega) (by simp; omega) (by omega) (by simpa using data) (by simp) valid (by simp [data] at hroom ⊢; omega)
  obtain ⟨⟨out, copied⟩, hres, hunchanged, hdata⟩ := success hs
  rw [hres, bind_ok]
  have hret (prev : Option U8) (xs : List U32) : (coalesced nodes prev xs).length ≤ xs.length := by
    induction xs generalizing prev with
    | nil => simp [coalesced]
    | cons x xs ih =>
      simp only [coalesced]
      split <;> simp <;> specialize ih (nodeMask nodes x) <;> omega
  have hMax : core.num.U32.MAX.val = U32.max := by rw [U32.max_eq]; decide +kernel
  apply spec_bind (UScalar.cast_inBounds_spec .Usize core.num.U32.MAX (by rw [hMax]; scalar_tac))
  intro cap hcap
  have hcap' : cap.val = U32.max := hcap.trans hMax
  cases copied
  · have hout : out.val = children.val := by simpa [data] using hdata
    have he : coalesced nodes none source = source := by simpa using hunchanged rfl
    simp [massert, spec_ok, hout, data, start, len, he]
  · have hout : out.val = children.val ++ coalesced nodes none source := by simpa [data] using hdata
    have hbound : alloc.vec.Vec.len out ≤ cap := by
      rw [UScalar.le_equiv]
      change out.val.length ≤ cap.val
      rw [hcap', hout, List.length_append]
      have := hret none source
      omega
    simp [massert, hbound]
    have hb : (alloc.vec.Vec.len children).val ≤ UScalar.max .U32 := by simp; omega
    apply spec_bind (UScalar.cast_inBounds_spec .U32 (alloc.vec.Vec.len children) hb)
    intro outStart hOutStart
    have hsub : alloc.vec.Vec.len children ≤ alloc.vec.Vec.len out := by
      rw [UScalar.le_equiv]
      simp [hout]
    apply spec_bind (Usize.sub_spec hsub)
    intro size hsize
    have hsize' : size.val = (coalesced nodes none source).length := by simpa [hout] using hsize.1
    have hcast : size.val ≤ UScalar.max .U32 := by
      simp only [hsize', UScalar.max_U32_eq, U32.max_eq] at room ⊢
      have := hret none source
      omega
    apply spec_bind (UScalar.cast_inBounds_spec .U32 size hcast)
    intro n hn
    simp [hout, hOutStart, hn, hsize', spec_ok]

/-- Skip the second PC without renumbering the rest of the graph. The second
instruction, now unreachable, keeps its slot so the search budgets are equal. -/
def bypassAssertion (p : Program) (first : Nat) (kind : EmptyWidth) (next : Nat) : Program :=
  { p with code := p.code.set! first (.emptyWidth kind next) }

private def Avoids (pc : Nat) (threads : List Thread) : Prop :=
  ∀ t ∈ threads, (Thread.pc t) ≠ pc

private theorem avoids_cons {pc : Nat} {t : Thread} {ts : List Thread} :
    Avoids pc (t :: ts) ↔ (Thread.pc t) ≠ pc ∧ Avoids pc ts := by
  simp [Avoids]

private def fresh (seen : Array Bool) : Nat := seen.countP (! ·)

private theorem fresh_set (seen : Array Bool) (pc : Nat) (hp : pc < seen.size)
    (h : seen[pc]? ≠ some true) : fresh (seen.set! pc true) + 1 = fresh seen := by
  have hb : seen[pc] = false := by
    rw [Array.getElem?_eq_getElem hp] at h
    cases hb : seen[pc] <;> simp_all
  have hpos : 0 < fresh seen := by
    apply Array.countP_pos_iff.mpr
    exact ⟨false, Array.mem_iff_getElem.mpr ⟨pc, hp, hb⟩, rfl⟩
  unfold fresh at *
  rw [Array.set!_eq_setIfInBounds, Array.setIfInBounds_def, dite_eq_left hp, Array.countP_set hp, hb]
  simp only [Bool.not_false, Bool.not_true, ite_true, Bool.false_eq_true, ite_false, Nat.add_zero]
  omega

private theorem advance_bypass (p : Program) (a b c : Nat) (w : EmptyWidth)
    (ha : p.code[a]? = some (.emptyWidth w b)) (hb : p.code[b]? = some (.emptyWidth w c))
    (hab : a ≠ b) (edges : ∀ pc i, pc ≠ a → p.code[pc]? = some i → b ∉ i.targets)
    (here : Cursor) (fuel fuel' : Nat) (pending : List Thread) (seen seen' : Array Bool)
    (revNext : List Thread) (steps steps' : Nat)
    (hs : seen.size = p.size) (hs' : seen'.size = p.size)
    (agree : ∀ pc, pc ≠ b → seen[pc]? = seen'[pc]?)
    (seenB : seen[b]? = some true → seen[a]? = some true)
    (hp : Avoids b pending) (hn : Avoids b revNext)
    (hf : pending.length + 2 * fresh seen ≤ fuel) (hf' : pending.length + 2 * fresh seen' ≤ fuel')
    (hl : revNext.length + fresh seen ≤ p.size) :
    let old := PositionReport.result (advance p here fuel pending seen revNext steps)
    let new := PositionReport.result (advance (bypassAssertion p a w c) here fuel' pending seen' revNext steps')
    old = new ∧ ∀ m next, old = .ok (m, next) → next.length ≤ p.size ∧ Avoids b next := by
  have ha' := (Array.getElem?_eq_some_iff.mp ha).1
  have hb' := (Array.getElem?_eq_some_iff.mp hb).1
  have hcb : c ≠ b := fun h => edges b (.emptyWidth w c) (Ne.symm hab) hb (by simp [Inst.targets, h])
  induction fuel using Nat.strongRecOn generalizing fuel' pending seen seen' revNext steps steps'
  rename_i total ih
  cases total with
  | zero =>
    cases pending with
    | nil => simpa [advance.eq_1, Avoids] using And.intro (show revNext.length ≤ p.size by omega) hn
    | cons t ts => simp at hf
  | succ fuel =>
    cases pending with
    | nil => simpa [advance.eq_1, Avoids] using And.intro (show revNext.length ≤ p.size by omega) hn
    | cons t ts =>
      obtain ⟨htb, hts⟩ := avoids_cons.mp hp
      cases fuel' with
      | zero => simp at hf'
      | succ fuel' =>
        simp only [List.length_cons] at hf hf'
        simp only [advance.eq_3, beq_iff_eq, ← agree _ htb]
        by_cases visited : seen[(Thread.pc t)]? = some true
        · simp only [visited, ite_true]
          exact ih fuel (by omega) fuel' ts seen seen' revNext (steps + 1) (steps' + 1) hs hs' agree seenB hts hn
            (by omega) (by omega) hl
        · simp only [visited, ite_false]
          let s := seen.set! (Thread.pc t) true
          let s' := seen'.set! (Thread.pc t) true
          by_cases hpa : (Thread.pc t) = a
          · have hvb : seen[b]? ≠ some true := fun h => visited (hpa ▸ seenB h)
            have hsb : s[b]? ≠ some true := by simpa [s, htb] using hvb
            have hd := fresh_set seen (Thread.pc t) (by simpa [hpa, hs, Program.size] using ha') visited
            have hd' := fresh_set seen' (Thread.pc t) (by simpa [hpa, hs', Program.size] using ha')
              (by rwa [← agree _ htb])
            change fresh s + 1 = fresh seen at hd
            change fresh s' + 1 = fresh seen' at hd'
            have hd2 := fresh_set s b (by simpa [s, hs, Program.size] using hb') hsb
            have qfirst : (bypassAssertion p a w c).code[(Thread.pc t)]? = some (.emptyWidth w c) := by
              simp [bypassAssertion, hpa, ha']
            have agr (k : Nat) (hkb : k ≠ b) : s[k]? = s'[k]? := by
              simp [s, s', Array.getElem?_setIfInBounds, agree k hkb, hs, hs']
            rw [show p.code[(Thread.pc t)]? = some (.emptyWidth w b) by rw [hpa, ha], qfirst]
            cases htest : assertion w here
            · simp only [htest, Bool.false_eq_true, ite_false]
              exact ih fuel (by omega) fuel' ts s s' revNext (steps + 1) (steps' + 1)
                (by simpa [s] using hs) (by simpa [s'] using hs') agr
                (fun _ => by simp [s, hpa, hs, Program.size, ha']) hts hn (by omega) (by omega) (by omega)
            · simp only [htest, ite_true]
              cases fuel with
              | zero => omega
              | succ fuel =>
                simp only [advance.eq_3, beq_iff_eq]
                have hsb' : (seen.set! (Thread.pc t) true)[b]? ≠ some true := hsb
                simp only [hsb', ite_false, hb, htest, ite_true]
                exact (ih fuel (by omega) fuel' (Thread.mk c (Thread.startByte t) (Thread.slots t) :: ts) (s.set! b true) s' revNext
                  (steps + 1 + 1) (steps' + 1) (by simpa [s] using hs) (by simpa [s'] using hs')
                  (fun k hk => by simpa [Ne.symm hk] using agr k hk)
                  (fun _ => by simp [s, hpa, hs, Program.size, ha', Ne.symm hab])
                  (avoids_cons.mpr ⟨hcb, hts⟩) hn (by simp only [List.length_cons]; omega)
                  (by simp only [List.length_cons]; omega) (by omega))
          · have other : (bypassAssertion p a w c).code[(Thread.pc t)]? = p.code[(Thread.pc t)]? := by
              simp [bypassAssertion, Ne.symm hpa]
            rw [other]
            cases hc : p.code[(Thread.pc t)]? with
            | none => simp
            | some i =>
              have hpc := (Array.getElem?_eq_some_iff.mp hc).1
              have hd := fresh_set seen (Thread.pc t) (by simpa [hs, Program.size] using hpc) visited
              have hd' := fresh_set seen' (Thread.pc t) (by simpa [hs', Program.size] using hpc)
                (by rwa [← agree _ htb])
              change fresh s + 1 = fresh seen at hd
              change fresh s' + 1 = fresh seen' at hd'
              have htargets := edges _ _ hpa hc
              have cont (pending rev : List Thread) (pavoid : Avoids b pending) (ravoid : Avoids b rev)
                  (np : pending.length ≤ ts.length + 2) (nr : rev.length ≤ revNext.length + 1) :=
                ih fuel (by omega) fuel' pending s s' rev (steps + 1) (steps' + 1)
                  (by simpa [s] using hs) (by simpa [s'] using hs')
                  (fun k hk => by simp [s, s', Array.getElem?_setIfInBounds, agree k hk, hs, hs'])
                  (fun h => by simpa [s, hpa] using seenB (by simpa [s, htb] using h))
                  pavoid ravoid (by omega) (by omega) (by omega)
              cases i with
              | fail => exact cont ts revNext hts hn (by omega) (by omega)
              | accept =>
                simp only [true_and, Except.ok.injEq, Prod.mk.injEq]
                rintro m next ⟨_, rfl⟩
                simpa [Avoids] using And.intro (show revNext.length ≤ p.size by omega) hn
              | split x y =>
                simp [Inst.targets] at htargets
                exact cont _ revNext (avoids_cons.mpr ⟨Ne.symm htargets.1,
                  avoids_cons.mpr ⟨Ne.symm htargets.2, hts⟩⟩) hn (by simp) (by omega)
              | save slot pc =>
                simp [Inst.targets] at htargets
                exact cont _ revNext (avoids_cons.mpr ⟨Ne.symm htargets, hts⟩) hn (by simp) (by omega)
              | emptyWidth kind pc =>
                simp [Inst.targets] at htargets
                by_cases test : assertion kind here = true
                · simp only [test, ite_true]
                  exact cont _ revNext (avoids_cons.mpr ⟨Ne.symm htargets, hts⟩) hn (by simp) (by omega)
                · simp only [test]
                  exact cont ts revNext hts hn (by omega) (by omega)
              | charClass rs pc =>
                simp [Inst.targets] at htargets
                by_cases test : (Cursor.nextRune here).any (fun c => CharClass.contains c.val rs) = true
                · simp only [test, ite_true]
                  exact cont ts _ hts (avoids_cons.mpr ⟨Ne.symm htargets, hn⟩) (by omega) (by simp)
                · simp only [test]
                  exact cont ts revNext hts hn (by omega) (by omega)

/-- Eliminating the second identical empty-width instruction preserves the
Pike result (including captures and errors) whenever it has no separate entry
or predecessor. Capture and consuming instructions cannot be bypassed by this
rewrite. The count of dequeued paths can change. -/
theorem coalesce_concat_sound (p : Program) (a b c : Nat) (w : EmptyWidth)
    (ha : p.code[a]? = some (.emptyWidth w b)) (hb : p.code[b]? = some (.emptyWidth w c))
    (hab : a ≠ b) (entry : p.entry ≠ b)
    (edges : ∀ pc i, pc ≠ a → p.code[pc]? = some i → b ∉ i.targets)
    (input : String) (start : Nat) :
    (pikeSearch p input start).result = (pikeSearch (bypassAssertion p a w c) input start).result := by
  let q := bypassAssertion p a w c
  have hsize : q.size = p.size := by simp [q, bypassAssertion, Program.size]
  have hentry : q.entry = p.entry := rfl
  have search_eq (input : Input) (blank : Array Int) (positions pos : Nat)
      (seeds : List Thread) (best : Option Match) (steps steps' : Nat)
      (length : seeds.length ≤ p.size) (avoids : Avoids b seeds) :
      (search p input blank positions pos seeds best steps).result =
        (search q input blank positions pos seeds best steps').result := by
    induction positions generalizing pos seeds best steps steps' with
    | zero => simp [search.eq_1]
    | succ n ih =>
      rw [search.eq_2, search.eq_2]
      split
      · rfl
      · let here := Input.cursor input pos
        let seeded := if best.isSome then seeds else seeds ++ [Thread.mk p.entry (Cursor.byteIndex here) blank]
        have hs : seeded.length ≤ p.size + 1 ∧ Avoids b seeded := by
          cases h : best.isSome
          · simp only [seeded, h, Bool.false_eq_true, ite_false, List.length_append, List.length_singleton]
            refine ⟨Nat.add_le_add_right length 1, ?_⟩
            intro t ht
            rcases List.mem_append.mp ht with ht | ht
            · exact avoids t ht
            · obtain rfl := List.mem_singleton.mp ht
              exact entry
          · simpa [seeded, h] using And.intro (Nat.le_succ_of_le length) avoids
        let seen := Array.replicate p.size false
        have hfresh : fresh seen = p.size := by simp [fresh, seen, Array.countP_replicate]
        have hbudget : seeded.length + 2 * fresh seen ≤ positionBudget p := by
          rw [hfresh]; unfold positionBudget; omega
        obtain ⟨eq, bound⟩ := advance_bypass p a b c w ha hb hab edges here
          (positionBudget p) (positionBudget p) seeded seen seen [] steps steps'
          (by simp [seen]) (by simp [seen]) (fun _ _ => rfl)
          (by simp [seen, Array.getElem?_replicate]) hs.2 (by simp [Avoids]) hbudget hbudget (by simp [hfresh])
        have hbgt : positionBudget q = positionBudget p := by simp [positionBudget, hsize]
        simp only [hentry, hsize, hbgt]
        let old := advance p here (positionBudget p) seeded seen [] steps
        let new := advance q here (positionBudget p) seeded seen [] steps'
        change (match PositionReport.result old with
          | .error err => SearchReport.mk (.error err) (PositionReport.steps old)
          | .ok (m, next) => search p input blank n (pos + 1) next (m.or best) (PositionReport.steps old)).result =
          (match PositionReport.result new with
          | .error err => SearchReport.mk (.error err) (PositionReport.steps new)
          | .ok (m, next) => search q input blank n (pos + 1) next (m.or best) (PositionReport.steps new)).result
        change PositionReport.result old = PositionReport.result new at eq
        rw [← eq]
        cases hr : PositionReport.result old with
        | error => rfl
        | ok value =>
          obtain ⟨m, next⟩ := value
          obtain ⟨nlength, navoids⟩ := bound m next hr
          exact ih _ _ _ _ _ nlength navoids
  exact search_eq _ _ _ _ [] none 0 0 (by simp) (by simp [Avoids])

#print axioms lower_kernel_atomic_refines
#print axioms lower_kernel_no_match_refines
#print axioms lower_kernel_atomic_valid_targets
#print axioms coalesce_concat_refines
#print axioms coalesce_concat_sound

end GoRegexSpec.Aeneas
