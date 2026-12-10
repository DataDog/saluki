import GoRegexSpec.Aeneas.GoRegex
import GoRegexSpec.GoExtract.GoRefinement

open Aeneas Aeneas.Std Result WP

namespace GoRegexSpec.Aeneas

open GoRegexSpec.GoExtract GoRegexMIR

/-- Encode a rune in the scalar representation used by Aeneas's Rust model. -/
abbrev foldRuneU32 (n : Nat) : U32 := ⟨BitVec.ofNat 32 n⟩

theorem foldRuneU32_val {n : Nat} (h : n < 2 ^ 32) : (foldRuneU32 n).val = n := by
  change n % (2 ^ 32) = n
  exact Nat.mod_eq_of_lt h

set_option maxRecDepth 12000 in
set_option maxHeartbeats 2000000 in
private theorem mirFoldRows_agree : unicode_tables.simple_fold_rows = goSimpleFoldRows :=
  beq_iff_eq.mp (by decide +kernel : (unicode_tables.simple_fold_rows == goSimpleFoldRows) = true)

set_option maxRecDepth 12000 in
set_option maxHeartbeats 8000000 in
private theorem mirFoldSlice : unicode_tables.SIMPLE_FOLD.val =
    goSimpleFoldRows.map (fun (a, b) => (foldRuneU32 a, foldRuneU32 b)) := by
  unfold unicode_tables.SIMPLE_FOLD
  rw [Array.val_to_slice, Array.make_val]
  exact congrArg (List.map (fun (a, b) => (foldRuneU32 a, foldRuneU32 b))) mirFoldRows_agree

private theorem mirFoldLength : unicode_tables.SIMPLE_FOLD.length = goSimpleFoldRows.length := by
  simp only [Slice.length, mirFoldSlice, List.length_map]

private theorem mirFoldIndex (i : Usize) (hi : i.val < goSimpleFoldRows.length) :
    unicode_tables.SIMPLE_FOLD.index_usize i ⦃ p =>
      p.1.val = goSimpleFoldRows[i.val].1 ∧ p.2.val = goSimpleFoldRows[i.val].2 ⦄ := by
  have h := Slice.index_usize_spec unicode_tables.SIMPLE_FOLD i (by rwa [mirFoldLength])
  apply WP.spec_mono h
  intro p hp
  have bounds := goSimpleFoldRows_bound (List.getElem_mem hi)
  have row : p = (foldRuneU32 goSimpleFoldRows[i.val].1, foldRuneU32 goSimpleFoldRows[i.val].2) := by
    rw [hp]
    simp [mirFoldSlice]
  rw [row]
  exact ⟨foldRuneU32_val (by have := bounds.1; omega), foldRuneU32_val (by have := bounds.2; omega)⟩

-- The search window contains every table entry that could match. Strict row
-- order justifies discarding each excluded half; its width proves termination.
private theorem mirFoldSearch (r : U32) (lo hi : Usize) (hlo : lo.val ≤ hi.val)
    (hhi : hi.val ≤ goSimpleFoldRows.length)
    (inside : ∀ j (hj : j < goSimpleFoldRows.length), goSimpleFoldRows[j].1 = r.val →
      lo.val ≤ j ∧ j < hi.val) :
    unicode_tables.simple_fold_search r lo hi ⦃ x => x.val = goSimpleFold r.val ⦄ := by
  rw [unicode_tables.simple_fold_search.eq_1]
  split
  · rename_i stop
    have hempty : hi.val ≤ lo.val := stop
    rw [WP.spec_ok, goSimpleFold_of_missing]
    intro s hs
    obtain ⟨j, hj, he⟩ := List.mem_iff_getElem.mp hs
    have hit := inside j hj (congrArg Prod.fst he)
    omega
  · rename_i running
    have hlt : lo.val < hi.val := Nat.lt_of_not_ge running
    step as ⟨width, hw, _⟩
    step as ⟨half, hh⟩
    step as ⟨mid, hm⟩
    have hmidLo : lo.val ≤ mid.val := by omega
    have hmidHi : mid.val < hi.val := by omega
    have hmid : mid.val < goSimpleFoldRows.length := by omega
    step with mirFoldIndex as ⟨p, hp, hq⟩
    change (if r = p.1 then ok p.2 else
      if r < p.1 then unicode_tables.simple_fold_search r lo mid
      else do
        let next ← mid + 1#usize
        unicode_tables.simple_fold_search r next hi) ⦃ x => x.val = goSimpleFold r.val ⦄
    split
    · rename_i hit
      rw [WP.spec_ok, hq]
      have eqKey : goSimpleFoldRows[mid.val].1 = r.val := hp.symm.trans (congrArg UScalar.val hit.symm)
      have mem : (r.val, goSimpleFoldRows[mid.val].2) ∈ goSimpleFoldRows := by
        rw [← eqKey, Prod.mk.eta]
        exact List.getElem_mem hmid
      exact (goSimpleFold_of_mem mem).symm
    · rename_i miss
      split
      · rename_i left
        have left' : r.val < p.1.val := left
        apply mirFoldSearch r lo mid hmidLo (by omega)
        intro j hj hit
        obtain ⟨a, b⟩ := inside j hj hit
        refine ⟨a, ?_⟩
        by_contra! h
        rcases Nat.eq_or_lt_of_le h with rfl | h
        · omega
        · have ordered := goSimpleFoldRows_ordered.rel_getElem_of_lt hmid hj h
          omega
      · rename_i right
        have neq : r.val ≠ p.1.val := fun he => miss (UScalar.eq_of_val_eq he)
        have right' : ¬ r.val < p.1.val := right
        step as ⟨next, hn⟩
        change next.val = mid.val + 1 at hn
        apply mirFoldSearch r next hi (by omega) hhi
        intro j hj hit
        obtain ⟨a, b⟩ := inside j hj hit
        refine ⟨?_, b⟩
        by_contra! h
        have leMid : j ≤ mid.val := by omega
        rcases Nat.eq_or_lt_of_le leMid with rfl | h
        · omega
        · have ordered := goSimpleFoldRows_ordered.rel_getElem_of_lt hj hmid h
          omega
