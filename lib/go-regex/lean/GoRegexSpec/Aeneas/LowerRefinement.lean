import GoRegexSpec.Aeneas.CompileRefinement
import GoRegexSpec.Aeneas.DecisionRefinement
import GoRegexSpec.Aeneas.InstRefinement
import GoRegexSpec.PikeVM

open Aeneas Aeneas.Std Aeneas.Std.Result Aeneas.Std.WP GoRegexMIR
open GoRegexSpec.Aeneas.Compiler
open private success from GoRegexSpec.Aeneas.InstRefinement
open private field instData jumpField follows_valid open_snoc bounded_snoc linkArg_false from GoRegexSpec.Aeneas.CompileRefinement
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

/-- The least width we need from a consuming instruction. For a singleton the
width is exact on UTF-8 input; for a class or fold only positivity is needed. -/
def lowerInstBytes (i : prog.Inst) : Nat :=
  match i.op with
  | .Rune1 => if i.arg.val < 128 then 1 else if i.arg.val < 2048 then 2
      else if i.arg.val < 65536 then 3 else 4
  | .Rune | .RuneFold | .RuneAny | .RuneAnyNotNL => 1
  | _ => 0

/-- A fragment path stops by selecting one of its open slots, not by following
the intrusive link stored in it. These weighted paths overapproximate successful
UTF-8 execution: assertions and nonsingleton rune predicates are unrestricted. -/
inductive LowerFragmentTrace (code : List prog.Inst) (exits : List U32) : Nat → Nat → Prop
  | exit {e : U32} {i : prog.Inst} :
      code[linkIndex e]? = some i → jumpField i.op (linkArg e) → e ∈ exits →
      LowerFragmentTrace code exits (linkIndex e) (lowerInstBytes i)
  | next {e : U32} {i : prog.Inst} {bytes : Nat} :
      code[linkIndex e]? = some i → jumpField i.op (linkArg e) → e ∉ exits →
      LowerFragmentTrace code exits (field i (linkArg e)).val bytes →
      LowerFragmentTrace code exits (linkIndex e) (lowerInstBytes i + bytes)

/-- `none` records an instruction outside this fragment's region. A finite
potential is a lower bound on the remaining weight to an open slot. Edges to
the reserved Fail instruction may leave the region: they never accept. -/
def LowerRegion (code : List prog.Inst) (frag : compile.Frag) (exits : List U32)
    (potential : Nat → Option Nat) : Prop :=
  FragmentTargets code frag exits ∧ code[0]?.map prog.Inst.op = some .Fail ∧
  (frag.pc.val ≠ 0 → ∃ n, potential frag.pc.val = some n ∧ frag.min_bytes.val ≤ n) ∧
  ∀ e i n, code[linkIndex e]? = some i → jumpField i.op (linkArg e) →
    potential (linkIndex e) = some n →
    if e ∈ exits then n ≤ lowerInstBytes i
    else (field i (linkArg e)).val = 0 ∨
      ∃ m, potential (field i (linkArg e)).val = some m ∧
        (field i (linkArg e)).val < code.length ∧ n ≤ lowerInstBytes i + m

private theorem trace_not_fail {code : List prog.Inst} {exits : List U32} {pc bytes : Nat}
    (fail : code[0]?.map prog.Inst.op = some .Fail) (trace : LowerFragmentTrace code exits pc bytes) :
    pc ≠ 0 := by
  intro h
  cases trace with
  | exit lookup opcode _ | next lookup opcode _ _ =>
    simp [← h, lookup] at fail
    simp [fail, jumpField] at opcode

private theorem trace_potential {code : List prog.Inst} {frag : compile.Frag}
    {exits : List U32} {potential : Nat → Option Nat} (region : LowerRegion code frag exits potential)
    {pc bytes n : Nat} (trace : LowerFragmentTrace code exits pc bytes)
    (atEntry : potential pc = some n) : n ≤ bytes := by
  obtain ⟨_, fail, _, edges⟩ := region
  induction trace generalizing n with
  | exit lookup opcode isExit =>
    simpa only [if_pos isExit] using edges _ _ _ lookup opcode atEntry
  | next lookup opcode internal rest ih =>
    have step := edges _ _ _ lookup opcode atEntry
    rw [ite_eq_right internal] at step
    rcases step with dead | ⟨m, here, _, step⟩
    · exact (trace_not_fail fail rest dead).elim
    · have := ih here
      omega

/-- An instruction-level certificate bounds every path to an open exit,
including cyclic paths through repetitions. -/
theorem LowerRegion.min_bytes_sound {code : List prog.Inst} {frag : compile.Frag}
    {exits : List U32} {potential : Nat → Option Nat} (region : LowerRegion code frag exits potential)
    {bytes : Nat} (trace : LowerFragmentTrace code exits frag.pc.val bytes) :
    frag.min_bytes.val ≤ bytes := by
  obtain ⟨n, atEntry, bound⟩ := region.2.2.1 (trace_not_fail region.2.1 trace)
  exact bound.trans (trace_potential region trace atEntry)

private theorem lower_fail_region {code : List prog.Inst}
    (fail : code[0]?.map prog.Inst.op = some .Fail) :
    LowerRegion code compile.Frag.FAIL [] (fun _ => none) := by
  have h : 0 < code.length := by cases code <;> simp_all
  exact ⟨by simpa [compile.Frag.FAIL, FragmentTargets, OpenList, Follows] using h,
    fail, by simp [compile.Frag.FAIL], by simp⟩

private theorem lowerInstBytes_rune1 (i : prog.Inst) (c : Char) (op : i.op = .Rune1)
    (hit : i.arg.val = c.toNat) : lowerInstBytes i = c.utf8Size := by
  rw [lowerInstBytes, op, hit]
  simp only [Char.utf8Size, Char.toNat, UInt32.le_iff_toNat_le, UInt32.toNat_ofNatLT]
  split_ifs <;> omega

/-- A consumed Unicode scalar, or an epsilon step. As in the weighted graph,
this relaxes class, fold, dot and empty-width predicates, not consumption. -/
def LowerConsumes (i : prog.Inst) (r : Option Char) : Prop :=
  match i.op, r with
  | .Rune1, some c => i.arg.val = c.toNat
  | .Rune, some _ | .RuneFold, some _ | .RuneAny, some _ | .RuneAnyNotNL, some _ => True
  | .Nop, none | .Capture, none | .EmptyWidth, none | .Alt, none => True
  | _, _ => False

private theorem consuming_weight (i : prog.Inst) (r : Option Char) (h : LowerConsumes i r) :
    lowerInstBytes i ≤ (r.map Char.utf8Size).getD 0 := by
  cases hi : i.op <;> cases r <;> simp only [LowerConsumes, hi] at h
  all_goals
    first
    | contradiction
    | simpa [lowerInstBytes_rune1 i _ hi h]
    | simpa [lowerInstBytes, hi] using Nat.succ_le_of_lt (Char.utf8Size_pos _)
    | simp [lowerInstBytes, hi]

/-- The byte count accrues the *actual* UTF-8 width of each consumed scalar. -/
inductive LowerUTF8Trace (code : List prog.Inst) (exits : List U32) : Nat → Nat → Prop
  | exit {e : U32} {i : prog.Inst} {r : Option Char} :
      code[linkIndex e]? = some i → jumpField i.op (linkArg e) → LowerConsumes i r → e ∈ exits →
      LowerUTF8Trace code exits (linkIndex e) ((r.map Char.utf8Size).getD 0)
  | next {e : U32} {i : prog.Inst} {r : Option Char} {bytes : Nat} :
      code[linkIndex e]? = some i → jumpField i.op (linkArg e) → LowerConsumes i r → e ∉ exits →
      LowerUTF8Trace code exits (field i (linkArg e)).val bytes →
      LowerUTF8Trace code exits (linkIndex e) ((r.map Char.utf8Size).getD 0 + bytes)

/-- Every UTF-8 accepting fragment path respects the certified lower bound. -/
theorem LowerRegion.min_utf8_sound {code : List prog.Inst} {frag : compile.Frag}
    {exits : List U32} {potential : Nat → Option Nat} (region : LowerRegion code frag exits potential)
    {bytes : Nat} (trace : LowerUTF8Trace code exits frag.pc.val bytes) : frag.min_bytes.val ≤ bytes := by
  have relax {pc bytes : Nat} (ht : LowerUTF8Trace code exits pc bytes) :
      ∃ w, LowerFragmentTrace code exits pc w ∧ w ≤ bytes := by
    induction ht with
    | exit look slot hit exit => exact ⟨_, .exit look slot exit, consuming_weight _ _ hit⟩
    | next look slot hit internal _ ih =>
      obtain ⟨w, path, hw⟩ := ih
      exact ⟨_, .next look slot internal path, Nat.add_le_add (consuming_weight _ _ hit) hw⟩
  obtain ⟨w, path, hw⟩ := relax trace
  exact (region.min_bytes_sound path).trans hw

/-- Structural reachability follows either edge of Alt and the Out edge of
every nonterminal. It deliberately ignores assertions and rune tests. -/
inductive LowerReachable (code : List prog.Inst) (start : Nat) : Nat → Prop
  | start : LowerReachable code start start
  | edge {e : U32} {i : prog.Inst} :
      LowerReachable code start (linkIndex e) → code[linkIndex e]? = some i →
      jumpField i.op (linkArg e) → LowerReachable code start (field i (linkArg e)).val

private theorem frame_opcode {a b : List prog.Inst} (frame : CodeFrame a b) {pc : Nat}
    {j : prog.Inst} (atNew : b[pc]? = some j) : ∃ i, a[pc]? = some i ∧ i.op = j.op := by
  have h := congrArg (fun l => l[pc]?) frame.2
  simp only [List.getElem?_map, atNew, Option.map_some] at h
  cases atOld : a[pc]? with
  | none => simp [atOld] at h
  | some i =>
    exact ⟨i, rfl, congrArg Prod.fst (by simpa only [atOld, Option.map_some, Option.some.injEq] using h.symm)⟩

