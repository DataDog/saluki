import GoRegexSpec.Aeneas.GoRegex
import GoRegexSpec.CharClass

open Aeneas Aeneas.Std Result ControlFlow

namespace GoRegexSpec.Aeneas

open GoRegexMIR

private abbrev lower (ranges : Slice U32) (i : Nat) : U32 := ranges.val[2 * i]!
private abbrev upper (ranges : Slice U32) (i : Nat) : U32 := ranges.val[2 * i + 1]!

private def Ordered (ranges : Slice U32) : Prop :=
  (∀ i, i < ranges.val.length / 2 → lower ranges i ≤ upper ranges i) ∧
  ∀ i j, i < j → j < ranges.val.length / 2 → upper ranges i < lower ranges j

private def MatchesAt (rune : U32) (ranges : Slice U32) (i : Nat) : Prop :=
  lower ranges i ≤ rune ∧ rune ≤ upper ranges i

-- In-bounds interval indices are less than the slice length divided by two.
-- Search windows are half-open and count complete intervals, not endpoints.
private def HasMatch (rune : U32) (ranges : Slice U32) (lo hi : Nat) : Prop :=
  ∃ i, lo ≤ i ∧ i < hi ∧ MatchesAt rune ranges i

private theorem index_value (ranges : Slice U32) (i : Usize) (valid : i.val < ranges.val.length) :
    ranges.index_usize i ⦃ x => x = ranges.val[i.val]! ⦄ := by
  simpa only [getElem!_pos ranges.val i.val valid] using Slice.index_usize_spec ranges i valid

private theorem success {α : Type} {r : Result α} {p : α → Prop} (h : r ⦃ p ⦄) :
    ∃ x, r = ok x ∧ p x := by
  induction r using Result.cases with
  | ret x => exact ⟨x, rfl, (WP.spec_ok x).mp h⟩
  | vis e k => exact ((WP.spec_vis e k).mp h).elim
  | div => exact (WP.spec_div.mp h).elim

private theorem restrict_window {rune : U32} {ranges : Slice U32} {lo hi lo' hi' : Nat}
    (hlo : lo ≤ lo') (hhi : hi' ≤ hi)
    (discard : ∀ i, lo ≤ i → i < hi → (i < lo' ∨ hi' ≤ i) → ¬ MatchesAt rune ranges i) :
    HasMatch rune ranges lo' hi' ↔ HasMatch rune ranges lo hi := by
  constructor
  · rintro ⟨i, h₁, h₂, hit⟩
    exact ⟨i, Nat.le_trans hlo h₁, Nat.lt_of_lt_of_le h₂ hhi, hit⟩
  · rintro ⟨i, h₁, h₂, hit⟩
    by_cases hwin : lo' ≤ i ∧ i < hi'
    · exact ⟨i, hwin.1, hwin.2, hit⟩
    · exact (discard i h₁ h₂ (by omega) hit).elim

private theorem no_match_at_or_after {rune : U32} {ranges : Slice U32} {mid i : Nat}
    (ord : Ordered ranges) (hij : mid ≤ i) (hib : i < ranges.val.length / 2)
    (below : rune < lower ranges mid) : ¬ MatchesAt rune ranges i := by
  intro hit
  rcases Nat.eq_or_lt_of_le hij with rfl | hlt
  · exact (not_le_of_gt below) hit.1
  · have hmid := ord.1 mid (Nat.lt_trans hlt hib)
    have hsep := ord.2 mid i hlt hib
    exact (not_le_of_gt (lt_trans (lt_of_lt_of_le below hmid) hsep)) hit.1

private theorem no_match_at_or_before {rune : U32} {ranges : Slice U32} {mid i : Nat}
    (ord : Ordered ranges) (hij : i ≤ mid) (hib : mid < ranges.val.length / 2)
    (above : upper ranges mid < rune) : ¬ MatchesAt rune ranges i := by
  intro hit
  rcases Nat.eq_or_lt_of_le hij with rfl | hlt
  · exact (not_le_of_gt above) hit.2
  · have hmid := ord.1 mid hib
    have hsep := ord.2 i mid hlt hib
    exact (not_le_of_gt (lt_trans (lt_of_lt_of_le hsep hmid) above)) hit.2