termination_by hi.val - lo.val
decreasing_by
  all_goals simp only [show (1#usize : Usize).val = 1 from rfl,
    show (2#usize : Usize).val = 2 from rfl] at *
  all_goals omega

set_option maxRecDepth 12000 in
set_option maxHeartbeats 2000000 in
private theorem asciiFold_agrees : (List.finRange 128).all
    (fun i => unicode_tables.ASCII_FOLD.val[i.val]!.val == goSimpleFold i.val) = true := by
  decide +kernel

private theorem mirSimpleFold (r : U32) :
    unicode_tables.simple_fold r ⦃ x => x.val = goSimpleFold r.val ⦄ := by
  unfold unicode_tables.simple_fold
  split
  · rename_i ascii
    have ha : r.val < 128 := ascii
    simp only [lift, bind_ok]
    have cast : (UScalar.cast .Usize r).val = r.val := U32.cast_Usize_val_eq r
    have length : unicode_tables.ASCII_FOLD.val.length = 128 := Array.length_eq _
    have hi : r.val < unicode_tables.ASCII_FOLD.val.length := by rwa [length]
    have hbound : (UScalar.cast .Usize r).val < unicode_tables.ASCII_FOLD.length := by rwa [cast]
    step with Array.index_usize_spec as ⟨a, h⟩
    rw [core.convert.num.FromU32U16.from_val_eq, h]
    have good := List.all_eq_true.mp asciiFold_agrees ⟨r.val, ha⟩ (List.mem_finRange _)
    simpa only [cast, getElem!_pos unicode_tables.ASCII_FOLD.val r.val hi, beq_iff_eq] using good
  · have hlen : unicode_tables.SIMPLE_FOLD.len.val = goSimpleFoldRows.length := by
      simp [mirFoldLength]
    apply mirFoldSearch r 0#usize unicode_tables.SIMPLE_FOLD.len (by scalar_tac) (by omega)
    intro j hj hit
    exact ⟨Nat.zero_le j, by simpa [hlen] using hj⟩

/-- The production MIR lookup terminates and gives Go's successor on every valid rune. -/
theorem simple_fold_refines (r : U32) (valid : r.val < 0x110000) :
    unicode_tables.simple_fold r = .ok (foldRuneU32 (goSimpleFold r.val)) := by
  have h := mirSimpleFold r
  have hb := goSimpleFold_bound valid
  generalize unicode_tables.simple_fold r = result at h ⊢
  induction result using Result.cases with
  | ret x =>
    apply congrArg Result.ok
    exact UScalar.eq_of_val_eq ((WP.spec_ok x).mp h |>.trans (foldRuneU32_val (by omega)).symm)
  | vis e k => exact ((WP.spec_vis e k).mp h).elim
  | div => exact (WP.spec_div.mp h).elim

#print axioms foldRuneU32_val
#print axioms mirFoldRows_agree
#print axioms mirFoldSlice
#print axioms mirFoldLength
#print axioms mirFoldIndex
#print axioms mirFoldSearch
#print axioms asciiFold_agrees
#print axioms mirSimpleFold
#print axioms simple_fold_refines

end GoRegexSpec.Aeneas
