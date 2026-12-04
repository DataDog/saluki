import GoRegexSpec.Aeneas.GoRegex
import GoRegexSpec.Expand
import Batteries.Tactic.OpenPrivate

open Aeneas Aeneas.Std Aeneas.Std.Result Aeneas.Std.WP
open private numericName from GoRegexSpec.Expand

namespace GoRegexSpec.Aeneas

private abbrev byteChar (b : U8) : Char := Char.ofNat b.val

private abbrev foldDigits (cs : List Char) (n : Nat) : Option Nat :=
  cs.foldlM (fun acc c =>
    if acc < maxGroupIndexPrefix && c.isDigit then some (acc * 10 + c.toNat - 48) else none) n

private theorem foldDigitsCons (c : Char) (cs : List Char) (n : Nat) :
    foldDigits (c :: cs) n =
      if n < maxGroupIndexPrefix && c.isDigit then foldDigits cs (n * 10 + c.toNat - 48)
      else none := by
  simp only [foldDigits, List.foldlM_cons]
  split <;> simp

private theorem charOfNatVal {n : Nat} (h : n < 256) : (Char.ofNat n).toNat = n := by
  rw [Char.ofNat, dite_eq_left (Or.inl (by omega) : n.isValidChar)]
  rfl

private theorem byteCharVal (b : U8) : (byteChar b).toNat = b.val :=
  charOfNatVal (U8.lt_succ_max b)