-- Safety does not depend on order. Order is used only to identify the return value.
private theorem linear_spec (rune : U32) (ranges : Slice U32) (hshort : ranges.val.length ≤ 8) :
    prog.matches_class_loop0 rune ranges 0#usize ⦃ b =>
      Ordered ranges → (b = true ↔ HasMatch rune ranges 0 (ranges.val.length / 2)) ⦄ := by
  unfold prog.matches_class_loop0
  apply loop.spec_decr_nat (fun cursor => ranges.val.length - cursor.val)
    (fun cursor => cursor.val ≤ ranges.val.length ∧ cursor.val % 2 = 0 ∧
      (Ordered ranges → (HasMatch rune ranges (cursor.val / 2) (ranges.val.length / 2) ↔
        HasMatch rune ranges 0 (ranges.val.length / 2))))
  · intro cursor ⟨hbound, heven, hwindow⟩
    unfold prog.matches_class_loop0.body
    step as ⟨next, hnext⟩
    split
    · rename_i htest
      have hnextBound : next.val < ranges.val.length := by
        simpa only [Slice.len_val] using (show next.val < ranges.len.val from htest)
      have hEvenIndex : cursor.val = 2 * (cursor.val / 2) := by omega
      have hright : cursor.val / 2 < ranges.val.length / 2 := by omega
      step with index_value as ⟨lo, hlo⟩
      have hloEq : lo = lower ranges (cursor.val / 2) := by rw [hlo, lower, ← hEvenIndex]
      split
      · rename_i hbelow
        rw [WP.spec_ok]
        intro ord
        simp only [Bool.false_eq_true, false_iff]
        rintro hit
        obtain ⟨i, h₁, h₂, hi⟩ := (hwindow ord).mpr hit
        exact no_match_at_or_after ord h₁ h₂ (hloEq ▸ hbelow) hi
      · rename_i hnotBelow
        step with index_value as ⟨hi, hhi⟩
        have hhiEq : hi = upper ranges (cursor.val / 2) := by rw [hhi, upper, ← hEvenIndex, hnext]
        split
        · rename_i hwithin
          rw [WP.spec_ok]
          intro ord
          simp only [true_iff]
          apply (hwindow ord).mp
          exact ⟨cursor.val / 2, Nat.le_refl _, hright, hloEq ▸ le_of_not_gt hnotBelow, hhiEq ▸ hwithin⟩
        · rename_i habove
          step as ⟨at', hat'⟩
          have hnextPair : at'.val / 2 = cursor.val / 2 + 1 := by omega
          refine ⟨by omega, by omega, ?_, by omega⟩
          intro ord
          rw [hnextPair]
          refine (restrict_window (by omega) (Nat.le_refl _) ?_).trans (hwindow ord)
          intro i h₁ h₂ hout
          have : i = cursor.val / 2 := by omega
          subst i
          exact fun hit => habove (hhiEq.symm ▸ hit.2)
    · rename_i hstop
      have hstop' : ¬ next.val < ranges.val.length := by
        simpa only [Slice.len_val] using (show ¬ next.val < ranges.len.val from hstop)
      rw [WP.spec_ok]
      intro ord
      simp only [Bool.false_eq_true, false_iff]
      rintro hit
      obtain ⟨i, h₁, h₂, _⟩ := (hwindow ord).mpr hit
      omega
  · exact ⟨by scalar_tac, by scalar_tac, fun _ => by simp⟩

