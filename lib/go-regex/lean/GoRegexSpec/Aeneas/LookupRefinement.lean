import GoRegexSpec.Aeneas.GroupIndexRefinement
import GoRegexSpec.Expand
import Batteries.Tactic.OpenPrivate

open Aeneas Aeneas.Std Aeneas.Std.Result Aeneas.Std.WP
open private byteSlice captureText lookupName lookup numericName from GoRegexSpec.Expand

namespace GoRegexSpec.Aeneas
private def captureBounds (size : Nat) (slots : Array Int) (i : Nat) : Option (Nat × Nat) := do
  let start ← slots[2 * i]?
  let stop ← slots[2 * i + 1]?
  if start < 0 || stop < start || stop.toNat > size then none
  else some (start.toNat, stop.toNat)

private def lookupNameBounds (size : Nat) (slots : Array Int) (query : String) :
    Nat → List String → Option (Nat × Nat)
  | _, [] => none
  | i, n :: rest =>
    if n == query then (captureBounds size slots i).orElse (fun _ => lookupNameBounds size slots query (i + 1) rest)
    else lookupNameBounds size slots query (i + 1) rest

private def lookupBounds (size : Nat) (names : List String) (slots : Array Int) : GroupRef → Option (Nat × Nat)
  | .index i => captureBounds size slots i
  | .name query => lookupNameBounds size slots query 0 names

private theorem captureText_eq_map_bounds (src : ByteArray) (slots : Array Int) (i : Nat) :
    captureText src slots i = (captureBounds src.size slots i).map fun (s, e) => byteSlice src s e := by
  simp only [captureText, captureBounds, Bind.bind, Option.bind]
  cases slots[2 * i]? <;> simp
  cases slots[2 * i + 1]? <;> simp
  split <;> simp

private theorem lookupName_eq_map_bounds (src : ByteArray) (slots : Array Int) (query : String)
    (i : Nat) (names : List String) :
    lookupName src slots query i names = (lookupNameBounds src.size slots query i names).map fun (s, e) => byteSlice src s e := by
  induction names generalizing i with
  | nil => simp [lookupName, lookupNameBounds]
  | cons n rest ih =>
    simp only [lookupName, lookupNameBounds]
    split
    · rw [captureText_eq_map_bounds, ih]
      cases captureBounds src.size slots i <;> simp
    · exact ih (i + 1)

private theorem lookup_eq_map_bounds (src : ByteArray) (names : List String) (slots : Array Int) :
    ∀ ref : GroupRef,
    lookup src names slots ref = ((lookupBounds src.size names slots ref).map fun (s, e) => byteSlice src s e).getD ""
  | .index i => by simp [lookup, lookupBounds, captureText_eq_map_bounds]
  | .name query => by simp [lookup, lookupBounds, lookupName_eq_map_bounds]


private abbrev unmatched := GoRegexMIR.exec.UNMATCHED

private def captureRange (slots : Slice Usize) (i : Nat) : Option (Usize × Usize) := do
  let start ← slots.val[2 * i]?
  let stop ← slots.val[2 * i + 1]?
  if start = unmatched then none else some (start, stop)

