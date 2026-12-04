import GoRegexSpec.Proofs.CostBounds
import GoRegexSpec.Proofs.ExpandAndTargets

namespace GoRegexSpec.Proofs

-- Use the frozen executable definitions without changing their exports.
open Lean Elab Command in
local elab "open_frozen" mod:ident ns:ident : command => do
  let hidden := Name.num (`_private.GoRegexSpec ++ mod.getId) 0 ++ ns.getId
  modifyScope fun scope => { scope with openDecls := .simple hidden [] :: scope.openDecls }

section Classes

open_frozen CharClass GoRegexSpec.CharClass
open CharClass (maxRune runeUniverse)

/-- Set membership without the early stop in `CharClass.contains`. -/
def IntervalMember (c : UInt32) (rs : CharClass) : Prop :=
  ∃ r ∈ rs, r.1 ≤ c ∧ c ≤ r.2

private theorem intervalMember_cons (c : UInt32) (r : Interval) (rs : CharClass) :
    IntervalMember c (r :: rs) ↔ (r.1 ≤ c ∧ c ≤ r.2) ∨ IntervalMember c rs := by
  simp only [IntervalMember, List.mem_cons]
  constructor
  · rintro ⟨a, rfl | h, ha, hb⟩
    · exact Or.inl ⟨ha, hb⟩
    · exact Or.inr ⟨a, h, ha, hb⟩
  · rintro (⟨ha, hb⟩ | ⟨a, h, ha, hb⟩)
    · exact ⟨r, Or.inl rfl, ha, hb⟩
    · exact ⟨a, Or.inr h, ha, hb⟩

private theorem intervalMember_append (c : UInt32) (a b : CharClass) :
    IntervalMember c (a ++ b) ↔ IntervalMember c a ∨ IntervalMember c b := by
  constructor
  · rintro ⟨r, h, hlo, hhi⟩
    rcases List.mem_append.mp h with h | h
    · exact Or.inl ⟨r, h, hlo, hhi⟩
    · exact Or.inr ⟨r, h, hlo, hhi⟩
  · rintro (⟨r, h, hlo, hhi⟩ | ⟨r, h, hlo, hhi⟩)
    · exact ⟨r, List.mem_append_left _ h, hlo, hhi⟩
    · exact ⟨r, List.mem_append_right _ h, hlo, hhi⟩

/-- The executable membership test implements set membership on ranges sorted by lower endpoint. -/
theorem class_contains_ordered (c : UInt32) (rs : CharClass)
    (horder : rs.Pairwise (fun a b => a.1 ≤ b.1)) :
    CharClass.contains c rs = true ↔ IntervalMember c rs := by
  induction rs with
  | nil => simp [CharClass.contains, IntervalMember]
  | cons r rs ih =>
    obtain ⟨lo, hi⟩ := r
    obtain ⟨hlo, hrs⟩ := List.pairwise_cons.mp horder
    rw [CharClass.contains, intervalMember_cons, ← ih hrs]
    by_cases h : c < lo
    · have htail : CharClass.contains c rs ≠ true := by
        intro hmem
        obtain ⟨r, hr, hrc, _⟩ := (ih hrs).mp hmem
        exact UInt32.not_le.mpr h (UInt32.le_trans (hlo r hr) hrc)
      simp [h, htail, UInt32.not_le.mpr h]
    · simp only [h, ite_false]
      by_cases hhi : c ≤ hi <;> simp [hhi, UInt32.not_lt.mp h]

private theorem rune_successor (x : UInt32) (hx : x ≤ maxRune) :
    (x + 1).toNat = x.toNat + 1 := by
  rw [UInt32.toNat_add]
  have h := UInt32.le_iff_toNat_le.mp hx
  change x.toNat ≤ 1114111 at h
  change (x.toNat + 1) % 4294967296 = x.toNat + 1
  exact Nat.mod_eq_of_lt (by omega)

private def clipRange (r : Interval) : Option Interval :=
  let hi := min r.2 maxRune
  if r.1 ≤ hi then some (r.1, hi) else none

private def mergeRange (acc : CharClass) (r : Interval) : CharClass :=
  match acc with
  | (a, b) :: rest => if r.1 ≤ b + 1 then (a, max b r.2) :: rest else r :: acc
  | [] => [r]

private theorem mergeRange_spec (c : UInt32) (acc : CharClass) (r : Interval)
    (hr : r.2 ≤ maxRune)
    (hcap : ∀ a ∈ acc, a.2 ≤ maxRune)
    (hsorted : acc.Pairwise (fun a b => b.1 ≤ a.1))
    (hlo : ∀ a ∈ acc, a.1 ≤ r.1) :
    (∀ a ∈ mergeRange acc r, a.2 ≤ maxRune ∧ a.1 ≤ r.1) ∧
    (mergeRange acc r).Pairwise (fun a b => b.1 ≤ a.1) ∧
    (IntervalMember c (mergeRange acc r) ↔ IntervalMember c acc ∨ (r.1 ≤ c ∧ c ≤ r.2)) := by
  obtain ⟨lo, hi⟩ := r
  cases acc with
  | nil => simp [mergeRange, IntervalMember, hr]
  | cons a rest =>
    obtain ⟨a, b⟩ := a
    have hab := hlo (a, b) List.mem_cons_self
    have hb := hcap (a, b) List.mem_cons_self
    have hrest : ∀ i ∈ rest, i.2 ≤ maxRune ∧ i.1 ≤ lo := fun i h =>
      ⟨hcap i (List.mem_cons_of_mem _ h), hlo i (List.mem_cons_of_mem _ h)⟩
    by_cases hjoin : lo ≤ b + 1
    · have hmax : ∀ n : UInt32, n ≤ max b hi ↔ n ≤ b ∨ n ≤ hi := by
        intro n
        change n ≤ (if b ≤ hi then hi else b) ↔ _
        split
        · rename_i h
          exact ⟨Or.inr, fun h' => h'.elim (fun hb => UInt32.le_trans hb h) id⟩
        · rename_i h
          exact ⟨Or.inl, fun h' => h'.elim id (fun hh => UInt32.le_trans hh (UInt32.le_of_lt (UInt32.not_le.mp h)))⟩
      have hmaxBound : max b hi ≤ maxRune := by
        change (if b ≤ hi then hi else b) ≤ maxRune
        split <;> assumption
      have hmerge : (a ≤ c ∧ c ≤ max b hi) ↔ (a ≤ c ∧ c ≤ b) ∨ (lo ≤ c ∧ c ≤ hi) := by
        rw [hmax]
        simp only [UInt32.le_iff_toNat_le, rune_successor _ hb] at hab hjoin ⊢
        omega
      rw [mergeRange, ite_eq_left hjoin]
      refine ⟨List.forall_mem_cons.mpr ⟨⟨hmaxBound, hab⟩, hrest⟩,
        List.pairwise_cons.mpr (List.pairwise_cons.mp hsorted), ?_⟩
      simp only [intervalMember_cons c (a, max b hi), intervalMember_cons c (a, b), hmerge]
      exact or_right_comm
    · rw [mergeRange, ite_eq_right hjoin]
      exact ⟨List.forall_mem_cons.mpr ⟨⟨hr, UInt32.le_refl _⟩, fun i h => ⟨hcap i h, hlo i h⟩⟩,
        List.pairwise_cons.mpr ⟨hlo, hsorted⟩,
        (intervalMember_cons _ _ _).trans or_comm⟩

private theorem mergeRanges_spec (c : UInt32) (rs acc : CharClass)
    (horder : rs.Pairwise (fun a b => a.1 ≤ b.1))
    (hcap : ∀ r ∈ rs, r.2 ≤ maxRune)
    (hacc : acc.Pairwise (fun a b => b.1 ≤ a.1))
    (haccCap : ∀ a ∈ acc, a.2 ≤ maxRune)
    (hlo : ∀ a ∈ acc, ∀ r ∈ rs, a.1 ≤ r.1) :
    let merged := rs.foldl mergeRange acc
    merged.Pairwise (fun a b => b.1 ≤ a.1) ∧
    (IntervalMember c merged ↔ IntervalMember c acc ∨ IntervalMember c rs) := by
  induction rs generalizing acc with
  | nil => simpa [IntervalMember] using hacc
  | cons r rs ih =>
    obtain ⟨hhead, htail⟩ := List.pairwise_cons.mp horder
    obtain ⟨hnew, hsorted, hmem⟩ := mergeRange_spec c acc r (hcap r List.mem_cons_self)
      haccCap hacc (fun a ha => hlo a ha r List.mem_cons_self)
    obtain ⟨hs, hm⟩ := ih (mergeRange acc r) htail (fun x h => hcap x (List.mem_cons_of_mem _ h))
      hsorted (fun a h => (hnew a h).1) (fun a ha x hx => UInt32.le_trans (hnew a ha).2 (hhead x hx))
    refine ⟨hs, hm.trans ?_⟩
    rw [hmem, intervalMember_cons]
    exact or_assoc

/-- Normalization preserves precisely the input intervals' members in Go's rune universe. -/
theorem class_normalize_contains (c : UInt32) (rs : CharClass) :
    CharClass.contains c (CharClass.normalize rs) = true ↔ c ≤ maxRune ∧ IntervalMember c rs := by
  let sorted := (rs.filterMap clipRange).mergeSort (fun a b => a.1 ≤ b.1)
  have hsorted : sorted.Pairwise (fun a b => a.1 ≤ b.1) := by
    apply List.Pairwise.imp (fun h => of_decide_eq_true h)
    apply List.pairwise_mergeSort
    · intro a b d hab hbd
      exact decide_eq_true (UInt32.le_trans (of_decide_eq_true hab) (of_decide_eq_true hbd))
    · intro a b
      rcases UInt32.le_total a.1 b.1 with h | h <;> simp [h]
  have hperm : ∀ r : Interval, r ∈ sorted ↔ r ∈ rs.filterMap clipRange := fun _ =>
    (List.mergeSort_perm _ _).mem_iff
  have hcap : ∀ r ∈ sorted, r.2 ≤ maxRune := by
    intro r hr
    obtain ⟨a, _, h⟩ := List.mem_filterMap.mp ((hperm r).mp hr)
    dsimp only [clipRange] at h
    split at h
    · cases h
      change (if a.2 ≤ maxRune then a.2 else maxRune) ≤ maxRune
      split <;> first | assumption | exact UInt32.le_refl _
    · cases h
  obtain ⟨horder, hmember⟩ := mergeRanges_spec c sorted [] hsorted hcap (by simp) (by simp) (by simp)
  change CharClass.contains c (sorted.foldl mergeRange []).reverse = true ↔ _
  rw [class_contains_ordered _ _ (List.pairwise_reverse.mpr horder)]
  simp only [IntervalMember, List.mem_reverse] at hmember ⊢
  simp only [List.not_mem_nil, false_and, exists_false, false_or] at hmember
  rw [hmember]
  simp only [hperm, List.mem_filterMap]
  constructor
  · rintro ⟨r, ⟨a, ha, hago⟩, h1, h2⟩
    dsimp only [clipRange] at hago
    split at hago
    · cases hago
      change c ≤ (if a.2 ≤ maxRune then a.2 else maxRune) at h2
      split at h2
      · exact ⟨UInt32.le_trans h2 (by assumption), a, ha, h1, h2⟩
      · exact ⟨h2, a, ha, h1, UInt32.le_trans h2 (UInt32.le_of_lt (UInt32.not_le.mp (by assumption)))⟩
    · cases hago
  · rintro ⟨hmax, a, ha, hlo, hhi⟩
    have hc : c ≤ min a.2 maxRune := by
      change c ≤ (if a.2 ≤ maxRune then a.2 else maxRune)
      split <;> assumption
    exact ⟨(a.1, min a.2 maxRune), ⟨a, ha,
      by simp [clipRange, UInt32.le_trans hlo hc]⟩, hlo, hc⟩

/-- Union honors intervals from either input, even when its inputs are not normalized. -/
theorem class_union_contains (c : UInt32) (a b : CharClass) :
    CharClass.contains c (CharClass.union a b) = true ↔
      c ≤ maxRune ∧ (IntervalMember c a ∨ IntervalMember c b) := by
  rw [CharClass.union, class_normalize_contains, intervalMember_append]

/-- Intervals are valid, in the rune universe, ordered, and disjoint. -/
def ClassFrom : UInt32 → CharClass → Prop
  | _, [] => True
  | start, (lo, hi) :: rest => start ≤ lo ∧ lo ≤ hi ∧ hi ≤ maxRune ∧ ClassFrom (hi + 1) rest

private theorem class_gaps_contains (c start : UInt32) (rs : CharClass) (h : ClassFrom start rs) :
    CharClass.contains c (CharClass.complement.gaps start rs) = true ↔
      start ≤ c ∧ c ≤ maxRune ∧ CharClass.contains c rs = false := by
  induction rs generalizing start with
  | nil =>
    rw [CharClass.complement.gaps.eq_1]
    by_cases hs : start ≤ maxRune
    · simp only [hs, ite_true, CharClass.contains]
      by_cases hc : c < start
      · simp [hc, UInt32.not_le.mpr hc]
      · simp [hc, UInt32.not_lt.mp hc]
    · simp only [hs, ite_false, CharClass.contains, Bool.false_eq_true, and_true, false_iff]
      exact fun ⟨hc, hm⟩ => hs (UInt32.le_trans hc hm)
  | cons r rs ih =>
    obtain ⟨lo, hi⟩ := r
    obtain ⟨hstart, hvalid, hrune, htail⟩ := h
    have hsucc := rune_successor hi hrune
    rw [CharClass.complement.gaps.eq_2]
    by_cases hg : start < lo
    · have hsub : (lo - 1).toNat = lo.toNat - 1 := by
        apply UInt32.toNat_sub_of_le
        simp only [UInt32.le_iff_toNat_le, UInt32.lt_iff_toNat_lt] at hg ⊢
        change 1 ≤ lo.toNat
        omega
      rw [ite_eq_left hg, CharClass.contains, CharClass.contains]
      by_cases hc : c < start
      · simp [hc, UInt32.not_le.mpr hc]
      · rw [ite_eq_right hc]
        by_cases hcl : c < lo
        · have hle : c ≤ lo - 1 := by
            simp only [UInt32.le_iff_toNat_le, UInt32.lt_iff_toNat_lt, hsub] at hcl ⊢
            omega
          have hm := UInt32.le_trans (UInt32.le_of_lt hcl) (UInt32.le_trans hvalid hrune)
          simp [hcl, hle, hm, UInt32.not_lt.mp hc]
        · have hle : ¬ c ≤ lo - 1 := by
            simp only [UInt32.le_iff_toNat_le, UInt32.lt_iff_toNat_lt, hsub] at hg hcl ⊢
            omega
          rw [ite_eq_right hle, ite_eq_right hcl, ih _ htail]
          by_cases hc' : c ≤ hi
          · have hs : ¬ hi + 1 ≤ c := by
              simp only [UInt32.le_iff_toNat_le, hsucc] at hc' ⊢
              omega
            simp [hc', hs]
          · have hs : hi + 1 ≤ c := by
              simp only [UInt32.le_iff_toNat_le, hsucc] at hc' ⊢
              omega
            simp [hc', hs, UInt32.not_lt.mp hc]
    · have he : start = lo := UInt32.le_antisymm hstart (UInt32.not_lt.mp hg)
      rw [ite_eq_right hg, ih _ htail, CharClass.contains, he]
      by_cases hc : c < lo
      · have hs : ¬ hi + 1 ≤ c := by
          simp only [UInt32.le_iff_toNat_le, UInt32.lt_iff_toNat_lt, hsucc] at hvalid hc ⊢
          omega
        simp [hc, hs, UInt32.not_le.mpr hc]
      · by_cases hc' : c ≤ hi
        · have hs : ¬ hi + 1 ≤ c := by
            simp only [UInt32.le_iff_toNat_le, hsucc] at hc' ⊢
            omega
          simp [hc, hc', hs]
        · have hs : hi + 1 ≤ c := by
            simp only [UInt32.le_iff_toNat_le, hsucc] at hc' ⊢
            omega
          simp [hc, hc', hs, UInt32.not_lt.mp hc]

/-- Complement is negation restricted to the rune universe. -/
theorem class_complement_contains (c : UInt32) (rs : CharClass) (h : ClassFrom 0 rs) :
    CharClass.contains c (CharClass.complement rs) = true ↔
      c ≤ maxRune ∧ CharClass.contains c rs = false := by
  have hzero : (0 : UInt32) ≤ c := UInt32.le_iff_toNat_le.mpr (Nat.zero_le _)
  simpa [CharClass.complement, hzero] using class_gaps_contains c 0 rs h

theorem class_signed_contains (negative : Bool) (c : UInt32) (rs : CharClass)
    (h : ClassFrom 0 rs) (hc : c ≤ maxRune) :
    CharClass.contains c (CharClass.signed negative rs) = (negative != CharClass.contains c rs) := by
  cases negative
  · simp [CharClass.signed]
  · exact Bool.eq_iff_iff.mpr (by simpa [CharClass.signed, hc, bne] using class_complement_contains c rs h)

theorem class_empty_contains (c : UInt32) : CharClass.contains c [] = false := rfl

theorem class_universe_contains (c : UInt32) :
    CharClass.contains c runeUniverse = decide (c ≤ maxRune) := by
  have hzero : ¬ c < (0 : UInt32) := fun h => Nat.not_lt_zero _ (UInt32.lt_iff_toNat_lt.mp h)
  by_cases hc : c ≤ maxRune <;> simp [runeUniverse, CharClass.contains, hzero, hc]

/-- Nontrivial Unicode SimpleFold cycles from the pinned data. -/
def ShareSimpleFoldOrbit (a b : UInt32) : Prop := ∃ orbit ∈ foldOrbits, a ∈ orbit ∧ b ∈ orbit

private def addOrbit (rs acc : CharClass) (orbit : List UInt32) : CharClass :=
  if orbit.any (fun c => CharClass.contains c rs) then
    orbit.foldl (fun acc c => (c, c) :: acc) acc
  else acc

private theorem addOrbit_members (rs : CharClass) (orbits : List (List UInt32))
    (c : UInt32) (acc : CharClass) :
    IntervalMember c (orbits.foldl (addOrbit rs) acc) ↔
      IntervalMember c acc ∨
        ∃ orbit ∈ orbits, c ∈ orbit ∧ ∃ a ∈ orbit, CharClass.contains a rs = true := by
  have hadd (orbit : List UInt32) (initial : CharClass) :
      IntervalMember c (orbit.foldl (fun xs x => (x, x) :: xs) initial) ↔
        IntervalMember c initial ∨ c ∈ orbit := by
    induction orbit generalizing initial with
    | nil => simp
    | cons x xs ih =>
      simp only [List.foldl_cons, ih, intervalMember_cons, List.mem_cons]
      have same : x ≤ c ∧ c ≤ x ↔ c = x :=
        ⟨fun h => UInt32.le_antisymm h.2 h.1, fun h => by rw [h]; exact ⟨UInt32.le_refl _, UInt32.le_refl _⟩⟩
      rw [same, (or_comm : c = x ∨ IntervalMember c initial ↔ _), or_assoc]
  induction orbits generalizing acc with
  | nil => simp
  | cons orbit rest ih =>
    simp only [List.foldl_cons, ih]
    have hsplit : (∃ cycle ∈ orbit :: rest, c ∈ cycle ∧ ∃ a ∈ cycle, CharClass.contains a rs = true) ↔
        (c ∈ orbit ∧ ∃ a ∈ orbit, CharClass.contains a rs = true) ∨
          ∃ cycle ∈ rest, c ∈ cycle ∧ ∃ a ∈ cycle, CharClass.contains a rs = true := by
      constructor
      · rintro ⟨cycle, hm, hp⟩
        rcases List.mem_cons.mp hm with rfl | hm
        · exact Or.inl hp
        · exact Or.inr ⟨cycle, hm, hp⟩
      · rintro (h | ⟨cycle, hm, h⟩)
        · exact ⟨orbit, List.mem_cons_self, h⟩
        · exact ⟨cycle, List.mem_cons_of_mem _ hm, h⟩
    rw [hsplit]
    by_cases horbit : orbit.any (fun a => CharClass.contains a rs) = true
    · have hw := List.any_eq_true.mp horbit
      simp only [addOrbit, horbit, ite_true, hadd, hw, and_true, or_assoc]
    · have hw : ¬ ∃ a ∈ orbit, CharClass.contains a rs = true := fun h => horbit (List.any_eq_true.mpr h)
      simp [addOrbit, horbit, hw]

/-- Fold expansion adds exactly the in-universe members of the cycles touched by the input. -/
theorem class_closeFold_contains (c : UInt32) (rs : CharClass)
    (horder : rs.Pairwise (fun a b => a.1 ≤ b.1)) :
    CharClass.contains c (CharClass.closeFold rs) = true ↔
      c ≤ maxRune ∧ (CharClass.contains c rs = true ∨
        ∃ a, CharClass.contains a rs = true ∧ ShareSimpleFoldOrbit a c) := by
  by_cases he : rs = []
  · subst rs
    simp [CharClass.closeFold, CharClass.contains]
  by_cases hf : rs = runeUniverse
  · subst rs
    simp [CharClass.closeFold, class_universe_contains]
    exact fun h => Or.inl h
  have hs : CharClass.closeFold rs = CharClass.normalize (foldOrbits.foldl (addOrbit rs) rs) := by
    simp only [CharClass.closeFold, Bool.or_eq_true, beq_iff_eq, he, hf, or_self, ite_false]
    rfl
  rw [hs, class_normalize_contains, addOrbit_members, ← class_contains_ordered _ _ horder]
  refine and_congr_right fun _ => or_congr_right ?_
  constructor
  · rintro ⟨orbit, ho, hc, a, ha, hmem⟩
    exact ⟨a, hmem, orbit, ho, ha, hc⟩
  · rintro ⟨a, hmem, orbit, ho, ha, hc⟩
    exact ⟨orbit, ho, hc, a, ha, hmem⟩

theorem class_closeFold_extensive (c : UInt32) (rs : CharClass)
    (horder : rs.Pairwise (fun a b => a.1 ≤ b.1)) (hc : c ≤ maxRune)
    (h : CharClass.contains c rs = true) : CharClass.contains c (CharClass.closeFold rs) = true :=
  (class_closeFold_contains c rs horder).mpr ⟨hc, Or.inl h⟩

theorem class_closeFold_saturates_orbit (a b : UInt32) (rs : CharClass)
    (horder : rs.Pairwise (fun a b => a.1 ≤ b.1)) (hb : b ≤ maxRune)
    (ha : CharClass.contains a rs = true) (horbit : ShareSimpleFoldOrbit a b) :
    CharClass.contains b (CharClass.closeFold rs) = true :=
  (class_closeFold_contains b rs horder).mpr ⟨hb, Or.inr ⟨a, ha, horbit⟩⟩

theorem class_closeFold_monotone (c : UInt32) (rs ss : CharClass)
    (hr : rs.Pairwise (fun a b => a.1 ≤ b.1)) (hs : ss.Pairwise (fun a b => a.1 ≤ b.1))
    (h : ∀ a, CharClass.contains a rs = true → CharClass.contains a ss = true) :
    CharClass.contains c (CharClass.closeFold rs) = true →
      CharClass.contains c (CharClass.closeFold ss) = true := by
  rw [class_closeFold_contains c rs hr, class_closeFold_contains c ss hs]
  rintro ⟨hc, hm | ⟨a, ha, ho⟩⟩
  · exact ⟨hc, Or.inl (h c hm)⟩
  · exact ⟨hc, Or.inr ⟨a, h a ha, ho⟩⟩

example : ClassFrom 0 [(10, 20)] := ⟨by decide, by decide, by decide, trivial⟩

#guard CharClass.contains 2 (CharClass.union [(3, 5), (0, 1)] [(1, 3)])
#guard !(CharClass.contains 10 (CharClass.complement [(10, 20)])) &&
  CharClass.contains 9 (CharClass.complement [(10, 20)])
#guard CharClass.contains 'K'.val (CharClass.closeFold (CharClass.singleton 'k'.val))

end Classes

section Expansion

open_frozen Expand GoRegexSpec
open_frozen Proofs.ExpandAndTargets GoRegexSpec.Proofs

private def decimalStep (n : Nat) (c : Char) : Nat := 10 * n + (c.toNat - 48)

/-- ASCII decimal spelling: no leading zero on a multi-digit name, and each
    prefix stays below the Go limit before another digit is read. -/
def DecimalGroup (spelling : List Char) (group : Nat) : Prop :=
  (spelling.head? ≠ some '0' ∨ spelling.length ≤ 1) ∧
    (∀ k c, spelling[k]? = some c → c.isDigit = true ∧
      (spelling.take k).foldl decimalStep 0 < maxGroupIndexPrefix) ∧
    group = spelling.foldl decimalStep 0

private theorem numericName_spec (cs : List Char) (group : Nat) :
    numericName cs = some group ↔ DecimalGroup cs group := by
  let step := fun (n : Nat) (c : Char) =>
    if n < maxGroupIndexPrefix && c.isDigit then some (n * 10 + c.toNat - 48) else none
  have hfold (ds : List Char) (n : Nat) : ds.foldlM step n = some group ↔
      (∀ k c, ds[k]? = some c → c.isDigit = true ∧
        (ds.take k).foldl decimalStep n < maxGroupIndexPrefix) ∧ group = ds.foldl decimalStep n := by
    induction ds generalizing n with
    | nil => simp only [List.foldlM_nil, List.foldl_nil, pure, Option.some.injEq,
        List.getElem?_nil, reduceCtorEq, false_implies, implies_true, true_and]; exact eq_comm
    | cons c cs ih =>
      rw [List.foldlM_cons]
      by_cases h : n < maxGroupIndexPrefix ∧ c.isDigit = true
      · obtain ⟨hn, hd⟩ := h
        have hmin := (Char.isDigit_iff_toNat.mp hd).1
        change 48 ≤ c.toNat at hmin
        have hval : n * 10 + c.toNat - 48 = decimalStep n c := by unfold decimalStep; omega
        have hs : step n c = some (decimalStep n c) := by simp [step, hn, hd, hval]
        rw [hs]
        change cs.foldlM step (decimalStep n c) = some group ↔ _
        rw [ih, List.foldl_cons]
        refine and_congr_left fun _ => ⟨?_, ?_⟩
        · intro hh k d hget
          cases k with
          | zero => cases hget; exact ⟨hd, hn⟩
          | succ k => exact hh k d hget
        · intro hh k d hget
          exact hh (k + 1) d hget
      · have hs : step n c = none := by simp [step, Bool.and_eq_true, h]
        rw [hs]
        change none = some group ↔ _
        simp only [reduceCtorEq, false_iff]
        rintro ⟨hall, _⟩
        exact h ⟨(hall 0 c rfl).2, (hall 0 c rfl).1⟩
  change (if cs.head? == some '0' && cs.length > 1 then none else cs.foldlM step 0) = some group ↔ _
  by_cases hzero : cs.head? = some '0' <;> by_cases hlen : cs.length ≤ 1
  · simpa [DecimalGroup, hzero, hlen, Nat.not_lt.mpr hlen] using hfold cs 0
  · have hl : 1 < cs.length := by omega
    simp [DecimalGroup, hzero, hlen, hl]
  · simpa [DecimalGroup, hzero] using hfold cs 0
  · simpa [DecimalGroup, hzero] using hfold cs 0

/-- A legal nonempty name and a delimiter for an unbraced spelling. -/
def ReferenceBoundary (braced : Bool) (name tail : String) : Prop :=
  name.toList ≠ [] ∧ (∀ c ∈ name.toList, CharClass.isReplacementNameChar c = true) ∧
    (braced = false → ∀ c, tail.toList.head? = some c → CharClass.isReplacementNameChar c = false)

/-- A replacement reference body, without its leading dollar. -/
def referenceBody (braced : Bool) (name tail : String) : String :=
  if braced then "{" ++ name ++ "}" ++ tail else name ++ tail

private theorem extractChars_reference (braced : Bool) (name tail : String)
    (h : ReferenceBoundary braced name tail) :
    extractChars (referenceBody braced name tail).toList =
      some ((match numericName name.toList with | some i => .index i | none => .name name), tail.toList) := by
  rcases h with ⟨hne, hlegal, htail⟩
  have he : name.toList.isEmpty = false := by cases hh : name.toList <;> simp_all
  cases braced with
  | false =>
    have hnot (rest : List Char) : name.toList ++ tail.toList ≠ '{' :: rest := by
      obtain ⟨a, as, ha⟩ := List.exists_cons_of_ne_nil hne
      rw [ha, List.cons_append]
      intro hc
      have hfirst := (List.cons.inj hc).1
      subst a
      exact Bool.noConfusion (hlegal '{' (ha ▸ List.mem_cons_self))
    have hstop : tail.toList.takeWhile CharClass.isReplacementNameChar = [] := by
      cases ht : tail.toList with
      | nil => rfl
      | cons a as =>
        have hz := htail rfl a (by simp [ht])
        simp [hz]
    simp only [referenceBody, Bool.false_eq_true, ite_false, String.toList_append]
    rw [extractChars.eq_2 _ hnot, List.takeWhile_append_of_pos hlegal, hstop, List.append_nil, List.drop_left]
    simp [he, String.ofList_toList]; rfl
  | true =>
    have hbody : (referenceBody true name tail).toList = '{' :: (name.toList ++ '}' :: tail.toList) := by
      simp only [referenceBody, ite_true, String.toList_append, List.append_assoc]
      rfl
    rw [hbody, extractChars.eq_1, List.takeWhile_append_of_pos hlegal,
      show List.takeWhile CharClass.isReplacementNameChar ('}' :: tail.toList) = [] from rfl,
      List.append_nil, List.drop_left]
    simp [he, String.ofList_toList]; rfl

private theorem extractChars_shorter {cs tail : List Char} {ref : GroupRef}
    (h : extractChars cs = some (ref, tail)) : tail.length < cs.length := by
  by_cases hbrace : ∃ rest, cs = '{' :: rest
  · obtain ⟨rest, rfl⟩ := hbrace
    rw [extractChars.eq_1] at h
    dsimp only at h
    split at h
    · cases h
    · cases hd : rest.drop (rest.takeWhile CharClass.isReplacementNameChar).length with
      | nil => simp [hd] at h
      | cons c cs =>
        by_cases hc : c = '}'
        · subst c
          rw [hd] at h
          change some (_, cs) = some (ref, tail) at h
          have htail := congrArg Prod.snd (Option.some.inj h)
          change cs = tail at htail
          subst tail
          have hl := congrArg List.length hd
          simp only [List.length_drop, List.length_cons] at hl ⊢
          omega
        · simp [hd, hc] at h
  · rw [extractChars.eq_2 _ (fun rest he => hbrace ⟨rest, he⟩)] at h
    dsimp only at h
    split at h
    · cases h
    · rename_i hn
      change some (_, cs.drop (cs.takeWhile CharClass.isReplacementNameChar).length) = some (ref, tail) at h
      have htail := congrArg Prod.snd (Option.some.inj h)
      change cs.drop (cs.takeWhile CharClass.isReplacementNameChar).length = tail at htail
      have hlen : 0 < (cs.takeWhile CharClass.isReplacementNameChar).length := by
        cases he : cs.takeWhile CharClass.isReplacementNameChar <;> simp_all
      rw [← htail, List.length_drop]
      have := (List.takeWhile_prefix (l := cs) CharClass.isReplacementNameChar).length_le
      omega

/-- Extraction either fails or consumes a nonempty prefix and returns one reference. -/
theorem extract_total (template : String) :
    extract template = none ∨ ∃ ref tail, extract template = some (ref, tail) ∧ tail.length < template.length := by
  unfold extract
  cases h : extractChars template.toList with
  | none => exact Or.inl rfl
  | some pair =>
    obtain ⟨ref, tail⟩ := pair
    exact Or.inr ⟨ref, String.ofList tail, rfl, by simpa [← String.length_toList] using extractChars_shorter h⟩

theorem extract_deterministic (template : String) (a b : Option (GroupRef × String))
    (ha : extract template = a) (hb : extract template = b) : a = b := ha.symm.trans hb

private theorem pieces_enough_fuel (cs : List Char) (n m : Nat)
    (hn : cs.length ≤ n) (hm : cs.length ≤ m) : pieces n cs = pieces m cs := by
  induction n using Nat.strongRecOn generalizing cs m with
  | ind n ih =>
    cases cs with
    | nil =>
      have hnil (k : Nat) : pieces k [] = [] := pieces.eq_4 _ _ (by simp) (by simp) (by simp)
      rw [hnil, hnil]
    | cons c rest =>
      cases n with
      | zero => simp at hn
      | succ n =>
        cases m with
        | zero => simp at hm
        | succ m =>
          have hn' : rest.length ≤ n := Nat.le_of_succ_le_succ hn
          have hm' : rest.length ≤ m := Nat.le_of_succ_le_succ hm
          by_cases hc : c = '$'
          · subst c
            by_cases hesc : ∃ tail, rest = '$' :: tail
            · obtain ⟨tail, rfl⟩ := hesc
              cases n with
              | zero => simp at hn'
              | succ n =>
                cases m with
                | zero => simp at hm'
                | succ m =>
                  rw [pieces.eq_1, pieces.eq_1, ih n (by omega) tail m (Nat.le_of_succ_le_succ hn') (Nat.le_of_succ_le_succ hm')]
            · rw [pieces.eq_2 _ _ (fun _ tail _ he => hesc ⟨tail, he⟩),
                pieces.eq_2 _ _ (fun _ tail _ he => hesc ⟨tail, he⟩)]
              cases he : extractChars rest with
              | none => rw [ih n (by omega) rest m hn' hm']
              | some pair =>
                obtain ⟨ref, tail⟩ := pair
                have hshort := extractChars_shorter he
                dsimp only
                rw [ih n (by omega) tail m (by omega) (by omega)]
          · rw [pieces.eq_3 _ _ _ (fun _ _ _ he _ => hc he) hc,
              pieces.eq_3 _ _ _ (fun _ _ _ he _ => hc he) hc,
              ih n (by omega) rest m hn' hm']

private theorem expandPieces_reference (braced : Bool) (name tail : String)
    (h : ReferenceBoundary braced name tail) :
    expandPieces ("$" ++ referenceBody braced name tail) =
      .lookup (match numericName name.toList with | some i => .index i | none => .name name) :: expandPieces tail := by
  have hnot : ∀ rest, (referenceBody braced name tail).toList ≠ '$' :: rest := by
    cases braced
    · obtain ⟨c, cs, hc⟩ := List.exists_cons_of_ne_nil h.1
      simp only [referenceBody, Bool.false_eq_true, ite_false, String.toList_append, hc, List.cons_append,
        ne_eq, List.cons.injEq]
      rintro rest ⟨rfl, _⟩
      exact Bool.noConfusion (h.2.1 '$' (hc ▸ List.mem_cons_self))
    · intro rest hh
      simp [referenceBody, String.toList_append] at hh
  have hex := extractChars_reference braced name tail h
  have hd : ("$" ++ referenceBody braced name tail).toList = '$' :: (referenceBody braced name tail).toList := by
    rw [String.toList_append]
    rfl
  simp only [expandPieces, hd, List.length_cons]
  rw [pieces.eq_2 _ _ (fun _ rest _ he => hnot rest he), hex]
  dsimp only
  congr 1
  exact pieces_enough_fuel tail.toList _ _ (Nat.le_of_lt (extractChars_shorter hex)) (Nat.le_refl _)

/-- Copy a dollar-free prefix before expanding the rest of the template. -/
theorem expand_preserves_literal_prefix (pfx tail input : String) (names : Array String) (slots : Array Int)
    (h : '$' ∉ pfx.toList) :
    expand (pfx ++ tail) input names slots = pfx ++ expand tail input names slots := by
  have ht : expandPieces (pfx ++ tail) = pfx.toList.map .text ++ expandPieces tail := by
    rw [expandPieces, String.toList_append, List.length_append, pieces_literal_prefix _ _ _ h]
    rfl
  rw [expand, ht, append_text_prefix, String.empty_append, String.ofList_toList]
  simpa only [expand, String.append_empty] using
    appendPieces_left (expandPieces tail) (lookup input.toUTF8 names.toList slots) pfx ""

/-- A present capture participates, even when its text is empty. -/
def CaptureTextAt (input : String) (row : Array Int) (i : Nat) : Option String :=
  match row[2 * i]?, row[2 * i + 1]? with
  | some a, some b =>
    if 0 ≤ a ∧ a ≤ b ∧ b.toNat ≤ input.toUTF8.size then
      some ((String.fromUTF8? (input.toUTF8.extract a.toNat b.toNat)).getD "")
    else none
  | _, _ => none

private theorem captureText_eq_at (input : String) (row : Array Int) (i : Nat) :
    captureText input.toUTF8 row i = CaptureTextAt input row i := by
  unfold captureText CaptureTextAt
  cases ha : row[2 * i]? with
  | none => rfl
  | some a =>
    cases hb : row[2 * i + 1]? with
    | none => rfl
    | some b =>
      simp only [bind, Option.bind_some, Bool.or_eq_true, decide_eq_true_eq, byteSlice]
      have hg : (a < 0 ∨ b < a) ∨ input.toUTF8.size < b.toNat ↔
          ¬ (0 ≤ a ∧ a ≤ b ∧ b.toNat ≤ input.toUTF8.size) := by omega
      by_cases h : 0 ≤ a ∧ a ≤ b ∧ b.toNat ≤ input.toUTF8.size
      · rw [ite_eq_right (fun hbad => hg.mp hbad h), ite_eq_left h]
      · rw [ite_eq_left (hg.mpr h), ite_eq_right h]

private theorem expand_reference (braced : Bool) (name tail input : String) (names : Array String)
    (slots : Array Int) (h : ReferenceBoundary braced name tail) :
    expand ("$" ++ referenceBody braced name tail) input names slots =
      lookup input.toUTF8 names.toList slots
        (match numericName name.toList with | some i => .index i | none => .name name) ++
          expand tail input names slots := by
  rw [expand, expandPieces_reference _ _ _ h]
  change appendPieces (expandPieces tail) (lookup input.toUTF8 names.toList slots) ("" ++ _) = _
  rw [String.empty_append]
  simpa only [expand, String.append_empty] using
    appendPieces_left (expandPieces tail) (lookup input.toUTF8 names.toList slots) _ ""

/-- `$num` and `${num}` use the decimal index independently of capture names. -/
theorem expand_numeric_sound (braced : Bool) (digits tail input : String) (names : Array String)
    (slots : Array Int) (i : Nat) (hlex : ReferenceBoundary braced digits tail)
    (hnum : DecimalGroup digits.toList i) :
    expand ("$" ++ referenceBody braced digits tail) input names slots =
      (CaptureTextAt input slots i).getD "" ++ expand tail input names slots := by
  rw [expand_reference _ _ _ _ _ _ hlex, (numericName_spec _ _).mpr hnum]
  simp only [lookup, captureText_eq_at]

private theorem lookupName_first (input : String) (slots : Array Int) (name : String)
    (names : List String) (base i : Nat) (value : String)
    (hname : names[i]? = some name) (hvalue : CaptureTextAt input slots (base + i) = some value)
    (hearlier : ∀ j, j < i → names[j]? = some name → CaptureTextAt input slots (base + j) = none) :
    lookupName input.toUTF8 slots name base names = some value := by
  induction names generalizing base i with
  | nil => simp at hname
  | cons n names ih =>
    cases i with
    | zero =>
      have he : n = name := Option.some.inj hname
      subst n
      simp only [Nat.add_zero] at hvalue
      simp only [lookupName, beq_self_eq_true, captureText_eq_at, hvalue]
      rfl
    | succ i =>
      have hnext : lookupName input.toUTF8 slots name (base + 1) names = some value :=
        ih (base + 1) i hname (by simpa only [← Nat.add_assoc, Nat.add_right_comm] using hvalue) (fun j hj h => by
          have hu := hearlier (j + 1) (by omega) h
          simpa only [← Nat.add_assoc, Nat.add_right_comm] using hu)
      by_cases he : n = name
      · have hn : CaptureTextAt input slots base = none := by
          simpa only [Nat.add_zero] using hearlier 0 (Nat.zero_lt_succ _) (congrArg some he)
        simp only [lookupName, beq_iff_eq, he, ite_true, captureText_eq_at, hn]
        exact hnext
      · simp only [lookupName, beq_iff_eq, he, ite_false]
        exact hnext

/-- `$name` and `${name}` skip earlier absent captures with the same name. -/
theorem expand_name_first_participating (braced : Bool) (name tail input : String) (names : Array String)
    (slots : Array Int) (i : Nat) (value : String) (hlex : ReferenceBoundary braced name tail)
    (hnonnumeric : ¬ ∃ group, DecimalGroup name.toList group)
    (hname : names[i]? = some name) (hvalue : CaptureTextAt input slots i = some value)
    (hearlier : ∀ j, j < i → names[j]? = some name → CaptureTextAt input slots j = none) :
    expand ("$" ++ referenceBody braced name tail) input names slots = value ++ expand tail input names slots := by
  have hnum : numericName name.toList = none := by
    cases he : numericName name.toList with
    | none => rfl
    | some i => exact False.elim (hnonnumeric ⟨i, (numericName_spec _ _).mp he⟩)
  have hlookup : lookupName input.toUTF8 slots name 0 names.toList = some value :=
    lookupName_first input slots name names.toList 0 i value
      (by simpa using hname) (by simpa using hvalue) (by simpa using hearlier)
  rw [expand_reference _ _ _ _ _ _ hlex, hnum, lookup, hlookup]
  rfl

example : extract "{1}!" = some (.index 1, "!") := rfl

#guard expand "$1/$2/${2}/${dup}/$dup" "éAB" #["", "dup", "dup"] #[0, 4, -1, -1, 2, 4] == "/AB/AB/AB/AB"

end Expansion

section Matching

open_frozen PikeVM GoRegexSpec
open_frozen Proofs.PikeVMProofs GoRegexSpec.Proofs
open_frozen Proofs.CostBounds GoRegexSpec.Proofs

-- CostBounds also exports an unrelated wrapper named `findAll`.
open Lean Elab Command in
local elab "open_scan_matches" : command => do
  let decl := Name.num `_private.GoRegexSpec.PikeVM 0 ++ `GoRegexSpec.findAll
  modifyScope fun scope => { scope with openDecls := .explicit `scanMatches decl :: scope.openDecls }