private theorem byteCharZero (b : U8) : byteChar b = '0' ↔ b = 48#u8 := by
  rw [← Char.toNat_inj, byteCharVal]
  exact ⟨UScalar.val_eq_imp b (48#u8), fun h => congrArg (fun x : U8 => x.val) h⟩

private theorem byteCharDigit (b : U8) :
    (byteChar b).isDigit ↔ core.num.U8.wrapping_sub b 48#u8 ≤ 9#u8 := by
  rw [Char.isDigit_iff_toNat, byteCharVal, UScalar.le_equiv,
    core.num.U8.wrapping_sub_val_eq, UScalar.size_def]
  change 48 ≤ b.val ∧ b.val ≤ 57 ↔ (b.val + 208) % 256 ≤ 9
  have := U8.lt_succ_max b
  omega

private theorem digitVal (b : U8) (h : (byteChar b).isDigit) :
    (core.num.U8.wrapping_sub b 48#u8).val = b.val - 48 := by
  rw [Char.isDigit_iff_toNat, byteCharVal] at h
  rw [core.num.U8.wrapping_sub_val_eq, UScalar.size_def]
  change 48 ≤ b.val ∧ b.val ≤ 57 at h
  change (b.val + 208) % 256 = b.val - 48
  omega

private theorem belowPrefix (n : Usize) :
    n < GoRegexMIR.replace.MAX_GROUP_INDEX_PREFIX ↔ n.val < maxGroupIndexPrefix := by
  rw [UScalar.lt_equiv, GoRegexMIR.replace.MAX_GROUP_INDEX_PREFIX]
  rfl

private theorem decimalFitsUsize : 999999999 ≤ Usize.max := by
  rcases Usize.bounds_eq with h | h <;>
    simp [h, U32.max_def, U64.max_def, U32.numBits_def, U64.numBits_def, UScalarTy.numBits]

private theorem groupIndexLoop (bytes : Slice U8) :
    GoRegexMIR.replace.parse_group_index_loop0 bytes 0#usize 0#usize ⦃ out =>
      (if out.2 then some out.1.val else none) = foldDigits (bytes.val.map byteChar) 0 ⦄ := by
  simp only [GoRegexMIR.replace.parse_group_index_loop0]
  refine loop.spec_decr_nat
    (fun state : Usize × Usize => bytes.length - state.2.val)
    (fun state => state.2.val ≤ bytes.length ∧
      foldDigits ((bytes.val.drop state.2.val).map byteChar) state.1.val =
        foldDigits (bytes.val.map byteChar) 0)
    (fun out => (if out.2 then some out.1.val else none) = foldDigits (bytes.val.map byteChar) 0)
    (fun (num, i) => GoRegexMIR.replace.parse_group_index_loop0.body bytes num i)
    (0#usize, 0#usize) ?_ ?_
  · rintro ⟨num, i⟩ ⟨indexBound, foldEq⟩
    simp only [GoRegexMIR.replace.parse_group_index_loop0.body]
    split
    · rename_i more
      have hRead : i.val < bytes.length := by simpa only [UScalar.lt_equiv, Slice.len_val] using more
      apply spec_bind (Slice.index_usize_spec bytes i hRead)
      intro byte byteEq
      rw [List.drop_eq_getElem_cons hRead, ← byteEq, List.map_cons, foldDigitsCons] at foldEq
      simp only [Aeneas.Std.lift, Aeneas.Std.bind_ok]
      split
      · rename_i badDigit
        have hDigit : ¬(byteChar byte).isDigit := fun h =>
          (not_lt_of_ge ((byteCharDigit byte).mp h)) badDigit
        simpa [hDigit] using foldEq
      · rename_i goodDigit
        have hDigit := (byteCharDigit byte).mpr (le_of_not_gt goodDigit)
        split
        · rename_i tooLarge
          have hPrefix : ¬num.val < maxGroupIndexPrefix := fun h =>
            (not_lt_of_ge tooLarge) ((belowPrefix num).mpr h)
          simpa [hPrefix] using foldEq
        · rename_i small
          have hPrefix := (belowPrefix num).mp (lt_of_not_ge small)
          have hNum : num.val < 100000000 := hPrefix
          have hDigitVal := digitVal byte hDigit
          have hByte : 48 ≤ byte.val ∧ byte.val ≤ 57 := by
            have h := Char.isDigit_iff_toNat.mp hDigit
            rw [byteCharVal] at h
            exact h
          have hMul : num.val * (10#usize).val ≤ Usize.max :=
            Nat.le_trans (by change num.val * 10 ≤ 999999999; omega) decimalFitsUsize
          apply spec_bind (Usize.mul_spec hMul)
          intro scaled scaledEq
          change scaled.val = num.val * 10 at scaledEq
          have hAdd : scaled.val + (core.convert.num.FromUsizeU8.from
              (core.num.U8.wrapping_sub byte 48#u8)).val ≤ Usize.max := by
            rw [core.convert.num.FromUsizeU8.from_val_eq, hDigitVal, scaledEq]
            exact Nat.le_trans (by omega) decimalFitsUsize
          apply spec_bind (Usize.add_spec hAdd)
          intro nextNum nextNumEq
          have hNext : i.val + (1#usize).val ≤ Usize.max :=
            Nat.le_trans hRead bytes.length_ineq
          apply spec_bind (Usize.add_spec hNext)
          intro nextIndex nextIndexEq
          change nextIndex.val = i.val + 1 at nextIndexEq
          simp only [spec_ok]
          refine ⟨⟨by omega, ?_⟩, by omega⟩
          have hAcc : nextNum.val = num.val * 10 + (byteChar byte).toNat - 48 := by
            simpa only [core.convert.num.FromUsizeU8.from_val_eq, hDigitVal, scaledEq,
              byteCharVal, Nat.add_sub_assoc hByte.1] using nextNumEq
          simpa [hPrefix, hDigit, nextIndexEq, hAcc] using foldEq
    · rename_i finished
      have hEnd : bytes.length ≤ i.val := by
        simpa only [UScalar.lt_equiv, Slice.len_val, not_lt] using finished
      simpa [foldDigits, List.drop_eq_nil_of_le hEnd] using foldEq
  · simp

/-- The Rust parser succeeds on every raw byte slice and matches the independent numeric-name spec. -/
theorem parse_group_index_refines (bytes : Slice U8) :
    GoRegexMIR.replace.parse_group_index bytes ⦃ result =>
      result.map (fun n => n.val) = numericName (bytes.val.map (fun b => Char.ofNat b.val)) ⦄ := by
  have loopEq : GoRegexMIR.replace.parse_group_index_loop1 bytes 0#usize 0#usize =
      GoRegexMIR.replace.parse_group_index_loop0 bytes 0#usize 0#usize := rfl
  simp only [GoRegexMIR.replace.parse_group_index, loopEq]
  split
  · rename_i long
    have hLength : 1 < bytes.length := by
      simpa only [UScalar.lt_equiv, Slice.len_val, show (1#usize).val = 1 from rfl] using long
    have hRead : 0 < bytes.length := Nat.lt_trans (by decide) hLength
    apply spec_bind (Slice.index_usize_spec bytes 0#usize hRead)
    intro firstByte firstByteEq
    have hHead : (bytes.val.map byteChar).head? = some (byteChar firstByte) := by
      have hFirst : firstByte = bytes.val[0] := firstByteEq
      rw [List.head?_map, List.head?_eq_getElem?, List.getElem?_eq_getElem hRead, ← hFirst]
      rfl
    split
    · rename_i zero
      have hZero := (byteCharZero firstByte).mpr zero
      simp [numericName, hHead, hLength, hZero]
    · rename_i nonzero
      have hZero : byteChar firstByte ≠ '0' := fun h => nonzero ((byteCharZero firstByte).mp h)
      apply spec_bind (groupIndexLoop bytes)
      rintro ⟨num, valid⟩ hLoop
      cases valid <;> simpa [numericName, foldDigits, byteChar, hHead, hZero] using hLoop
  · rename_i short
    have hLength : ¬1 < bytes.length := by
      simpa only [UScalar.lt_equiv, Slice.len_val, show (1#usize).val = 1 from rfl] using short
    apply spec_bind (groupIndexLoop bytes)
    rintro ⟨num, valid⟩ hLoop
    cases valid <;> simpa [numericName, foldDigits, byteChar, hLength] using hLoop

/-- No raw byte slice traps or diverges in the generated Rust parser. -/
theorem parse_group_index_total (bytes : Slice U8) :
    ∃ result, GoRegexMIR.replace.parse_group_index bytes = ok result := by
  have h := parse_group_index_refines bytes
  generalize GoRegexMIR.replace.parse_group_index bytes = result at h ⊢
  cases result using Result.cases with
  | ret value => exact ⟨value, rfl⟩
  | vis e k => exact False.elim (spec_vis e k |>.mp h)
  | div => exact False.elim (spec_div.mp h)

private abbrev utf8ByteChars (cs : List Char) : List Char :=
  (cs.flatMap String.utf8EncodeChar).map (fun b => Char.ofNat b.toNat)

private theorem utf8ByteCharsCons (c : Char) (cs : List Char) :
    utf8ByteChars (c :: cs) =
      (String.utf8EncodeChar c).map (fun b => Char.ofNat b.toNat) ++ utf8ByteChars cs := by
  simp only [utf8ByteChars, List.flatMap_cons, List.map_append]

private theorem utf8ByteCharsEmpty (cs : List Char) : utf8ByteChars cs = [] ↔ cs = [] := by
  cases cs with
  | nil => rfl
  | cons c cs => simp [utf8ByteCharsCons, String.utf8EncodeChar_ne_nil]

-- ASCII encodes as itself. Every other character and its first octet are above ASCII.
private theorem utf8CharShape (c : Char) :
    (String.utf8EncodeChar c).map (fun b => Char.ofNat b.toNat) = [c] ∨
      ∃ head rest, (String.utf8EncodeChar c).map (fun b => Char.ofNat b.toNat) = head :: rest ∧
        128 ≤ c.toNat ∧ 128 ≤ head.toNat := by
  by_cases hc : c.toNat ≤ 127
  · left
    have hBound : c.toNat < 256 := by omega
    simp [String.utf8EncodeChar, hc, UInt8.toNat_ofNat', Nat.mod_eq_of_lt hBound]
  · right
    simp only [String.utf8EncodeChar, Char.toNat_val, ite_eq_right hc]
    split <;> try split
    all_goals
      refine ⟨_, _, rfl, by omega, ?_⟩
      rw [charOfNatVal (UInt8.toNat_lt _), UInt8.toNat_ofNat']
      omega

private theorem notAsciiDigit {c : Char} (h : 128 ≤ c.toNat) : ¬c.isDigit := by
  rw [Char.isDigit_iff_toNat]
  change ¬(48 ≤ c.toNat ∧ c.toNat ≤ 57)
  omega

private theorem utf8FoldDigits (cs : List Char) (n : Nat) :
    foldDigits (utf8ByteChars cs) n = foldDigits cs n := by
  induction cs generalizing n with
  | nil => rfl
  | cons c cs ih =>
    rw [utf8ByteCharsCons]
    rcases utf8CharShape c with ascii | ⟨head, rest, hBytes, hChar, hLead⟩
    · simp only [ascii, List.singleton_append, foldDigitsCons, ih]
    · simp [hBytes, notAsciiDigit hChar, notAsciiDigit hLead]

private theorem numericNameUTF8 (cs : List Char) : numericName (utf8ByteChars cs) = numericName cs := by
  change
    (if (utf8ByteChars cs).head? == some '0' && 1 < (utf8ByteChars cs).length
      then none else foldDigits (utf8ByteChars cs) 0) =
    (if cs.head? == some '0' && 1 < cs.length then none else foldDigits cs 0)
  rw [utf8FoldDigits]
  cases cs with
  | nil => rfl
  | cons c cs =>
    rw [utf8ByteCharsCons]
    rcases utf8CharShape c with ascii | ⟨head, rest, hBytes, hChar, hLead⟩
    · have hTail : 0 < (utf8ByteChars cs).length ↔ 0 < cs.length := by
        rw [List.length_pos_iff, List.length_pos_iff]
        exact not_congr (utf8ByteCharsEmpty cs)
      have hLen : 1 < (c :: utf8ByteChars cs).length ↔ 1 < (c :: cs).length := by
        change Nat.succ 0 < Nat.succ (utf8ByteChars cs).length ↔ Nat.succ 0 < Nat.succ cs.length
        simpa only [Nat.succ_lt_succ_iff] using hTail
      simp only [ascii, List.singleton_append, List.head?_cons, hLen]
      first | rfl | split_ifs <;> rfl
    · have notZero (d : Char) (h : 128 ≤ d.toNat) : d ≠ '0' := by
        rintro rfl
        exact (by decide : ¬128 ≤ '0'.toNat) h
      simp [hBytes, notZero c hChar, notZero head hLead]

/-- A slice containing a string's UTF-8 bytes has the same numeric-name result as the string. -/
theorem parse_group_index_refines_utf8 (bytes : Slice U8) (text : String)
    (encoded : bytes.val.map (fun b => UInt8.ofNat b.val) = text.toUTF8.data.toList) :
    GoRegexMIR.replace.parse_group_index bytes ⦃ result =>
      result.map (fun n => n.val) = numericName text.toList ⦄ := by
  have utf8Eq : text.toList.flatMap String.utf8EncodeChar = text.toUTF8.data.toList := by
    rw [String.toUTF8_eq_toByteArray, ← String.utf8Encode_toList, List.utf8Encode,
      List.toList_data_toByteArray]
  have encodedChars : bytes.val.map byteChar = utf8ByteChars text.toList := by
    rw [utf8ByteChars, utf8Eq, ← encoded, List.map_map]
    apply congrArg (fun f => bytes.val.map f)
    funext b
    simp [byteChar, UInt8.toNat_ofNat', Nat.mod_eq_of_lt (U8.lt_succ_max b)]
  apply spec_mono (parse_group_index_refines bytes)
  intro result h
  change result.map _ = numericName (bytes.val.map byteChar) at h
  rw [h, encodedChars, numericNameUTF8]

#print axioms charOfNatVal
#print axioms foldDigitsCons
#print axioms byteCharVal
#print axioms byteCharZero
#print axioms byteCharDigit
#print axioms digitVal
#print axioms belowPrefix
#print axioms decimalFitsUsize
#print axioms groupIndexLoop
#print axioms parse_group_index_refines
#print axioms parse_group_index_total
#print axioms utf8ByteCharsCons
#print axioms utf8ByteCharsEmpty
#print axioms utf8CharShape
#print axioms notAsciiDigit
#print axioms utf8FoldDigits
#print axioms numericNameUTF8
#print axioms parse_group_index_refines_utf8

end GoRegexSpec.Aeneas
