import GoRegexSpec.Aeneas.GoRegex

open Aeneas Aeneas.Std Aeneas.Std.WP GoRegexMIR

namespace GoRegexSpec.Aeneas

/-- Go's six single-letter control escapes (regexp/syntax.parseEscape). -/
def simpleEscapeSpec (c : U32) : Option U32 :=
  if c.val = 97 then some 7#u32
  else if c.val = 102 then some 12#u32
  else if c.val = 110 then some 10#u32
  else if c.val = 114 then some 13#u32
  else if c.val = 116 then some 9#u32
  else if c.val = 118 then some 11#u32
  else none

theorem simple_escape_refines (c : U32) :
    syntax.escape_simple c = .ok (simpleEscapeSpec c) := by
  unfold syntax.escape_simple simpleEscapeSpec
  split <;> simp_all [show ((97#32)#uscalar : U32).val = 97 by decide,
    show ((102#32)#uscalar : U32).val = 102 by decide,
    show ((110#32)#uscalar : U32).val = 110 by decide,
    show ((114#32)#uscalar : U32).val = 114 by decide,
    show ((116#32)#uscalar : U32).val = 116 by decide,
    show ((118#32)#uscalar : U32).val = 118 by decide]

theorem dot_opcode_refines (dotNL : Bool) :
    compile.dot_opcode dotNL = .ok (if dotNL then prog.InstOp.RuneAny else .RuneAnyNotNL) := by
  cases dotNL <;> rfl

/-- Go's ordered Alt takes Out first; the exit takes Arg for greedy repeats. -/
theorem repeat_branch_order_refines (flags : U16) :
    compile.repeat_branch_order flags = .ok
      (if (flags.val &&& 32) = 0 then (false, true) else (true, false)) := by
  have bit : syntax.Flags.NON_GREEDY = .ok 32#u16 := by
    unfold syntax.Flags.NON_GREEDY
    rfl
  by_cases h : flags.val &&& 32 = 0 <;>
    simp [compile.repeat_branch_order, bit, lift, h]
  exact UScalar.eq_of_val_eq (by simpa using h)

/-- The two endpoints of capture n are exactly slots 2n and 2n+1. -/
theorem capture_slot_index_refines (index : U32) (closing : Bool) (h : 2 * index.val + 1 ≤ U32.max) :
    compile.capture_slot_index index closing ⦃ slot =>
      slot.val = 2 * index.val + (if closing then 1 else 0) ⦄ := by
  unfold compile.capture_slot_index
  apply spec_bind (U32.mul_spec (x := 2#u32) (y := index) (by scalar_tac))
  intro twice hv
  cases closing <;> simp only [lift, core.convert.num.FromU32Bool.from, bind_ok,
    Bool.false_eq_true, ↓reduceIte]
  all_goals
    apply spec_mono
    · apply U32.add_spec
      scalar_tac
    · intro out hout
      scalar_tac

theorem should_expand_template_refines (dollar : Option Usize) :
    replace.should_expand_template dollar = .ok dollar.isSome := by
  cases dollar <;> rfl

/-- The substring search can return any legal start, not just byte zero. The
    two procedures are parameters of the extraction; this does not assert a
    verification of memchr or memmem. -/
theorem select_literal_match_refines {W S : Type} (wholeCall : core.ops.function.Fn W Unit Bool)
    (findCall : core.ops.function.Fn S Unit (Option Usize)) (latest : Usize) (whole : W) (find : S) :
    exec.select_literal_match wholeCall findCall latest whole find =
      if latest = 0#usize then wholeCall.call whole ()
      else (do
        let offset ← findCall.call find ()
        Result.ok offset.isSome) := by
  have test : (fun offset : Option Usize => Result.ok (core.option.Option.is_some offset)) =
      (fun offset : Option Usize => Result.ok offset.isSome) := by
    funext offset
    cases offset <;> rfl
  simp only [exec.select_literal_match, test]

/-- The production coalescer can skip only an immediately preceding equal mask;
    None is a barrier, not an implicitly successful assertion. -/
theorem coalesce_empty_width_refines (previous current : Option U8) :
    compile.coalesce_empty_width previous current = .ok
      (previous.isSome && previous == current) := by
  cases previous <;> cases current <;> simp [compile.coalesce_empty_width]
  rename_i a b
  by_cases h : a = b <;> simp [h]

/-- Two identical assertions at one cursor leave exactly the same continuation
    and capture state as one. The predicate is read-only and no instruction
    occurs between the two checks. This covers every assertion context/mask. -/
theorem coalesce_empty_width_sound {α : Type} (test : U8 → Bool) (a b : U8) (state : α)
    (h : compile.coalesce_empty_width (some a) (some b) = .ok true) :
    ((if test a then some state else none).filter (fun _ => test b)) =
      (if test a then some state else none) := by
  have he : a = b := by simpa [compile.coalesce_empty_width] using h
  subst b
  cases test a <;> rfl

#print axioms simple_escape_refines
#print axioms dot_opcode_refines
#print axioms repeat_branch_order_refines
#print axioms capture_slot_index_refines
#print axioms should_expand_template_refines
#print axioms select_literal_match_refines
#print axioms coalesce_empty_width_refines
#print axioms coalesce_empty_width_sound

end GoRegexSpec.Aeneas
