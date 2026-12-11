import GoRegexSpec.Aeneas.SimpleFoldRefinement
import Batteries.Tactic.OpenPrivate
import GoRegexSpec.Proofs.ExtendedTheorems

open Aeneas Aeneas.Std Result WP
open GoRegexSpec.GoExtract GoRegexMIR
open private classHit classHit_after classHit_before classHit_narrow classHit_contains
  from GoRegexSpec.GoExtract.GoRefinement

namespace GoRegexSpec.Aeneas

private abbrev rs := goIsLetterOrDigitRows
private abbrev code (r : U32) : UInt32 := UInt32.ofBitVec r.bv

set_option maxRecDepth 12000 in
set_option maxHeartbeats 8000000 in
private theorem nameRows : unicode_tables.letter_or_digit_rows =
    rs.map (fun p => (p.1.toNat, p.2.toNat)) :=
  beq_iff_eq.mp (by decide +kernel : (unicode_tables.letter_or_digit_rows ==
    rs.map (fun p => (p.1.toNat, p.2.toNat))) = true)

private theorem codeInterval (p : UInt32 × UInt32) :
    (foldRuneU32 p.1.toNat, foldRuneU32 p.2.toNat) =
      (⟨p.1.toBitVec⟩, ⟨p.2.toBitVec⟩) := by
  rcases p with ⟨a,b⟩
  change ((⟨BitVec.ofNat 32 a.toNat⟩ : U32), (⟨BitVec.ofNat 32 b.toNat⟩ : U32)) = _
  simp only [UInt32.toNat, BitVec.ofNat_toNat, BitVec.setWidth_eq]

set_option maxRecDepth 12000 in
private theorem nameSlice : unicode_tables.LETTER_OR_DIGIT.val =
    rs.map (fun p => (⟨p.1.toBitVec⟩, ⟨p.2.toBitVec⟩)) := by
  unfold unicode_tables.LETTER_OR_DIGIT
  rw [Array.val_to_slice, Array.make_val, nameRows, List.map_map]
  apply List.map_congr_left
  intro p _
  exact codeInterval p

private theorem nameLength : unicode_tables.LETTER_OR_DIGIT.length = rs.length := by
  simp only [Slice.length, nameSlice, List.length_map]

set_option maxRecDepth 12000 in
private theorem nameValid : ∀ p ∈ rs, p.1 ≤ p.2 := by
  have h : rs.all (fun p => decide (p.1 ≤ p.2)) = true := by decide +kernel
  intro p hp
  exact of_decide_eq_true (List.all_eq_true.mp h p hp)

private def separated : CharClass → Bool
  | a :: b :: rest => decide (a.2 < b.1) && separated (b :: rest)
  | _ => true

private theorem ordered_of_separated (xs : CharClass) (valid : ∀ p ∈ xs, p.1 ≤ p.2)
    (h : separated xs = true) : xs.Pairwise (fun a b => a.2 < b.1) := by
  cases xs with
  | nil => exact .nil
  | cons a xs =>
    cases xs with
    | nil => simp
    | cons b xs =>
      change (decide (a.2 < b.1) && separated (b :: xs)) = true at h
      simp only [Bool.and_eq_true, decide_eq_true_eq] at h
      obtain ⟨ab, ht⟩ := h
      have htail := ordered_of_separated (b :: xs) (fun p hp => valid p (List.mem_cons_of_mem _ hp)) ht
      apply List.pairwise_cons.mpr ⟨?_, htail⟩
      intro y hy
      rcases List.mem_cons.mp hy with rfl | hy
      · exact ab
      · exact UInt32.lt_trans (UInt32.lt_of_lt_of_le ab
          (valid b (List.mem_cons_of_mem _ List.mem_cons_self))) ((List.pairwise_cons.mp htail).1 y hy)

set_option maxRecDepth 12000 in
private theorem nameOrdered : rs.Pairwise (fun a b => a.2 < b.1) :=
  ordered_of_separated rs nameValid (by decide +kernel)

private theorem nameIndex (i : Usize) (hi : i.val < rs.length) :
    unicode_tables.LETTER_OR_DIGIT.index_usize i ⦃ p =>
      code p.1 = rs[i.val].1 ∧ code p.2 = rs[i.val].2 ⦄ := by
  apply spec_mono (Slice.index_usize_spec _ i (by rwa [nameLength]))
  intro p hp
  rw [hp]
  simp only [nameSlice, List.getElem_map, code, and_self]

