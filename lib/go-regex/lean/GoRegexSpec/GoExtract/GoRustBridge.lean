import GoRegexSpec.GoExtract.GoRefinement
import GoRegexSpec.Aeneas.RustMirRefinement
import GoRegexSpec.Aeneas.ScannerRefinement

open Aeneas Aeneas.Std Aeneas.Std.Result Aeneas.Std.WP
open private assertion from GoRegexSpec.PikeVM
open private byteChar is_word_refines emptyWidthSpec from GoRegexSpec.Aeneas.RustMirRefinement

namespace GoRegexSpec.GoExtract

theorem go_rust_isWordChar (b : U8) :
    GoRegexMIR.exec.is_word b = .ok (Syntax.IsWordChar (runeValue (byteChar b).val)) := by
  rw [is_word_refines, isWordChar_refines]

theorem go_rust_matchRune1 (fold : Int → Int) (literal r : U32) :
    GoRegexMIR.prog.matches_basic .Rune1 literal r = .ok
      (Syntax.Inst.MatchRune fold ⟨7, 0, 0, [runeValue (UInt32.ofBitVec literal.bv)]⟩
        (runeValue (UInt32.ofBitVec r.bv))) := by
  rw [GoRegexSpec.Aeneas.matches_basic_refines, matchRune_literal_refines]
  rfl

theorem go_rust_matchEmptyWidth (prev next : Option U8) (kind : EmptyWidth) (i : Syntax.Inst)
    (tag : UInt8.ofNat i.Arg.toNat = widthFlag kind) :
    GoRegexMIR.exec.match_empty_width prev next ⟨(widthFlag kind).toBitVec⟩ =
      .ok ((i.MatchEmptyWidth (runeAt (prev.map byteChar)) (runeAt (next.map byteChar))).getD false) := by
  rw [GoRegexSpec.Aeneas.match_empty_width_refines, matchEmptyWidth_refines i kind _ _ tag]
  have eqBits (a b : U8) : (a == b) = (a.bv == b.bv) := by
    apply Bool.eq_iff_iff.mpr
    simp [UScalar.eq_equiv_bv_eq]
  cases kind <;> simp [emptyWidthSpec, widthFlag, widthAssertion, assertion, eqBits]
  all_goals
    cases (prev.map byteChar).any (fun c => CharClass.asciiWord c.val) <;>
    cases (next.map byteChar).any (fun c => CharClass.asciiWord c.val) <;> decide

private abbrev octet (b : U8) : UInt8 := UInt8.ofNat b.val
private abbrev utf8 (cs : List Char) : List UInt8 := cs.flatMap String.utf8EncodeChar

/-- The Rust scanner and numeric parser agree with the extracted Go scanner.
    The Rust iterator supplies each classified UTF-8 rune and byte width. -/
theorem go_rust_extract {σ : Type _} {it : core.iter.traits.iterator.Iterator σ (Option (Usize × Usize))}
    (state : σ) (bytes : Slice U8) (braced : Bool) (cs : List Char) (text : String)
    (body : (braced, cs) = (match text.toList with
      | '{' :: tail => (true, tail)
      | _ => (false, text.toList)))
    (encoded : bytes.val.map octet = utf8 cs)
    (input : GoRegexSpec.Aeneas.ClassifiedNameInput it state 0 cs) :
    let go := (extractedReference (Regexp.extract unicodeLetter unicodeDigit text.toList)).map
      (fun (ref, rest) => (ref, String.ofList rest))
    GoRegexMIR.replace.reference_bounds it bytes state braced ⦃ bounds =>
      match bounds with
      | none => go = none
      | some (endOffset, suffixStart) =>
        endOffset.val ≤ suffixStart.val ∧ suffixStart.val ≤ bytes.length ∧
        ∃ nameText suffix : String,
          (bytes.val.take endOffset.val).map octet = nameText.toUTF8.data.toList ∧
          (bytes.val.drop suffixStart.val).map octet = suffix.toUTF8.data.toList ∧
          ∀ nameBytes : Slice U8, nameBytes.val = bytes.val.take endOffset.val →
            GoRegexMIR.replace.parse_group_index nameBytes ⦃ index =>
              (some ((match index with
                | some n => GroupRef.index n.val
                | none => GroupRef.name nameText), suffix)) = go ⦄ ⦄ := by
  simpa only [extract_refines] using!
    GoRegexSpec.Aeneas.extract_kernels_refine state bytes braced cs text body encoded input

#print axioms go_rust_isWordChar
#print axioms go_rust_matchRune1
#print axioms go_rust_matchEmptyWidth
#print axioms go_rust_extract

end GoRegexSpec.GoExtract