open_scan_matches

theorem compile_entry_in_bounds (r : Regexp) : (compile r).entry < (compile r).code.size :=
  (compile_valid_targets r).1

theorem compile_program_nonempty (r : Regexp) : 0 < (compile r).code.size :=
  Nat.zero_lt_of_lt (compile_entry_in_bounds r)

/-- Empty input needs at most one boundary budget, regardless of capture count. -/
theorem pikeSearch_empty_input_bounded (r : Regexp) :
    ∃ m, (pikeSearch (compile r) "" 0).result = .ok m ∧
      (pikeSearch (compile r) "" 0).steps ≤ positionBudget (compile r) := by
  obtain ⟨frames, hc, he⟩ := compiled_code_fits r
  rw [pikeSearch, searchFrom, decoded_size, String.length_empty, Nat.sub_zero]
  simpa only [Nat.zero_add, Nat.mul_one] using
    search_bounded (compile r) frames hc he.1 (decodeInput "")
      (Array.replicate (2 * (compile r).subexpNames.size) (-1)) 1 0 [] none 0 (by simp) (by simp [ValidPcs])

theorem pikeSearch_deterministic (p : Program) (input : String) (start : Nat) (a b : SearchReport)
    (ha : pikeSearch p input start = a) (hb : pikeSearch p input start = b) : a = b := ha.symm.trans hb

