import GoRegexSpec.GoExtract.GoRefinement

namespace GoRegexSpec.GoExtract

-- Decode the generated ASCII cycle format with structural folds, so each
-- source line can be compared by the kernel without native evaluation.
private def splitFoldData (separator : UInt8) (data : List UInt8) : List (List UInt8) :=
  let (word, words) := data.foldl (fun (word, words) c =>
    if c == separator then ([], word.reverse :: words) else (c :: word, words)) ([], [])
  (word.reverse :: words).reverse

private def foldDecimal (digits : List UInt8) : Option Nat :=
  if digits.isEmpty then none else
    digits.foldlM (fun n c =>
      if 48 ≤ c.toNat && c.toNat ≤ 57 then some (10 * n + (c.toNat - 48)) else none) 0

private def decodeFoldLine (line : String) : List (Nat × Nat) :=
  (splitFoldData 59 line.toUTF8.data.toList).flatMap fun cycle =>
    let rs := (splitFoldData 44 cycle).filterMap foldDecimal
    rs.zip (rs.drop 1 ++ rs.take 1)

private theorem consEqual {α : Type} {x y : α} {xs ys : List α}
    (a : x = y) (b : xs = ys) : x :: xs = y :: ys := by
  cases a; cases b; rfl

-- The elaborator supplies candidate literals only. Each line's equality is
-- kernel-checked, then the checked parts are assembled without reparsing the
-- source strings during the whole-table comparison.
set_option maxRecDepth 12000 in
set_option maxHeartbeats 2000000 in
open Lean Elab Command in
run_cmd do
  let mut parts := #[]
  let mut facts := #[]
  for line in UnicodeData.simpleFold do
    let i := parts.size
    let name := mkIdent (Name.mkSimple s!"decodedFoldPart{i}")
    let fact := mkIdent (Name.mkSimple s!"decodedFoldPart{i}_eq")
    let text := Syntax.mkStrLit line
    let rows ← (decodeFoldLine line).toArray.mapM fun (r, s) =>
      `(term| ($(Syntax.mkNumLit (toString r)), $(Syntax.mkNumLit (toString s))))
    elabCommand (← `(private def $name : List (Nat × Nat) := [$rows,*]))
    elabCommand (← `(private theorem $fact : decodeFoldLine $text = $name :=
      beq_iff_eq.mp (by decide +kernel : (decodeFoldLine $text == $name) = true)))
    parts := parts.push name
    facts := facts.push fact
  let table := mkIdent `decodedFoldParts
  let certificate := mkIdent `decodedFoldParts_eq
  elabCommand (← `(private def $table : List (List (Nat × Nat)) := [$parts,*]))
  let mut proof ← `(term| rfl)
  for fact in facts.toList.reverse do
    proof ← `(term| consEqual $fact $proof)
  elabCommand (← `(private theorem $certificate :
    UnicodeData.simpleFold.map decodeFoldLine = $table := $proof))

private def sortedFoldRows (rows : List (Nat × Nat)) : List (Nat × Nat) :=
  (Std.TreeMap.ofList rows).toList

private def specSimpleFoldRows : List (Nat × Nat) :=
  sortedFoldRows (UnicodeData.simpleFold.map decodeFoldLine).flatten

/-- The spec's successor, with identity for singleton and unassigned runes. -/
def specSimpleFold (r : Nat) : Nat := (Std.TreeMap.ofList specSimpleFoldRows).getD r r

set_option maxRecDepth 12000 in
set_option maxHeartbeats 2000000 in
private theorem foldRows_agree : specSimpleFoldRows = goSimpleFoldRows := by
  unfold specSimpleFoldRows
  rw [decodedFoldParts_eq]
  exact beq_iff_eq.mp (by decide +kernel : (sortedFoldRows decodedFoldParts.flatten == goSimpleFoldRows) = true)

/-- The complete nonidentity tables agree; all other code points use the same identity default. -/
theorem simpleFold_agrees (r : Nat) (_ : r < 0x110000) : specSimpleFold r = goSimpleFold r := by
  rw [specSimpleFold, foldRows_agree]
  rfl

#print axioms decodedFoldParts_eq
#print axioms foldRows_agree
#print axioms simpleFold_agrees

end GoRegexSpec.GoExtract