private theorem capture_range_total (slots : Slice Usize) (i : Usize) :
    GoRegexMIR.replace.capture_range slots i ⦃ range => range = captureRange slots i.val ⦄ := by
  unfold GoRegexMIR.replace.capture_range
  apply spec_bind (Usize.div_spec (Slice.len slots) (y := 2#usize) (by decide))
  intro count hCount
  change count.val = slots.val.length / 2 at hCount
  split
  · rename_i hOutside
    change count ≤ i at hOutside
    rw [UScalar.le_equiv, hCount] at hOutside
    have hStop : slots.val.length ≤ 2 * i.val + 1 := by omega
    simp [spec_ok, captureRange, List.getElem?_eq_none hStop]
  · rename_i hInside
    change ¬count ≤ i at hInside
    rw [UScalar.le_equiv, hCount] at hInside
    have hStop : 2 * i.val + 1 < slots.val.length := by omega
    have hMul : (2#usize).val * i.val ≤ Usize.max := by
      have := slots.length_ineq
      change 2 * i.val ≤ Usize.max
      omega
    apply spec_bind (Usize.mul_spec hMul)
    intro offset hOffset
    change offset.val = 2 * i.val at hOffset
    apply spec_bind (Slice.index_usize_spec slots offset (by simp only [Slice.length, hOffset]; omega))
    intro start hStart
    have hStart' : slots.val[2 * i.val]? = some start := by
      calc
        slots.val[2 * i.val]? = slots.val[offset.val]? := by rw [hOffset]
        _ = some start := by simp [hStart]
    simp only [captureRange, hStart']
    split
    · rename_i hAbsent
      simp [spec_ok, hAbsent]
    · rename_i hPresent
      have hAdd : offset.val + (1#usize).val ≤ Usize.max := by
        have := slots.length_ineq
        change offset.val + 1 ≤ Usize.max
        omega
      apply spec_bind (Usize.add_spec hAdd)
      intro stopIndex hStopIndex
      change stopIndex.val = offset.val + 1 at hStopIndex
      apply spec_bind (Slice.index_usize_spec slots stopIndex (by simp only [Slice.length, hStopIndex, hOffset]; omega))
      intro stop hStopRead
      have hStop' : slots.val[2 * i.val + 1]? = some stop := by
        calc
          slots.val[2 * i.val + 1]? = slots.val[stopIndex.val]? := by rw [hStopIndex, hOffset]
          _ = some stop := by simp [hStopRead]
      simp [spec_ok, hPresent, hStop']

private def decodeSlot (slot : Usize) : Int :=
  if slot = unmatched then -1 else Int.ofNat slot.val

/-- Interpret the Rust row's unsigned slot offsets in the Go expansion model. -/
def replacementSlots (slots : Slice Usize) : Array Int := (slots.val.map decodeSlot).toArray

/-- Participating pairs in a capture row have ordered, in-bounds byte offsets. Nonparticipating
pairs and absent pairs need no bound. The producer uses `UNMATCHED` only as a sentinel. -/
def ReplacementRowBounds (src : ByteArray) (slots : Slice Usize) : Prop :=
  ∀ i start stop, slots.val[2 * i]? = some start → slots.val[2 * i + 1]? = some stop →
    start ≠ unmatched → start.val ≤ stop.val ∧ stop.val ≤ src.size ∧ stop ≠ unmatched

/-- Convert a selected MIR span to the expansion model's natural byte offsets. -/
def replacementSpan (range : Option (Usize × Usize)) : Option (Nat × Nat) :=
  range.map fun (start, stop) => (start.val, stop.val)

private theorem capture_range_refines (src : ByteArray) (slots : Slice Usize)
    (bounds : ReplacementRowBounds src slots) (i : Usize) :
    GoRegexMIR.replace.capture_range slots i ⦃ range =>
      replacementSpan range = captureBounds src.size (replacementSlots slots) i.val ⦄ := by
  apply spec_mono (capture_range_total slots i)
  rintro range rfl
  simp only [replacementSpan, captureRange, captureBounds, replacementSlots, List.getElem?_toArray,
    List.getElem?_map]
  cases hStart : slots.val[2 * i.val]? with
  | none => simp
  | some start =>
    cases hStop : slots.val[2 * i.val + 1]? with
    | none => simp
    | some stop =>
      by_cases absent : start = unmatched
      · simp [decodeSlot, absent]
      · obtain ⟨ordered, inBounds, hStopValue⟩ := bounds i.val start stop hStart hStop absent
        simp [decodeSlot, absent, hStopValue, Nat.not_lt.mpr ordered, Nat.not_lt.mpr inBounds]

private theorem lookup_capture_loop_refines {α : Type _} (eq : core.ops.function.Fn α String Bool)
    (eqState : α) (src : ByteArray) (slots : Slice Usize) (names : Slice String) (query : String)
    (bounds : ReplacementRowBounds src slots) (compare : ∀ n, eq.call eqState n = ok (n == query))
    (rest : List String) (i : Usize) (suffix : names.val.drop i.val = rest) :
    GoRegexMIR.replace.lookup_capture_loop eq slots names eqState i ⦃ range =>
      replacementSpan range = lookupNameBounds src.size (replacementSlots slots) query i.val rest ⦄ := by
  induction rest generalizing i with
  | nil =>
    have hEnd : names.val.length ≤ i.val := List.drop_eq_nil_iff.mp suffix
    have hOut : ¬i < Slice.len names := by
      rw [UScalar.lt_equiv, Slice.len_val]
      exact Nat.not_lt.mpr hEnd
    rw [GoRegexMIR.replace.lookup_capture_loop, loop.eq_def]
    simp [GoRegexMIR.replace.lookup_capture_loop.body, hOut, lookupNameBounds, replacementSpan, spec_ok]
  | cons candidate rest ih =>
    have hIn : i.val < names.val.length := by
      by_contra! h
      rw [List.drop_eq_nil_iff.mpr h] at suffix
      contradiction
    rw [List.drop_eq_getElem_cons hIn] at suffix
    obtain ⟨headEq, tailEq⟩ := List.cons.inj suffix
    have hMore : i < Slice.len names := by
      simpa only [UScalar.lt_equiv, Slice.len_val] using hIn
    have hRead : Slice.index_usize names i = ok candidate := by
      simp [Slice.index_usize, show names[i]? = some candidate from by
        change names.val[i.val]? = some candidate
        rw [List.getElem?_eq_getElem hIn, headEq]]
    have hNext : i.val + (1#usize).val ≤ Usize.max := Nat.le_trans hIn names.length_ineq
    have hContinue : (do
        let j ← i + 1#usize
        GoRegexMIR.replace.lookup_capture_loop eq slots names eqState j) ⦃ range =>
        replacementSpan range = lookupNameBounds src.size (replacementSlots slots) query (i.val + 1) rest ⦄ := by
      apply spec_bind (Usize.add_spec hNext)
      intro j hJ
      change j.val = i.val + 1 at hJ
      rw [← hJ]
      exact ih j (by simpa only [hJ] using tailEq)
    simp only [GoRegexMIR.replace.lookup_capture_loop, GoRegexMIR.replace.lookup_capture_loop.body,
      compare, bind_ok] at hContinue
    rw [GoRegexMIR.replace.lookup_capture_loop, loop.eq_def]
    simp only [GoRegexMIR.replace.lookup_capture_loop.body, hMore, ite_true, hRead,
      compare, bind_ok, lookupNameBounds]
    split
    · simp only [Aeneas.Std.bind_assoc]
      apply spec_bind (capture_range_refines src slots bounds i)
      intro range hRange
      cases range with
      | none =>
        simp only [replacementSpan, Option.map_none] at hRange
        simpa only [← hRange, Option.orElse_none, Aeneas.Std.bind_assoc, bind_ok] using hContinue
      | some span =>
        rcases span with ⟨start, stop⟩
        simp only [bind_ok, spec_ok, ← hRange]; rfl
    · simpa only [Aeneas.Std.bind_assoc, bind_ok] using hContinue

/-- Refines exact span selection, including first-participating duplicate names, and returns
successfully. Only single-candidate string equality is supplied by the caller. Parsed named
references are nonempty, and the name table is empty or has an empty entry for group zero.
`bounds` describes the producer's capture row. -/
theorem lookup_capture_span_refines {α : Type _} (eq : core.ops.function.Fn α String Bool) (eqState : α)
    (src : ByteArray) (slots : Slice Usize) (names : Slice String) (query : String)
    (index : Option Usize) (bounds : ReplacementRowBounds src slots)
    (compare : index = none → ∀ n, eq.call eqState n = ok (n == query))
    (groupZero : index = none → names.val.head? ≠ some query) :
    GoRegexMIR.replace.lookup_capture eq slots names index eqState ⦃ range =>
      replacementSpan range = lookupBounds src.size names.val (replacementSlots slots)
        ((index.map (fun i => GroupRef.index i.val)).getD (.name query)) ⦄ := by
  cases index with
  | some i =>
    exact capture_range_refines src slots bounds i
  | none =>
    apply spec_mono (lookup_capture_loop_refines eq eqState src slots names query bounds (compare rfl)
      (names.val.drop 1) 1#usize rfl)
    intro range hRange
    change replacementSpan range = lookupNameBounds src.size (replacementSlots slots) query 0 names.val
    rw [hRange]
    have hZero := groupZero rfl
    cases hNames : names.val with
    | nil => simp [lookupNameBounds]
    | cons head rest =>
      have hNe : head ≠ query := by simpa [hNames] using hZero
      simp [lookupNameBounds, hNe]

/-- Interpreting the selected span with the model's byte slicing yields expansion's lookup text.
This does not model Rust's final UTF-8 string indexing. -/
theorem lookup_capture_refines {α : Type _} (eq : core.ops.function.Fn α String Bool) (eqState : α)
    (src : ByteArray) (slots : Slice Usize) (names : Slice String) (query : String)
    (index : Option Usize) (bounds : ReplacementRowBounds src slots)
    (compare : index = none → ∀ n, eq.call eqState n = ok (n == query))
    (groupZero : index = none → names.val.head? ≠ some query) :
    GoRegexMIR.replace.lookup_capture eq slots names index eqState ⦃ range =>
      ((replacementSpan range).map fun (start, stop) => byteSlice src start stop).getD "" =
        lookup src names.val (replacementSlots slots)
          ((index.map (fun i => GroupRef.index i.val)).getD (.name query)) ⦄ := by
  apply spec_mono (lookup_capture_span_refines eq eqState src slots names query index bounds compare groupZero)
  intro range hRange
  rw [hRange, lookup_eq_map_bounds]

/-- The two shipped helpers dispatch a parsed nonempty UTF-8 name exactly as expansion does.
Name scanning, the `&str`/UTF-8 adapter, and the final haystack slice are outside this composition. -/
theorem parse_lookup_capture_refines_utf8 {α : Type _} (eq : core.ops.function.Fn α String Bool)
    (eqState : α) (src : ByteArray) (slots : Slice Usize) (names : Slice String) (query : String)
    (bytes : Slice U8) (bounds : ReplacementRowBounds src slots)
    (encoded : bytes.val.map (fun b => UInt8.ofNat b.val) = query.toUTF8.data.toList)
    (compare : numericName query.toList = none → ∀ n, eq.call eqState n = ok (n == query))
    (groupZero : numericName query.toList = none → names.val.head? ≠ some query) :
    (do
      let index ← GoRegexMIR.replace.parse_group_index bytes
      GoRegexMIR.replace.lookup_capture eq slots names index eqState) ⦃ range =>
        ((replacementSpan range).map fun (start, stop) => byteSlice src start stop).getD "" =
          lookup src names.val (replacementSlots slots)
            (((numericName query.toList).map GroupRef.index).getD (.name query)) ⦄ := by
  apply spec_bind (parse_group_index_refines_utf8 bytes query encoded)
  intro index hIndex
  have hNone (h : index = none) : numericName query.toList = none := by simpa [h] using hIndex.symm
  apply spec_mono (lookup_capture_refines eq eqState src slots names query index bounds
    (fun h => compare (hNone h)) (fun h => groupZero (hNone h)))
  intro range hRange
  rw [← hIndex]
  cases index <;> exact hRange

#print axioms lookup_capture_span_refines
#print axioms lookup_capture_refines
#print axioms parse_lookup_capture_refines_utf8

end GoRegexSpec.Aeneas