private theorem binary_spec (rune : U32) (ranges : Slice U32) (start stop : Usize)
    (hstart : start.val ≤ stop.val) (hstop : stop.val ≤ ranges.val.length / 2) :
    prog.matches_class_loop1 rune ranges start stop ⦃ b =>
      Ordered ranges → (b = true ↔ HasMatch rune ranges start.val stop.val) ⦄ := by
  unfold prog.matches_class_loop1
  apply loop.spec_decr_nat (fun (lo, hi) => hi.val - lo.val)
    (fun (lo, hi) => lo.val ≤ hi.val ∧ hi.val ≤ ranges.val.length / 2 ∧
      (Ordered ranges → (HasMatch rune ranges lo.val hi.val ↔
        HasMatch rune ranges start.val stop.val)))
  · rintro ⟨lo, hi⟩ ⟨hLe, hHi, hwindow⟩
    dsimp only
    unfold prog.matches_class_loop1.body
    split
    · rename_i hlt
      have hlt' : lo.val < hi.val := hlt
      step as ⟨diff, hdiff, _⟩
      step as ⟨half, hhalf⟩
      step as ⟨mid, hmid⟩
      have hhalf' : half.val = (hi.val - lo.val) / 2 := by simpa [hdiff] using hhalf
      have hmidLo : lo.val ≤ mid.val := by omega
      have hmidHi : mid.val < hi.val := by omega
      have hmidBound : mid.val < ranges.val.length / 2 := by omega
      step as ⟨idx, hidx⟩
      step with index_value as ⟨l, hl⟩
      have hlEq : l = lower ranges mid.val := by simpa [lower, hidx, Nat.mul_comm] using hl
      split
      · rename_i hbelow
        rw [WP.spec_ok]
        dsimp only
        refine ⟨hmidLo, by omega, ?_, by omega⟩
        intro ord
        refine (restrict_window (Nat.le_refl _) (by omega) ?_).trans (hwindow ord)
        intro i h₁ h₂ hout
        exact no_match_at_or_after ord (by omega) (by omega) (hlEq ▸ hbelow)
      · rename_i hnotBelow
        step as ⟨next, hnext⟩
        step with index_value as ⟨u, hu⟩
        have huEq : u = upper ranges mid.val := by simpa [upper, hnext, hidx, Nat.mul_comm] using hu
        split
        · rename_i habove
          step as ⟨lo', hlo'⟩
          refine ⟨by omega, hHi, ?_, by omega⟩
          intro ord
          refine (restrict_window (by omega) (Nat.le_refl _) ?_).trans (hwindow ord)
          intro i h₁ h₂ hout
          exact no_match_at_or_before ord (by omega) hmidBound (huEq ▸ habove)
        · rename_i hnotAbove
          rw [WP.spec_ok]
          intro ord
          simp only [true_iff]
          apply (hwindow ord).mp
          exact ⟨mid.val, hmidLo, hmidHi, hlEq ▸ le_of_not_gt hnotBelow, huEq ▸ le_of_not_gt hnotAbove⟩
    · rename_i hstopLoop
      have hstopLoop' : ¬ lo.val < hi.val := hstopLoop
      rw [WP.spec_ok]
      intro ord
      simp only [Bool.false_eq_true, false_iff]
      rintro hit
      obtain ⟨i, h₁, h₂, _⟩ := (hwindow ord).mpr hit
      omega
  · exact ⟨hstart, hstop, fun _ => Iff.rfl⟩

private theorem prefix_result {rune : U32} {ranges : Slice U32} {i : Nat}
    (ord : Ordered ranges) (hib : i < ranges.val.length / 2)
    (before : ∀ j, j < i → ¬ MatchesAt rune ranges j)
    (hwithin : rune ≤ upper ranges i) :
    decide (lower ranges i ≤ rune) = true ↔ HasMatch rune ranges 0 (ranges.val.length / 2) := by
  simp only [decide_eq_true_eq]
  constructor
  · intro hlo
    exact ⟨i, Nat.zero_le i, hib, hlo, hwithin⟩
  · rintro ⟨j, _, hj, hit⟩
    by_contra hn
    by_cases hji : j < i
    · exact before j hji hit
    · exact no_match_at_or_after ord (by omega) hj (lt_of_not_ge hn) hit