private theorem sealed_region_reachable (code : List prog.Inst) (root : compile.Frag)
    (exits : List U32) (potential : Nat → Option Nat)
    (region : LowerRegion code root exits potential)
    (accept : prog.Inst) (opcode : accept.op = .Match)
    (after : List prog.Inst) (target : U32) (atEnd : target.val = code.length)
    (frame : CodeFrame (code ++ [accept]) after)
    (fields : ∀ e, readLink after e =
      if e ∈ exits then some target else readLink (code ++ [accept]) e) :
    ∀ pc, LowerReachable after root.pc.val pc → pc < after.length := by
  have hlength : after.length = code.length + 1 := by simp [frame.1]
  intro pc hpc
  suffices pc = 0 ∨ pc = target.val ∨ ∃ n, potential pc = some n ∧ pc < code.length by
    rcases this with h | h | ⟨n, hn, h⟩ <;> omega
  induction hpc with
  | start =>
    by_cases h : root.pc.val = 0
    · exact Or.inl h
    · obtain ⟨n, hn, _⟩ := region.2.2.1 h
      exact Or.inr (Or.inr ⟨n, hn, region.1.1⟩)
  | @edge e j _ atNew branch ih =>
    obtain ⟨i, atOld, sameOp⟩ := frame_opcode frame atNew
    rw [← sameOp] at branch
    rcases ih with h | h | ⟨n, hn, hi⟩
    · have nonempty : linkIndex e < code.length := by have := region.1.1; omega
      rw [List.getElem?_append_left nonempty] at atOld
      have fail := region.2.1
      simp [← h, atOld] at fail
      simp [fail, jumpField] at branch
    · have hmatch : i = accept := by simpa [h, atEnd] using atOld.symm
      simp [hmatch, opcode, jumpField] at branch
    · rw [List.getElem?_append_left hi] at atOld
      have w := fields e
      simp only [readLink, atNew, List.getElem?_append_left hi, atOld, Option.map_some] at w
      by_cases he : e ∈ exits
      · simp only [he, ite_true, Option.some.injEq] at w
        exact Or.inr (Or.inl (congrArg UScalar.val w))
      · simp only [he, ite_false, Option.some.injEq] at w
        have step := region.2.2.2 e i n atOld branch hn
        rw [ite_eq_right he] at step
        rw [w]
        rcases step with step | ⟨m, hm, hb, _⟩
        · exact Or.inl step
        · exact Or.inr (Or.inr ⟨m, hm, hb⟩)