theorem findAllSubmatchIndex_deterministic (p : Program) (input : String) (count : Int)
    (a b : Except VmError (Array (Array Int)))
    (ha : findAllSubmatchIndex p input count = a) (hb : findAllSubmatchIndex p input count = b) : a = b :=
  ha.symm.trans hb

/-- The overall match span, from the first two slots in a row. -/
def RowSpan (row : Array Int) (start stop : Nat) : Prop :=
  row[0]? = some (Int.ofNat start) ∧ row[1]? = some (Int.ofNat stop)

/-- The byte offset of a rune boundary, with one byte added per step past EOF. -/
def runeByte (input : String) (pos : Nat) : Nat :=
  (String.ofList (input.toList.take pos)).utf8ByteSize + (pos - input.length)

private theorem runeByte_in_range (input : String) {pos : Nat} (h : pos ≤ input.length) :
    runeByte input pos = offset input pos := by
  change offset input pos + (pos - input.length) = offset input pos
  simp [Nat.sub_eq_zero_of_le h]

private theorem runeByte_strict (input : String) {a b : Nat} (h : a < b) :
    runeByte input a < runeByte input b := by
  by_cases hb : b ≤ input.length
  · rw [runeByte_in_range input (by omega), runeByte_in_range input hb]
    exact offset_strict input h hb
  · change offset input a + (a - input.length) < offset input b + (b - input.length)
    have hm := offset_mono input (Nat.le_of_lt h)
    omega

