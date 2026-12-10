import GoRegexSpec.GoExtract.GoRefinement
import GoRegexSpec.Aeneas.RustMirRefinement
import GoRegexSpec.Aeneas.ScannerRefinement
import GoRegexSpec.Aeneas.DecisionRefinement
import GoRegexSpec.Aeneas.SimpleFoldRefinement
import GoRegexSpec.Aeneas.InstRefinement
import GoRegexSpec.Aeneas.CharClassRefinement

open Aeneas Aeneas.Std Aeneas.Std.Result Aeneas.Std.WP
open private assertion from GoRegexSpec.PikeVM
open private byteChar is_word_refines emptyWidthSpec basicMatch rune from GoRegexSpec.Aeneas.RustMirRefinement
open private packInline unpackPack from GoRegexSpec.Aeneas.InstRefinement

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

theorem go_rust_matchClass (r : U32) (ranges : Slice U32) (rs : CharClass)
    (enc : ranges.val = rs.flatMap (fun p => [⟨p.1.toBitVec⟩, ⟨p.2.toBitVec⟩]))
    (valid : ∀ p ∈ rs, p.1 ≤ p.2) (ordered : rs.Pairwise (fun a b => a.2 < b.1)) :
    GoRegexMIR.prog.matches_class r ranges = .ok
      (Syntax.Inst.MatchRune id ⟨7, 0, 0, classRunes rs⟩ (runeValue (UInt32.ofBitVec r.bv))) := by
  rw [GoRegexSpec.Aeneas.matches_class_refines r ranges rs enc valid ordered,
    matchRune_class_refines _ rs valid ordered]

#print axioms go_rust_matchClass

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

open GoRegexSpec.Aeneas (foldRuneU32 foldRuneU32_val simple_fold_refines)

private abbrev runeInt (r : U32) : Int := Int.ofNat r.val
private abbrev longFoldBit : U32 := 2097152#u32
private abbrev encodeFold (third : U32) (long : Bool) : U32 :=
  if long then third ||| longFoldBit else third