/-- Closing the slots of a certified root changes only those slots. This is
the append-Match/patch boundary, before class compaction or Go-prefix copying. -/
theorem lower_region_finalize (code : Slice prog.Inst) (root : compile.Frag)
    (exits abandoned : List U32) (potential : Nat → Option Nat)
    (region : LowerRegion code.val root exits potential)
    (bounds : BoundedJumps code.val (exits ++ abandoned))
    (accept : prog.Inst) (opcode : accept.op = .Match)
    (acceptOut : accept.out = 0#u32) (acceptArg : accept.arg = 0#u32)
    (target : U32) (atEnd : target.val = code.val.length)
    (extended : Slice prog.Inst) (codePlus : extended.val = code.val ++ [accept]) :
    ∃ sealed, compile.patch extended root.head target = .ok sealed ∧
      (∀ pc, LowerReachable sealed.val root.pc.val pc → pc < sealed.val.length) ∧
      BoundedJumps sealed.val abandoned := by
  obtain ⟨sealed, run, frame, fields, patched⟩ := patch_refines extended root.head root.tail target
    exits abandoned (codePlus ▸ open_snoc region.1.2 accept)
    (by simp [codePlus, atEnd]) (codePlus ▸ bounded_snoc bounds accept
      (by simpa [acceptOut] using Nat.zero_lt_of_lt region.1.1)
      (by simpa [acceptArg] using Nat.zero_lt_of_lt region.1.1))
  exact ⟨sealed, run, sealed_region_reachable code.val root exits potential region accept opcode sealed.val
    target atEnd (codePlus ▸ frame) (by simpa only [codePlus] using fields), patched⟩

private theorem lower_bind_ok {α β : Type} {act : Result α} {next : α → Result β} {res : β}
    (run : (act >>= next) = .ok res) : ∃ v, act = .ok v ∧ next v = .ok res := by
  induction act using Result.cases with
  | ret v => exact ⟨v, rfl, by simpa using run⟩
  | vis e k => simp at run
  | div => simp at run

unseal Result in
open Lean.Order Aeneas.Data.Coinductive in
private theorem lower_loop_ok {α β : Type} (body : α → Result (ControlFlow α β))
    (inv : α → Prop) (post : β → Prop)
    (step : ∀ x y, inv x → body x = .ok y →
      match y with | .cont x' => inv x' | .done out => post out)
    {x : α} {out : β} (initial : inv x) (run : loop body x = .ok out) : post out := by
  revert x out initial run
  apply loop.fixpoint_induct body (fun f => ∀ x out, inv x → f x = .ok out → post out)
  · apply admissible_pi
    intro x
    apply admissible_apply (fun (_ : α) (r : Result β) => ∀ (out : β), inv x → r = Result.ok out → post out) x
    intro c hc hall out hx h
    have hret : CCPO.csup hc = ITree.ret out := h
    have hm := ITree.csup_ret_mem hc hret
    exact hall _ hm out hx rfl
  · intro f ih x out hx run
    obtain ⟨y, hy, h⟩ := lower_bind_ok run
    have inv' := step x y hx hy
    cases y with
    | cont x' => exact ih x' out inv' h
    | done v => exact Result.ok_injective h ▸ inv'

private theorem emit_lower_ok {code output : alloc.vec.Vec prog.Inst} {budget remaining : Usize}
    {goShape : Bool} {op : prog.InstOp} {arg start len width : U32} {frag : compile.Frag}
    (run : compile.emit_lower code budget goShape op arg start len width = .ok (.Ok frag, output, remaining)) :
    compile.emit code budget op arg start len width = .ok (.Ok frag, output, remaining) := by
  cases goShape
  · simpa [compile.emit_lower] using run
  · simp only [compile.emit_lower, ite_true] at run
    obtain ⟨n, _, run⟩ := lower_bind_ok (act := code.len + 2#usize) run
    split at run
    · simp at run
    · exact run

private theorem emit_lower_budget {code output : alloc.vec.Vec prog.Inst} {budget remaining : Usize}
    {goShape : Bool} {op : prog.InstOp} {arg start len width : U32} {frag : compile.Frag}
    (run : compile.emit_lower code budget goShape op arg start len width = .ok (.Ok frag, output, remaining)) :
    16 ≤ budget.val := by
  by_contra h
  have noRoom := emit_budget_refused code budget op arg start len width (by omega)
  have yesRoom := emit_lower_ok run
  rw [noRoom] at yesRoom
  simp at yesRoom

/-- A successful nonbranching emission produces a singleton region with its
full byte cost at entry. Its open slot is new, and all old fields are unchanged. -/
theorem lower_emit_region (code output : alloc.vec.Vec prog.Inst) (budget remaining : Usize)
    (goShape : Bool) (op : prog.InstOp) (arg start len width : U32) (frag : compile.Frag)
    (other : List U32) (fail : code.val[0]?.map prog.Inst.op = some .Fail)
    (cap : code.val.length < 2 ^ 31) (packed : len.val < 2 ^ 24) (bounds : BoundedJumps code.val other)
    (jump : jumpField op false) (single : op ≠ .Alt)
    (cost : ∀ i : prog.Inst, i.op = op → i.arg = arg → width.val ≤ lowerInstBytes i)
    (run : compile.emit_lower code budget goShape op arg start len width = .ok (.Ok frag, output, remaining)) :
    ∃ i, output.val = code.val ++ [i] ∧ remaining.val = budget.val - 16 ∧
      frag.pc.val = code.val.length ∧ linkIndex frag.head = frag.pc.val ∧ frag.min_bytes = width ∧
      LowerRegion output.val frag [frag.head]
        (fun pc => if pc = frag.pc.val then some width.val else none) ∧
      BoundedJumps output.val (frag.head :: other) := by
  have nonempty : 0 < code.val.length := by cases h : code.val <;> simp_all
  obtain ⟨f, out, rem, i, em, hout, hiop, hiarg, _, _, hrem, hpc, hpBound, hhead, hmin, chain, hb⟩ :=
    emit_refines code budget op arg start len width other (emit_lower_budget run) nonempty cap
      packed jump (fun h => (single h).elim) bounds
  have eq := Result.ok_injective (em.symm.trans (emit_lower_ok run))
  simp only [Prod.mk.injEq, core.result.Result.Ok.injEq] at eq
  obtain ⟨rfl, rfl, rfl⟩ := eq
  have hidx : linkIndex f.head = f.pc.val := by simp [linkIndex, hhead]
  refine ⟨i, hout, hrem, hpc, hidx, hmin, ⟨⟨hpBound, chain⟩, ?_, ?_, ?_⟩, hb⟩
  · rw [hout, List.getElem?_append_left nonempty]
    exact fail
  · simp [hmin]
  · intro e j n lookup slot hp
    have he : linkIndex e = f.pc.val := by by_contra h; simp [h] at hp
    have hn : n = width.val := by simpa [he, eq_comm] using hp
    subst n
    have hidx : linkIndex e = code.val.length := he.trans hpc
    have same : j = i := by simpa [hout, hidx] using lookup.symm
    subst j
    have isOut : linkArg e = false := by
      rw [hiop] at slot
      cases op <;> simp_all [jumpField]
    have isHead : e = f.head := by
      apply UScalar.eq_of_val_eq
      simp only [linkIndex] at hidx
      have := (linkArg_false e).mp isOut
      omega
    simpa [isHead] using cost i hiop hiarg

private theorem packed_of_new_ok (op : prog.InstOp) (arg start len : U32) (i : prog.Inst)
    (run : prog.Inst.new op arg start len = .ok i) : len.val < 2 ^ 24 := by
  have sh : ((1#u32) <<< (24#i32)) = ok 16777216#u32 := rfl
  by_contra hn
  have hbad : ¬ len.val < 16777216 := hn
  simp [prog.Inst.new, sh, massert, hbad] at run

private theorem packed_of_emit_ok (code output : alloc.vec.Vec prog.Inst) (budget remaining : Usize)
    (goShape : Bool) (op : prog.InstOp) (arg start len width : U32) (frag : compile.Frag)
    (run : compile.emit_lower code budget goShape op arg start len width = .ok (.Ok frag, output, remaining)) :
    len.val < 2 ^ 24 := by
  have em := emit_lower_ok run
  have enough := emit_lower_budget run
  obtain ⟨b, ch, _⟩ := ite_eq_left (show (16#usize).val ≤ budget.val from enough) ▸
    charge_refines budget (16#usize)
  simp only [compile.emit, compile.INST_BYTES, ch, bind_ok,
    core.result.Result.Insts.CoreOpsTry.branch, lift] at em
  obtain ⟨i, hi, _⟩ := lower_bind_ok (act := prog.Inst.new op arg start len) em
  exact packed_of_new_ok op arg start len i hi

private theorem fold_literal_opcode (r : U32) (op : prog.InstOp) (a b c : U32)
    (run : compile.fold_literal_inst r = .ok (some (op, a, b, c))) : op = .RuneFold := by
  unfold compile.fold_literal_inst at run
  obtain ⟨s, _, hs⟩ := lower_bind_ok (act := unicode_tables.simple_fold r) run
  split at hs
  · simp at hs
  · obtain ⟨t, _, ht⟩ := lower_bind_ok (act := unicode_tables.simple_fold s) hs
    obtain ⟨long, _, hl⟩ := lower_bind_ok ht
    simp only [lift, bind_ok] at hl
    obtain ⟨mask, _, hm⟩ := lower_bind_ok (act := prog.LONG_FOLD) hl
    obtain ⟨bit, _, hb⟩ := lower_bind_ok (act := core.convert.num.FromU32Bool.from long * mask) hm
    have e : some (.RuneFold, r, s, t ||| bit) = some (op, a, b, c) :=
      Result.ok_injective (by simpa [lift] using hb)
    exact (congrArg Prod.fst (Option.some.inj e)).symm

/-- A lowering leaf either returns the reserved failure fragment or extends
the code with one instruction, accounting for its byte budget and owned slots. -/
def LowerLeaf (before after : List prog.Inst) (budget remaining : Usize)
    (frag : compile.Frag) (other : List U32) : Prop :=
  ∃ exits potential,
    LowerRegion after frag exits potential ∧ BoundedJumps after (exits ++ other) ∧
    (∀ pc, (potential pc).isSome → before.length ≤ pc ∧ pc < after.length) ∧
    (∀ e ∈ exits, (potential (linkIndex e)).isSome) ∧
    ((frag = compile.Frag.FAIL ∧ after = before ∧ remaining = budget) ∨
      ∃ i, after = before ++ [i] ∧ remaining.val = budget.val - 16 ∧ 16 ≤ budget.val)

private theorem leaf_fail {code : List prog.Inst} {budget : Usize} {other : List U32}
    (fail : code[0]?.map prog.Inst.op = some .Fail) (bounds : BoundedJumps code other) :
    LowerLeaf code code budget budget compile.Frag.FAIL other :=
  ⟨[], fun _ => none, lower_fail_region fail, bounds, by simp, by simp, Or.inl ⟨rfl, rfl, rfl⟩⟩

private theorem leaf_emit (code output : alloc.vec.Vec prog.Inst) (budget remaining : Usize)
    (goShape : Bool) (op : prog.InstOp) (arg start len width : U32) (frag : compile.Frag)
    (other : List U32) (fail : code.val[0]?.map prog.Inst.op = some .Fail)
    (cap : code.val.length < 2 ^ 31) (bounds : BoundedJumps code.val other)
    (jump : jumpField op false) (single : op ≠ .Alt)
    (cost : ∀ i : prog.Inst, i.op = op → i.arg = arg → width.val ≤ lowerInstBytes i)
    (run : compile.emit_lower code budget goShape op arg start len width = .ok (.Ok frag, output, remaining)) :
    LowerLeaf code.val output.val budget remaining frag other := by
  obtain ⟨i, hout, hrem, hp, hidx, _, region, hb⟩ := lower_emit_region code output budget remaining goShape op arg
    start len width frag other fail cap (packed_of_emit_ok code output budget remaining goShape op arg start len
      width frag run) bounds jump single cost run
  refine ⟨[frag.head], fun pc => if pc = frag.pc.val then some width.val else none,
    region, hb, ?_, ?_, Or.inr ⟨i, hout, hrem, emit_lower_budget run⟩⟩
  · intro pc hc
    have eq : pc = frag.pc.val := by simpa using hc
    subst pc
    exact ⟨by rw [hp], region.1.1⟩
  · intro e he
    obtain rfl := List.mem_singleton.mp he
    simp [hidx]

/-- Every successful emitted literal, including the folded and invalid-scalar
cases, preserves existing jumps and owns its new open slot if it has one. -/
theorem lower_literal_region (rune : U32) (fold goShape : Bool)
    (code output : alloc.vec.Vec prog.Inst) (budget remaining : Usize) (frag : compile.Frag)
    (other : List U32) (fail : code.val[0]?.map prog.Inst.op = some .Fail)
    (cap : code.val.length < 2 ^ 31) (bounds : BoundedJumps code.val other)
    (run : compile.lower_literal rune fold code budget goShape = .ok (.Ok frag, output, remaining)) :
    LowerLeaf code.val output.val budget remaining frag other := by
  have emit (op : prog.InstOp) (arg start len width : U32) (jump : jumpField op false) (single : op ≠ .Alt)
      (cost : ∀ i : prog.Inst, i.op = op → i.arg = arg → width.val ≤ lowerInstBytes i) :
      compile.emit_lower code budget goShape op arg start len width = .ok (.Ok frag, output, remaining) →
        LowerLeaf code.val output.val budget remaining frag other :=
    leaf_emit code output budget remaining goShape op arg start len width frag other fail cap bounds jump single cost
  have invalid (run : (if goShape then compile.emit_lower code budget goShape .Rune1 rune 0#u32 0#u32 3#u32
      else .ok (.Ok compile.Frag.FAIL, code, budget)) = .ok (.Ok frag, output, remaining))
      (hrune : 2048 ≤ rune.val) : LowerLeaf code.val output.val budget remaining frag other := by
    split at run
    · apply emit .Rune1 rune 0#u32 0#u32 3#u32 rfl (by simp) _ run
      intro i ho ha
      simp only [lowerInstBytes, ho, ha]
      split_ifs <;> simp_all <;> omega
    · have eq := Result.ok_injective run
      simp only [Prod.mk.injEq, core.result.Result.Ok.injEq] at eq
      obtain ⟨rfl, rfl, rfl⟩ := eq
      exact leaf_fail fail bounds
  have plain (width : U32) (h : width.val = if rune.val < 128 then 1 else if rune.val < 2048 then 2
      else if rune.val < 65536 then 3 else 4) :
      compile.emit_lower code budget goShape .Rune1 rune 0#u32 0#u32 width = .ok (.Ok frag, output, remaining) →
        LowerLeaf code.val output.val budget remaining frag other :=
    emit .Rune1 rune 0#u32 0#u32 width rfl (by simp) (by intro i ho ha; simp [lowerInstBytes, ho, ha, h])
  let width : Result U32 := if rune < 128#u32 then .ok 1#u32 else if rune < 2048#u32 then .ok 2#u32
    else if rune < 65536#u32 then .ok 3#u32 else .ok 4#u32
  have basic (h : (do
      let w ← width
      compile.emit_lower code budget goShape .Rune1 rune 0#u32 0#u32 w) = .ok (.Ok frag, output, remaining)) :
      LowerLeaf code.val output.val budget remaining frag other := by
    obtain ⟨w, hw, he⟩ := lower_bind_ok (act := width) h
    apply plain w ?_ he
    dsimp only [width] at hw
    split_ifs at hw <;>
      rw [← Result.ok_injective hw] <;>
      simp only [UScalar.lt_equiv, show (128#u32).val = 128 from rfl,
        show (2048#u32).val = 2048 from rfl, show (65536#u32).val = 65536 from rfl,
        show (1#u32).val = 1 from rfl, show (2#u32).val = 2 from rfl,
        show (3#u32).val = 3 from rfl, show (4#u32).val = 4 from rfl] at * <;>
      split_ifs <;> omega
  unfold compile.lower_literal at run
  split at run
  · exact invalid run (by simp [compile.MAX_RUNE, UScalar.lt_equiv] at *; omega)
  · split at run
    case' isTrue =>
      split at run
      case isTrue => exact invalid run (by simp [UScalar.le_equiv] at *; omega)
    all_goals
      split at run
      · obtain ⟨o, ho, hr⟩ := lower_bind_ok (act := compile.fold_literal_inst rune) run
        cases o with
        | none => exact basic hr
        | some t =>
          obtain ⟨op, a, b, c⟩ := t
          have eq := fold_literal_opcode rune op a b c ho
          subst op
          exact emit .RuneFold a b c 1#u32 rfl (by simp)
            (by intro i h _; simp [lowerInstBytes, h]) hr
      · exact basic run

/-- Class-pool bookkeeping does not change the fragment proof: a nontrivial
class emits one consuming instruction, irrespective of its arena indices. -/
theorem lower_class_region (shape : compile.ClassShape) (id : U32) (span : syntax.PoolSpan)
    (code output : alloc.vec.Vec prog.Inst) (ids starts ids' starts' : Children)
    (budget remaining : Usize) (goShape : Bool) (frag : compile.Frag) (other : List U32)
    (fail : code.val[0]?.map prog.Inst.op = some .Fail) (cap : code.val.length < 2 ^ 31)
    (bounds : BoundedJumps code.val other)
    (run : compile.lower_class shape id span code ids starts budget goShape =
      .ok (.Ok frag, output, ids', starts', remaining)) :
    LowerLeaf code.val output.val budget remaining frag other := by
  have liftEmit {op arg start len width} {action : Result (core.result.Result compile.Frag compile.Limit ×
      alloc.vec.Vec prog.Inst × Usize)} {newIds newStarts : Children}
      (run : (do
        let (r, insts, rem) ← action
        Result.ok (r, insts, newIds, newStarts, rem)) = .ok (.Ok frag, output, ids', starts', remaining))
      (hj : jumpField op false) (hs : op ≠ .Alt)
      (hw : ∀ i : prog.Inst, i.op = op → i.arg = arg → width.val ≤ lowerInstBytes i)
      (eq : action = compile.emit_lower code budget goShape op arg start len width) :
      LowerLeaf code.val output.val budget remaining frag other := by
    subst action
    obtain ⟨⟨r, insts, rem⟩, he, hr⟩ := lower_bind_ok run
    obtain ⟨rfl, rfl, _, _, rfl⟩ := by
      simpa only [Prod.mk.injEq] using Result.ok_injective hr
    exact leaf_emit code insts budget rem goShape op arg start len width frag other fail cap bounds hj hs hw he
  have unchanged (h : (Result.ok (.Ok compile.Frag.FAIL, code, ids, starts, budget) :
      Result (core.result.Result compile.Frag compile.Limit × alloc.vec.Vec prog.Inst × Children × Children × Usize)) =
      .ok (.Ok frag, output, ids', starts', remaining)) :
      LowerLeaf code.val output.val budget remaining frag other := by
    obtain ⟨rfl, rfl, _, _, rfl⟩ := by
      simpa only [Prod.mk.injEq, core.result.Result.Ok.injEq] using Result.ok_injective h
    exact leaf_fail fail bounds
  cases shape
  · exact unchanged run
  · unfold compile.lower_class at run
    obtain ⟨⟨r, insts, rem⟩, he, hr⟩ := lower_bind_ok run
    obtain ⟨rfl, rfl, _, _, rfl⟩ := by
      simpa only [Prod.mk.injEq] using Result.ok_injective hr
    exact lower_literal_region _ false goShape code insts budget rem frag other fail cap bounds he
  · exact liftEmit run (show jumpField .RuneAny false by rfl) (by simp)
      (by intro i h _; simp [lowerInstBytes, h]) rfl
  · exact liftEmit run (show jumpField .RuneAnyNotNL false by rfl) (by simp)
      (by intro i h _; simp [lowerInstBytes, h]) rfl
  · simp only [compile.lower_class] at run
    split at run
    · obtain ⟨i, _, h⟩ := lower_bind_ok run
      obtain ⟨newStarts, _, h⟩ := lower_bind_ok h
      obtain ⟨oldIndex, _, h⟩ := lower_bind_ok h
      obtain ⟨⟨newIds, newStarts'⟩, _, h⟩ := lower_bind_ok h
      exact liftEmit h (show jumpField .Rune false by rfl) (by simp)
        (by intro j h _; simp [lowerInstBytes, h]) rfl
    · exact unchanged run
  · unfold compile.lower_class at run
    obtain ⟨i, _, h⟩ := lower_bind_ok run
    obtain ⟨newStarts, _, h⟩ := lower_bind_ok h
    obtain ⟨oldIndex, _, h⟩ := lower_bind_ok h
    obtain ⟨⟨newIds, newStarts'⟩, _, h⟩ := lower_bind_ok h
    exact liftEmit h (show jumpField .Rune false by rfl) (by simp)
      (by intro j h _; simp [lowerInstBytes, h]) rfl

/-- Both capture boundaries emit a zero-cost instruction. -/
theorem lower_capture_region (index : U32) (closing goShape : Bool)
    (code output : alloc.vec.Vec prog.Inst) (budget remaining : Usize) (frag : compile.Frag)
    (other : List U32) (fail : code.val[0]?.map prog.Inst.op = some .Fail)
    (cap : code.val.length < 2 ^ 31) (bounds : BoundedJumps code.val other)
    (run : compile.emit_capture code budget goShape index closing = .ok (.Ok frag, output, remaining)) :
    LowerLeaf code.val output.val budget remaining frag other := by
  unfold compile.emit_capture at run
  obtain ⟨slot, _, emit⟩ := lower_bind_ok run
  exact leaf_emit code output budget remaining goShape .Capture slot 0#u32 0#u32 0#u32 frag other
    fail cap bounds rfl (by simp) (by intro i h _; simp [lowerInstBytes, h]) emit

private theorem lower_alternate_next_shape {children : Slice U32} {next end_ : U32}
    {prior : compile.Frag} {frames output : alloc.vec.Vec compile.LowerFrame} {step : compile.LowerStep}
    (run : compile.lower_alternate_next children next end_ prior frames = .ok (.Ok step, output)) :
    (step = .Resume prior ∧ output = frames) ∨
      ∃ child next', step = .Enter child ∧ output.val = frames.val ++ [.Alternate prior next' end_] := by
  unfold compile.lower_alternate_next at run
  split at run
  · exact Or.inl (by simpa only [Prod.mk.injEq, core.result.Result.Ok.injEq] using (Result.ok_injective run).symm)
  · obtain ⟨next', _, run⟩ := lower_bind_ok run
    obtain ⟨frames', push, run⟩ := lower_bind_ok run
    obtain ⟨ix, _, run⟩ := lower_bind_ok run
    obtain ⟨child, _, run⟩ := lower_bind_ok run
    obtain ⟨rfl, rfl⟩ := by
      simpa only [Prod.mk.injEq, core.result.Result.Ok.injEq] using Result.ok_injective run
    unfold alloc.vec.Vec.push at push
    dsimp only at push
    split at push
    · exact Or.inr ⟨child, next', rfl, by simp [← Result.ok_injective push, List.concat_eq_append]⟩
    · simp at push

private def argSlot (e : U32) : U32 :=
  U32.ofNatCore (2 * linkIndex e + 1) (by
    have := U32.le_max e
    simp only [linkIndex, UScalarTy.numBits]
    omega)

private theorem argSlot_index (e : U32) : linkIndex (argSlot e) = linkIndex e := by
  simp only [linkIndex, argSlot, U32.ofNatCore_val_eq]
  omega

private theorem lower_region_frame {before after : List prog.Inst} {frag : compile.Frag}
    {xs : List U32} {p : Nat → Option Nat} (region : LowerRegion before frag xs p)
    (length : before.length ≤ after.length) (fail : after[0]?.map prog.Inst.op = some .Fail)
    (own : ∀ e ∈ xs, (p (linkIndex e)).isSome)
    (preserve : ∀ pc, (p pc).isSome → after[pc]? = before[pc]?) :
    LowerRegion after frag xs p := by
  refine ⟨⟨region.1.1.trans_le length, region.1.2.1, region.1.2.2.1, region.1.2.2.2.1, ?_⟩,
    fail, region.2.2.1, ?_⟩
  · have follow {ys : List U32} (keep : ∀ e ∈ ys, after[linkIndex e]? = before[linkIndex e]?)
        (h : Follows before 0#u32 ys) : Follows after 0#u32 ys := by
      induction ys with
      | nil => trivial
      | cons e ys ih =>
        have he := keep e (by simp)
        exact ⟨by simpa only [ValidEntry, he] using h.1, by simpa only [readLink, he] using h.2.1,
          ih (fun e hm => keep e (List.mem_cons_of_mem _ hm)) h.2.2⟩
    exact follow (fun e h => preserve _ (own e h)) region.1.2.2.2.2
  · intro e i n lookup slot atHere
    rw [preserve _ (by simp [atHere])] at lookup
    have h := region.2.2.2 e i n lookup slot atHere
    split_ifs at h ⊢ with he
    · exact h
    · rcases h with z | ⟨m, hm, lt, le⟩
      · exact Or.inl z
      · exact Or.inr ⟨m, hm, lt.trans_le length, le⟩

private def LowerSegment (code : List prog.Inst) (frag : compile.Frag) (lo hi : Nat) : Prop :=
  ∃ xs p, LowerRegion code frag xs p ∧
    (∀ pc, (p pc).isSome → lo ≤ pc ∧ pc < hi ∧ pc < code.length) ∧
    (∀ e ∈ xs, (p (linkIndex e)).isSome)

private theorem LowerSegment.frame {before after : List prog.Inst} {frag : compile.Frag} {lo hi : Nat}
    (cert : LowerSegment before frag lo hi) (length : before.length ≤ after.length)
    (fail : after[0]?.map prog.Inst.op = some .Fail)
    (preserve : ∀ pc < hi, after[pc]? = before[pc]?) : LowerSegment after frag lo hi := by
  obtain ⟨xs, p, h, footprint, own⟩ := cert
  exact ⟨xs, p, lower_region_frame h length fail own (fun pc hp => preserve pc (footprint pc hp).2.1),
    fun pc hp => let ⟨hl, hh, hb⟩ := footprint pc hp; ⟨hl, hh, hb.trans_le length⟩, own⟩

private theorem LowerSegment.weaken {code : List prog.Inst} {frag : compile.Frag} {lo hi lo' hi' : Nat}
    (cert : LowerSegment code frag lo hi) (low : lo' ≤ lo) (high : hi ≤ hi') : LowerSegment code frag lo' hi' := by
  obtain ⟨xs, p, h, supp, own⟩ := cert
  exact ⟨xs, p, h, fun pc hp => let ⟨hl, hh, hb⟩ := supp pc hp; ⟨low.trans hl, hh.trans_le high, hb⟩, own⟩

private theorem LowerSegment.fail {code : List prog.Inst} {lo hi : Nat}
    (fail : code[0]?.map prog.Inst.op = some .Fail) : LowerSegment code compile.Frag.FAIL lo hi :=
  ⟨[], fun _ => none, lower_fail_region fail, by simp, by simp⟩

private def LowerGrowth (before after : List prog.Inst) (budget remaining : Usize) (cut : Nat) : Prop :=
  before.length ≤ after.length ∧
  16 * after.length + remaining.val ≤ 16 * before.length + budget.val ∧
  ∀ pc < cut, after[pc]? = before[pc]?

private theorem LowerGrowth.refl (code : List prog.Inst) (budget : Usize) (cut : Nat) :
    LowerGrowth code code budget budget cut := ⟨Nat.le_refl _, Nat.le_refl _, fun _ _ => rfl⟩

private theorem LowerGrowth.trans {a b c : List prog.Inst} {g h j : Usize} {cut : Nat}
    (x : LowerGrowth a b g h cut) (y : LowerGrowth b c h j cut) : LowerGrowth a c g j cut :=
  ⟨x.1.trans y.1, y.2.1.trans x.2.1, fun pc hp => (y.2.2 pc hp).trans (x.2.2 pc hp)⟩

private theorem LowerGrowth.weaken {a b : List prog.Inst} {g h : Usize} {cut cut' : Nat}
    (x : LowerGrowth a b g h cut) (le : cut' ≤ cut) : LowerGrowth a b g h cut' :=
  ⟨x.1, x.2.1, fun pc hp => x.2.2 pc (hp.trans_le le)⟩

private theorem lower_leaf_segment {a b : List prog.Inst} {g h : Usize} {other : List U32}
    {frag : compile.Frag} (leaf : LowerLeaf a b g h frag other) :
    LowerSegment b frag a.length b.length ∧ LowerGrowth a b g h a.length := by
  obtain ⟨xs, p, region, _, supp, own, shape⟩ := leaf
  refine ⟨⟨xs, p, region, fun pc hp => let ⟨hl, hh⟩ := supp pc hp; ⟨hl, hh, hh⟩, own⟩, ?_⟩
  rcases shape with ⟨_, rfl, rfl⟩ | ⟨i, rfl, hb, room⟩
  · exact LowerGrowth.refl _ _ _
  · refine ⟨by simp, ?_, fun _ hp => List.getElem?_append_left hp⟩
    simp [hb]
    omega

private def allLowerSlots : List U32 :=
  List.ofFn (n := 2 ^ 32) (fun i => U32.ofNatCore i.val i.isLt)

private theorem allLowerSlots_mem (e : U32) : e ∈ allLowerSlots := by
  have h : e.val < 2 ^ 32 := e.bv.isLt
  rw [allLowerSlots, List.mem_ofFn]
  exact ⟨⟨e.val, h⟩, UScalar.eq_of_val_eq (by simp [U32.ofNatCore_val_eq])⟩

private theorem lower_bounds_any (code : List prog.Inst) (xs : List U32) :
    BoundedJumps code (xs ++ allLowerSlots) := by
  intro e _ h
  exact (h (List.mem_append_right _ (allLowerSlots_mem e))).elim


private theorem argSlot_arg (e : U32) : linkArg (argSlot e) = true := by
  simp [linkArg, argSlot, U32.ofNatCore_val_eq]

private theorem open_valid {code : List prog.Inst} {f : compile.Frag} {xs : List U32}
    (h : OpenList code f.head f.tail xs) : ∀ e ∈ xs, ValidEntry code e :=
  fun _ hmem => follows_valid h.2.2.2 hmem

private theorem patch_preserves_weight {before after : List prog.Inst} {xs : List U32}
    {target : U32} (fields : ∀ e, readLink after e =
      if e ∈ xs then some target else readLink before e)
    (valid : ∀ e ∈ xs, ValidEntry before e)
    {pc : U32} {i j : prog.Inst} (old : before[linkIndex pc]? = some i)
    (new : after[linkIndex pc]? = some j) (same : i.op = j.op) :
    lowerInstBytes j = lowerInstBytes i := by
  unfold lowerInstBytes
  rw [← same]
  cases h : i.op <;> try rfl
  have he : argSlot pc ∉ xs := by
    intro hm
    obtain ⟨_, op, hop, hslot⟩ := valid (argSlot pc) hm
    simp only [argSlot_index, old, Option.map_some, Option.some.injEq, h] at hop
    simp [← hop, argSlot_arg, jumpField] at hslot
  have hw := fields (argSlot pc)
  simp only [ite_eq_right he, readLink, argSlot_index, new, old, Option.map_some, argSlot_arg,
    field, ite_true, Option.some.injEq] at hw
  rw [hw]

private theorem frame_fail {before after : List prog.Inst} (h : CodeFrame before after)
    (fail : before[0]?.map prog.Inst.op = some .Fail) :
    after[0]?.map prog.Inst.op = some .Fail := by
  have eq := congrArg (fun l => l[0]?.map Prod.fst) h.2
  simp only [List.getElem?_map, Option.map_map] at eq
  exact eq.trans fail

/-- A live concatenation shifts the left potential by the right fragment's
minimum. Patch writes are exactly the cross-region edges used by that shift. -/
theorem lower_cat_region (code : Slice prog.Inst) (first second : compile.Frag)
    (xs ys other : List U32) (p q : Nat → Option Nat)
    (active : first.pc ≠ 0#u32 ∧ second.pc ≠ 0#u32)
    (left : LowerRegion code.val first xs p) (right : LowerRegion code.val second ys q)
    (distinct : ∀ pc, p pc = none ∨ q pc = none)
    (ownLeft : ∀ e ∈ xs, (p (linkIndex e)).isSome)
    (ownRight : ∀ e ∈ ys, (q (linkIndex e)).isSome)
    (bounds : BoundedJumps code.val (xs ++ ys ++ other)) :
    ∃ frag after, compile.cat code first second = .ok (frag, after) ∧
      LowerRegion after.val frag ys (fun pc =>
        ((p pc).map (· + second.min_bytes.val)).or (q pc)) ∧
      BoundedJumps after.val (ys ++ other) := by
  have disjoint : ∀ e ∈ xs, e ∉ ys := by
    intro e hx hy
    have hp := ownLeft e hx
    have hq := ownRight e hy
    rcases distinct (linkIndex e) with h | h <;> simp_all
  obtain ⟨frag, after, run, entry, width, targets, frame, fields, hb⟩ :=
    cat_refines code first second xs ys other active left.1 right.1 disjoint bounds
  have nz (pc : U32) (h : pc ≠ 0#u32) : pc.val ≠ 0 := by
    intro z
    exact h (UScalar.eq_of_val_eq z)
  obtain ⟨n₀, atFirst, bFirst⟩ := left.2.2.1 (nz _ active.1)
  obtain ⟨m₀, atSecond, bSecond⟩ := right.2.2.1 (nz _ active.2)
  refine ⟨frag, after, run, ⟨targets, frame_fail frame left.2.1, ?_, ?_⟩, hb⟩
  · intro _
    refine ⟨n₀ + second.min_bytes.val, by simp [entry, atFirst], ?_⟩
    rw [width]
    exact (Nat.min_le_right ..).trans (Nat.add_le_add_right bFirst _)
  · intro e j n lookup slot hp
    obtain ⟨i, old, same⟩ := frame_opcode frame lookup
    have weight := patch_preserves_weight fields (open_valid left.1.2) old lookup same
    rw [← same] at slot
    have w := fields e
    simp only [readLink, old, lookup, Option.map_some] at w
    cases hP : p (linkIndex e) with
    | none =>
      have hQ : q (linkIndex e) = some n := by simpa [hP] using hp
      have hx : e ∉ xs := by intro h; simpa [hP] using ownLeft e h
      have step := right.2.2.2 e i n old slot hQ
      by_cases hy : e ∈ ys
      · simpa [hy, weight] using step
      · simp only [hy, ite_false] at step ⊢
        simp only [hx, ite_false, Option.some.injEq] at w
        rw [w, weight]
        rcases step with z | ⟨m, hm, bound, le⟩
        · exact Or.inl z
        · have hnone : p (field i (linkArg e)).val = none := by
            rcases distinct (field i (linkArg e)).val with h | h
            · exact h
            · simp [hm] at h
          exact Or.inr ⟨m, by simp [hnone, hm], by rwa [frame.1], le⟩
    | some k =>
      have hn : n = k + second.min_bytes.val := by simpa [hP, eq_comm] using hp
      subst n
      have hQ : q (linkIndex e) = none := by
        rcases distinct (linkIndex e) with h | h
        · simp [hP] at h
        · exact h
      have hy : e ∉ ys := by intro h; simpa [hQ] using ownRight e h
      have step := left.2.2.2 e i k old slot hP
      simp only [hy, ite_false, weight]
      by_cases hx : e ∈ xs
      · simp only [hx, ite_true, Option.some.injEq] at w
        simp only [hx, ite_true] at step
        rw [w]
        have hnone : p second.pc.val = none := by
          rcases distinct second.pc.val with h | h
          · exact h
          · simp [atSecond] at h
        exact Or.inr ⟨m₀, by simp [hnone, atSecond], by rw [frame.1]; exact right.1.1, by omega⟩
      · simp only [hx, ite_false, Option.some.injEq] at w
        simp only [hx, ite_false] at step
        rw [w]
        rcases step with z | ⟨m, hm, bound, le⟩
        · exact Or.inl z
        · exact Or.inr ⟨m + second.min_bytes.val, by simp [hm], by rwa [frame.1], by omega⟩

private def lowerOut (pc : Nat) (cap : pc < 2 ^ 31) : U32 := U32.ofNatCore (2 * pc) (by
  change 2 * pc < 2 ^ 32
  omega)

private theorem lowerOut_index (pc : Nat) (cap : pc < 2 ^ 31) : linkIndex (lowerOut pc cap) = pc := by
  simp [linkIndex, lowerOut, U32.ofNatCore_val_eq]

private theorem lowerOut_arg (pc : Nat) (cap : pc < 2 ^ 31) : linkArg (lowerOut pc cap) = false :=
  (linkArg_false _).mpr (by simp [lowerOut, U32.ofNatCore_val_eq])

private theorem lower_frame_lookup {a b : List prog.Inst} (frame : CodeFrame a b)
    {pc : Nat} (cap : pc < 2 ^ 31)
    (unchanged : ∀ e, linkIndex e = pc → readLink b e = readLink a e) :
    b[pc]? = a[pc]? := by
  have h := congrArg (fun l : List _ => l[pc]?) frame.2
  simp only [List.getElem?_map] at h
  cases hb : b[pc]? <;> cases ha : a[pc]? <;> simp only [hb, ha, Option.map_none, Option.map_some,
    Option.some.injEq, reduceCtorEq] at h ⊢
  rename_i j i
  have hout := unchanged (lowerOut pc cap) (lowerOut_index pc cap)
  have harg := unchanged (argSlot (lowerOut pc cap)) (by rw [argSlot_index, lowerOut_index])
  simp only [readLink, lowerOut_index, lowerOut_arg, argSlot_index, argSlot_arg, ha, hb,
    Option.map_some, field, Bool.false_eq_true, ite_false, ite_true, Option.some.injEq] at hout harg
  cases i; cases j
  simp_all only [instData, Prod.mk.injEq, prog.Inst.mk.injEq]

private theorem lower_cat_segment {code after : Slice prog.Inst} {first second frag : compile.Frag}
    {lo mid : Nat} {budget : Usize} (cap : code.val.length ≤ 2 ^ 31) (splitAt : mid ≤ code.val.length)
    (hlo : lo ≤ mid) (left : LowerSegment code.val first lo mid)
    (right : LowerSegment code.val second mid code.val.length)
    (run : compile.cat code first second = .ok (frag, after)) :
    LowerSegment after.val frag lo after.val.length ∧ LowerGrowth code.val after.val budget budget lo := by
  obtain ⟨xs, p, hleft, sx, ox⟩ := left
  obtain ⟨ys, q, hright, sy, oy⟩ := right
  by_cases live : first.pc ≠ 0#u32 ∧ second.pc ≠ 0#u32
  · have distinct (pc : Nat) : p pc = none ∨ q pc = none := by
      cases hp : p pc <;> cases hq : q pc <;> try simp
      have x := sx pc (by simp [hp]); have y := sy pc (by simp [hq]); omega
    have disjoint : ∀ e ∈ xs, e ∉ ys := by
      intro e hx hy
      have x := sx _ (ox e hx); have y := sy _ (oy e hy); omega
    obtain ⟨new, out, cat, region, _⟩ := lower_cat_region code first second xs ys allLowerSlots p q live
      hleft hright distinct ox oy (lower_bounds_any _ (xs ++ ys))
    obtain ⟨new', out', laws, _, _, _, frame, fields, _⟩ := cat_refines code first second xs ys allLowerSlots
      live hleft.1 hright.1 disjoint (lower_bounds_any _ (xs ++ ys))
    have e := Result.ok_injective (cat.symm.trans run)
    have e' := Result.ok_injective (laws.symm.trans run)
    simp only [Prod.mk.injEq] at e e'
    obtain ⟨rfl, rfl⟩ := e
    obtain ⟨rfl, rfl⟩ := e'
    refine ⟨⟨ys, _, region, ?_, ?_⟩, ?_⟩
    · intro pc hp
      rw [frame.1]
      have hsome : (p pc).isSome ∨ (q pc).isSome := by
        cases x : p pc <;> cases y : q pc <;> simp [x, y] at hp ⊢
      rcases hsome with hp | hq
      · have h := sx pc hp; exact ⟨h.1, h.2.1.trans_le splitAt, h.2.2⟩
      · have h := sy pc hq; exact ⟨hlo.trans h.1, h.2.1, h.2.2⟩
    · intro e he
      have y := oy e he
      cases x : p (linkIndex e) <;> simp [x, y]
    · refine ⟨by rw [frame.1], by rw [frame.1], ?_⟩
      intro pc hpc
      apply lower_frame_lookup frame (by omega)
      intro e he
      rw [fields, ite_eq_right]
      intro hm
      have h := sx _ (ox e hm)
      omega
  · have dead : first.pc = 0#u32 ∨ second.pc = 0#u32 := by push_neg at live; tauto
    have h := (cat_fail_refines code first second dead (Nat.zero_lt_of_lt hleft.1.1)).1
    have eq := Result.ok_injective (h.symm.trans run)
    simp only [Prod.mk.injEq] at eq
    obtain ⟨rfl, rfl⟩ := eq
    exact ⟨LowerSegment.fail hleft.2.1, LowerGrowth.refl _ _ _⟩

private def lowerRoom (code : List prog.Inst) (budget : Usize) : Prop :=
  16 * code.length + budget.val < 16 * 2 ^ 31

private theorem lowerRoom.emit {code : List prog.Inst} {budget : Usize}
    (h : lowerRoom code budget) (room : 16 ≤ budget.val) : code.length < 2 ^ 31 := by
  unfold lowerRoom at h
  omega

private theorem lower_emit_segment {code output : alloc.vec.Vec prog.Inst} {budget remaining : Usize}
    {goShape : Bool} {op : prog.InstOp} {arg start len width : U32} {frag : compile.Frag}
    (fail : code.val[0]?.map prog.Inst.op = some .Fail) (room : lowerRoom code.val budget)
    (jump : jumpField op false) (single : op ≠ .Alt)
    (cost : ∀ i : prog.Inst, i.op = op → i.arg = arg → width.val ≤ lowerInstBytes i)
    (run : compile.emit_lower code budget goShape op arg start len width = .ok (.Ok frag, output, remaining)) :
    LowerSegment output.val frag code.val.length output.val.length ∧
      LowerGrowth code.val output.val budget remaining code.val.length :=
  lower_leaf_segment (leaf_emit code output budget remaining goShape op arg start len width frag
    ([] ++ allLowerSlots) fail (room.emit (emit_lower_budget run)) (lower_bounds_any _ []) jump single cost run)

private theorem lower_literal_segment {code output : alloc.vec.Vec prog.Inst} {budget remaining : Usize}
    {goShape fold : Bool} {rune : U32} {frag : compile.Frag}
    (fail : code.val[0]?.map prog.Inst.op = some .Fail) (room : lowerRoom code.val budget)
    (run : compile.lower_literal rune fold code budget goShape = .ok (.Ok frag, output, remaining)) :
    LowerSegment output.val frag code.val.length output.val.length ∧
      LowerGrowth code.val output.val budget remaining code.val.length :=
  lower_leaf_segment (lower_literal_region rune fold goShape code output budget remaining frag
    ([] ++ allLowerSlots) fail (by unfold lowerRoom at room; omega) (lower_bounds_any _ []) run)

private theorem lower_branch_shape {code output : alloc.vec.Vec prog.Inst} {budget remaining : Usize}
    {linear goShape linear' : Bool} {body branch : compile.Frag} {flags : syntax.Flags}
    (nonempty : 0 < code.val.length) (room : lowerRoom code.val budget)
    (run : compile.emit_branch code budget linear goShape body flags = .ok (.Ok branch, output, remaining, linear')) :
    ∃ i, output.val = code.val ++ [i] ∧ i.op = .Alt ∧ branch.pc.val = code.val.length ∧
      branch.min_bytes = 0#u32 ∧ OpenList output.val branch.head branch.tail [branch.head] ∧
      linkIndex branch.head = branch.pc.val ∧
      (∀ e, linkIndex e = branch.pc.val → e ≠ branch.head → field i (linkArg e) = body.pc) ∧
      LowerGrowth code.val output.val budget remaining code.val.length := by
  unfold compile.emit_branch at run
  obtain ⟨⟨r, tmp, rem⟩, emit, run⟩ := lower_bind_ok run
  cases r with
  | Err u => cases u; simp [core.result.Result.Insts.CoreOpsTry.branch,
      core.result.Result.Insts.CoreOpsTry_traitFromResidualResult.from_residual] at run
  | Ok fresh =>
    have enough := emit_lower_budget emit
    obtain ⟨f, out, rem', i, hemit, hout, hi, ha, ho, _, hrem, hpc, hsize, hh, hm, _, _⟩ :=
      emit_refines code budget .Alt 0#u32 0#u32 0#u32 0#u32 ([] ++ allLowerSlots) enough nonempty
        (room.emit enough) (by decide) trivial (by simp) (lower_bounds_any _ [])
    have eq := Result.ok_injective (hemit.symm.trans (emit_lower_ok emit))
    simp only [Prod.mk.injEq, core.result.Result.Ok.injEq] at eq
    obtain ⟨rfl, rfl, rfl⟩ := eq
    let idx := UScalar.cast .Usize f.pc
    have hidx : idx.val = code.val.length := (U32.cast_Usize_val_eq f.pc).trans hpc
    obtain ⟨⟨old, back⟩, index, hold, hback⟩ :=
      success (alloc.vec.Vec.index_mut_usize_spec out idx (by simpa [hidx, ← hpc] using hsize))
    have lookup : out.val[idx.val]? = some i := by simp [hout, hidx]
    have hold' : old = i := hold.trans (List.getElem?_eq_some_iff.mp lookup).choose_spec
    have eval (toArg exitArg : Bool) (order : compile.repeat_branch_order flags = .ok (toArg, exitArg))
        (opposite : exitArg = !toArg) :
        ∃ j, output.val = code.val ++ [j] ∧ j.op = .Alt ∧ branch.pc.val = code.val.length ∧
          branch.min_bytes = 0#u32 ∧ OpenList output.val branch.head branch.tail [branch.head] ∧
          linkIndex branch.head = branch.pc.val ∧
          (∀ e, linkIndex e = branch.pc.val → e ≠ branch.head → field j (linkArg e) = body.pc) ∧
          LowerGrowth code.val output.val budget remaining code.val.length := by
      let j := if toArg then { i with arg := body.pc } else { i with out := body.pc }
      let exit := f.head ||| core.convert.num.FromU32Bool.from exitArg
      have res : output = out.set idx j ∧ branch = { f with head := exit, tail := exit } ∧ remaining = rem' := by
        have h := run
        have indexed : out.index_mut_usize (UScalar.cast .Usize f.pc) = .ok (old, back) := index
        simp [core.result.Result.Insts.CoreOpsTry.branch, bind_tc_eq, order, lift, indexed, hold', hback] at h
        cases toArg <;>
          simp [prog.Inst.link, j, Result.ok.injEq, core.result.Result.Ok.injEq] at h <;>
          exact ⟨h.2.1.symm, h.1.symm, h.2.2.1.symm⟩
      obtain ⟨rfl, rfl, rfl⟩ := res
      have hj : (out.set idx j).val = code.val ++ [j] := by
        rw [alloc.vec.Vec.set_val_eq, hidx, hout, List.set_append_right _ _ (Nat.le_refl _)]
        simp
      have jo : j.op = .Alt := by cases toArg <;> exact hi
      have exitIdx : linkIndex exit = f.pc.val := by
        unfold exit linkIndex
        rw [UScalar.val_or, Nat.or_div_two, hh]
        cases exitArg <;> simp [core.convert.num.FromU32Bool.from]
      have exitSide : linkArg exit = exitArg := by
        cases exitArg
        · apply (linkArg_false _).mpr
          simp [exit, UScalar.val_or, core.convert.num.FromU32Bool.from, hh]
        · unfold linkArg
          simp [exit, UScalar.val_or, core.convert.num.FromU32Bool.from, Nat.or_mod_two_eq_one]
      have atExit : (code.val ++ [j])[linkIndex exit]? = some j := by simp [exitIdx, hpc]
      refine ⟨j, hj, jo, hpc, hm, ⟨rfl, rfl, by simp, ?_⟩, exitIdx, ?_, ?_⟩
      · change ValidEntry (out.set idx j).val exit ∧ readLink (out.set idx j).val exit = some 0#u32 ∧ True
        rw [hj]
        exact ⟨⟨by omega, .Alt, by simp [atExit, jo], trivial⟩,
          by rw [readLink, atExit]; cases toArg <;> simp [exitSide, opposite, field, j, ho, ha], trivial⟩
      · intro e he ne
        change linkIndex e = f.pc.val at he
        have hn : linkArg e ≠ exitArg := by
          intro hs
          apply ne
          apply UScalar.eq_of_val_eq
          change e.val = exit.val
          unfold linkIndex at he exitIdx
          have hv : e.val % 2 = exit.val % 2 := by
            have eq := hs.trans exitSide.symm
            unfold linkArg at eq
            by_cases hz : e.val % 2 = 0 <;> by_cases hz' : exit.val % 2 = 0 <;> simp_all <;> omega
          omega
        cases toArg <;> simp_all [field, j]
      · rw [hj]
        refine ⟨by simp, ?_, fun _ hp => List.getElem?_append_left hp⟩
        simp [hrem]
        omega
    have order := repeat_branch_order_refines flags
    split at order
    · exact eval false true order rfl
    · exact eval true false order rfl


private theorem lower_split_rebuild {code after : List prog.Inst} {i : prog.Inst}
    {body branch out : compile.Frag} {xs : List U32} {p : Nat → Option Nat} {lo : Nat}
    (region : LowerRegion code body xs p)
    (foot : ∀ pc, (p pc).isSome → lo ≤ pc ∧ pc < code.length)
    (own : ∀ e ∈ xs, (p (linkIndex e)).isSome)
    (hlo : lo ≤ code.length) (iAlt : i.op = .Alt) (bpc : branch.pc.val = code.length)
    (exitIdx : linkIndex branch.head = branch.pc.val)
    (bodyEdge : ∀ e, linkIndex e = branch.pc.val → e ≠ branch.head → field i (linkArg e) = body.pc)
    (looping : Bool) (entry : (out.pc = body.pc ∧ out.min_bytes = body.min_bytes) ∨
      (out.pc = branch.pc ∧ out.min_bytes = 0#u32))
    (chain : OpenList after out.head out.tail (branch.head :: if looping then [] else xs))
    (frame : CodeFrame (code ++ [i]) after)
    (fields : ∀ e, readLink after e =
      if looping then if e ∈ xs then some branch.pc else readLink (code ++ [i]) e
      else if xs ≠ [] ∧ e = branch.head then some body.head else readLink (code ++ [i]) e) :
    LowerSegment after out lo after.length := by
  let q := fun pc => if pc = code.length then some 0 else p pc
  let exits := branch.head :: if looping then [] else xs
  have len : after.length = code.length + 1 := by simp [frame.1]
  have nonempty := Nat.zero_lt_of_lt region.1.1
  have embed {pc n} (hp : p pc = some n) : q pc = some n := by
    have h := (foot pc (by simp [hp])).2
    simp [q, Nat.ne_of_lt h, hp]
  have hwidth (e : U32) (j k : prog.Inst) (old : (code ++ [i])[linkIndex e]? = some j)
      (new : after[linkIndex e]? = some k) (opcode : j.op = k.op) : lowerInstBytes k = lowerInstBytes j := by
    cases looping
    · have adjust (e : U32) : readLink after e =
          if e ∈ (if xs ≠ [] then [branch.head] else []) then some body.head else readLink (code ++ [i]) e := by
        by_cases h : xs = [] <;> simp [fields, h]
      apply patch_preserves_weight adjust ?_ old new opcode
      intro s hs
      by_cases h : xs = []
      · simp [h] at hs
      · have he : s = branch.head := by simpa [h] using hs
        rw [he, ValidEntry, exitIdx, bpc]
        exact ⟨by omega, .Alt, by simp [iAlt], trivial⟩
    · apply patch_preserves_weight (fun e => by simpa using fields e) ?_ old new opcode
      exact open_valid (f := body) (open_snoc region.1.2 i)
  refine ⟨exits, q, ⟨⟨?_, chain⟩, ?_, ?_, ?_⟩, ?_, ?_⟩
  · rcases entry with ⟨h, _⟩ | ⟨h, _⟩
    · rw [h, len]; exact region.1.1.trans_le (by omega)
    · rw [h, bpc, len]; omega
  · apply frame_fail frame
    simpa only [List.getElem?_append_left nonempty] using region.2.1
  · intro nz
    rcases entry with ⟨h, w⟩ | ⟨h, w⟩
    · rw [h] at nz ⊢
      rw [w]
      obtain ⟨n, hn, le⟩ := region.2.2.1 nz
      exact ⟨n, embed hn, le⟩
    · exact ⟨0, by simp [q, h, bpc], by rw [w]; decide⟩
  · intro e k n lookup slot hq
    obtain ⟨j, old, opcode⟩ := frame_opcode frame lookup
    have weight := hwidth e j k old lookup opcode
    have hw := fields e
    simp only [readLink, lookup, old, Option.map_some] at hw
    by_cases hpc : linkIndex e = code.length
    · have eq : j = i := by simpa [hpc] using old.symm
      subst j
      have hn : n = 0 := by simpa [q, hpc, eq_comm] using hq
      subst n
      by_cases he : e = branch.head
      · simp [exits, he]
      · have notOld : e ∉ xs := fun hm => Nat.lt_irrefl _ (hpc ▸ (foot _ (own e hm)).2)
        have tgt : field k (linkArg e) = body.pc := by
          simpa [he, notOld, bodyEdge e (hpc.trans bpc.symm) he] using hw
        simp only [exits, List.mem_cons, he, false_or, tgt]
        have notExit : e ∉ (if looping then [] else xs) := by cases looping <;> simp [notOld]
        rw [ite_eq_right notExit]
        by_cases zero : body.pc.val = 0
        · exact Or.inl zero
        · obtain ⟨m, hm, _⟩ := region.2.2.1 zero
          exact Or.inr ⟨m, embed hm, by have := region.1.1; omega, Nat.zero_le _⟩
    · have hp : p (linkIndex e) = some n := by simpa [q, hpc] using hq
      have lt := (foot (linkIndex e) (by simp [hp])).2
      rw [List.getElem?_append_left lt] at old
      have he : e ≠ branch.head := by intro he; subst e; omega
      have step := region.2.2.2 e j n old (opcode ▸ slot) hp
      cases looping <;> by_cases hx : e ∈ xs <;>
        simp only [exits, List.mem_cons, List.not_mem_nil, he, hx, Bool.false_eq_true, ite_true, ite_false,
          false_or, and_false, false_and, Option.some.injEq] at hw step ⊢
      · rwa [weight]
      · rw [hw, weight]
        rcases step with dead | ⟨m, hm, lt, le⟩
        · exact Or.inl dead
        · exact Or.inr ⟨m, embed hm, by omega, le⟩
      · rw [hw, weight]
        exact Or.inr ⟨0, by simp [q, bpc], by omega, by omega⟩
      · rw [hw, weight]
        rcases step with dead | ⟨m, hm, lt, le⟩
        · exact Or.inl dead
        · exact Or.inr ⟨m, embed hm, by omega, le⟩
  · intro pc hs
    by_cases h : pc = code.length
    · exact ⟨by omega, by omega, by omega⟩
    · have ⟨l, u⟩ := foot pc (by simpa [q, h] using hs)
      exact ⟨l, by omega, by omega⟩
  · intro e he
    rcases List.mem_cons.mp he with rfl | he
    · simp [q, exitIdx, bpc]
    · have hx : e ∈ xs := by cases looping <;> simpa using he
      have lt := (foot _ (own e hx)).2
      simpa [q, Nat.ne_of_lt lt] using own e hx


open private follows_congr from GoRegexSpec.Aeneas.CompileRefinement in
private theorem lower_split_close {code tmp : alloc.vec.Vec prog.Inst} {after : Slice prog.Inst}
    {budget rem : Usize} {linear goShape linear' : Bool} {body branch out : compile.Frag}
    {flags : syntax.Flags} {lo : Nat} (hlo : lo ≤ code.val.length)
    (cert : LowerSegment code.val body lo code.val.length) (room : lowerRoom code.val budget)
    (branchRun : compile.emit_branch code budget linear goShape body flags = .ok (.Ok branch, tmp, rem, linear'))
    (run : compile.patch tmp.slice body.head branch.pc = .ok after)
    (head : out.head = branch.head) (tail : out.tail = branch.tail)
    (entry : (out.pc = body.pc ∧ out.min_bytes = body.min_bytes) ∨ (out.pc = branch.pc ∧ out.min_bytes = 0#u32)) :
    LowerSegment after.val out lo after.val.length ∧ LowerGrowth code.val after.val budget rem lo := by
  obtain ⟨xs, p, hbody, foot, own⟩ := cert
  obtain ⟨i, data, opcode, bpc, _, chain, idx, edge, grow⟩ :=
    lower_branch_shape (Nat.zero_lt_of_lt hbody.1.1) room branchRun
  have extended : tmp.slice.val = code.val ++ [i] := data
  obtain ⟨s, patch, frame, fields, _⟩ := patch_refines tmp.slice body.head body.tail branch.pc xs allLowerSlots
    (extended ▸ open_snoc hbody.1.2 i) (by simp [extended, bpc]) (lower_bounds_any _ _)
  have eq := Result.ok_injective (patch.symm.trans run)
  subst s
  rw [extended] at frame fields
  rw [data] at chain
  have outside : ∀ e ∈ xs, linkIndex e < code.val.length := fun e he => (foot _ (own e he)).2.2
  have hchain : OpenList after.val out.head out.tail [branch.head] := by
    rw [head, tail]
    refine ⟨chain.1, chain.2.1, chain.2.2.1, follows_congr frame ?_ chain.2.2.2⟩
    intro e he
    obtain rfl := List.mem_singleton.mp he
    exact (fields branch.head).trans (ite_eq_right (fun hm => by have h := outside _ hm; omega))
  refine ⟨lower_split_rebuild hbody (fun pc hp => ⟨(foot pc hp).1, (foot pc hp).2.2⟩)
      own hlo opcode bpc idx edge true entry hchain frame fields, ?_⟩
  have len : after.val.length = tmp.val.length := by simp [frame.1, data]
  refine ⟨by rw [len]; exact grow.1, by rw [len]; exact grow.2.1, ?_⟩
  intro pc hpc
  have cap : pc < 2 ^ 31 := by unfold lowerRoom at room; omega
  rw [lower_frame_lookup frame cap, List.getElem?_append_left (hpc.trans_le hlo)]
  intro e he
  rw [fields, ite_eq_right]
  intro hm
  have h := (foot _ (own e hm)).1
  omega

private theorem lower_split_append {code tmp : alloc.vec.Vec prog.Inst} {after : Slice prog.Inst}
    {budget rem : Usize} {linear goShape linear' : Bool} {body branch out : compile.Frag}
    {flags : syntax.Flags} {lo : Nat} (hlo : lo ≤ code.val.length)
    (cert : LowerSegment code.val body lo code.val.length) (room : lowerRoom code.val budget)
    (branchRun : compile.emit_branch code budget linear goShape body flags = .ok (.Ok branch, tmp, rem, linear'))
    (run : compile.append tmp.slice branch body = .ok (out, after)) :
    LowerSegment after.val out lo after.val.length ∧ LowerGrowth code.val after.val budget rem lo := by
  obtain ⟨xs, p, hbody, foot, own⟩ := cert
  obtain ⟨i, data, opcode, bpc, width, chain, idx, edge, grow⟩ :=
    lower_branch_shape (Nat.zero_lt_of_lt hbody.1.1) room branchRun
  have extended : tmp.slice.val = code.val ++ [i] := data
  have tail : branch.tail = branch.head := chain.2.1
  obtain ⟨o, s, app, entry, w, chain', frame, fields, _⟩ :=
    append_refines tmp.slice branch body [branch.head] xs allLowerSlots chain (extended ▸ open_snoc hbody.1.2 i)
      (fun e he hx => by have := (foot _ (own e hx)).2.2; obtain rfl := List.mem_singleton.mp he; omega)
      (lower_bounds_any _ ([branch.head] ++ xs))
  have eq := Result.ok_injective (app.symm.trans run)
  simp only [Prod.mk.injEq] at eq
  obtain ⟨rfl, rfl⟩ := eq
  rw [extended] at frame fields
  simp only [tail, List.cons_ne_nil, not_false_eq_true, true_and] at fields
  refine ⟨lower_split_rebuild hbody (fun pc hp => ⟨(foot pc hp).1, (foot pc hp).2.2⟩)
      own hlo opcode bpc idx edge false (Or.inr ⟨entry, w.trans width⟩) chain' frame
      (fun e => by simpa using fields e), ?_⟩
  have len : s.val.length = tmp.val.length := by simp [frame.1, data]
  refine ⟨by rw [len]; exact grow.1, by rw [len]; exact grow.2.1, ?_⟩
  intro pc hpc
  have cap : pc < 2 ^ 31 := by unfold lowerRoom at room; omega
  rw [lower_frame_lookup frame cap, List.getElem?_append_left (hpc.trans_le hlo)]
  intro e he
  have hne : e ≠ branch.head := by intro ht; rw [ht] at he; omega
  simp [fields, hne]


private theorem LowerGrowth.room {a b : List prog.Inst} {g h : Usize} {cut : Nat}
    (growth : LowerGrowth a b g h cut) (room : lowerRoom a g) : lowerRoom b h :=
  Nat.lt_of_le_of_lt growth.2.1 room

private theorem lower_nop_segment {code output : alloc.vec.Vec prog.Inst} {budget remaining : Usize}
    {goShape : Bool} {frag : compile.Frag} (fail : code.val[0]?.map prog.Inst.op = some .Fail)
    (room : lowerRoom code.val budget)
    (run : compile.emit_lower code budget goShape .Nop 0#u32 0#u32 0#u32 0#u32 =
      .ok (.Ok frag, output, remaining)) :
    LowerSegment output.val frag code.val.length output.val.length ∧
      LowerGrowth code.val output.val budget remaining code.val.length :=
  lower_emit_segment (op := .Nop) fail room rfl (by simp) (by intro i h _; simp [lowerInstBytes, h]) run

private abbrev LowerCode := alloc.vec.Vec prog.Inst
private abbrev LowerFragResult := core.result.Result compile.Frag compile.Limit

open Lean.Parser.Tactic in
local macro "lower_rust_branch" loc:location : tactic => `(tactic|
  (simp [core.result.Result.Insts.CoreOpsTry.branch,
    core.result.Result.Insts.CoreOpsTry_traitFromResidualResult.from_residual,
    lift, bind_tc_eq, alloc.vec.Vec.deref_mut] $loc))

private theorem lower_plus_segment {code output : LowerCode} {budget remaining : Usize}
    {linear goShape linear' : Bool} {flags : syntax.Flags} {body frag : compile.Frag} {lo : Nat}
    (hlo : lo ≤ code.val.length) (cert : LowerSegment code.val body lo code.val.length)
    (room : lowerRoom code.val budget)
    (run : compile.emit_plus code budget linear goShape body flags = .ok (.Ok frag, output, remaining, linear')) :
    LowerSegment output.val frag lo output.val.length ∧ LowerGrowth code.val output.val budget remaining lo := by
  unfold compile.emit_plus at run
  obtain ⟨⟨r, tmp, rem, ln⟩, branch, run⟩ := lower_bind_ok run
  cases r with
  | Err u => cases u; lower_rust_branch at run
  | Ok b =>
    lower_rust_branch at run
    obtain ⟨after, patch, run⟩ := lower_bind_ok run
    obtain ⟨rfl, rfl, rfl, _⟩ := by
      simpa only [Prod.mk.injEq, core.result.Result.Ok.injEq] using (Result.ok_injective run).symm
    exact lower_split_close hlo cert room branch patch rfl rfl (Or.inl ⟨rfl, rfl⟩)

private theorem lower_repeat_segment {code output : LowerCode} {budget remaining : Usize}
    {linear goShape linear' : Bool} {flags : syntax.Flags} {kind : compile.Repeat} {body frag : compile.Frag} {lo : Nat}
    (hlo : lo ≤ code.val.length) (cert : LowerSegment code.val body lo code.val.length)
    (room : lowerRoom code.val budget)
    (run : compile.lower_repeat code budget linear goShape body kind flags = .ok (.Ok frag, output, remaining, linear')) :
    LowerSegment output.val frag lo output.val.length ∧ LowerGrowth code.val output.val budget remaining lo := by
  have ⟨_, _, hbody, _, _⟩ := cert
  unfold compile.lower_repeat at run
  obtain ⟨⟨body', stationary⟩, pre, run⟩ := lower_bind_ok run
  have same : body' = body := by
    split at pre
    · exact (congrArg Prod.fst (Result.ok_injective pre)).symm
    · obtain ⟨b, _, h⟩ := lower_bind_ok pre
      exact (congrArg Prod.fst (Result.ok_injective h)).symm
  subst body'
  have nop (h : (do
      let (r, v, b) ← compile.emit_lower code budget goShape .Nop 0#u32 0#u32 0#u32 0#u32
      Result.ok (r, v, b, linear)) = .ok (.Ok frag, output, remaining, linear')) :
      LowerSegment output.val frag lo output.val.length ∧ LowerGrowth code.val output.val budget remaining lo := by
    obtain ⟨⟨r, v, b⟩, he, h⟩ := lower_bind_ok h
    obtain ⟨rfl, rfl, rfl, _⟩ := by simpa only [Prod.mk.injEq] using (Result.ok_injective h).symm
    obtain ⟨c, g⟩ := lower_nop_segment hbody.2.1 room he
    exact ⟨c.weaken hlo (Nat.le_refl _), g.weaken hlo⟩
  cases stationary
  · simp only [Bool.false_eq_true, ite_false] at run
    cases kind with
    | Plus => exact lower_plus_segment hlo cert room run
    | Quest =>
      obtain ⟨⟨r, v, b, ln⟩, he, h⟩ := lower_bind_ok run
      cases r with
      | Err u => cases u; lower_rust_branch at h
      | Ok branch =>
        lower_rust_branch at h
        obtain ⟨⟨new, after⟩, append, h⟩ := lower_bind_ok h
        obtain ⟨rfl, rfl, rfl, _⟩ := by
          simpa only [Prod.mk.injEq, core.result.Result.Ok.injEq] using (Result.ok_injective h).symm
        exact lower_split_append hlo cert room he append
    | Star =>
      change (if body.min_bytes = 0#u32 then _ else _) = _ at run
      split at run
      · obtain ⟨⟨r, v, b, ln⟩, he, h⟩ := lower_bind_ok run
        cases r with
        | Err u => cases u; lower_rust_branch at h
        | Ok plus =>
          lower_rust_branch at h
          obtain ⟨⟨r, v', b', ln'⟩, he', h⟩ := lower_bind_ok h
          cases r with
          | Err u => cases u; lower_rust_branch at h
          | Ok branch =>
            lower_rust_branch at h
            obtain ⟨⟨new, after⟩, append, h⟩ := lower_bind_ok h
            obtain ⟨rfl, rfl, rfl, _⟩ := by
              simpa only [Prod.mk.injEq, core.result.Result.Ok.injEq] using (Result.ok_injective h).symm
            obtain ⟨plusRegion, plusGrow⟩ := lower_plus_segment hlo cert room he
            obtain ⟨starRegion, starGrow⟩ := lower_split_append (hlo.trans plusGrow.1) plusRegion
              (plusGrow.room room) he' append
            exact ⟨starRegion, plusGrow.trans starGrow⟩
      · obtain ⟨⟨r, v, b, ln⟩, he, h⟩ := lower_bind_ok run
        cases r with
        | Err u => cases u; lower_rust_branch at h
        | Ok branch =>
          lower_rust_branch at h
          obtain ⟨after, patch, h⟩ := lower_bind_ok h
          obtain ⟨rfl, rfl, rfl, _⟩ := by
            simpa only [Prod.mk.injEq, core.result.Result.Ok.injEq] using (Result.ok_injective h).symm
          obtain ⟨_, _, _, _, width, _, _, _, _⟩ := lower_branch_shape (Nat.zero_lt_of_lt hbody.1.1) room he
          exact lower_split_close hlo cert room he patch rfl rfl (Or.inr ⟨rfl, width⟩)
  · cases kind with
    | Star => exact nop run
    | Quest => exact nop run
    | Plus =>
      obtain ⟨rfl, rfl, rfl, _⟩ := by
        simpa only [Prod.mk.injEq, core.result.Result.Ok.injEq] using (Result.ok_injective run).symm
      exact ⟨cert, LowerGrowth.refl _ _ _⟩


private theorem lower_literal_cat_segment {code output : LowerCode} {budget remaining : Usize}
    {goShape fold : Bool} {rune : U32} {prior frag : compile.Frag} {cut : Nat}
    (hcut : cut ≤ code.val.length) (cert : LowerSegment code.val prior cut code.val.length)
    (room : lowerRoom code.val budget)
    (run : compile.lower_literal_cat code budget goShape prior rune fold = .ok (.Ok frag, output, remaining)) :
    LowerSegment output.val frag cut output.val.length ∧ LowerGrowth code.val output.val budget remaining cut := by
  have ⟨_, _, hprior, _, _⟩ := cert
  unfold compile.lower_literal_cat at run
  obtain ⟨⟨r, tmp, rem⟩, lit, run⟩ := lower_bind_ok run
  cases r with
  | Err e => cases e; simp [core.result.Result.Insts.CoreOpsTry.branch,
      core.result.Result.Insts.CoreOpsTry_traitFromResidualResult.from_residual] at run
  | Ok next =>
    lower_rust_branch at run
    obtain ⟨⟨f, after⟩, cat, run⟩ := lower_bind_ok run
    obtain ⟨rfl, rfl, rfl⟩ := by
      simpa only [Prod.mk.injEq, core.result.Result.Ok.injEq] using Result.ok_injective run
    obtain ⟨nextCert, grow⟩ := lower_literal_segment hprior.2.1 room lit
    have ⟨_, _, hnext, _, _⟩ := nextCert
    have bound := grow.room room
    obtain ⟨region, catGrow⟩ := lower_cat_segment (budget := rem) (by
      change tmp.val.length ≤ 2 ^ 31; unfold lowerRoom at bound; omega)
      grow.1 hcut (cert.frame grow.1 hnext.2.1 grow.2.2) nextCert cat
    exact ⟨region, (grow.weaken hcut).trans catGrow⟩

private theorem lower_literal_run_segment {runes : Slice U32} {span : syntax.PoolSpan}
    {flags : syntax.Flags} {code output : LowerCode} {budget remaining : Usize} {goShape : Bool}
    {frag : compile.Frag} (fail : code.val[0]?.map prog.Inst.op = some .Fail) (room : lowerRoom code.val budget)
    (run : compile.lower_literal_run runes span flags code budget goShape = .ok (.Ok frag, output, remaining)) :
    LowerSegment output.val frag code.val.length output.val.length ∧
      LowerGrowth code.val output.val budget remaining code.val.length := by
  unfold compile.lower_literal_run at run
  split at run
  · exact lower_nop_segment fail room run
  · obtain ⟨_, _, run⟩ := lower_bind_ok run
    obtain ⟨fold, _, run⟩ := lower_bind_ok run
    obtain ⟨start, _, run⟩ := lower_bind_ok run
    obtain ⟨_, _, run⟩ := lower_bind_ok run
    obtain ⟨stop, _, run⟩ := lower_bind_ok run
    obtain ⟨rune, _, run⟩ := lower_bind_ok run
    obtain ⟨⟨r, tmp, rem⟩, lit, run⟩ := lower_bind_ok run
    obtain ⟨ix, _, run⟩ := lower_bind_ok run
    let cut := code.val.length
    let valid (c : LowerCode) (b : Usize) (res : LowerFragResult) : Prop :=
      match res with
      | .Err _ => True
      | .Ok f => LowerSegment c.val f cut c.val.length ∧ LowerGrowth code.val c.val budget b cut
    have initial : valid tmp rem r := by
      cases r with
      | Err => trivial
      | Ok => exact lower_literal_segment fail room lit
    unfold compile.lower_literal_run_loop at run
    exact lower_loop_ok _ (fun (c, b, res, _) => valid c b res) (fun (res, c, b) => valid c b res)
      (by
        rintro ⟨c, b, res, ix⟩ y hv h
        simp only [compile.lower_literal_run_loop.body] at h
        split at h
        · cases res with
          | Err =>
            simp only [bind_ok, Bool.false_eq_true, ite_false] at h
            obtain rfl := (Result.ok_injective h).symm
            trivial
          | Ok prior =>
            simp only [bind_ok, ite_true] at h
            obtain ⟨⟨c', b', r'⟩, step, h⟩ := lower_bind_ok h
            obtain ⟨ix', _, h⟩ := lower_bind_ok h
            obtain rfl := (Result.ok_injective h).symm
            change valid c' b' r'
            cases r' with
            | Err => trivial
            | Ok next =>
              obtain ⟨rune, _, step⟩ := lower_bind_ok step
              obtain ⟨⟨r'', c'', b''⟩, cat, h⟩ := lower_bind_ok step
              obtain ⟨rfl, rfl, rfl⟩ := by
                simpa only [Prod.mk.injEq] using Result.ok_injective h
              obtain ⟨cert, growth⟩ := hv
              obtain ⟨region, grow⟩ := lower_literal_cat_segment growth.1 cert (growth.room room) cat
              exact ⟨region, growth.trans grow⟩
        · obtain rfl := (Result.ok_injective h).symm
          exact hv) initial run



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
#print axioms LowerRegion.min_utf8_sound
#print axioms lower_region_finalize
#print axioms lower_emit_region
#print axioms lower_literal_region
#print axioms lower_cat_region
#print axioms lower_class_region
#print axioms lower_capture_region
#print axioms lower_alternate_next_shape
#print axioms lower_literal_run_segment
#print axioms lower_repeat_segment
#print axioms coalesce_concat_refines
#print axioms coalesce_concat_sound

end GoRegexSpec.Aeneas
