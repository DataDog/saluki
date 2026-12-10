import Lean
import GoRegexSpec.Aeneas.GoRegex
import GoRegexSpec.Syntax

open Aeneas Aeneas.Std Aeneas.Std.alloc.vec GoRegexMIR

namespace GoRegexSpec.Aeneas

-- Resolve the frozen parser's private admission check without changing its exports.
open Lean Elab Command in
local elab "open_frozen" mod:ident ns:ident : command => do
  let hidden := Name.num (`_private.GoRegexSpec ++ mod.getId) 0 ++ ns.getId
  modifyScope fun scope => { scope with openDecls := .simple hidden [] :: scope.openDecls }

open_frozen Syntax GoRegexSpec

/-- When the Rust arena's cached size and height represent the model node's
    metrics, the extracted admission decision returns the model's result,
    including size-error precedence when both limits are exceeded. -/
theorem check_size_refines (whole : String) (re : Regexp) (size : U32) (height : U16)
    (hs : size.val = re.calcSize) (hh : height.val = re.calcHeight) :
    (do
      let rejection ← syntax.check_size size height
      .ok (match rejection with
        | some .Size => tooLarge whole
        | some .Height => nesting whole
        | none => .ok ())) = .ok (checkLimits whole re) := by
  have sizeResult : syntax.MAX_SIZE = .ok 3355443#u32 := by
    have shift : (128#u32 <<< 20#i32) = .ok 134217728#u32 := rfl
    simp only [syntax.MAX_SIZE, shift, bind_ok]
    obtain ⟨q, hq, hv⟩ := UScalar.div_spec (134217728#u32 : U32) (y := 40#u32) (by decide)
    rw [hq]
    congr 1
    exact UScalar.eq_of_val_eq (hv.trans (by decide))
  have sizeMax : (3355443#u32 : U32).val = maxSize := by decide
  have heightMax : syntax.MAX_HEIGHT.val = maxHeight := by
    unfold syntax.MAX_HEIGHT
    decide
  simp only [syntax.check_size, sizeResult, bind_ok, checkLimits,
    UScalar.lt_equiv, sizeMax, heightMax, hs, hh]
  split <;> simp_all
  split <;> simp_all <;> rfl

#print axioms check_size_refines

/-- A complete expansion scan, interpreted as a list of output bytes. Literal
    and capture spans are read from separate inputs; absent captures emit nothing.
    The scan equations make the scanner boundary explicit. -/
inductive ExpansionTrace (template source : Slice U8)
    (scan : Usize → Result (Usize × replace.Piece)) : Usize → List U8 → Prop
  | done {pos} (atEnd : template.length ≤ pos.val) : ExpansionTrace template source scan pos []
  | literal {pos next start stop tail} (inTemplate : pos.val < template.length)
      (step : scan pos = .ok (next, .Literal start stop))
      (ordered : start.val ≤ stop.val) (inBounds : stop.val ≤ template.length)
      (rest : ExpansionTrace template source scan next tail) :
      ExpansionTrace template source scan pos (template.val.slice start.val stop.val ++ tail)
  | capture {pos next start stop tail} (inTemplate : pos.val < template.length)
      (step : scan pos = .ok (next, .Capture start stop))
      (ordered : start.val ≤ stop.val) (inBounds : stop.val ≤ source.length)
      (rest : ExpansionTrace template source scan next tail) :
      ExpansionTrace template source scan pos (source.val.slice start.val stop.val ++ tail)
  | absent {pos next tail} (inTemplate : pos.val < template.length)
      (step : scan pos = .ok (next, .Absent))
      (rest : ExpansionTrace template source scan next tail) :
      ExpansionTrace template source scan pos tail

private theorem clone_bytes (bytes : List U8) :
    List.clone (liftFun1 core.clone.impls.CloneU8.clone) bytes = .ok ⟨bytes, rfl⟩ := by
  unfold List.clone
  induction bytes with
  | nil => rfl
  | cons b bs ih =>
    rw [List.mapM_with_length, ih]
    simp [core.clone.impls.CloneU8.clone, liftFun1, pure]

private theorem append_span (src : Slice U8) (dst : Vec U8) (start stop : Usize)
    (ordered : start.val ≤ stop.val) (inBounds : stop.val ≤ src.length)
    (fits : dst.val.length + (src.val.slice start.val stop.val).length ≤ Usize.max) :
    ∃ out : Vec U8, (do
      let bytes ← core.slice.index.Slice.index (core.slice.index.SliceIndexRangeUsizeSlice U8) src
        { start := start, «end» := stop }
      alloc.vec.Vec.extend_from_slice core.clone.CloneU8 dst bytes) = .ok out ∧
      out.val = dst.val ++ src.val.slice start.val stop.val := by
  have range : start ≤ stop ∧ stop ≤ src.length := ⟨ordered, inBounds⟩
  simp only [core.slice.index.Slice.index, core.slice.index.SliceIndexRangeUsizeSlice.index,
    ite_eq_left range, bind_tc_eq, bind_ok]
  refine ⟨Vec.from (dst.val ++ src.val.slice start.val stop.val) (by simpa using fits), ?_, by simp⟩
  simp only [alloc.vec.Vec.extend_from_slice, Slice.length, Slice.from_val,
    dite_eq_left fits, clone_bytes, bind_tc_eq, bind_ok]

private theorem expand_trace {σ : Type _}
    (compare : core.ops.function.Fn σ (String × Slice U8) Bool)
    (template source : Slice U8) (slots : Slice Usize) (names : Slice String) (state : σ)
    (dst : Vec U8) {pos : Usize} {bytes : List U8}
    (trace : ExpansionTrace template source (replace.expansion_piece compare template source slots names state)
      pos bytes) (fits : dst.val.length + bytes.length ≤ Usize.max) :
    ∃ out, replace.expand_bytes_kernel_loop compare template source slots names state dst pos = .ok out ∧
      out.val = dst.val ++ bytes := by
  induction trace generalizing dst with
  | @done pos atEnd =>
    rw [replace.expand_bytes_kernel_loop, loop.eq_def]
    have bound : ¬ (pos < template.len) := Nat.not_lt.mpr atEnd
    exact ⟨dst, by simp [replace.expand_bytes_kernel_loop.body, bound], by simp⟩
  | @literal pos next start stop tail inTemplate step ordered inBounds rest ih =>
    have bound : pos < template.len := inTemplate
    obtain ⟨out, append, content⟩ := append_span template dst start stop ordered inBounds
      (by simp only [List.length_append] at fits; omega)
    obtain ⟨final, eval, eq⟩ := ih out (by rw [content]; simpa [List.length_append, Nat.add_assoc] using fits)
    refine ⟨final, ?_, by rw [eq, content, List.append_assoc]⟩
    have body : replace.expand_bytes_kernel_loop.body compare template source slots names state dst pos =
        .ok (.cont (out, next)) := by
      simp only [replace.expand_bytes_kernel_loop.body, bound, ite_true, step, bind_ok]
      change (do
        let s ← core.slice.index.Slice.index (core.slice.index.SliceIndexRangeUsizeSlice U8) template
          { start := start, «end» := stop }
        let v ← Vec.extend_from_slice core.clone.CloneU8 dst s
        Result.ok (ControlFlow.cont (v, next))) = _
      rw [← bind_assoc, append]
      simp only [bind_tc_eq, bind_ok]
    rw [replace.expand_bytes_kernel_loop, loop.eq_def]
    simp only [body, bind_ok]
    simpa only [replace.expand_bytes_kernel_loop] using eval
  | @capture pos next start stop tail inTemplate step ordered inBounds rest ih =>
    have bound : pos < template.len := inTemplate
    obtain ⟨out, append, content⟩ := append_span source dst start stop ordered inBounds
      (by simp only [List.length_append] at fits; omega)
    obtain ⟨final, eval, eq⟩ := ih out (by rw [content]; simpa [List.length_append, Nat.add_assoc] using fits)
    refine ⟨final, ?_, by rw [eq, content, List.append_assoc]⟩
    have body : replace.expand_bytes_kernel_loop.body compare template source slots names state dst pos =
        .ok (.cont (out, next)) := by
      simp only [replace.expand_bytes_kernel_loop.body, bound, ite_true, step, bind_ok]
      change (do
        let s ← core.slice.index.Slice.index (core.slice.index.SliceIndexRangeUsizeSlice U8) source
          { start := start, «end» := stop }
        let v ← Vec.extend_from_slice core.clone.CloneU8 dst s
        Result.ok (ControlFlow.cont (v, next))) = _
      rw [← bind_assoc, append]
      simp only [bind_tc_eq, bind_ok]
    rw [replace.expand_bytes_kernel_loop, loop.eq_def]
    simp only [body, bind_ok]
    simpa only [replace.expand_bytes_kernel_loop] using eval
  | @absent pos next tail inTemplate step rest ih =>
    have bound : pos < template.len := inTemplate
    obtain ⟨out, eval, content⟩ := ih dst fits
    refine ⟨out, ?_, content⟩
    have body : replace.expand_bytes_kernel_loop.body compare template source slots names state dst pos =
        .ok (.cont (dst, next)) := by
      simp [replace.expand_bytes_kernel_loop.body, bound, step, bind_ok]
    rw [replace.expand_bytes_kernel_loop, loop.eq_def]
    simp only [body, bind_ok]
    simpa only [replace.expand_bytes_kernel_loop] using eval

/-- For a complete, in-bounds trace of the extracted scanner, the kernel returns
    the prior destination followed by exactly the trace bytes, in order.
    This is the byte assembly contract, not a proof of Go template parsing. -/
theorem expand_bytes_kernel_refines {σ : Type _}
    (compare : core.ops.function.Fn σ (String × Slice U8) Bool)
    (template source : Slice U8) (slots : Slice Usize) (names : Slice String) (state : σ)
    (dst : Vec U8) (bytes : List U8)
    (trace : ExpansionTrace template source (replace.expansion_piece compare template source slots names state)
      0#usize bytes) (fits : dst.val.length + bytes.length ≤ Usize.max) :
    ∃ out, replace.expand_bytes_kernel compare template source slots names state dst = .ok out ∧
      out.val = dst.val ++ bytes :=
  expand_trace compare template source slots names state dst trace fits

#print axioms expand_bytes_kernel_refines

end GoRegexSpec.Aeneas
