import Lean
import GoRegexSpec.Aeneas.GoRegex
import GoRegexSpec.Syntax
import GoRegexSpec.Aeneas.ScannerRefinement

open Aeneas Aeneas.Std Aeneas.Std.alloc.vec GoRegexMIR
open Aeneas.Std.Result Aeneas.Std.WP
open private encodedBytes utf8 from GoRegexSpec.Aeneas.ScannerRefinement

namespace GoRegexSpec.Aeneas

set_option allowUnsafeReducibility true in
attribute [local reducible] replace.expansion_piece.closure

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

private abbrev notDollar (b : U8) : Bool := b != 36#u8

private theorem readExpansionByte (template : Slice U8) (pos : Usize) {byte : U8}
    (h : template.val[pos.val]? = some byte) : template.index_usize pos = .ok byte := by
  simp only [Slice.index_usize, show template[pos]? = template.val[pos.val]? from rfl, h]

private theorem literal_end (template : Slice U8) (pos : Usize) (bound : pos.val ≤ template.length) :
    replace.expansion_piece_loop template pos ⦃ stop =>
      stop.val = pos.val + ((template.val.drop pos.val).takeWhile notDollar).length ⦄ := by
  rw [replace.expansion_piece_loop, loop.eq_def]
  by_cases h : pos.val < template.length
  · have hlt : pos < template.len := h
    have hget : template.val[pos.val]? = some template.val[pos.val] := List.getElem?_eq_getElem h
    have cut := List.drop_eq_getElem_cons (l := template.val) h
    simp only [replace.expansion_piece_loop.body, hlt, ite_true, readExpansionByte _ _ hget,
      bind_tc_eq, bind_ok]
    cases b : ((template.val[pos.val]) != 36#u8)
    · simp only [Bool.false_eq_true, ite_false, bind_ok, spec_ok, cut, List.takeWhile_cons]
      split
      · rename_i contradiction
        exact (Bool.false_ne_true (b.symm.trans contradiction)).elim
      · rfl
    · simp only [ite_true, Std.bind_assoc, bind_ok]
      apply spec_bind (Usize.add_spec (Nat.le_trans h template.length_ineq))
      intro next hn
      have hn' : next.val = pos.val + 1 := hn
      apply spec_mono (literal_end template next (by omega))
      intro stop hs
      rw [hs, hn', cut]
      simp only [List.takeWhile_cons]
      split
      · simp only [List.length_cons]; omega
      · rename_i contradiction; exact (contradiction b).elim
  · have hn : ¬ pos < template.len := h
    have empty : template.val.drop pos.val = [] := List.drop_eq_nil_of_le (Nat.le_of_not_gt h)
    simp [replace.expansion_piece_loop.body, hn, empty, spec_ok]
termination_by template.length - pos.val
decreasing_by omega

/-- A literal chunk consumes exactly the maximal prefix that contains no dollar byte. -/
theorem expansion_piece_refines_literal {σ : Type _}
    (compare : core.ops.function.Fn σ (String × Slice U8) Bool)
    (template source : Slice U8) (slots : Slice Usize) (names : Slice String) (state : σ)
    (pos : Usize) (byte : U8) (read : template.val[pos.val]? = some byte) (literal : byte ≠ 36#u8) :
    replace.expansion_piece compare template source slots names state pos ⦃ out =>
      out.2 = .Literal pos out.1 ∧
      out.1.val = pos.val + ((template.val.drop pos.val).takeWhile notDollar).length ⦄ := by
  have h : pos.val < template.length := (List.getElem?_eq_some_iff.mp read).choose
  have cut := List.drop_eq_getElem_cons (l := template.val) h
  have hbyte := (List.getElem?_eq_some_iff.mp read).choose_spec
  have hb : notDollar byte := by simp [notDollar, literal]
  have hl : (byte != 36#u8) = true := hb
  simp only [replace.expansion_piece, readExpansionByte _ _ read, bind_ok, hl, ite_true]
  apply spec_bind (Usize.add_spec (x := pos) (y := 1#usize) (Nat.le_trans h template.length_ineq))
  intro next hn
  have hn' : next.val = pos.val + 1 := hn
  apply spec_bind (literal_end template next (by omega))
  intro stop hs
  rw [spec_ok, cut, hbyte, hs, hn']
  simp only [List.takeWhile_cons, hb, ite_true, List.length_cons]
  exact ⟨True.intro, by omega⟩

/-- Two adjacent dollar bytes consume both bytes and return a span for just the first. -/
theorem expansion_piece_refines_escape {σ : Type _}
    (compare : core.ops.function.Fn σ (String × Slice U8) Bool)
    (template source : Slice U8) (slots : Slice Usize) (names : Slice String) (state : σ)
    (pos : Usize) (first : template.val[pos.val]? = some 36#u8)
    (second : template.val[pos.val + 1]? = some 36#u8) :
    replace.expansion_piece compare template source slots names state pos ⦃ out =>
      out.1.val = pos.val + 2 ∧ ∃ stop, stop.val = pos.val + 1 ∧ out.2 = .Literal pos stop ⦄ := by
  have hFirst : pos.val < template.length := (List.getElem?_eq_some_iff.mp first).choose
  have hSecond : pos.val + 1 < template.length := (List.getElem?_eq_some_iff.mp second).choose
  have classified : replace.after_dollar template pos ⦃ out =>
      out.1.val = pos.val + 1 ∧ out.2 = .Escaped ⦄ := by
    unfold replace.after_dollar
    apply spec_bind (Usize.add_spec (Nat.le_trans hFirst template.length_ineq))
    intro next hn
    have hn' : next.val = pos.val + 1 := hn
    have within : next < template.len := (show next.val < template.length by omega)
    have nextByte : template.val[next.val]? = some 36#u8 := by rwa [hn']
    simp only [within, ite_true, readExpansionByte _ _ nextByte, bind_ok,
      show replace.dollar_prefix (some 36#u8) = .ok .Escaped from rfl, spec_ok]
    exact ⟨hn', True.intro⟩
  simp only [replace.expansion_piece, readExpansionByte _ _ first, bind_ok,
    bne_self_eq_false, Bool.false_eq_true, ite_false]
  refine spec_bind classified ?_
  rintro ⟨next, tag⟩ ⟨hn', rfl⟩
  change next.val = pos.val + 1 at hn'
  change WP.spec (Std.bind (.ok true : Result Bool) _) _
  rw [bind_ok, ite_eq_left rfl]
  have hAdd : next.val + 1 ≤ Usize.max := Nat.le_trans (by omega)
    (show template.length ≤ Usize.max from template.length_ineq)
  refine spec_bind (Usize.add_spec (x := next) (y := 1#usize) hAdd) ?_
  intro stop hs
  change stop.val = next.val + 1 at hs
  rw [spec_ok]
  exact ⟨by change stop.val = pos.val + 2; omega, next, hn', rfl⟩

private noncomputable abbrev referenceIterator :=
  replace.ReferenceChars.Insts.CoreIterTraitsIteratorIteratorOptionPairUsizeUsize

private abbrev referencePrefix (braced : Bool) : replace.DollarPrefix :=
  if braced then .Braced else .Bare

private def capturePiece : Option (Usize × Usize) → replace.Piece
  | none => .Absent
  | some (a, b) => .Capture a b

/-- A bare or braced reference leaves the suffix returned by model `extract`,
    or emits just the dollar on failure. The premises expose the input view and
    capture-table lookup, not the result of either template scanner. -/
theorem expansion_piece_refines_reference {σ : Type _}
    (compare : core.ops.function.Fn σ (String × Slice U8) Bool)
    (template source : Slice U8) (slots : Slice Usize) (names : Slice String) (state : σ)
    (pos next start : Usize) (braced : Bool) (cs : List Char) (text : String)
    (first : template.val[pos.val]? = some 36#u8)
    (after : replace.after_dollar template pos = .ok (next, referencePrefix braced))
    (startAt : (if braced then next + 1#usize else .ok next : Result Usize) = .ok start)
    (inTemplate : start.val ≤ template.length)
    (body : (braced, cs) = (match text.toList with | '{' :: tail => (true, tail) | _ => (false, text.toList)))
    (encoded : encodedBytes (template.val.drop start.val) = utf8 cs)
    (input : ClassifiedNameInput referenceIterator ⟨template.drop start, 0#usize⟩ 0 cs)
    (resolve : GroupRef → Option (Usize × Usize))
    (lookup : ∀ (bytes : Slice U8) (nameText : String) (index : Option Usize),
      encodedBytes bytes.val = nameText.toUTF8.data.toList →
      replace.lookup_capture
        (replace.expansion_piece.closure.Insts.CoreOpsFunctionFnTupleShared2StringBool compare)
        slots names index (show replace.expansion_piece.closure σ from (state, bytes)) =
        .ok (resolve (match index with | none => .name nameText | some n => .index n.val)))
    (valid : ∀ ref a b, resolve ref = some (a, b) → a ≤ b ∧
      replace.is_utf8_boundary source a = .ok true ∧ replace.is_utf8_boundary source b = .ok true) :
    replace.expansion_piece compare template source slots names state pos ⦃ out =>
      match GoRegexSpec.extract text with
      | none => out = (next, .Literal pos next)
      | some (ref, suffix) => out.1.val + suffix.toUTF8.size = template.length ∧
          out.2 = capturePiece (resolve ref) ⦄ := by
  let bodyBytes := template.drop start
  have hSlice : core.slice.index.Slice.index (core.slice.index.SliceIndexRangeFromUsizeSlice U8)
      template { start := start } = .ok bodyBytes := by
    simp only [core.slice.index.Slice.index, core.slice.index.SliceIndexRangeFromUsizeSlice.index,
      if_pos inTemplate, bodyBytes]
  have hPrefix : (match referencePrefix braced with
      | .Escaped => .ok true | .Braced => .ok false | .Bare => .ok false : Result Bool) = .ok false := by
    cases braced <;> rfl
  have hBrace : (match referencePrefix braced with
      | .Escaped => .ok false | .Braced => .ok true | .Bare => .ok false : Result Bool) = .ok braced := by
    cases braced <;> rfl
  simp only [replace.expansion_piece, readExpansionByte _ _ first, bind_ok,
    bne_self_eq_false, Bool.false_eq_true, ite_false, after]
  change WP.spec (Std.bind (match referencePrefix braced with
    | .Escaped => .ok true | .Braced => .ok false | .Bare => .ok false : Result Bool) _) _
  rw [hPrefix, bind_ok, ite_eq_right Bool.false_ne_true]
  change WP.spec (Std.bind (match referencePrefix braced with
    | .Escaped => .ok false | .Braced => .ok true | .Bare => .ok false : Result Bool) _) _
  rw [hBrace, bind_ok, startAt, bind_ok, hSlice, bind_ok]
  refine spec_bind (extract_kernels_refine (it := referenceIterator) ⟨bodyBytes, 0#usize⟩
    bodyBytes braced cs text body (by simpa [bodyBytes] using encoded) input) ?_
  intro result scanned
  cases result with
  | none => simp [show GoRegexSpec.extract text = none from scanned, spec_ok]
  | some cuts =>
    rcases cuts with ⟨nameEnd, restStart⟩
    obtain ⟨ordered, fits, nameText, suffix, nameEq, suffixEq, parse⟩ := scanned
    change WP.spec (Std.bind (core.slice.index.Slice.index
      (core.slice.index.SliceIndexRangeToUsizeSlice U8) bodyBytes { «end» := nameEnd }) _) _
    refine spec_bind (core.slice.index.SliceIndexRangeToUsizeSlice.index.step_spec
      { «end» := nameEnd } bodyBytes (Nat.le_trans ordered fits)) ?_
    rintro nameBytes ⟨hSlice, _⟩
    have hTake : nameBytes.val = bodyBytes.val.take nameEnd.val := by
      simpa [List.slice] using hSlice
    refine spec_bind (parse nameBytes hTake) ?_
    intro index href
    let ref : GroupRef := match index with | some n => .index n.val | none => .name nameText
    have resultEq : GoRegexSpec.extract text = some (ref, suffix) := by
      cases index <;> exact href.symm
    have encName : encodedBytes nameBytes.val = nameText.toUTF8.data.toList := by rw [hTake, nameEq]
    have select := lookup nameBytes nameText index encName
    have sel : (replace.lookup_capture
      (replace.expansion_piece.closure.Insts.CoreOpsFunctionFnTupleShared2StringBool compare)
      slots names index (state, nameBytes)) = Result.ok (resolve ref) := by
      cases index <;> exact select
    have size : bodyBytes.length = template.length - start.val := by simp [bodyBytes, Slice.length]
    have remaining : bodyBytes.length - restStart.val = suffix.toUTF8.size := by
      simpa [Slice.length, encodedBytes] using congrArg List.length suffixEq
    have hAdd : start.val + restStart.val ≤ Usize.max := Nat.le_trans (by omega)
      (show template.length ≤ Usize.max from template.length_ineq)
    rw [sel, bind_ok, resultEq]
    refine spec_bind (Pₘ := fun piece => piece = capturePiece (resolve ref)) ?_ ?_
    · cases hRange : resolve ref with
      | none => exact (spec_ok _).mpr rfl
      | some pair =>
        rcases pair with ⟨a, b⟩
        obtain ⟨hab, first, second⟩ := valid ref a b hRange
        simp [Std.massert, show a.val ≤ b.val from hab, first, second, bind_ok, capturePiece]
    rintro piece rfl
    refine spec_bind (Usize.add_spec (x := start) (y := restStart) hAdd) ?_
    intro stop hs
    rw [spec_ok]
    change stop.val = start.val + restStart.val at hs
    exact ⟨by change stop.val + suffix.toUTF8.size = template.length; omega, rfl⟩

#print axioms expansion_piece_refines_reference

#print axioms expansion_piece_refines_literal
#print axioms expansion_piece_refines_escape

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
