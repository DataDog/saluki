import GoRegexSpec.GoExtract.GoRefinement
import GoRegexSpec.Aeneas.RustMirRefinement
import GoRegexSpec.Aeneas.ScannerRefinement
import GoRegexSpec.Aeneas.DecisionRefinement

open Aeneas Aeneas.Std Aeneas.Std.Result Aeneas.Std.WP
open private assertion from GoRegexSpec.PikeVM
open private byteChar is_word_refines emptyWidthSpec basicMatch rune from GoRegexSpec.Aeneas.RustMirRefinement

namespace GoRegexSpec.GoExtract

theorem go_rust_isWordChar (b : U8) :
    GoRegexMIR.exec.is_word b = .ok (Syntax.IsWordChar (runeValue (byteChar b).val)) := by
  rw [is_word_refines, isWordChar_refines]

theorem go_rust_matchRune1 (literal r : U32) :
    GoRegexMIR.prog.matches_basic .Rune1 literal r = .ok
      (Syntax.Inst.MatchRune id ⟨7, 0, 0, [runeValue (UInt32.ofBitVec literal.bv)]⟩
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

theorem go_rust_dot_opcode (dotNL : Bool) (r : U32)
    (notEof : r ≠ GoRegexMIR.prog.END_OF_INPUT) :
    (do
      let op ← GoRegexMIR.compile.dot_opcode dotNL
      GoRegexMIR.prog.matches_basic op 0#u32 r) =
      .ok (Syntax.matchRune ⟨if dotNL then 6 else 5, []⟩ (runeValue (UInt32.ofBitVec r.bv))) := by
  simp only [GoRegexSpec.Aeneas.dot_opcode_refines, GoRegexSpec.Aeneas.matches_basic_refines]
  obtain ⟨any, notNL⟩ := astAny_refines (UInt32.ofBitVec r.bv)
  cases dotNL <;> simp_all [basicMatch, rune]

private abbrev runeInt (r : U32) : Int := Int.ofNat r.val

/-- A four-member orbit exercises the packed three comparisons and the
    production dynamic lookup on the fourth rune. `foldCall` must agree with
    Go's successor at that rune; this is a separate table-lookup obligation. -/
theorem go_rust_matchRuneFold {F : Type} (foldCall : core.ops.function.Fn F U32 U32) (f : F)
    (goFold : Int → Int) (first second third fourth arg input : U32)
    (chain : FoldChain goFold (runeInt first) (goFold (runeInt first))
      [runeInt second, runeInt third, runeInt fourth])
    (decoded : arg &&& ~~~(2097152#u32) = third)
    (long : arg &&& 2097152#u32 ≠ 0#u32)
    (notEof : input ≠ GoRegexMIR.prog.END_OF_INPUT)
    (fourthLookup : foldCall.call f third = .ok fourth) :
    GoRegexMIR.prog.matches_fold foldCall first second arg input f =
      .ok (Syntax.Inst.MatchRune goFold ⟨7, 0, 1, [runeInt first]⟩ (runeInt input)) := by
  rw [matchRune_fold_refines goFold _ _ _ (by change 3 < 0x110001; decide) chain]
  have eq (a b : U32) : runeInt a = runeInt b ↔ a = b :=
    ⟨fun h => UScalar.eq_of_val_eq (Int.ofNat_inj.mp h), fun h => h ▸ rfl⟩
  have packed : GoRegexMIR.prog.LONG_FOLD = .ok 2097152#u32 := by
    unfold GoRegexMIR.prog.LONG_FOLD
    rfl
  have members : (runeInt input == runeInt first ||
      [runeInt second, runeInt third, runeInt fourth].contains (runeInt input)) =
      (input == first || input == second || input == third || input == fourth) := by
    apply Bool.eq_iff_iff.mpr
    simp only [Bool.or_eq_true, beq_iff_eq, List.contains_iff_mem, List.mem_cons,
      List.not_mem_nil, or_false, eq, or_assoc]
  rw [members]
  simp only [GoRegexMIR.prog.matches_fold, packed, lift, bind_ok, decoded]
  by_cases h₁ : input = first
  · simp [h₁]
  by_cases h₂ : input = second
  · simp [h₂]
  by_cases h₃ : input = third
  · simp [h₃]
  by_cases h₄ : input = fourth
  · subst input
    simp [h₁, h₂, h₃, long, notEof, fourthLookup]
  · have h₄' : fourth ≠ input := Ne.symm h₄
    simp [h₁, h₂, h₃, h₄, h₄', long, notEof, fourthLookup]

#print axioms go_rust_matchRuneFold

export GoRegexSpec.Aeneas (simple_escape_refines repeat_branch_order_refines capture_slot_index_refines
  should_expand_template_refines select_literal_match_refines)

#print axioms go_rust_dot_opcode

#print axioms go_rust_isWordChar
#print axioms go_rust_matchRune1
#print axioms go_rust_matchEmptyWidth
#print axioms go_rust_extract

end GoRegexSpec.GoExtract