private theorem nameSearch (r : U32) (lo hi : Usize) (hl : lo.val ≤ hi.val)
    (bound : hi.val ≤ rs.length) : unicode_tables.letter_or_digit_search r lo hi ⦃ b =>
      b = true ↔ classHit (code r) rs lo.val hi.val ⦄ := by
  rw [unicode_tables.letter_or_digit_search.eq_1]
  split
  · rename_i done
    have h : hi.val ≤ lo.val := done
    rw [spec_ok]
    simp only [Bool.false_eq_true, false_iff]
    rintro ⟨i, _, h₁, h₂, _⟩
    omega
  · rename_i run
    have h : lo.val < hi.val := Nat.lt_of_not_ge run
    step as ⟨width, hw, _⟩
    step as ⟨half, hh⟩
    step as ⟨mid, hm⟩
    have hml : lo.val ≤ mid.val := by omega
    have hmh : mid.val < hi.val := by omega
    have hmb : mid.val < rs.length := by omega
    step with nameIndex as ⟨p, pl, ph⟩
    change (if r < p.1 then unicode_tables.letter_or_digit_search r lo mid else
      if p.2 < r then do
        let next ← mid + 1#usize
        unicode_tables.letter_or_digit_search r next hi
      else ok true) ⦃ b => b = true ↔ classHit (code r) rs lo.val hi.val ⦄
    split
    · rename_i below
      have low : code r < (rs[mid.val]'hmb).1 := pl ▸ below
      apply spec_mono (nameSearch r lo mid hml (by omega))
      intro b hb
      refine hb.trans (classHit_narrow (Nat.le_refl _) (by omega) ?_)
      intro i hib hlo _ out hit
      exact classHit_after nameValid nameOrdered hib hmb (by omega) low hit.1
    · rename_i notBelow
      split
      · rename_i above
        have high : (rs[mid.val]'hmb).2 < code r := ph ▸ above
        step as ⟨next, hn⟩
        apply spec_mono (nameSearch r next hi (by omega) bound)
        intro b hb
        refine hb.trans (classHit_narrow (by omega) (Nat.le_refl _) ?_)
        intro i hib _ hih out hit
        exact classHit_before nameValid nameOrdered hib hmb (by omega) high hit.2
      · rename_i notAbove
        rw [spec_ok]
        simp only [true_iff, eq_self]
        exact ⟨mid.val, hmb, hml, hmh,
          pl ▸ (show code p.1 ≤ code r from UInt32.not_lt.mp notBelow),
          ph ▸ (show code r ≤ code p.2 from UInt32.not_lt.mp notAbove)⟩
termination_by hi.val - lo.val
decreasing_by all_goals scalar_tac

private theorem asciiNameRows (r : UInt32) (h : r < 128) :
    CharClass.contains r rs = CharClass.asciiAlnum r := by
  have full : rs = (48, 57) :: (65, 90) :: (97, 122) :: (170, 170) :: rs.drop 4 := rfl
  have stop : r < (170 : UInt32) := UInt32.lt_trans h (by decide)
  calc
    CharClass.contains r rs = _ := congrArg (CharClass.contains r) full
    _ = _ := by
      simp only [CharClass.contains, CharClass.asciiAlnum, stop, ite_true,
        UInt32.lt_iff_toNat_lt, UInt32.le_iff_toNat_le, UInt32.reduceToNat]
      repeat' split
      all_goals (simp_all <;> omega)

/-- Go observes the runtime `unicode.IsLetter(r) || unicode.IsDigit(r)` for every rune,
    independently of the generated Rust table. The explicit underscore is regexp's rule. -/
theorem go_rust_isNameRune (r : U32) : GoRegexMIR.replace.is_name_rune r =
    .ok (code r == 95 || CharClass.contains (code r) goIsLetterOrDigitRows) := by
  have under : core.convert.num.FromU32U8.from (95#u8) = 95#u32 := rfl
  simp only [GoRegexMIR.replace.is_name_rune, under, lift, bind_ok]
  have eq : (code r == 95) = decide (r = 95#u32) := by
    apply Bool.eq_iff_iff.mpr
    simp only [beq_iff_eq, decide_eq_true_eq]
    constructor
    · intro h; exact U32.bv_eq_imp_eq _ _ (congrArg UInt32.toBitVec h)
    · rintro rfl; rfl
  by_cases underscore : r = 95#u32
  · subst r
    rfl
  · simp only [eq, underscore, decide_false, Bool.false_or, ite_false, unicode_tables.is_unicode_letter_or_digit]
    by_cases ascii : r < 128#u32
    · rw [ite_eq_left ascii, asciiNameRows (code r) ascii]
      simp only [CharClass.asciiAlnum, UInt32.le_iff_toNat_le, UInt32.reduceToNat]
      repeat' split
      all_goals
        simp_all <;> (first | scalar_tac | (congr 1 <;> (apply Bool.eq_iff_iff.mpr; simp; omega)))
    · rw [ite_eq_right ascii]
      have h := nameSearch r 0#usize unicode_tables.LETTER_OR_DIGIT.len
        (by scalar_tac) (by simp only [Slice.len_val, nameLength, Nat.le_refl])
      induction he : unicode_tables.letter_or_digit_search r 0#usize unicode_tables.LETTER_OR_DIGIT.len using Result.cases with
      | ret b =>
        apply congrArg Result.ok
        apply Bool.eq_iff_iff.mpr
        rw [he, spec_ok] at h
        have hz : (0#usize : Usize).val = 0 := rfl
        rw [hz, Slice.len_val, nameLength] at h
        exact h.trans (classHit_contains (code r) rs nameValid nameOrdered)
      | div => rw [he, WP.spec_div] at h; exact h.elim
      | vis e k => rw [he, WP.spec_vis] at h; exact h.elim

set_option maxRecDepth 12000 in
set_option maxHeartbeats 8000000 in
set_option cbv.maxSteps 500000 in
private theorem nameUnion : rs = CharClass.union goIsLetterRows goIsDigitRows := by
  apply beq_iff_eq.mp
  cbv

private theorem lower_order (xs : CharClass) (h : separated xs = true)
    (valid : ∀ p ∈ xs, p.1 ≤ p.2) : xs.Pairwise (fun a b => a.1 ≤ b.1) :=
  (ordered_of_separated xs valid h).imp_of_mem fun hx _ hab =>
    UInt32.le_trans (valid _ hx) (UInt32.le_of_lt hab)

set_option maxRecDepth 12000 in
set_option maxHeartbeats 8000000 in
private theorem lettersOrdered : goIsLetterRows.Pairwise (fun a b => a.1 ≤ b.1) := by
  apply lower_order _ (by decide +kernel)
  exact fun p hp => List.all_eq_true.mp (show goIsLetterRows.all (fun p => decide (p.1 ≤ p.2)) = true by
    decide +kernel) p hp |> of_decide_eq_true

set_option maxRecDepth 12000 in
set_option maxHeartbeats 8000000 in
private theorem digitsOrdered : goIsDigitRows.Pairwise (fun a b => a.1 ≤ b.1) := by
  apply lower_order _ (by decide +kernel)
  exact fun p hp => List.all_eq_true.mp (show goIsDigitRows.all (fun p => decide (p.1 ≤ p.2)) = true by
    decide +kernel) p hp |> of_decide_eq_true

/-- The predicate inlined by Go's `Regexp.extract`, instantiated with the two
    independently enumerated Go runtime categories, agrees with Rust on every scalar. -/
theorem is_name_rune_refines_go (c : Char) : replace.is_name_rune (⟨c.val.toBitVec⟩ : U32) =
    .ok (!((!CharClass.contains c.val goIsLetterRows && !CharClass.contains c.val goIsDigitRows) &&
      (c != Char.ofNat 95))) := by
  rw [go_rust_isNameRune]
  change Result.ok (c.val == 95 || CharClass.contains c.val rs) = _
  congr 1
  have under : (c == Char.ofNat 95) = (c.val == 95) := by
    apply Bool.eq_iff_iff.mpr
    rw [beq_iff_eq, beq_iff_eq, ← Char.val_inj]
    rfl
  have bound : c.val ≤ CharClass.maxRune := by
    have hv := c.valid
    simp [UInt32.isValidChar] at hv
    simp [CharClass.maxRune, UInt32.le_iff_toNat_le]
    omega
  have union : CharClass.contains c.val rs =
      (CharClass.contains c.val goIsLetterRows || CharClass.contains c.val goIsDigitRows) := by
    apply Bool.eq_iff_iff.mpr
    rw [nameUnion, GoRegexSpec.Proofs.class_union_contains, Bool.or_eq_true,
      GoRegexSpec.Proofs.class_contains_ordered _ _ lettersOrdered,
      GoRegexSpec.Proofs.class_contains_ordered _ _ digitsOrdered, and_iff_right bound]
  simp only [union, bne, under, Bool.not_and, Bool.not_not]
  ac_rfl

#print axioms nameRows
#print axioms ordered_of_separated
#print axioms nameSearch
#print axioms go_rust_isNameRune
#print axioms is_name_rune_refines_go

end GoRegexSpec.Aeneas