/-- A row has both overall offsets, two slots per capture, and either two `-1`s
    or a complete UTF-8 byte span within the overall match for each capture. -/
def WellFormedMatchRow (r : Regexp) (input : String) (row : Array Int) : Prop :=
  let boundary (b : Nat) := ∃ k, k ≤ input.length ∧ b = runeByte input k
  ∃ a b, RowSpan row a b ∧ a ≤ b ∧ b ≤ input.utf8ByteSize ∧ boundary a ∧ boundary b ∧
    row.size = 2 * (r.numSubexp + 1) ∧
      ∀ i, i ≤ r.numSubexp →
        (row[2*i]? = some (-1) ∧ row[2*i + 1]? = some (-1)) ∨
        ∃ l u, row[2*i]? = some (Int.ofNat l) ∧ row[2*i + 1]? = some (Int.ofNat u) ∧
          a ≤ l ∧ l ≤ u ∧ u ≤ b ∧ boundary l ∧ boundary u

private theorem match_at_cursor_fits (r : Regexp) (input : String) (pos : Nat) (m : Match)
    (hpos : pos ≤ input.length) (hm : (pikeSearch (compile r) input pos).result = .ok (some m)) :
    MatchFits input (offset input pos) (r.numSubexp + 1) m := by
  obtain ⟨frames, hc, he⟩ := compiled_code_fits r
  let n := (compile r).subexpNames.size
  let k := (Input.runes (decodeInput input)).size + 1 - pos
  have hn : 0 < n := by dsimp only [n]; rw [names_size]; omega
  have hk : pos + k ≤ input.length + 1 := by simp only [k, decoded_size]; omega
  simpa only [n, names_size] using search_captures (compile r) frames hc he input pos n hn k pos [] none 0 m
    (Nat.le_refl _) hk (by simp [AllThreads]) (by simp) hm

-- Record the successful path pops without fuel or the work counter. `later`
-- contains the consuming successors, in the VM's reversed accumulation order.
private inductive Pop where
  | hit (m : Match)
  | more (here later : List Thread)

private def retarget (t : Thread) (pc : Nat) : Thread := Thread.mk pc (Thread.startByte t) (Thread.slots t)

private def popInst (p : Program) (atPos : Cursor) (t : Thread) : Pop :=
  match p.code[Thread.pc t]? with
  | some .accept => .hit (acceptedMatch t atPos)
  | some (.split a b) => .more [retarget t a, retarget t b] []
  | some (.save slot pc) =>
    .more [Thread.mk pc (Thread.startByte t) ((Thread.slots t).set! slot (Int.ofNat (Cursor.byteIndex atPos)))] []
  | some (.emptyWidth kind pc) =>
    .more (if assertion kind atPos then [retarget t pc] else []) []
  | some (.charClass ranges pc) =>
    .more [] (if (Cursor.nextRune atPos).any (fun c => CharClass.contains c.val ranges) then
      [retarget t pc] else [])
  | _ => .more [] []

private abbrev PcMask := Nat → Bool

private def mark (seen : PcMask) (pc : Nat) : PcMask := fun i => decide (i = pc) || seen i

private def seenView (seen : Array Bool) : PcMask := fun pc => seen[pc]?.getD false

private theorem seenView_set (seen : Array Bool) (pc : Nat) (h : pc < seen.size) :
    seenView (seen.set! pc true) = mark (seenView seen) pc := by
  funext i
  rw [Array.set!_eq_setIfInBounds, Array.setIfInBounds_def, dite_eq_left h]
  by_cases he : i = pc
  · subst i
    simp [seenView, mark, h]
  · simp [seenView, mark, he, Ne.symm he]

