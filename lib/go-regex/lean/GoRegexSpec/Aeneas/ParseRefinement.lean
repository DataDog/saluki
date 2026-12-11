import GoRegexSpec.Aeneas.GoRegex

open Aeneas Aeneas.Std Aeneas.Std.WP GoRegexMIR

namespace GoRegexSpec.Aeneas

/-- The initial parser guard admits exactly the byte lengths within the configured limit. -/
theorem parse_input_admission_iff (len limit : Usize) :
    syntax.parse_input_admitted len limit = .ok true ↔ len.val ≤ limit.val := by
  simp [syntax.parse_input_admitted, UScalar.le_equiv]

/-- A recognized counted repeat is admissible exactly when its minimum and any finite
maximum are at most Go's cap, and its finite maximum is at least its minimum. -/
def RepeatBoundsAdmitted (lower : Nat) (upper : Option Nat) : Prop :=
  lower ≤ 1000 ∧ match upper with
  | none => True
  | some upper => lower ≤ upper ∧ upper ≤ 1000

theorem repeat_count_admission_iff (lower : U16) (upper : Option U16) :
    syntax.repeat_count_admitted lower upper = .ok true ↔
      RepeatBoundsAdmitted lower.val (upper.map (·.val)) := by
  cases upper <;> simp [syntax.repeat_count_admitted, syntax.MAX_REPEAT,
    RepeatBoundsAdmitted, UScalar.le_equiv]; split <;> simp_all
  split <;> simp_all

private theorem repeat_digit_refines (byte : U8) :
    syntax.repeat_digit byte = .ok (decide (48 ≤ byte.val ∧ byte.val ≤ 57)) := by
  unfold syntax.repeat_digit
  split <;> rename_i h
  · have : 48 ≤ byte.val := h
    simp [this, UScalar.le_equiv]
  · have : ¬48 ≤ byte.val := h
    simp [this]

/-- Scan the longest decimal prefix, counting its bytes and saturating its numerical
value at Go's over-limit sentinel. Saturation does not stop the scan. -/
private def decimalPrefix : List U8 → Nat → Nat × Nat
  | [], acc => (0, acc)
  | b :: rest, acc =>
    if 48 ≤ b.val ∧ b.val ≤ 57 then
      let (n, value) := decimalPrefix rest (min (acc * 10 + (b.val - 48)) 1001)
      (n + 1, value)
    else (0, acc)

private theorem counted_digits_loop_refines (bytes : Slice U8) (start : Usize)
    (hstart : start.val ≤ bytes.length) :
    syntax.counted_digits_loop bytes start 0#u16 ⦃ out =>
      let expected := decimalPrefix (bytes.val.drop start.val) 0
      out.1.val = start.val + expected.1 ∧ out.2.val = expected.2 ⦄ := by
  simp only [syntax.counted_digits_loop]
  let expected := decimalPrefix (bytes.val.drop start.val) 0
  refine loop.spec_decr_nat
    (fun state : Usize × U16 => bytes.length - state.1.val)
    (fun state => start.val ≤ state.1.val ∧ state.1.val ≤ bytes.length ∧ state.2.val ≤ 1001 ∧
      let remaining := decimalPrefix (bytes.val.drop state.1.val) state.2.val
      state.1.val + remaining.1 = start.val + expected.1 ∧ remaining.2 = expected.2)
    (fun out => out.1.val = start.val + expected.1 ∧ out.2.val = expected.2)
    (fun (pos, acc) => syntax.counted_digits_loop.body bytes pos acc)
    (start, 0#u16) ?_ ?_
  · rintro ⟨pos, acc⟩ ⟨fromStart, within, cap, eqEnd, eqValue⟩
    dsimp only at fromStart within cap eqEnd eqValue
    simp only [syntax.counted_digits_loop.body]
    split
    · rename_i more
      have read : pos.val < bytes.length := by simpa only [UScalar.lt_equiv, Slice.len_val] using more
      apply spec_bind (Slice.index_usize_spec bytes pos read)
      intro byte byteEq
      rw [List.drop_eq_getElem_cons read, ← byteEq] at eqEnd eqValue
      simp only [repeat_digit_refines, Aeneas.Std.lift, bind_ok]
      by_cases digit : 48 ≤ byte.val ∧ byte.val ≤ 57
      · simp only [digit]
        apply spec_bind (U16.mul_spec (x := acc) (y := 10#u16) (by scalar_tac))
        intro tens tensEq
        apply spec_bind (U8.sub_spec (x := byte) (y := 48#u8) (by scalar_tac))
        intro units unitsEq
        apply spec_bind (U16.add_spec (x := tens) (y := core.convert.num.FromU16U8.from units)
          (by simp only [core.convert.num.FromU16U8.from_val_eq]; scalar_tac))
        intro value valueEq
        apply spec_bind (U16.add_spec (x := syntax.MAX_REPEAT) (y := 1#u16)
          (by rw [syntax.MAX_REPEAT]; scalar_tac))
        intro sentinel sentinelEq
        apply spec_bind (Usize.add_spec (x := pos) (y := 1#usize)
          (by have := bytes.length_ineq; scalar_tac))
        intro next nextEq
        have hNext : next.val = pos.val + 1 := nextEq
        have hCap : sentinel.val = 1001 := by simpa [syntax.MAX_REPEAT] using sentinelEq
        change tens.val = acc.val * 10 at tensEq
        change units.val = byte.val - 48 ∧ 48 ≤ byte.val at unitsEq
        have hValue : value.val = acc.val * 10 + (byte.val - 48) := by
          simpa only [core.convert.num.FromU16U8.from_val_eq, tensEq, unitsEq.1] using valueEq
        simp only [decimalPrefix, ite_eq_left digit] at eqEnd eqValue
        simp only [spec_ok, core.cmp.impls.OrdU16.min_val, hCap, hValue, hNext]
        refine ⟨⟨by omega, by omega, Nat.min_le_right _ _, ?_, ?_⟩, by omega⟩
        · omega
        · exact eqValue
      · simp only [decimalPrefix, ite_eq_right digit, Nat.add_zero] at eqEnd eqValue
        simpa [digit] using And.intro eqEnd eqValue
    · rename_i finished
      have endOfInput : bytes.length ≤ pos.val := by simpa only [UScalar.lt_equiv, Slice.len_val, not_lt] using finished
      simp only [List.drop_eq_nil_of_le endOfInput, decimalPrefix, Nat.add_zero] at eqEnd eqValue
      simpa using And.intro eqEnd eqValue
  · simp [expected, hstart]

/-- The extracted count scanner consumes exactly the decimal prefix and returns its
saturated value. The start cursor must be at or before the end of the pattern. -/
theorem counted_digits_refines (bytes : Slice U8) (start : Usize)
    (hstart : start.val ≤ bytes.length) :
    syntax.counted_digits bytes start ⦃ out =>
      let expected := decimalPrefix (bytes.val.drop start.val) 0
      out.1.val = start.val + expected.1 ∧ out.2.val = expected.2 ⦄ := by
  simpa [syntax.counted_digits] using counted_digits_loop_refines bytes start hstart

#print axioms parse_input_admission_iff
#print axioms repeat_count_admission_iff
#print axioms counted_digits_refines

end GoRegexSpec.Aeneas
