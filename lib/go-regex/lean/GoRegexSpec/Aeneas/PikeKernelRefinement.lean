import GoRegexSpec.Aeneas.RustMirRefinement

open Aeneas Aeneas.Std Aeneas.Std.Result Aeneas.Std.WP GoRegexMIR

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