private theorem foldBitFields (third : U32) (valid : third.val < 0x110000) (long : Bool) :
    encodeFold third long &&& ~~~longFoldBit = third ∧
    encodeFold third long &&& longFoldBit = (if long then longFoldBit else 0#u32) := by
  have zero : third.bv.getLsbD 21 = false := by
    have bound : third.bv.toNat < 2 ^ 21 := by change third.val < 2 ^ 21; omega
    exact (BitVec.toNat_lt_iff_getLsbD_eq_false 21 (by decide)).mp bound 0
  have maskAt (i : Nat) : longFoldBit.bv.getLsbD i = decide (i = 21) := by
    change (BitVec.twoPow 32 21).getLsbD i = _
    rw [BitVec.getLsbD_twoPow]
    simp only [Nat.reduceLT, decide_true, Bool.true_and, eq_comm]
  have zeroMask : (0#u32 : U32).bv = 0#32 := rfl
  constructor <;> apply U32.bv_eq_imp_eq <;> apply BitVec.eq_of_getLsbD_eq <;> intro i hi
  all_goals
    change i < 32 at hi
    cases long <;> by_cases h : i = 21 <;> simp only [encodeFold, Bool.false_eq_true, ite_false,
      ite_true, UScalar.bv_and, UScalar.bv_not, UScalar.bv_or, BitVec.getLsbD_and, BitVec.getLsbD_or,
      BitVec.getLsbD_not, maskAt, zeroMask] <;>
      first | (subst i; simp [zero, ← BitVec.getLsbD_eq_getElem]) | simp [h, hi]

private theorem packedFold_refines (first second third input : U32) (long : Bool)
    (valid : third.val < 0x110000) (notEof : input ≠ GoRegexMIR.prog.END_OF_INPUT) :
    GoRegexMIR.prog.matches_fold GoRegexMIR.P.Insts.CoreOpsFunctionFnTupleU32U32 first second
      (encodeFold third long) input GoRegexMIR.unicode_tables.simple_fold = .ok
      (input == first || input == second || input == third ||
        (long && input == foldRuneU32 (goSimpleFold third.val))) := by
  obtain ⟨decoded, flag⟩ := foldBitFields third valid long
  have packed : GoRegexMIR.prog.LONG_FOLD = .ok longFoldBit := by
    unfold GoRegexMIR.prog.LONG_FOLD
    rfl
  simp only [GoRegexMIR.prog.matches_fold, packed, lift, bind_ok, decoded, flag]
  have eqTest (u v : U32) : decide (u = v) = (v == u) := by
    apply Bool.eq_iff_iff.mpr
    exact ⟨fun h => beq_iff_eq.mpr (of_decide_eq_true h).symm,
      fun h => decide_eq_true (beq_iff_eq.mp h).symm⟩
  by_cases h₁ : input = first
  · simp [h₁]
  by_cases h₂ : input = second
  · simp [h₂]
  by_cases h₃ : input = third
  · simp [h₃]
  have firstMiss := beq_eq_false_iff_ne.mpr h₁
  have secondMiss := beq_eq_false_iff_ne.mpr h₂
  have thirdMiss := beq_eq_false_iff_ne.mpr h₃
  have eof : (input != GoRegexMIR.prog.END_OF_INPUT) = true := by simp [notEof]
  have setBit : (longFoldBit != 0#u32) = true := by decide
  have noBit : ((0#u32 : U32) != 0#u32) = false := by decide
  have lookup : GoRegexMIR.P.Insts.CoreOpsFunctionFnTupleU32U32.call
      GoRegexMIR.unicode_tables.simple_fold third = .ok (foldRuneU32 (goSimpleFold third.val)) :=
    simple_fold_refines third valid
  cases long <;> simp only [h₁, h₂, h₃, firstMiss, secondMiss, thirdMiss, eof, setBit, noBit, lookup,
    ite_false, ite_true, Bool.false_eq_true, Bool.false_and, Bool.true_and, Bool.false_or, bind_ok,
    eqTest]

/-- Composition of the compiler's pure field selection, packed constructor and dispatcher. -/
noncomputable def foldedLiteralKernel (first input : U32) : Result Bool := do
  let fields ← GoRegexMIR.compile.fold_literal_inst first
  let (op, arg, start, packed) := fields.getD (.Rune1, first, 0#u32, 0#u32)
  let inst ← GoRegexMIR.prog.Inst.new op arg start packed
  let tag ← GoRegexMIR.prog.Inst.impl.op inst
  GoRegexMIR.prog.Inst.matches inst tag input (Slice.new U32)

private theorem foldLiteralFields_refines (first : U32) (valid : first.val < 0x110000) :
    let r := first.val
    let a := goSimpleFold r
    let b := goSimpleFold a
    let c := goSimpleFold b
    GoRegexMIR.compile.fold_literal_inst first =
      .ok (if a = r then none else some (.RuneFold, first, foldRuneU32 a,
        encodeFold (foldRuneU32 b) (b != r && c != r))) := by
  dsimp only
  have av := goSimpleFold_bound valid
  have bv := goSimpleFold_bound av
  have cv := goSimpleFold_bound bv
  have av' : (foldRuneU32 (goSimpleFold first.val)).val = goSimpleFold first.val :=
    foldRuneU32_val (by omega)
  have bv' : (foldRuneU32 (goSimpleFold (goSimpleFold first.val))).val = goSimpleFold (goSimpleFold first.val) :=
    foldRuneU32_val (by omega)
  have cv' : (foldRuneU32 (goSimpleFold (goSimpleFold (goSimpleFold first.val)))).val =
      goSimpleFold (goSimpleFold (goSimpleFold first.val)) := foldRuneU32_val (by omega)
  have same (x : U32) (n : Nat) (h : x.val = n) : (x = first) ↔ n = first.val :=
    ⟨fun e => h ▸ congrArg UScalar.val e, fun e => UScalar.eq_of_val_eq (h.trans e)⟩
  have bits (x : U32) (n : Nat) (h : x.val = n) : (x != first) = (n != first.val) := by
    have eq : (x == first) = (n == first.val) := Bool.eq_iff_iff.mpr (by simp [same x n h])
    exact congrArg (!·) eq
  simp only [GoRegexMIR.compile.fold_literal_inst, simple_fold_refines first valid, bind_ok]
  by_cases ha : goSimpleFold first.val = first.val
  · rw [ite_eq_left ((same _ _ av').mpr ha), ite_eq_left ha]
  · rw [ite_eq_right (fun h => ha ((same _ _ av').mp h)), ite_eq_right ha]
    have lookupB : GoRegexMIR.unicode_tables.simple_fold (foldRuneU32 (goSimpleFold first.val)) =
        .ok (foldRuneU32 (goSimpleFold (goSimpleFold first.val))) := by
      have h := simple_fold_refines (foldRuneU32 (goSimpleFold first.val)) (by rw [av']; exact av)
      rwa [av'] at h
    have lookupC : GoRegexMIR.unicode_tables.simple_fold (foldRuneU32 (goSimpleFold (goSimpleFold first.val))) =
        .ok (foldRuneU32 (goSimpleFold (goSimpleFold (goSimpleFold first.val)))) := by
      have h := simple_fold_refines (foldRuneU32 (goSimpleFold (goSimpleFold first.val))) (by rw [bv']; exact bv)
      rwa [bv'] at h
    simp only [lookupB, bind_ok, bits _ _ bv', lookupC, bits _ _ cv']
    generalize (goSimpleFold (goSimpleFold first.val) != first.val) = b
    generalize (goSimpleFold (goSimpleFold (goSimpleFold first.val)) != first.val) = c
    have mask : GoRegexMIR.prog.LONG_FOLD = .ok longFoldBit := by
      unfold GoRegexMIR.prog.LONG_FOLD
      rfl
    have mul0 : (core.convert.num.FromU32Bool.from false * longFoldBit : Result U32) = .ok 0#u32 := rfl
    have mul1 : (core.convert.num.FromU32Bool.from true * longFoldBit : Result U32) = .ok longFoldBit := rfl
    have or0 (x : U32) : x ||| 0#u32 = x := by
      apply U32.bv_eq_imp_eq; exact BitVec.or_zero
    cases b <;> cases c <;>
      simp only [Bool.false_eq_true, Bool.false_and, Bool.true_and, ite_true, ite_false, mask,
        lift, bind_ok, mul0, mul1, or0, encodeFold]

set_option maxRecDepth 4000 in
private theorem foldedLiteralKernel_refines (first input : U32) (valid : first.val < 0x110000) :
    let r := first.val
    let a := goSimpleFold r
    let b := goSimpleFold a
    let c := goSimpleFold b
    foldedLiteralKernel first input =
      (if a = r then GoRegexMIR.prog.matches_basic .Rune1 first input else
        GoRegexMIR.prog.matches_fold GoRegexMIR.P.Insts.CoreOpsFunctionFnTupleU32U32 first
          (foldRuneU32 a) (encodeFold (foldRuneU32 b) (b != r && c != r)) input
          GoRegexMIR.unicode_tables.simple_fold) := by
  let a := goSimpleFold first.val
  let b := goSimpleFold a
  let c := goSimpleFold b
  let long := b != first.val && c != first.val
  have bv : b < 0x110000 := goSimpleFold_bound (goSimpleFold_bound valid)
  have bv' : (foldRuneU32 b).val = b := foldRuneU32_val (by omega)
  have bound : (encodeFold (foldRuneU32 b) long).val < 2 ^ 24 := by
    have under : (foldRuneU32 b).bv.toNat < 2^24 := by change (foldRuneU32 b).val < _; omega
    change (encodeFold (foldRuneU32 b) long).bv.toNat < 2^24
    rw [BitVec.toNat_lt_iff_getLsbD_eq_false 24 (by decide)] at under ⊢
    intro j
    have top (j : Nat) : longFoldBit.bv.getLsbD (24 + j) = false := by
      change (BitVec.twoPow 32 21).getLsbD (24 + j) = false
      simp only [BitVec.getLsbD_twoPow]
      have h : 24 + j ≠ 21 := by omega
      simp [Ne.symm h]
    cases long <;> simp only [encodeFold, Bool.false_eq_true, ite_false, ite_true, UScalar.bv_or,
      BitVec.getLsbD_or, under, top, Bool.or_false]
  dsimp only
  unfold foldedLiteralKernel
  rw [foldLiteralFields_refines first valid]
  by_cases ha : a = first.val
  · rw [ite_eq_left ha, ite_eq_left ha]
    rw [bind_ok]
    change (do
      let i ← GoRegexMIR.prog.Inst.new .Rune1 first 0#u32 0#u32
      let tag ← GoRegexMIR.prog.Inst.impl.op i
      GoRegexMIR.prog.Inst.matches i tag input (Slice.new U32)) = _
    rw [GoRegexSpec.Aeneas.inst_new_refines .Rune1 first 0#u32 0#u32 (by decide)]
    simp only [bind_tc_eq, bind_ok, GoRegexMIR.prog.Inst.impl.op, GoRegexMIR.prog.Inst.matches]
  · rw [ite_eq_right ha, ite_eq_right ha]
    rw [bind_ok]
    change (do
      let i ← GoRegexMIR.prog.Inst.new .RuneFold first (foldRuneU32 a) (encodeFold (foldRuneU32 b) long)
      let tag ← GoRegexMIR.prog.Inst.impl.op i
      GoRegexMIR.prog.Inst.matches i tag input (Slice.new U32)) = _
    rw [GoRegexSpec.Aeneas.inst_new_refines _ _ _ _ bound]
    simp only [bind_tc_eq, bind_ok, GoRegexMIR.prog.Inst.impl.op, GoRegexMIR.prog.Inst.matches,
      GoRegexSpec.Aeneas.inst_inline_refines, unpackPack _ _ _ _ _ bound]
    rfl

/-- On every Unicode code point, the Rust packed test and extracted Go's
    FoldCase literal agree, with the actual successor tables on both sides. -/
theorem go_rust_matchRuneFold (first input : U32)
    (firstValid : first.val < 0x110000) (inputValid : input.val < 0x110000) :
    foldedLiteralKernel first input =
      .ok (Syntax.Inst.MatchRune goRuneFold ⟨7, 0, 1, [runeInt first]⟩ (runeInt input)) := by
  let r := first.val
  let a := goSimpleFold r
  let b := goSimpleFold a
  let c := goSimpleFold b
  let d := goSimpleFold c
  have av : a < 0x110000 := goSimpleFold_bound firstValid
  have bv : b < 0x110000 := goSimpleFold_bound av
  have cv : c < 0x110000 := goSimpleFold_bound bv
  have av' : (foldRuneU32 a).val = a := foldRuneU32_val (by omega)
  have bv' : (foldRuneU32 b).val = b := foldRuneU32_val (by omega)
  have cv' : (foldRuneU32 c).val = c := foldRuneU32_val (by omega)
  have first' : foldRuneU32 r = first := UScalar.eq_of_val_eq (foldRuneU32_val (by omega))
  have safeEof : input ≠ GoRegexMIR.prog.END_OF_INPUT := by
    intro h
    rw [h, GoRegexMIR.prog.END_OF_INPUT] at inputValid
    change 4294967295 < 0x110000 at inputValid
    omega
  have eqRune (u v : U32) : (runeInt u == runeInt v) = (u == v) := by
    apply Bool.eq_iff_iff.mpr
    simp only [beq_iff_eq]
    exact ⟨fun h => UScalar.eq_of_val_eq (Int.ofNat.inj h), fun h => congrArg runeInt h⟩
  have fold_eq (n : Nat) (x : U32) (h : x.val = n) :
      (runeInt input == Int.ofNat n) = (input == x) := by
    rw [← h, eqRune]
  have stepA : goRuneFold (runeInt first) = Int.ofNat a := goRuneFold_nat r
  have stepB : goRuneFold (Int.ofNat a) = Int.ofNat b := goRuneFold_nat a
  have stepC : goRuneFold (Int.ofNat b) = Int.ofNat c := goRuneFold_nat b
  have stepD : goRuneFold (Int.ofNat c) = Int.ofNat d := goRuneFold_nat c
  rw [foldedLiteralKernel_refines first input firstValid]
  change (if a = r then GoRegexMIR.prog.matches_basic .Rune1 first input else
    GoRegexMIR.prog.matches_fold GoRegexMIR.P.Insts.CoreOpsFunctionFnTupleU32U32 first (foldRuneU32 a)
      (encodeFold (foldRuneU32 b) (b != r && c != r)) input GoRegexMIR.unicode_tables.simple_fold) = _
  by_cases ha : a = r
  · have chain : FoldChain goRuneFold (runeInt first) (goRuneFold (runeInt first)) [] :=
      stepA.trans (congrArg Int.ofNat ha)
    rw [matchRune_fold_refines _ _ _ [] (by decide) chain, ite_eq_left ha, eqRune]
    simp only [List.contains_nil, Bool.or_false, GoRegexMIR.prog.matches_basic]
    have eqTest : decide (input = first) = (input == first) := by
      apply Bool.eq_iff_iff.mpr
      simp only [decide_eq_true_eq, beq_iff_eq]
    rw [eqTest]
  · rw [ite_eq_right ha, packedFold_refines _ _ _ _ _ (by rw [bv']; exact bv) safeEof, bv']
    have na : Int.ofNat a ≠ runeInt first := fun h => ha (Int.ofNat.inj h)
    by_cases hb : b = r
    · have chain : FoldChain goRuneFold (runeInt first) (goRuneFold (runeInt first)) [Int.ofNat a] :=
        ⟨stepA, na, stepB.trans (congrArg Int.ofNat hb)⟩
      rw [matchRune_fold_refines _ _ _ [Int.ofNat a] (by change 1 < 0x110001; decide) chain, eqRune]
      simp only [List.contains_cons, List.contains_nil, Bool.or_false, fold_eq a _ av', hb, first',
        bne_self_eq_false, Bool.false_and, Bool.or_assoc]
      cases (input == first) <;> simp only [Bool.false_or, Bool.or_false, Bool.true_or]
    · have nb : Int.ofNat b ≠ runeInt first := fun h => hb (Int.ofNat.inj h)
      by_cases hc : c = r
      · have chain : FoldChain goRuneFold (runeInt first) (goRuneFold (runeInt first))
            [Int.ofNat a, Int.ofNat b] := ⟨stepA, na, stepB, nb, stepC.trans (congrArg Int.ofNat hc)⟩
        rw [matchRune_fold_refines _ _ _ [Int.ofNat a, Int.ofNat b]
          (by change 2 < 0x110001; decide) chain, eqRune]
        simp only [List.contains_cons, List.contains_nil, Bool.or_false, fold_eq a _ av', fold_eq b _ bv',
          hc, bne_self_eq_false, Bool.and_false, Bool.false_and, Bool.or_assoc]
      · have hd : d = r := by
          have ret : a = r ∨ b = r ∨ c = r ∨ d = r := goSimpleFold_returns r
          exact ret.resolve_left ha |>.resolve_left hb |>.resolve_left hc
        have nc : Int.ofNat c ≠ runeInt first := fun h => hc (Int.ofNat.inj h)
        have chain : FoldChain goRuneFold (runeInt first) (goRuneFold (runeInt first))
            [Int.ofNat a, Int.ofNat b, Int.ofNat c] :=
          ⟨stepA, na, stepB, nb, stepC, nc, stepD.trans (congrArg Int.ofNat hd)⟩
        rw [matchRune_fold_refines _ _ _ [Int.ofNat a, Int.ofNat b, Int.ofNat c]
          (by change 3 < 0x110001; decide) chain, eqRune]
        have flags : (b != r && c != r) = true := by
          simp only [bne, beq_eq_false_iff_ne.mpr hb, beq_eq_false_iff_ne.mpr hc, Bool.not_false, Bool.and_self]
        simp only [List.contains_cons, List.contains_nil, Bool.or_false, fold_eq a _ av', fold_eq b _ bv',
          fold_eq c _ cv', flags, Bool.true_and, Bool.or_assoc]
        rfl

#print axioms foldBitFields
#print axioms packedFold_refines
#print axioms foldLiteralFields_refines
#print axioms foldedLiteralKernel_refines
#print axioms go_rust_matchRuneFold

#print axioms go_rust_dot_opcode

#print axioms go_rust_isWordChar
#print axioms go_rust_matchRune1
#print axioms go_rust_matchEmptyWidth
#print axioms go_rust_extract

end GoRegexSpec.GoExtract