private theorem matches_class_spec (rune : U32) (ranges : Slice U32) :
    prog.matches_class rune ranges ⦃ b =>
      Ordered ranges → (b = true ↔ HasMatch rune ranges 0 (ranges.val.length / 2)) ⦄ := by
  unfold prog.matches_class
  dsimp only
  split
  · rename_i hshort
    apply linear_spec
    simpa only [Slice.len_val] using (show ranges.len.val ≤ 8 from hshort)
  · rename_i hlong
    have hlen : 8 < ranges.val.length := Nat.lt_of_not_ge (by
      simpa only [Slice.len_val] using (show ¬ ranges.len.val ≤ 8 from hlong))
    step with index_value as ⟨hi₁, hhi₁⟩
    have hhi₁' : hi₁ = upper ranges 1 := hhi₁
    split
    · rename_i hwithin₁
      step with index_value as ⟨hi₀, hhi₀⟩
      have hhi₀' : hi₀ = upper ranges 0 := hhi₀
      split
      · rename_i hwithin₀
        step with index_value as ⟨lo₀, hlo₀⟩
        intro ord
        have hlo₀' : lo₀ = lower ranges 0 := hlo₀
        rw [hlo₀']
        exact prefix_result ord (by omega) (by omega) (hhi₀' ▸ hwithin₀)
      · rename_i hnotWithin₀
        step with index_value as ⟨lo₁, hlo₁⟩
        intro ord
        have hlo₁' : lo₁ = lower ranges 1 := hlo₁
        rw [hlo₁']
        refine prefix_result ord (by omega) ?_ (hhi₁' ▸ hwithin₁)
        intro j hj
        exact no_match_at_or_before ord (by omega) (by omega) (hhi₀' ▸ lt_of_not_ge hnotWithin₀)
    · rename_i hnotWithin₁
      step as ⟨high, hhigh⟩
      have hhigh' : high.val = ranges.val.length / 2 := by simpa only [Slice.len_val] using hhigh
      have hlow : (2#usize).val = 2 := rfl
      refine WP.spec_mono (binary_spec rune ranges 2#usize high (by omega) (by omega)) ?_
      intro b post ord
      refine (post ord).trans ?_
      rw [hlow, hhigh']
      refine restrict_window (by omega) (Nat.le_refl _) ?_
      intro i _ _ hout
      exact no_match_at_or_before ord (by omega) (by omega) (hhi₁' ▸ lt_of_not_ge hnotWithin₁)

private abbrev encode (rs : CharClass) : List U32 :=
  rs.flatMap fun p => [⟨p.1.toBitVec⟩, ⟨p.2.toBitVec⟩]

private theorem encode_length (rs : CharClass) : (encode rs).length = 2 * rs.length := by
  induction rs with
  | nil => rfl
  | cons p ps ih =>
    simp only [encode, List.flatMap_cons, List.cons_append, List.nil_append, List.length_cons] at *
    omega

private theorem encode_pair (rs : CharClass) {i : Nat} (hib : i < rs.length) :
    (encode rs)[2 * i]! = ⟨rs[i].1.toBitVec⟩ ∧ (encode rs)[2 * i + 1]! = ⟨rs[i].2.toBitVec⟩ := by
  induction rs generalizing i with
  | nil => simp at hib
  | cons p ps ih =>
    cases i with
    | zero =>
      simp only [encode, List.flatMap_cons, List.cons_append, List.nil_append, Nat.mul_zero,
        Nat.zero_add, List.getElem!_cons_zero, List.getElem!_cons_succ, List.getElem_cons_zero, and_self]
    | succ i =>
      have hib' : i < ps.length := by simpa using hib
      have h₀ : 2 * (i + 1) = (2 * i + 1) + 1 := by omega
      have h₁ : 2 * (i + 1) + 1 = ((2 * i + 1) + 1) + 1 := by omega
      simpa only [encode, List.flatMap_cons, List.cons_append, List.nil_append, Nat.succ_eq_add_one,
        h₀, h₁, List.getElem!_cons_succ, List.getElem_cons_succ] using ih hib'

private theorem scalar_le {a b : U32} :
    a ≤ b ↔ UInt32.ofBitVec a.bv ≤ UInt32.ofBitVec b.bv := Iff.rfl

private theorem scalar_lt {a b : U32} :
    a < b ↔ UInt32.ofBitVec a.bv < UInt32.ofBitVec b.bv := Iff.rfl

private theorem encoded_ordered (ranges : Slice U32) (rs : CharClass) (enc : ranges.val = encode rs)
    (valid : ∀ p ∈ rs, p.1 ≤ p.2) (ordered : rs.Pairwise (fun a b => a.2 < b.1)) : Ordered ranges := by
  have hlen : ranges.val.length / 2 = rs.length := by rw [enc, encode_length]; omega
  constructor
  · intro i hib
    have hi : i < rs.length := by omega
    obtain ⟨hl, hu⟩ := encode_pair rs hi
    simpa only [lower, upper, enc, hl, hu, scalar_le, UInt32.ofBitVec_toBitVec]
      using valid rs[i] (List.getElem_mem hi)
  · intro i j hij hjb
    have hi : i < rs.length := by omega
    have hj : j < rs.length := by omega
    have hu := (encode_pair rs hi).2
    have hl := (encode_pair rs hj).1
    simpa only [lower, upper, enc, hl, hu, scalar_lt, UInt32.ofBitVec_toBitVec]
      using List.pairwise_iff_getElem.mp ordered i j hi hj hij

private theorem contains_iff_member (rune : UInt32) (rs : CharClass)
    (valid : ∀ p ∈ rs, p.1 ≤ p.2) (ordered : rs.Pairwise (fun a b => a.2 < b.1)) :
    CharClass.contains rune rs = true ↔ ∃ p ∈ rs, p.1 ≤ rune ∧ rune ≤ p.2 := by
  induction rs with
  | nil => simp [CharClass.contains]
  | cons p ps ih =>
    rcases p with ⟨lo, hi⟩
    obtain ⟨hsep, hrest⟩ := List.pairwise_cons.mp ordered
    have hvalid := valid (lo, hi) (List.mem_cons_self)
    have htail := ih (fun q hq => valid q (List.mem_cons_of_mem _ hq)) hrest
    by_cases hbelow : rune < lo
    · simp only [CharClass.contains, ite_eq_left hbelow, Bool.false_eq_true, false_iff]
      rintro ⟨q, hq, hlow, _⟩
      rcases List.mem_cons.mp hq with rfl | hq
      · exact UInt32.not_le.mpr hbelow hlow
      · exact UInt32.not_le.mpr (UInt32.lt_trans (UInt32.lt_of_lt_of_le hbelow hvalid) (hsep q hq)) hlow
    · by_cases hwithin : rune ≤ hi
      · simp only [CharClass.contains, ite_eq_right hbelow, ite_eq_left hwithin, true_iff]
        exact ⟨(lo, hi), List.mem_cons_self, UInt32.not_lt.mp hbelow, hwithin⟩
      · simp only [CharClass.contains, ite_eq_right hbelow, ite_eq_right hwithin, htail]
        constructor
        · rintro ⟨q, hq, hlow, hhigh⟩
          exact ⟨q, List.mem_cons_of_mem _ hq, hlow, hhigh⟩
        · rintro ⟨q, hq, hlow, hhigh⟩
          rcases List.mem_cons.mp hq with rfl | hq
          · exact (hwithin hhigh).elim
          · exact ⟨q, hq, hlow, hhigh⟩

private theorem encoded_hasMatch (rune : U32) (ranges : Slice U32) (rs : CharClass)
    (enc : ranges.val = encode rs) :
    HasMatch rune ranges 0 (ranges.val.length / 2) ↔
      ∃ p ∈ rs, p.1 ≤ UInt32.ofBitVec rune.bv ∧ UInt32.ofBitVec rune.bv ≤ p.2 := by
  have hlen : ranges.val.length / 2 = rs.length := by rw [enc, encode_length]; omega
  constructor
  · rintro ⟨i, _, hib, hit⟩
    have hi : i < rs.length := by omega
    obtain ⟨hl, hu⟩ := encode_pair rs hi
    refine ⟨rs[i], List.getElem_mem hi, ?_⟩
    simpa only [MatchesAt, lower, upper, enc, hl, hu, scalar_le, UInt32.ofBitVec_toBitVec] using hit
  · rintro ⟨p, hp, hit⟩
    obtain ⟨i, hi, rfl⟩ := List.getElem_of_mem hp
    obtain ⟨hl, hu⟩ := encode_pair rs hi
    refine ⟨i, Nat.zero_le i, by omega, ?_⟩
    simpa only [MatchesAt, lower, upper, enc, hl, hu, scalar_le, UInt32.ofBitVec_toBitVec] using hit

/-- The MIR search returns a Boolean even for odd-length or unordered slices. -/
theorem matches_class_total (rune : U32) (ranges : Slice U32) :
    ∃ b : Bool, prog.matches_class rune ranges = ok b := by
  obtain ⟨b, hb, _⟩ := success (matches_class_spec rune ranges)
  exact ⟨b, hb⟩

/-- The MIR search implements class membership on flattened, ordered and separated intervals. -/
theorem matches_class_refines (rune : U32) (ranges : Slice U32) (rs : CharClass)
    (enc : ranges.val = rs.flatMap (fun p => [⟨p.1.toBitVec⟩, ⟨p.2.toBitVec⟩]))
    (valid : ∀ p ∈ rs, p.1 ≤ p.2) (ordered : rs.Pairwise (fun a b => a.2 < b.1)) :
    prog.matches_class rune ranges = ok (CharClass.contains (UInt32.ofBitVec rune.bv) rs) := by
  obtain ⟨b, hb, post⟩ := success (matches_class_spec rune ranges)
  have eqTrue : b = true ↔ CharClass.contains (UInt32.ofBitVec rune.bv) rs = true :=
    (post (encoded_ordered ranges rs enc valid ordered)).trans
      ((encoded_hasMatch rune ranges rs enc).trans (contains_iff_member _ rs valid ordered).symm)
  rw [hb, Bool.eq_iff_iff.mpr eqTrue]

private theorem linear_entry_witness :
    (Slice.new U32).len ≤ 8#usize ∧ prog.matches_class 0#u32 (Slice.new U32) = ok false := by
  refine ⟨by decide, ?_⟩
  exact matches_class_refines 0#u32 (Slice.new U32) [] (Slice.new_val U32) (by simp) (by decide)

private theorem binary_entry_witness :
    let ranges : Slice U32 :=
      ⟨10, .cons 1#u32 (.cons 1#u32 (.cons 3#u32 (.cons 3#u32 (.cons 5#u32
        (.cons 5#u32 (.cons 7#u32 (.cons 7#u32 (.cons 9#u32 (.cons 9#u32 .nil))))))))),
        by scalar_tac⟩
    8#usize < ranges.len ∧ upper ranges 1 < 9#u32 ∧
      prog.matches_class 9#u32 ranges = ok true := by
  intro ranges
  let rs : CharClass := [(1, 1), (3, 3), (5, 5), (7, 7), (9, 9)]
  have valid : ∀ p ∈ rs, p.1 ≤ p.2 := by
    simp only [rs, List.mem_cons, List.not_mem_nil, or_false]
    rintro p (rfl | rfl | rfl | rfl | rfl) <;> decide
  refine ⟨by decide, by decide, ?_⟩
  exact matches_class_refines 9#u32 ranges rs rfl valid (by decide)

#print axioms index_value
#print axioms success
#print axioms restrict_window
#print axioms no_match_at_or_after
#print axioms no_match_at_or_before
#print axioms linear_spec
#print axioms binary_spec
#print axioms prefix_result
#print axioms matches_class_spec
#print axioms encode_length
#print axioms encode_pair
#print axioms scalar_le
#print axioms scalar_lt
#print axioms encoded_ordered
#print axioms contains_iff_member
#print axioms encoded_hasMatch
#print axioms matches_class_total
#print axioms matches_class_refines
#print axioms linear_entry_witness
#print axioms binary_entry_witness

end GoRegexSpec.Aeneas
