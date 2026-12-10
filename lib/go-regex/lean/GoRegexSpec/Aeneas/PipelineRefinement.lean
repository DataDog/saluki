import Lean
import GoRegexSpec.Aeneas.GoRegex
import GoRegexSpec.Syntax

open Aeneas Aeneas.Std GoRegexMIR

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

end GoRegexSpec.Aeneas