private inductive Pops (act : Thread → Pop) :
    PcMask → List Thread → List Thread → Option Match → List Thread → Prop where
  | done : Pops act seen [] rev none rev.reverse
  | skip (h : seen (Thread.pc t) = true) (tail : Pops act seen ts rev m next) :
      Pops act seen (t :: ts) rev m next
  | hit (h : seen (Thread.pc t) = false) (hm : act t = .hit m) :
      Pops act seen (t :: ts) rev (some m) rev.reverse
  | more (h : seen (Thread.pc t) = false) (ha : act t = .more local' later)
      (tail : Pops act (mark seen (Thread.pc t)) (local' ++ ts) (later ++ rev) m next) :
      Pops act seen (t :: ts) rev m next

private theorem advance_pops (p : Program) (here : Cursor) (fuel : Nat) (pending : List Thread)
    (seen : Array Bool) (rev : List Thread) (steps : Nat) (m : Option Match) (next : List Thread)
    (hs : seen.size = p.size)
    (h : PositionReport.result (advance p here fuel pending seen rev steps) = .ok (m, next)) :
    Pops (popInst p here) (seenView seen) pending rev m next := by
  induction fuel generalizing pending seen rev steps with
  | zero =>
    cases pending with
    | nil => rw [advance.eq_1] at h; cases h; exact .done
    | cons => cases h
  | succ fuel ih =>
    cases pending with
    | nil => rw [advance.eq_1] at h; cases h; exact .done
    | cons t ts =>
      simp only [advance.eq_3, beq_iff_eq] at h
      by_cases hseen : seen[Thread.pc t]? = some true
      · rw [ite_eq_left hseen] at h
        exact .skip (by simp [seenView, hseen]) (ih _ _ _ _ hs h)
      · rw [ite_eq_right hseen] at h
        have hv : seenView seen (Thread.pc t) = false := by
          unfold seenView
          cases hget : seen[Thread.pc t]? with
          | none => rfl
          | some b => cases b <;> simp_all
        cases hi : p.code[Thread.pc t]? with
        | none => simp [hi] at h
        | some inst =>
          have hp : Thread.pc t < seen.size := hs ▸ (Array.getElem?_eq_some_iff.mp hi).choose
          have more (local' later : List Thread) (ha : popInst p here t = .more local' later)
              (hr : PositionReport.result (advance p here fuel (local' ++ ts)
                (seen.set! (Thread.pc t) true) (later ++ rev) (steps + 1)) = .ok (m, next)) :
              Pops (popInst p here) (seenView seen) (t :: ts) rev m next := by
            apply Pops.more hv ha
            rw [← seenView_set seen (Thread.pc t) hp]
            exact ih _ _ _ _ (by simpa using hs) hr
          cases inst with
          | fail => exact more [] [] (by simp [popInst, hi]) (by simpa only [hi, List.nil_append] using h)
          | accept =>
            simp only [hi] at h
            change Except.ok (some (acceptedMatch t here), rev.reverse) = .ok (m, next) at h
            cases h
            exact .hit hv (by simp [popInst, hi])
          | split a b =>
            exact more [retarget t a, retarget t b] [] (by simp [popInst, hi]) (by simpa only [hi, retarget, List.cons_append, List.nil_append] using h)
          | save slot pc =>
            exact more [Thread.mk pc (Thread.startByte t) ((Thread.slots t).set! slot (Int.ofNat (Cursor.byteIndex here)))] []
              (by simp [popInst, hi]) (by simpa only [hi, List.cons_append, List.nil_append] using h)
          | emptyWidth kind pc =>
            cases hn : assertion kind here
            · exact more [] [] (by simp [popInst, hi, hn]) (by simpa only [hi, hn, Bool.false_eq_true, ite_false, List.nil_append] using h)
            · exact more [retarget t pc] [] (by simp [popInst, hi, hn]) (by simpa only [hi, hn, ite_true, retarget, List.cons_append, List.nil_append] using h)
          | charClass rs pc =>
            cases hn : (Cursor.nextRune here).any (fun c => CharClass.contains c.val rs)
            · exact more [] [] (by simp [popInst, hi, hn]) (by simpa only [hi, hn, Bool.false_eq_true, ite_false, List.nil_append] using h)
            · exact more [] [retarget t pc] (by simp [popInst, hi, hn]) (by simpa only [hi, hn, ite_true, retarget, List.cons_append, List.nil_append] using h)

private theorem popInst_hit (p : Program) (here : Cursor) (t : Thread) (m : Match)
    (h : popInst p here t = .hit m) : m.startByte = Thread.startByte t ∧ m.endRune = Cursor.runeIndex here := by
  unfold popInst at h
  split at h <;> try contradiction
  case h_1 => cases h; exact ⟨rfl, rfl⟩
  all_goals split at h <;> contradiction

private theorem popInst_origins (p : Program) (here : Cursor) (t : Thread) (local' later : List Thread)
    (h : popInst p here t = .more local' later) :
    ∀ u ∈ local' ++ later, Thread.startByte u = Thread.startByte t := by
  unfold popInst at h
  split at h <;> try contradiction <;> try (split at h)
  all_goals obtain ⟨rfl, rfl⟩ := Pop.more.inj h; simp [retarget]

private theorem pops_origins (p : Program) (here : Cursor) (seen : PcMask) (pending rev : List Thread)
    (m : Option Match) (next : List Thread) (h : Pops (popInst p here) seen pending rev m next) :
    (∀ a, m = some a → a.endRune = Cursor.runeIndex here ∧
      ∃ t ∈ pending, a.startByte = Thread.startByte t) ∧
    (∀ u ∈ next, ∃ t ∈ pending ++ rev, Thread.startByte u = Thread.startByte t) ∧
    (∀ u ∈ rev, u ∈ next) := by
  induction h with
  | done => exact ⟨by simp, fun u hu => ⟨u, List.mem_reverse.mp hu, rfl⟩, fun u hu => List.mem_reverse.mpr hu⟩
  | skip _ _ ih =>
    refine ⟨?_, ?_, ih.2.2⟩
    · intro a ha
      obtain ⟨he, t, ht, hs⟩ := ih.1 a ha
      exact ⟨he, t, List.mem_cons_of_mem _ ht, hs⟩
    · intro u hu
      obtain ⟨t, ht, hs⟩ := ih.2.1 u hu
      exact ⟨t, List.mem_cons_of_mem _ ht, hs⟩
  | hit _ hh =>
    have ⟨hs, he⟩ := popInst_hit _ _ _ _ hh
    exact ⟨fun a ha => by cases ha; exact ⟨he, _, List.mem_cons_self, hs⟩,
      fun u hu => ⟨u, List.mem_append_right _ (List.mem_reverse.mp hu), rfl⟩,
      fun u hu => List.mem_reverse.mpr hu⟩
  | @more _ t local' later ts rev m next _ hh _ ih =>
    have hc := popInst_origins _ _ _ _ _ hh
    refine ⟨?_, ?_, fun u hu => ih.2.2 u (List.mem_append_right _ hu)⟩
    · intro a ha
      obtain ⟨he, u, hu, hs⟩ := ih.1 a ha
      rcases List.mem_append.mp hu with hu | hu
      · exact ⟨he, t, List.mem_cons_self, hs.trans (hc u (List.mem_append_left _ hu))⟩
      · exact ⟨he, u, List.mem_cons_of_mem _ hu, hs⟩
    · intro u hu
      obtain ⟨v, hv, hs⟩ := ih.2.1 u hu
      simp only [List.mem_append] at hv
      rcases hv with (hv | hv) | (hv | hv)
      · exact ⟨t, List.mem_cons_self, hs.trans (hc v (List.mem_append_left _ hv))⟩
      · exact ⟨v, List.mem_append_left _ (List.mem_cons_of_mem _ hv), hs⟩
      · exact ⟨t, List.mem_cons_self, hs.trans (hc v (List.mem_append_right _ hv))⟩
      · exact ⟨v, List.mem_append_right _ hv, hs⟩

private def staysDead (now later : PcMask) : Pop → Prop
  | .hit _ => False
  | .more local' consumed =>
      AllThreads (fun t => now (Thread.pc t) = true) local' ∧
      AllThreads (fun t => later (Thread.pc t) = true) consumed

private theorem staysDead_at_pc (p : Program) (here : Cursor) (now later : PcMask) (t u : Thread)
    (hpc : Thread.pc t = Thread.pc u) :
    staysDead now later (popInst p here t) ↔ staysDead now later (popInst p here u) := by
  simp only [popInst, hpc]
  split <;> try simp [staysDead, AllThreads, retarget]
  all_goals split <;> simp [staysDead, AllThreads, retarget]

private def filterLive (dead : PcMask) (ts : List Thread) : List Thread :=
  ts.filter (fun t => !(dead (Thread.pc t)))

private theorem filterLive_eq_nil {dead : PcMask} {ts : List Thread} :
    filterLive dead ts = [] ↔ AllThreads (fun t => dead (Thread.pc t) = true) ts := by
  simp [filterLive, AllThreads, List.filter_eq_nil_iff]

private def trimPop (now later : PcMask) (act : Thread → Pop) (t : Thread) : Pop :=
  match act t with
  | .hit m => .hit m
  | .more local' consumed => .more (filterLive now local') (filterLive later consumed)

private theorem pops_unique {act : Thread → Pop} {seen : PcMask} {pending rev : List Thread}
    {m₁ m₂ : Option Match} {n₁ n₂ : List Thread}
    (h₁ : Pops act seen pending rev m₁ n₁) (h₂ : Pops act seen pending rev m₂ n₂) :
    m₁ = m₂ ∧ n₁ = n₂ := by
  induction h₁ generalizing m₂ n₂ <;> cases h₂ <;> simp_all <;> solve_by_elim

private theorem pops_trim {act : Thread → Pop} {seen : PcMask} {pending rev : List Thread}
    {m : Option Match} {next : List Thread} (h : Pops act seen pending rev m next)
    (now later : PcMask) (hclosed : ∀ t, now (Thread.pc t) = true → staysDead now later (act t)) :
    Pops (trimPop now later act) (fun pc => now pc || seen pc)
      (filterLive now pending) (filterLive later rev) m (filterLive later next) := by
  induction h with
  | done => simpa only [filterLive, List.filter_nil, List.filter_reverse] using (Pops.done (act := trimPop now later act))
  | @skip seen ts rev m next t hseen ht ih =>
    cases hd : now (Thread.pc t)
    · simpa [filterLive, hd] using Pops.skip (by simp [hd, hseen]) ih
    · simpa [filterLive, hd] using ih
  | @hit seen t m ts rev hseen ha =>
    have hd : now (Thread.pc t) = false := by
      cases he : now (Thread.pc t)
      · rfl
      · have hh := hclosed t he
        rw [ha] at hh
        exact False.elim hh
    simpa only [filterLive, List.filter_cons, hd, Bool.not_false, ite_true, List.filter_reverse] using
      Pops.hit (act := trimPop now later act) (by simp [hd, hseen]) (by simp [trimPop, ha])
  | @more seen t local' consumed ts rev m next hseen ha ht ih =>
    cases hd : now (Thread.pc t)
    · have hm : (fun pc => now pc || mark seen (Thread.pc t) pc) = mark (fun pc => now pc || seen pc) (Thread.pc t) := by
        funext pc
        by_cases hpc : pc = Thread.pc t <;> simp [mark, hpc]
      rw [hm] at ih
      simp only [filterLive, List.filter_append] at ih
      simpa [filterLive, hd] using Pops.more (act := trimPop now later act)
        (by simp [hd, hseen]) (by simp [trimPop, filterLive, ha]) ih
    · have hc := hclosed t hd
      rw [ha] at hc
      change AllThreads _ _ ∧ AllThreads _ _ at hc
      have hm : (fun pc => now pc || mark seen (Thread.pc t) pc) = (fun pc => now pc || seen pc) := by
        funext pc
        by_cases hpc : pc = Thread.pc t <;> simp [mark, hpc, hd]
      rw [hm] at ih
      have hloc := filterLive_eq_nil.mpr hc.1
      have hcons := filterLive_eq_nil.mpr hc.2
      have hfilter (d : PcMask) (x y : List Thread) :
          filterLive d (x ++ y) = filterLive d x ++ filterLive d y := List.filter_append x y
      rw [hfilter, hfilter, hloc, hcons, List.nil_append, List.nil_append] at ih
      simpa [filterLive, hd] using ih

-- A nonaccepting prefix of a successful traversal can be marked dead if its
-- consuming successors are dead. Already-seen PCs carry the caller's obligation.
private theorem pops_prefix_mask (p : Program) (here : Cursor)
    {seen : PcMask} {pending rev : List Thread} {m : Option Match} {next : List Thread}
    (h : Pops (popInst p here) seen pending rev m next) (future : PcMask) (early : Nat → Prop)
    (hnext : AllThreads (fun t => future (Thread.pc t) = true) next)
    (hno : ∀ a, m = some a → ¬ early a.startByte) :
    ∀ first rest, pending = first ++ rest → AllThreads (fun t => early (Thread.startByte t)) first →
      ∃ dead : PcMask, AllThreads (fun t => dead (Thread.pc t) = true) first ∧
        (∀ pc, seen pc = true → dead pc = true) ∧
        ∀ t, dead (Thread.pc t) = true → seen (Thread.pc t) = false →
          staysDead dead future (popInst p here t) := by
  induction h with
  | done =>
    intro first rest he hf
    cases first with
    | nil => exact ⟨_, by simp [AllThreads], fun _ h => h, fun _ ht hf => by simp_all⟩
    | cons => cases he
  | @skip seen ts rev m next t hs ht ih =>
    intro first rest he hf
    cases first with
    | nil => exact ⟨seen, by simp [AllThreads], fun _ h => h, fun _ ht hf => by simp_all⟩
    | cons u first =>
      obtain ⟨rfl, htail⟩ := List.cons.inj he
      obtain ⟨d, hd, hs', hc⟩ := ih hnext hno first rest htail (fun t ht => hf t (List.mem_cons_of_mem _ ht))
      exact ⟨d, by simpa [AllThreads] using And.intro (hs' _ hs) hd, hs', hc⟩
  | @hit seen t m ts rev hs ha =>
    intro first rest he hf
    cases first with
    | nil => exact ⟨seen, by simp [AllThreads], fun _ h => h, fun _ ht hf => by simp_all⟩
    | cons u first =>
      obtain ⟨rfl, _⟩ := List.cons.inj he
      exact False.elim (hno m rfl ((popInst_hit _ _ _ _ ha).1.symm ▸ hf t List.mem_cons_self))
  | @more seen t local' consumed ts rev m next hs ha ht ih =>
    intro first rest he hf
    cases first with
    | nil => exact ⟨seen, by simp [AllThreads], fun _ h => h, fun _ ht hf => by simp_all⟩
    | cons u first =>
      obtain ⟨rfl, htail⟩ := List.cons.inj he
      have hlocal : AllThreads (fun t => early (Thread.startByte t)) (local' ++ first) := by
        intro v hv
        rcases List.mem_append.mp hv with hv | hv
        · rw [popInst_origins _ _ _ _ _ ha v (List.mem_append_left _ hv)]
          exact hf t List.mem_cons_self
        · exact hf v (List.mem_cons_of_mem _ hv)
      obtain ⟨d, hd, hs', hc⟩ := ih hnext hno (local' ++ first) rest
        (by rw [List.append_assoc]; exact congrArg (local' ++ ·) htail) hlocal
      have hhead : d (Thread.pc t) = true := hs' _ (by simp [mark])
      refine ⟨d, ?_, fun pc h => hs' pc (by simp [mark, h]), ?_⟩
      · intro u hu
        rcases List.mem_cons.mp hu with rfl | hu
        · exact hhead
        · exact hd u (List.mem_append_right _ hu)
      · intro u hu hv
        by_cases he : Thread.pc t = Thread.pc u
        · apply (staysDead_at_pc _ _ _ _ t u he).mp
          rw [ha]
          refine ⟨fun v hv => hd v (List.mem_append_left _ hv), fun v hv => hnext v ?_⟩
          exact (pops_origins _ _ _ _ _ _ _ ht).2.2 v (List.mem_append_left _ hv)
        · exact hc u hu (by simp [mark, Ne.symm he, hv])

private def tickAt (p : Program) (input : Input) (pos : Nat) (seeds : List Thread) (steps : Nat) : PositionReport :=
  advance p (Input.cursor input pos) (positionBudget p) seeds (Array.replicate p.size false) [] steps

private theorem tick_pops (p : Program) (input : Input) (pos : Nat) (seeds : List Thread) (steps : Nat)
    (m : Option Match) (next : List Thread) (h : PositionReport.result (tickAt p input pos seeds steps) = .ok (m, next)) :
    Pops (popInst p (Input.cursor input pos)) (fun _ => false) seeds [] m next := by
  have hseen : seenView (Array.replicate p.size false) = fun _ => false := by
    funext pc
    simp only [seenView, Array.getElem?_replicate]
    split <;> rfl
  rw [← hseen]
  exact advance_pops p _ _ _ _ _ _ _ _ (by simp) h

private theorem search_end_lower (p : Program) (input : Input) (blank : Array Int)
    (positions pos floor : Nat) (seeds : List Thread) (best : Option Match) (steps : Nat) (m : Match)
    (hpos : floor ≤ pos) (hbest : best = some m → floor ≤ m.endRune)
    (h : (search p input blank positions pos seeds best steps).result = .ok (some m)) : floor ≤ m.endRune := by
  induction positions generalizing pos seeds best steps with
  | zero => rw [search.eq_1] at h; exact hbest (Except.ok.inj h)
  | succ n ih =>
    rw [search.eq_2] at h
    split at h
    · exact hbest (Except.ok.inj h)
    · let here := Input.cursor input pos
      let seeded := if best.isSome then seeds else seeds ++ [Thread.mk p.entry (Cursor.byteIndex here) blank]
      let tick := tickAt p input pos seeded steps
      change SearchReport.result (match PositionReport.result tick with
        | .error e => ⟨Except.error e, PositionReport.steps tick⟩
        | .ok (a, next) => search p input blank n (pos+1) next (a.or best) (PositionReport.steps tick)) = _ at h
      cases ht : PositionReport.result tick with
      | error e => rw [ht] at h; cases h
      | ok pair =>
        obtain ⟨a, next⟩ := pair
        rw [ht] at h
        have ho := (pops_origins _ _ _ _ _ _ _ (tick_pops _ _ _ _ _ _ _ ht)).1
        apply ih (pos+1) next (a.or best) (PositionReport.steps tick) (by omega) ?_ h
        intro hm
        cases a with
        | none => exact hbest hm
        | some m' =>
          have he := (ho m' rfl).1
          change m'.endRune = pos at he
          cases hm
          omega

private theorem search_best_origin (p : Program) (input : Input) (blank : Array Int)
    (positions pos : Nat) (seeds : List Thread) (best : Match) (steps : Nat) (m : Match) (early : Nat → Prop)
    (hseeds : AllThreads (fun t => early (Thread.startByte t)) seeds) (hbest : early best.startByte)
    (h : (search p input blank positions pos seeds (some best) steps).result = .ok (some m)) : early m.startByte := by
  induction positions generalizing pos seeds best steps with
  | zero => rw [search.eq_1] at h; cases h; exact hbest
  | succ n ih =>
    simp only [search.eq_2, Option.isSome_some, Bool.true_and, ite_true] at h
    split at h
    · cases h; exact hbest
    · let tick := tickAt p input pos seeds steps
      change SearchReport.result (match PositionReport.result tick with
        | .error e => ⟨Except.error e, PositionReport.steps tick⟩
        | .ok (a, next) => search p input blank n (pos+1) next (a.or (some best)) (PositionReport.steps tick)) = _ at h
      cases ht : PositionReport.result tick with
      | error e => rw [ht] at h; cases h
      | ok pair =>
        obtain ⟨a, next⟩ := pair
        rw [ht] at h
        obtain ⟨haccepted, hnext, _⟩ := pops_origins _ _ _ _ _ _ _ (tick_pops _ _ _ _ _ _ _ ht)
        have hn : AllThreads (fun t => early (Thread.startByte t)) next := by
          intro u hu
          obtain ⟨t, ht, he⟩ := hnext u hu
          rw [he]
          exact hseeds t (by simpa using ht)
        cases a with
        | none => exact ih _ _ _ _ hn hbest h
        | some m' =>
          obtain ⟨_, t, ht, he⟩ := haccepted m' rfl
          exact ih _ _ _ _ hn (he ▸ hseeds t ht) h

private def ClosedMasks (p : Program) (input : Input) (pos positions : Nat) (dead : Nat → PcMask) : Prop :=
  ∀ j, pos ≤ j → j < pos + positions → ∀ t, dead j (Thread.pc t) = true →
    staysDead (dead j) (dead (j+1)) (popInst p (Input.cursor input j) t)

private theorem search_tail_masks (p : Program) (input : Input) (blank : Array Int)
    (positions pos : Nat) (seeds : List Thread) (best : Match) (steps : Nat)
    (hbefore : best.endRune < pos)
    (h : (search p input blank positions pos seeds (some best) steps).result = .ok (some best)) :
    ∃ dead, ClosedMasks p input pos positions dead ∧ AllThreads (fun t => dead pos (Thread.pc t) = true) seeds := by
  induction positions generalizing pos seeds steps with
  | zero => exact ⟨fun _ _ => true, by intro j h₁ h₂; omega, by simp [AllThreads]⟩
  | succ n ih =>
    simp only [search.eq_2, Option.isSome_some, Bool.true_and, ite_true] at h
    split at h
    · rename_i hs
      exact ⟨fun _ _ => false, by simp [ClosedMasks], by simp [AllThreads, List.isEmpty_iff.mp hs]⟩
    · let tick := tickAt p input pos seeds steps
      change SearchReport.result (match PositionReport.result tick with
        | .error e => ⟨Except.error e, PositionReport.steps tick⟩
        | .ok (a, next) => search p input blank n (pos+1) next (a.or (some best)) (PositionReport.steps tick)) = _ at h
      cases ht : PositionReport.result tick with
      | error e => rw [ht] at h; cases h
      | ok pair =>
        obtain ⟨a, next⟩ := pair
        rw [ht] at h
        have trace := tick_pops p input pos seeds steps a next ht
        have hn : a = none := by
          cases a with
          | none => rfl
          | some a =>
            have he := ((pops_origins _ _ _ _ _ _ _ trace).1 a rfl).1
            change a.endRune = pos at he
            have hh := search_end_lower p input blank n (pos+1) pos next (some a) (PositionReport.steps tick) best
              (Nat.le_succ _) (fun hb => by cases hb; omega) h
            omega
        subst a
        obtain ⟨dead, hclosed, hdead⟩ := ih (pos+1) next (PositionReport.steps tick) (by omega) h
        obtain ⟨localDead, hlocal, _, hclosure⟩ := pops_prefix_mask p (Input.cursor input pos) trace (dead (pos+1))
          (fun _ => True) hdead (by simp) seeds [] (by simp) (by simp [AllThreads])
        refine ⟨fun j => if j = pos then localDead else dead j, ?_, ?_⟩
        · intro j hlo hhi t ht
          by_cases he : j = pos
          · subst j
            simpa using hclosure t (by simpa using ht) rfl
          · have hs : j+1 ≠ pos := by omega
            simpa only [he, hs, ite_false] using hclosed j (by omega) (by omega) t (by simpa [he] using ht)
        · simpa using hlocal

private theorem search_masked_tail (p : Program) (input : Input) (blank : Array Int)
    (positions pos : Nat) (seeds : List Thread) (best : Match) (steps : Nat) (a : Option Match)
    (dead : Nat → PcMask) (hclosed : ClosedMasks p input pos positions dead)
    (hdead : AllThreads (fun t => dead pos (Thread.pc t) = true) seeds)
    (h : (search p input blank positions pos seeds (some best) steps).result = .ok a) : a = some best := by
  induction positions generalizing pos seeds steps with
  | zero => rw [search.eq_1] at h; exact (Except.ok.inj h).symm
  | succ n ih =>
    simp only [search.eq_2, Option.isSome_some, Bool.true_and, ite_true] at h
    split at h
    · exact (Except.ok.inj h).symm
    · let tick := tickAt p input pos seeds steps
      change SearchReport.result (match PositionReport.result tick with
        | .error e => ⟨Except.error e, PositionReport.steps tick⟩
        | .ok (m, next) => search p input blank n (pos+1) next (m.or (some best)) (PositionReport.steps tick)) = _ at h
      cases ht : PositionReport.result tick with
      | error e => rw [ht] at h; cases h
      | ok pair =>
        obtain ⟨m, next⟩ := pair
        rw [ht] at h
        have trace := tick_pops p input pos seeds steps m next ht
        have trimmed := pops_trim trace (dead pos) (dead (pos+1)) (hclosed pos (by omega) (by omega))
        rw [filterLive_eq_nil.mpr hdead] at trimmed
        obtain ⟨rfl, hn⟩ := pops_unique trimmed .done
        apply ih (pos+1) next (PositionReport.steps tick) ?_ (filterLive_eq_nil.mp hn) h
        intro j hlo hhi t ht
        exact hclosed j (by omega) (by omega) t ht

-- A search reaching a match at the target start has not accepted any earlier
-- start: after an accept it stops seeding new starts.
private theorem search_cut_to (p : Program) (text : String) (blank : Array Int)
    (positions pos q : Nat) (seeds : List Thread) (steps : Nat) (m : Match)
    (hq : q ≤ text.length) (hpos : pos ≤ q) (hbudget : pos + positions = text.length + 1)
    (hseeds : AllThreads (fun t => Thread.startByte t < offset text q) seeds)
    (hm : m.startByte = offset text q)
    (h : (search p (decodeInput text) blank positions pos seeds none steps).result = .ok (some m)) :
    ∃ prior work, AllThreads (fun t => Thread.startByte t < offset text q) prior ∧
      (search p (decodeInput text) blank (text.length + 1 - q) q prior none work).result = .ok (some m) := by
  induction positions generalizing pos seeds steps with
  | zero => omega
  | succ n ih =>
    by_cases he : pos = q
    · subst pos
      have hlen : text.length + 1 - q = n + 1 := by omega
      exact ⟨seeds, steps, hseeds, hlen.symm ▸ h⟩
    · let input := decodeInput text
      let seeded := seeds ++ [Thread.mk p.entry (Cursor.byteIndex (Input.cursor input pos)) blank]
      let tick := tickAt p input pos seeded steps
      simp only [search.eq_2, Option.isSome_none, Bool.false_and, Bool.false_eq_true, ite_false] at h
      change SearchReport.result (match PositionReport.result tick with
        | .error e => ⟨Except.error e, PositionReport.steps tick⟩
        | .ok (a, next) => search p input blank n (pos+1) next (a.or none) (PositionReport.steps tick)) = _ at h
      cases ht : PositionReport.result tick with
      | error e => rw [ht] at h; cases h
      | ok pair =>
        obtain ⟨a, next⟩ := pair
        rw [ht] at h
        have hs : AllThreads (fun t => Thread.startByte t < offset text q) seeded := by
          intro t ht
          rcases List.mem_append.mp ht with ht | ht
          · exact hseeds t ht
          · rw [List.mem_singleton] at ht
            subst t
            change Cursor.byteIndex (Input.cursor (decodeInput text) pos) < offset text q
            rw [cursor_offset text (by omega)]
            exact offset_strict text (by omega) hq
        obtain ⟨haccepted, hnext, _⟩ := pops_origins _ _ _ _ _ _ _ (tick_pops _ _ _ _ _ _ _ ht)
        have hn : AllThreads (fun t => Thread.startByte t < offset text q) next := by
          intro t ht
          obtain ⟨u, hu, hh⟩ := hnext t ht
          rw [hh]
          exact hs u (by simpa using hu)
        cases a with
        | none => exact ih (pos+1) next (PositionReport.steps tick) (by omega) (by omega) hn h
        | some a =>
          obtain ⟨_, t, ht, ha⟩ := haccepted a rfl
          have hx := search_best_origin p input blank n (pos+1) next a (PositionReport.steps tick) m
            (· < offset text q) hn (ha ▸ hs t ht) h
          omega

private theorem search_hit_at (p : Program) (input : Input) (blank : Array Int)
    (n q : Nat) (seeds : List Thread) (steps : Nat) (m : Match) (hr : m.endRune = q)
    (h : (search p input blank (n+1) q seeds none steps).result = .ok (some m)) :
    let tick := tickAt p input q (seeds ++ [Thread.mk p.entry (Cursor.byteIndex (Input.cursor input q)) blank]) steps
    ∃ next, PositionReport.result tick = .ok (some m, next) ∧
      (search p input blank n (q+1) next (some m) (PositionReport.steps tick)).result = .ok (some m) := by
  intro tick
  simp only [search.eq_2, Option.isSome_none, Bool.false_and, Bool.false_eq_true, ite_false] at h
  change SearchReport.result (match PositionReport.result tick with
    | .error e => ⟨Except.error e, PositionReport.steps tick⟩
    | .ok (a, next) => search p input blank n (q+1) next (a.or none) (PositionReport.steps tick)) = _ at h
  cases ht : PositionReport.result tick with
  | error e => rw [ht] at h; cases h
  | ok pair =>
    obtain ⟨a, next⟩ := pair
    rw [ht] at h
    have he : a = some m := by
      by_cases he : a = some m
      · exact he
      · have hh := search_end_lower p input blank n (q+1) (q+1) next (a.or none)
          (PositionReport.steps tick) m (Nat.le_refl _) (fun hh => False.elim (he (by simpa using hh))) h
        omega
    subst a
    exact ⟨next, rfl, h⟩

/-- Rebase an empty match to its own rune boundary without changing the match.
    Discarded priority prefixes consist only of PCs whose successors cannot accept. -/
theorem pikeSearch_empty_restarts (r : Regexp) (text : String) (start : Nat) (m : Match)
    (hstart : start ≤ text.length) (hmatch : (pikeSearch (compile r) text start).result = .ok (some m))
    (hempty : m.startByte = m.endByte) :
    (pikeSearch (compile r) text m.endRune).result = .ok (some m) := by
  obtain ⟨⟨hlo, _, _⟩, hrune, hbyte, _, _, _, _⟩ := match_at_cursor_fits r text start m hstart hmatch
  let q := m.endRune
  let n := text.length - q
  let p := compile r
  let input := decodeInput text
  let blank := Array.replicate (2 * p.subexpNames.size) (-1 : Int)
  let fresh := Thread.mk p.entry (Cursor.byteIndex (Input.cursor input q)) blank
  have hab : m.startByte = offset text q := hempty.trans hbyte
  have hq : start ≤ q := by
    by_cases hn : q < start
    · have := offset_strict text hn hstart
      omega
    · omega
  have hcount : text.length + 1 - q = n+1 := by dsimp only [n]; omega
  rw [pikeSearch, searchFrom, decoded_size] at hmatch
  obtain ⟨prior, work, hp, h⟩ := search_cut_to p text blank (text.length+1-start) start q [] 0 m hrune hq
    (by omega) (by simp [AllThreads]) hab hmatch
  rw [hcount] at h
  obtain ⟨next, hlocal, htail⟩ := search_hit_at p input blank n q prior work m rfl h
  obtain ⟨masks, hclosed, hdead⟩ := search_tail_masks p input blank n (q+1) next m
    (PositionReport.steps (tickAt p input q (prior ++ [fresh]) work)) (by dsimp [q]; omega) htail
  have trace := tick_pops p input q (prior ++ [fresh]) work (some m) next hlocal
  obtain ⟨localDead, hlocalDead, _, hnow⟩ := pops_prefix_mask p (Input.cursor input q) trace (masks (q+1))
    (· < offset text q) hdead (by intro a ha; cases ha; omega) prior [fresh] rfl hp
  have htrim := pops_trim trace localDead (masks (q+1)) (fun t ht => hnow t ht rfl)
  have hfiltered : filterLive localDead (prior ++ [fresh]) = filterLive localDead [fresh] := by
    have he : filterLive localDead (prior ++ [fresh]) =
        filterLive localDead prior ++ filterLive localDead [fresh] := List.filter_append prior [fresh]
    rw [he, filterLive_eq_nil.mpr hlocalDead, List.nil_append]
  rw [hfiltered] at htrim
  obtain ⟨answer, hanswer⟩ := (pikevm_bounded_steps r text q).1
  rw [pikeSearch, searchFrom, decoded_size, hcount] at hanswer
  simp only [search.eq_2, Option.isSome_none, Bool.false_and, Bool.false_eq_true, ite_false, List.nil_append] at hanswer
  let tick := tickAt p input q [fresh] 0
  change SearchReport.result (match PositionReport.result tick with
    | .error e => ⟨Except.error e, PositionReport.steps tick⟩
    | .ok (a, next) => search p input blank n (q+1) next (a.or none) (PositionReport.steps tick)) = _ at hanswer
  cases ht : PositionReport.result tick with
  | error e => rw [ht] at hanswer; cases hanswer
  | ok pair =>
    obtain ⟨a, next'⟩ := pair
    rw [ht] at hanswer
    have other := pops_trim (tick_pops p input q [fresh] 0 a next' ht) localDead (masks (q+1)) (fun t ht => hnow t ht rfl)
    obtain ⟨he, hsame⟩ := pops_unique other htrim
    subst a
    have hdead' : AllThreads (fun t => masks (q+1) (Thread.pc t) = true) next' :=
      filterLive_eq_nil.mp (hsame.trans (filterLive_eq_nil.mpr hdead))
    have he := search_masked_tail p input blank n (q+1) next' m (PositionReport.steps tick) answer masks hclosed hdead' hanswer
    rw [he] at hanswer
    rw [pikeSearch, searchFrom, decoded_size, hcount]
    simp only [search.eq_2, Option.isSome_none, Bool.false_and, Bool.false_eq_true, ite_false, List.nil_append]
    change SearchReport.result (match PositionReport.result tick with
      | .error e => ⟨Except.error e, PositionReport.steps tick⟩
      | .ok (a, next) => search p input blank n (q+1) next (a.or none) (PositionReport.steps tick)) = _
    rw [ht]
    exact hanswer

private theorem match_row_well_formed (r : Regexp) (input : String) (pos : Nat) (m : Match)
    (h : MatchFits input (offset input pos) (r.numSubexp + 1) m) : WellFormedMatchRow r input m.slots := by
  have liftBoundary (b : Nat) (h : Boundary input b) : ∃ k, k ≤ input.length ∧ b = runeByte input k := by
    obtain ⟨k, hk, hb⟩ := h
    exact ⟨k, hk, by rwa [runeByte_in_range input hk]⟩
  obtain ⟨hrange, hrune, hbyte, hcount, hstart, hstop, hgroups⟩ := h
  obtain ⟨_, hspan, hboundary⟩ := hrange
  have hend := offset_mono input hrune
  rw [offset_end, ← hbyte] at hend
  refine ⟨m.startByte, m.endByte, ⟨hstart, hstop⟩, hspan, hend,
    liftBoundary _ hboundary, liftBoundary _ ⟨_, hrune, hbyte⟩, hcount, ?_⟩
  intro i hi
  rcases hgroups i (by omega) with hblank | ⟨l, u, hl, hu, ⟨hleft, _, hlb⟩, ⟨_, hright, hub⟩, hlu⟩
  · exact Or.inl hblank
  · exact Or.inr ⟨l, u, hl, hu, hleft, hlu, hright, liftBoundary _ hlb, liftBoundary _ hub⟩

private theorem rowSpan_unique {row : Array Int} {a b c d : Nat} (h₁ : RowSpan row a b) (h₂ : RowSpan row c d) :
    a = c ∧ b = d := by
  exact ⟨Int.ofNat_inj.mp (Option.some.inj (h₁.1.symm.trans h₂.1)),
    Int.ofNat_inj.mp (Option.some.inj (h₁.2.symm.trans h₂.2))⟩

private def RowOrder (a b : Array Int) : Prop :=
  ∀ start stop nextStart nextStop, RowSpan a start stop → RowSpan b nextStart nextStop →
    stop ≤ nextStart ∧ stop < nextStop ∧ start < nextStart

-- At equality, `prevEnd` suppresses another match ending at the cursor.
-- An earlier empty match at this boundary also replays at the new cursor.
private structure RowsAt (r : Regexp) (input : String) (pos : Nat) (prevEnd : Option Nat)
    (rows : Array (Array Int)) : Prop where
  formed : ∀ row ∈ rows.toList, WellFormedMatchRow r input row
  ordered : rows.toList.Pairwise RowOrder
  before : ∀ row ∈ rows.toList, ∀ a b, RowSpan row a b →
    b ≤ runeByte input pos ∧ (b = runeByte input pos → prevEnd = some b ∧
      (a = b → ∃ m, (pikeSearch (compile r) input pos).result = .ok (some m) ∧ m.endRune = pos))

private theorem findAll_rows (r : Regexp) (input : String) (fuel pos : Nat) (prevEnd remaining : Option Nat)
    (rows out : Array (Array Int)) (hrows : RowsAt r input pos prevEnd rows)
    (hresult : scanMatches (compile r) (decodeInput input) fuel pos prevEnd remaining rows = .ok out) :
    (∀ row ∈ out.toList, WellFormedMatchRow r input row) ∧ out.toList.Pairwise RowOrder := by
  induction fuel generalizing pos prevEnd remaining rows with
  | zero =>
    rw [scanMatches.eq_1] at hresult
    split at hresult
    · cases hresult; exact ⟨hrows.formed, hrows.ordered⟩
    · cases hresult
  | succ fuel ih =>
    rw [scanMatches.eq_2, decoded_size] at hresult
    split at hresult
    · cases hresult; exact ⟨hrows.formed, hrows.ordered⟩
    · rename_i hcont
      have hpos : pos ≤ input.length := by
        by_cases hh : input.length < pos
        · simp [hh] at hcont
        · omega
      cases hm : (searchFrom (compile r) (decodeInput input) pos).result with
      | error err => rw [hm] at hresult; cases hresult
      | ok result =>
        rw [hm] at hresult
        cases result with
        | none => cases hresult; exact ⟨hrows.formed, hrows.ordered⟩
        | some m =>
          have hf := match_at_cursor_fits r input pos m hpos hm
          have hw := match_row_well_formed r input pos m hf
          obtain ⟨hrange, hem, hbyte, _, hs, he, _⟩ := hf
          obtain ⟨hstart, hspan, _⟩ := hrange
          have hroot : RowSpan m.slots m.startByte m.endByte := ⟨hs, he⟩
          rw [← runeByte_in_range input hpos] at hstart
          have hend : m.endByte = runeByte input m.endRune := hbyte.trans (runeByte_in_range input hem).symm
          have hrune : pos ≤ m.endRune := by
            by_cases hh : m.endRune < pos
            · have := runeByte_strict input hh
              omega
            · omega
          let emptyHere := m.endRune == pos
          let accept := !(emptyHere && prevEnd == some m.startByte)
          let next := if emptyHere then pos + 1 else m.endRune
          have hnext : pos < next := by
            by_cases he : m.endRune = pos <;> simp [next, emptyHere, he] <;> omega
          have hafter : m.endRune ≤ next := by
            by_cases he : m.endRune = pos <;> simp [next, emptyHere, he]
          have hprev (row : Array Int) (hr : row ∈ rows.toList) (a b : Nat) (hs : RowSpan row a b) :
              b ≤ runeByte input next ∧ (b = runeByte input next → some m.endByte = some b ∧
                (a = b → ∃ mx, (pikeSearch (compile r) input next).result = .ok (some mx) ∧ mx.endRune = next)) := by
            have hb := (hrows.before row hr a b hs).1
            have hlt := runeByte_strict input hnext
            exact ⟨by omega, fun he => by omega⟩
          apply ih next (some m.endByte) (if accept then remaining.map (· - 1) else remaining)
            (if accept then rows.push m.slots else rows) ?_ hresult
          by_cases ha : accept = true
          · rw [ite_eq_left ha]
            refine ⟨?_, ?_, ?_⟩
            · intro row hrow
              rw [Array.toList_push, List.mem_append, List.mem_singleton] at hrow
              rcases hrow with hrow | rfl
              · exact hrows.formed row hrow
              · exact hw
            · rw [Array.toList_push, List.pairwise_append]
              refine ⟨hrows.ordered, by simp, ?_⟩
              intro row hrow new hnew a b c d hleft hright
              simp only [List.mem_singleton] at hnew
              subst new
              obtain ⟨rfl, rfl⟩ := rowSpan_unique hright hroot
              obtain ⟨hb, hsame⟩ := hrows.before row hrow a b hleft
              have hordered : b ≤ m.startByte := by omega
              have hsuppress (hbp : b = runeByte input pos) (hrp : m.endRune = pos) : False := by
                have hprev' := (hsame hbp).1
                have he : m.endByte = runeByte input pos := by rw [hend, hrp]
                have hs : m.startByte = b := by omega
                simp [accept, emptyHere, hrp, hs, hprev'] at ha
              refine ⟨hordered, ?_, ?_⟩
              · by_cases hEq : b = m.endByte
                · have hrp : m.endRune = pos := by
                    by_cases hn : pos < m.endRune
                    · have := runeByte_strict input hn
                      omega
                    · omega
                  exact (hsuppress (by omega) hrp).elim
                · omega
              · obtain ⟨a', b', hrowSpan, hspan', _⟩ := hrows.formed row hrow
                obtain ⟨ha', hb'⟩ := rowSpan_unique hrowSpan hleft
                rw [ha', hb'] at hspan'
                by_cases hEq : a = m.startByte
                · have hbp : b = runeByte input pos := by omega
                  obtain ⟨mx, hmx, hxrune⟩ := (hsame hbp).2 (by omega)
                  change (pikeSearch (compile r) input pos).result = .ok (some m) at hm
                  have hsameMatch := Option.some.inj (Except.ok.inj (hm.symm.trans hmx))
                  exact (hsuppress hbp (hsameMatch ▸ hxrune)).elim
                · omega
            · intro row hrow a b hrowSpan
              rw [Array.toList_push, List.mem_append, List.mem_singleton] at hrow
              rcases hrow with hrow | rfl
              · exact hprev row hrow a b hrowSpan
              · obtain ⟨rfl, rfl⟩ := rowSpan_unique hrowSpan hroot
                by_cases he : m.endRune < next
                · have hlt := runeByte_strict input he
                  exact ⟨by omega, fun heq => by omega⟩
                · have hs : m.endRune = next := by omega
                  refine ⟨by rw [hend, hs]; exact Nat.le_refl _, fun _ => ⟨rfl, ?_⟩⟩
                  intro hEmpty
                  refine ⟨m, ?_, hs⟩
                  rw [← hs]
                  exact pikeSearch_empty_restarts r input pos m hpos hm hEmpty
          · rw [ite_eq_right ha]
            exact ⟨hrows.formed, hrows.ordered, hprev⟩

private theorem findAll_output_invariants (r : Regexp) (input : String) (count : Int) (out : Array (Array Int))
    (h : findAllSubmatchIndex (compile r) input count = .ok out) :
    (∀ row ∈ out.toList, WellFormedMatchRow r input row) ∧ out.toList.Pairwise RowOrder :=
  findAll_rows r input _ _ _ _ #[] out ⟨by simp, by simp, by simp⟩ h

theorem findAll_rows_well_formed (r : Regexp) (input : String) (count : Int) (rows : Array (Array Int))
    (h : findAllSubmatchIndex (compile r) input count = .ok rows) (i : Nat) (hi : i < rows.size) :
    WellFormedMatchRow r input rows[i] := by
  apply (findAll_output_invariants r input count rows h).1
  exact List.getElem_mem (l := rows.toList) hi

theorem findAll_spans_nonoverlapping (r : Regexp) (input : String) (count : Int) (rows : Array (Array Int))
    (h : findAllSubmatchIndex (compile r) input count = .ok rows)
    (i j : Nat) (hi : i < rows.size) (hj : j < rows.size) (hij : i < j)
    (a b c d : Nat) (hleft : RowSpan rows[i] a b) (hright : RowSpan rows[j] c d) : b ≤ c :=
  ((List.pairwise_iff_getElem.mp (findAll_output_invariants r input count rows h).2) i j hi hj hij
    a b c d hleft hright).1

theorem findAll_starts_strictly_increasing (r : Regexp) (input : String) (count : Int) (rows : Array (Array Int))
    (h : findAllSubmatchIndex (compile r) input count = .ok rows)
    (i j : Nat) (hi : i < rows.size) (hj : j < rows.size) (hij : i < j)
    (a b c d : Nat) (hleft : RowSpan rows[i] a b) (hright : RowSpan rows[j] c d) : a < c :=
  ((List.pairwise_iff_getElem.mp (findAll_output_invariants r input count rows h).2) i j hi hj hij
    a b c d hleft hright).2.2

theorem findAll_ends_strictly_increasing (r : Regexp) (input : String) (count : Int) (rows : Array (Array Int))
    (h : findAllSubmatchIndex (compile r) input count = .ok rows)
    (i j : Nat) (hi : i < rows.size) (hj : j < rows.size) (hij : i < j)
    (a b c d : Nat) (hleft : RowSpan rows[i] a b) (hright : RowSpan rows[j] c d) : b < d :=
  ((List.pairwise_iff_getElem.mp (findAll_output_invariants r input count rows h).2) i j hi hj hij
    a b c d hleft hright).2.1

/-- An empty match at the active cursor advances one rune, even if suppressed. -/
theorem findAll_empty_rune_advance (r : Regexp) (input : String) (pos fuel : Nat)
    (prevEnd remaining : Option Nat) (rows : Array (Array Int)) (m : Match)
    (hpos : pos ≤ input.length) (hcount : remaining ≠ some 0)
    (hm : (pikeSearch (compile r) input pos).result = .ok (some m)) (hrune : m.endRune = pos) :
    let accept := prevEnd != some m.startByte
    scanMatches (compile r) (decodeInput input) (fuel + 1) pos prevEnd remaining rows =
      scanMatches (compile r) (decodeInput input) fuel (pos + 1) (some m.endByte)
        (if accept then remaining.map (· - 1) else remaining)
        (if accept then rows.push m.slots else rows) ∧
      m.startByte = m.endByte ∧ m.endByte < runeByte input (pos + 1) := by
  obtain ⟨⟨hs, he, _⟩, _, hbyte, _, _, _, _⟩ := match_at_cursor_fits r input pos m hpos hm
  have hend : m.endByte = offset input pos := by rw [hbyte, hrune]
  have hadvance := runeByte_strict input (Nat.lt_succ_self pos)
  rw [runeByte_in_range input hpos, ← hend] at hadvance
  refine ⟨?_, by omega, hadvance⟩
  change (searchFrom (compile r) (decodeInput input) pos).result = .ok (some m) at hm
  rw [scanMatches.eq_2, decoded_size]
  simp only [Nat.not_lt.mpr hpos, decide_false, Bool.false_or, beq_iff_eq, hcount, ite_false,
    hm, bind, Except.bind, hrune, beq_self_eq_true, Bool.true_and, ite_true, bne]

example : findAllSubmatchIndex (compile .empty) "é" = .ok #[#[0, 0], #[2, 2]] := rfl

-- An older thread consumes two runes but fails its assertion. The delayed
-- empty match is emitted once when the scan reaches that boundary.
#guard
  let p := compile (.alternate [
    .concat [.literal false ['é'.val], .literal false ['c'.val], .emptyWidth .beginText],
    .emptyWidth .wordBoundary])
  (pikeSearch p "éca" 0).result.toOption.any (fun m =>
    m.any (fun m => m.endRune == 1 && m.slots == #[2, 2])) &&
  (findAllSubmatchIndex p "éca").toOption == some #[#[2, 2], #[4, 4]]

#guard (findAllSubmatchIndex (compile (.star (.literal false ['a'.val]) false)) "baac").toOption ==
  some #[#[0, 0], #[1, 3], #[4, 4]]

end Matching

#print axioms class_contains_ordered
#print axioms class_normalize_contains
#print axioms class_union_contains
#print axioms class_complement_contains
#print axioms class_signed_contains
#print axioms class_empty_contains
#print axioms class_universe_contains
#print axioms class_closeFold_contains
#print axioms class_closeFold_extensive
#print axioms class_closeFold_saturates_orbit
#print axioms class_closeFold_monotone
#print axioms extract_total
#print axioms extract_deterministic
#print axioms expand_preserves_literal_prefix
#print axioms expand_numeric_sound
#print axioms expand_name_first_participating
#print axioms compile_entry_in_bounds
#print axioms compile_program_nonempty
#print axioms pikeSearch_empty_input_bounded
#print axioms pikeSearch_deterministic
#print axioms findAllSubmatchIndex_deterministic
#print axioms pikeSearch_empty_restarts
#print axioms findAll_rows_well_formed
#print axioms findAll_spans_nonoverlapping
#print axioms findAll_starts_strictly_increasing
#print axioms findAll_ends_strictly_increasing
#print axioms findAll_empty_rune_advance

end GoRegexSpec.Proofs
