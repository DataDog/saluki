import GoRegexSpec.Aeneas.GroupIndexRefinement
import GoRegexSpec.Aeneas.RustMirRefinement

open Aeneas Aeneas.Std Aeneas.Std.Result Aeneas.Std.WP
open private extractChars numericName from GoRegexSpec.Expand
open private prefixSpec byteChar byteChar_nat from GoRegexSpec.Aeneas.RustMirRefinement

namespace GoRegexSpec.Aeneas

private abbrev utf8 (cs : List Char) : List UInt8 := cs.flatMap String.utf8EncodeChar
private abbrev octet (b : U8) : UInt8 := UInt8.ofNat b.val
private abbrev encodedBytes (xs : List U8) : List UInt8 := xs.map octet
private abbrev nameChar := CharClass.isReplacementNameChar
private abbrev NameIterator (σ : Type _) :=
  core.iter.traits.iterator.Iterator σ (Option (Usize × Usize))

/-- The external boundary is the production `char_indices().map(...)` adapter: UTF-8 offsets
and widths, and acceptance by the Go name-character classifier. No observations are needed
past the first rejected rune. This relation does not specify the scanner's result. -/
inductive ClassifiedNameInput {σ : Type _} (it : NameIterator σ) : σ → Nat → List Char → Prop
  | eof {state next offset} (step : it.next state = ok (none, next)) :
      ClassifiedNameInput it state offset []
  | rejected {state next offset c cs} (hc : nameChar c = false)
      (step : it.next state = ok (some none, next)) :
      ClassifiedNameInput it state offset (c :: cs)
  | accepted {state next offset c cs} {idx width : Usize} (hc : nameChar c = true)
      (hi : idx.val = offset) (hw : width.val = c.utf8Size)
      (step : it.next state = ok (some (some (idx, width)), next))
      (tail : ClassifiedNameInput it next (offset + c.utf8Size) cs) :
      ClassifiedNameInput it state offset (c :: cs)

private theorem utf8_cons (c : Char) (cs : List Char) :
    utf8 (c :: cs) = String.utf8EncodeChar c ++ utf8 cs := rfl

private theorem utf8_len_cons (c : Char) (cs : List Char) :
    (utf8 (c :: cs)).length = c.utf8Size + (utf8 cs).length := by
  rw [utf8_cons, List.length_append, String.length_utf8EncodeChar]

private theorem utf8_nonempty (cs : List Char) : utf8 cs = [] ↔ cs = [] := by
  cases cs with
  | nil => simp [utf8]
  | cons c cs => simp [String.utf8EncodeChar_ne_nil]

private theorem utf8_string (s : String) : utf8 s.toList = s.toUTF8.data.toList := by
  rw [String.toUTF8_eq_toByteArray, ← String.utf8Encode_toList, List.utf8Encode,
    List.toList_data_toByteArray]

private theorem scan_name_end {σ : Type _} {it : NameIterator σ} {state : σ} {cs : List Char}
    {offset : Nat} {start : Usize} (input : ClassifiedNameInput it state offset cs)
    (atOffset : start.val = offset) (fits : offset + (utf8 cs).length ≤ Usize.max) :
    GoRegexMIR.replace.reference_bounds_loop it state start ⦃ endOffset =>
      endOffset.val = offset + (utf8 (cs.takeWhile nameChar)).length ⦄ := by
  induction input generalizing start with
  | eof step =>
    rw [GoRegexMIR.replace.reference_bounds_loop, loop.eq_def]
    simp [GoRegexMIR.replace.reference_bounds_loop.body, step, atOffset, utf8, spec_ok]
  | rejected hc step =>
    rw [GoRegexMIR.replace.reference_bounds_loop, loop.eq_def]
    simp [GoRegexMIR.replace.reference_bounds_loop.body, step, atOffset, utf8, spec_ok, hc]
  | @accepted current next offset c cs idx width hc hi hw step tail ih =>
    have hBody : GoRegexMIR.replace.reference_bounds_loop.body it current start = (do
        let endOffset ← idx + width
        ok (.cont (next, endOffset))) := by
      simp [GoRegexMIR.replace.reference_bounds_loop.body, step]
    rw [GoRegexMIR.replace.reference_bounds_loop, loop.eq_def]
    dsimp only
    simp only [hBody, Aeneas.Std.bind_assoc, bind_ok]
    rw [utf8_len_cons] at fits
    have hAdd : idx.val + width.val ≤ Usize.max := by simp only [hi, hw]; omega
    apply spec_bind (Usize.add_spec hAdd)
    intro endOffset hEnd
    rw [hi, hw] at hEnd
    apply spec_mono (ih hEnd (by omega))
    intro result hResult
    rw [List.takeWhile_cons_of_pos hc, utf8_len_cons]
    omega

private def referenceSuffix (braced : Bool) (tail : List Char) : Option (List Char) :=
  if braced then match tail with | '}' :: rest => some rest | _ => none else some tail

private theorem referenceSuffix_none (tail : List Char) (h : tail.head? ≠ some '}') :
    referenceSuffix true tail = none := by
  simp only [referenceSuffix, ite_true]
  split
  · exact (h rfl).elim
  · rfl

private theorem utf8_head_ascii (c : Char) (b : UInt8) (ascii : b.toNat < 128) :
    (String.utf8EncodeChar c).head? = some b ↔ c.toNat = b.toNat := by
  by_cases small : c.toNat ≤ 127
  · simp [String.utf8EncodeChar, small, ← UInt8.toNat_inj, UInt8.toNat_ofNat',
      Nat.mod_eq_of_lt (show c.toNat < 256 by omega)]
  · have hn : c.toNat ≠ b.toNat := by omega
    simp only [String.utf8EncodeChar, Char.toNat_val, ite_eq_right small, hn, iff_false]
    split <;> try split
    all_goals
      simp only [List.head?_cons, Option.some.injEq, ← UInt8.toNat_inj, UInt8.toNat_ofNat']
      omega

private theorem octet_injective : Function.Injective octet := by
  intro a b eq
  apply UScalar.eq_of_val_eq
  simpa only [UInt8.toNat_ofNat', Nat.mod_eq_of_lt (U8.lt_succ_max a),
    Nat.mod_eq_of_lt (U8.lt_succ_max b)] using congrArg UInt8.toNat eq

private theorem utf8_head_ascii_eq (cs : List Char) (c : Char) (b : UInt8)
    (hb : b.toNat = c.toNat) (ascii : b.toNat < 128) :
    (utf8 cs).head? = some b ↔ cs.head? = some c := by
  cases cs with
  | nil => simp [utf8]
  | cons a cs =>
    rw [utf8_cons, List.head?_append]
    cases head : (String.utf8EncodeChar a).head? with
    | none => exact False.elim (String.utf8EncodeChar_ne_nil (List.head?_eq_none_iff.mp head))
    | some byte =>
      have h := (utf8_head_ascii a b ascii)
      rw [head] at h
      simp [h, hb, Char.toNat_inj]

private theorem encoded_get (bytes : Slice U8) (i : Usize) (b : U8) :
    bytes[i]? = some b ↔ (encodedBytes bytes.val)[i.val]? = some (octet b) := by
  change bytes.val[i.val]? = some b ↔ _
  rw [List.getElem?_map]
  cases bytes.val[i.val]? with
  | none => simp
  | some actual => simp [octet_injective.eq_iff]

private theorem utf8_split_name (cs : List Char) :
    utf8 cs = utf8 (cs.takeWhile nameChar) ++ utf8 (cs.drop (cs.takeWhile nameChar).length) := by
  have h := (List.takeWhile_prefix (l := cs) nameChar)
  exact (congrArg utf8 (List.take_append_drop (cs.takeWhile nameChar).length cs)).symm.trans
    (by simp only [← List.prefix_iff_eq_take.mp h, utf8, List.flatMap_append])

private theorem utf8_take_name (cs : List Char) :
    (utf8 cs).take (utf8 (cs.takeWhile nameChar)).length = utf8 (cs.takeWhile nameChar) := by
  exact (congrArg (fun xs : List UInt8 => xs.take (utf8 (cs.takeWhile nameChar)).length)
    (utf8_split_name cs)).trans List.take_append_length

private theorem utf8_drop_name (cs : List Char) :
    (utf8 cs).drop (utf8 (cs.takeWhile nameChar)).length =
      utf8 (cs.drop (cs.takeWhile nameChar).length) := by
  refine (congrArg (fun xs : List UInt8 => xs.drop (utf8 (cs.takeWhile nameChar)).length)
    (utf8_split_name cs)).trans ?_
  rw [List.drop_append_length]

private def checkReferenceCuts (bytes : Slice U8) (nameChars : List Char)
    (expected : Option (List Char)) (out : Option (Usize × Usize)) : Prop :=
  match out, expected with
  | none, none => True
  | some (endOffset, suffixStart), some suffix =>
    endOffset.val ≤ suffixStart.val ∧ suffixStart.val ≤ bytes.length ∧
    encodedBytes (bytes.val.take endOffset.val) = utf8 nameChars ∧
    encodedBytes (bytes.val.drop suffixStart.val) = utf8 suffix
  | _, _ => False

/-- Checked reference boundaries for every UTF-8 input presented by the production adapter.
The name and suffix byte views are exact, including rejection of empty and unclosed references. -/
theorem reference_bounds_refines {σ : Type _} {it : NameIterator σ} (state : σ)
    (bytes : Slice U8) (braced : Bool) (cs : List Char)
    (encoded : encodedBytes bytes.val = utf8 cs)
    (input : ClassifiedNameInput it state 0 cs) :
    let nameChars := cs.takeWhile nameChar
    let tail := cs.drop nameChars.length
    GoRegexMIR.replace.reference_bounds it bytes state braced ⦃ out =>
      checkReferenceCuts bytes nameChars
        (if nameChars.isEmpty then none else referenceSuffix braced tail) out ⦄ := by
  let nameChars := cs.takeWhile nameChar
  let tail := cs.drop nameChars.length
  have hLen : (utf8 cs).length = bytes.length := by
    simpa only [encodedBytes, List.length_map, Slice.length] using (congrArg List.length encoded).symm
  have hFits : (utf8 cs).length ≤ Usize.max := hLen ▸ bytes.length_ineq
  simp only [GoRegexMIR.replace.reference_bounds]
  apply spec_bind (scan_name_end (start := 0#usize) input rfl (by simpa using hFits))
  intro endOffset hEnd
  simp only [Nat.zero_add] at hEnd
  change endOffset.val = (utf8 nameChars).length at hEnd
  have hTake : encodedBytes (bytes.val.take endOffset.val) = utf8 nameChars := by
    rw [encodedBytes, List.map_take]
    change ((encodedBytes bytes.val).take endOffset.val) = _
    rw [encoded, hEnd]; exact utf8_take_name cs
  have hDrop : encodedBytes (bytes.val.drop endOffset.val) = utf8 tail := by
    rw [encodedBytes, List.map_drop]
    change ((encodedBytes bytes.val).drop endOffset.val) = _
    rw [encoded, hEnd]; exact utf8_drop_name cs
  have hBound : endOffset.val ≤ bytes.length := by
    have h := congrArg List.length hTake
    simp only [encodedBytes, List.length_map, List.length_take] at h
    change min endOffset.val bytes.length = (utf8 nameChars).length at h
    omega
  have hEmpty : endOffset = 0#usize ↔ nameChars = [] := by
    rw [UScalar.eq_equiv, hEnd, show (0#usize).val = 0 from rfl,
      List.length_eq_zero_iff, utf8_nonempty]
  split
  · rename_i zero
    have empty : (cs.takeWhile nameChar).isEmpty = true := List.isEmpty_iff.mpr (hEmpty.mp zero)
    simp only [spec_ok, empty, ite_true, checkReferenceCuts]
  · rename_i nonzero
    have nonempty : (cs.takeWhile nameChar).isEmpty = false :=
      List.isEmpty_eq_false_iff.mpr ((not_congr hEmpty).mp nonzero)
    simp only [nonempty, Bool.false_eq_true, ite_false]
    cases braced with
    | false =>
      simp only [Bool.false_eq_true, ite_false, spec_ok, referenceSuffix, checkReferenceCuts]
      exact ⟨Nat.le_refl _, hBound, hTake, hDrop⟩
    | true =>
      have hClose : bytes[endOffset]? = some 125#u8 ↔ tail.head? = some '}' := by
        rw [encoded_get, ← List.head?_drop, hEnd, encoded, utf8_drop_name cs]
        exact utf8_head_ascii_eq tail '}' (octet 125#u8) rfl (by decide)
      simp only [ite_true, core.slice.Slice.get, core.slice.index.Usize.get, bind_ok]
      by_cases closed : tail.head? = some '}'
      · have atBrace := hClose.mpr closed
        have hLt : endOffset.val < bytes.length := by
          change bytes.val[endOffset.val]? = some 125#u8 at atBrace
          exact List.getElem?_eq_some_iff.mp atBrace |>.choose
        rw [hClose.mpr closed]
        apply spec_bind (Usize.add_spec (Nat.le_trans hLt bytes.length_ineq))
        intro suffixStart hSuffix
        change suffixStart.val = endOffset.val + 1 at hSuffix
        generalize hTail : cs.drop (cs.takeWhile nameChar).length = tailChars at ⊢
        change (cs.drop (cs.takeWhile nameChar).length).head? = some '}' at closed
        change encodedBytes (bytes.val.drop endOffset.val) = utf8 (cs.drop (cs.takeWhile nameChar).length) at hDrop
        rw [hTail] at closed hDrop
        cases tailChars with
        | nil => simp at closed
        | cons c rest =>
          simp only [List.head?_cons, Option.some.injEq] at closed
          subst c
          have hRest : encodedBytes (bytes.val.drop suffixStart.val) = utf8 rest := by
            rw [hSuffix, ← List.drop_drop, encodedBytes, List.map_drop]
            change (encodedBytes (bytes.val.drop endOffset.val)).drop 1 = _
            rw [hDrop, utf8_cons]
            rfl
          simp only [spec_ok, referenceSuffix, ite_true, checkReferenceCuts]
          exact ⟨by omega, by omega, hTake, hRest⟩
      · have noBrace := hClose.not.mpr closed
        have hSuffix : referenceSuffix true (cs.drop (cs.takeWhile nameChar).length) = none :=
          referenceSuffix_none tail closed
        rw [hSuffix]
        cases hByte : bytes[endOffset]? with
        | none => simp only [spec_ok, checkReferenceCuts]
        | some b =>
          change (match b with
            | 125#uscalar => do
              let suffixStart ← endOffset + 1#usize
              ok (some (endOffset, suffixStart))
            | _ => ok none) ⦃ out => checkReferenceCuts bytes nameChars none out ⦄
          split
          · exact (noBrace hByte).elim
          · simp only [spec_ok, checkReferenceCuts]

private theorem extract_from_view (text : String) (braced : Bool) (cs : List Char)
    (body : (braced, cs) = (match text.toList with
      | '{' :: tail => (true, tail)
      | _ => (false, text.toList))) :
    let nameChars := cs.takeWhile nameChar
    let tail := cs.drop nameChars.length
    GoRegexSpec.extract text =
      (if nameChars.isEmpty then none else referenceSuffix braced tail).map fun suffix =>
        ((match numericName nameChars with
          | some n => GroupRef.index n
          | none => GroupRef.name (String.ofList nameChars)), String.ofList suffix) := by
  unfold GoRegexSpec.extract extractChars
  split
  rename_i viewBraced viewChars hView
  obtain ⟨hBraced, hChars⟩ := Prod.mk.inj (body.trans hView)
  subst viewBraced
  subst viewChars
  simp only [nameChar]
  split_ifs with hEmpty hBraced
  · rfl
  · subst braced
    split
    · rename_i rest hClose
      simp [referenceSuffix, hClose]
      cases numericName (cs.takeWhile CharClass.isReplacementNameChar) <;> rfl
    · rename_i noClose
      have hNoClose : (cs.drop (cs.takeWhile CharClass.isReplacementNameChar).length).head? ≠ some '}' := by
        intro h
        obtain ⟨rest, hRest⟩ := List.head?_eq_some_iff.mp h
        exact noClose rest hRest
      simp [referenceSuffix_none _ hNoClose]
  · simp [referenceSuffix, hBraced]
    cases numericName (cs.takeWhile CharClass.isReplacementNameChar) <;> rfl

/-- The extracted scanner terminates and, on success, its two cuts are UTF-8 boundaries. The
Rust wrapper's name slice feeds the extracted numeric parser and its suffix is returned unchanged.
The opening brace is handled by the caller; `body` relates that input to the string after `$`. -/
theorem extract_kernels_refine {σ : Type _} {it : NameIterator σ} (state : σ)
    (bytes : Slice U8) (braced : Bool) (cs : List Char) (text : String)
    (body : (braced, cs) = (match text.toList with
      | '{' :: tail => (true, tail)
      | _ => (false, text.toList)))
    (encoded : encodedBytes bytes.val = utf8 cs)
    (input : ClassifiedNameInput it state 0 cs) :
    GoRegexMIR.replace.reference_bounds it bytes state braced ⦃ bounds =>
      match bounds with
      | none => GoRegexSpec.extract text = none
      | some (endOffset, suffixStart) =>
        endOffset.val ≤ suffixStart.val ∧ suffixStart.val ≤ bytes.length ∧
        ∃ nameText suffix : String,
          encodedBytes (bytes.val.take endOffset.val) = nameText.toUTF8.data.toList ∧
          encodedBytes (bytes.val.drop suffixStart.val) = suffix.toUTF8.data.toList ∧
          ∀ nameBytes : Slice U8, nameBytes.val = bytes.val.take endOffset.val →
            GoRegexMIR.replace.parse_group_index nameBytes ⦃ index =>
              (some ((match index with
                | some n => GroupRef.index n.val
                | none => GroupRef.name nameText), suffix)) = GoRegexSpec.extract text ⦄ ⦄ := by
  apply spec_mono (reference_bounds_refines state bytes braced cs encoded input)
  intro bounds hBounds
  have hExtract := extract_from_view text braced cs body
  let nameChars := cs.takeWhile nameChar
  let tail := cs.drop nameChars.length
  change checkReferenceCuts bytes nameChars
    (if nameChars.isEmpty then none else referenceSuffix braced tail) bounds at hBounds
  unfold checkReferenceCuts at hBounds
  change GoRegexSpec.extract text =
    (if nameChars.isEmpty then none else referenceSuffix braced tail).map _ at hExtract
  cases suffixEq : (if nameChars.isEmpty then none else referenceSuffix braced tail) with
  | none =>
    rw [suffixEq] at hBounds hExtract
    cases bounds with
    | none => exact hExtract
    | some _ => exact False.elim hBounds
  | some suffix =>
    rw [suffixEq] at hBounds hExtract
    cases bounds with
    | none => exact False.elim hBounds
    | some cuts =>
      rcases cuts with ⟨endOffset, suffixStart⟩
      rcases hBounds with ⟨ordered, inBounds, nameEq, suffixBytes⟩
      have utf8Name : utf8 nameChars = (String.ofList nameChars).toUTF8.data.toList := by
        rw [← utf8_string, String.toList_ofList]
      have utf8Suffix : utf8 suffix = (String.ofList suffix).toUTF8.data.toList := by
        rw [← utf8_string, String.toList_ofList]
      refine ⟨ordered, inBounds, String.ofList nameChars, String.ofList suffix,
        nameEq.trans utf8Name, suffixBytes.trans utf8Suffix, ?_⟩
      intro nameBytes hSlice
      have hNameBytes : encodedBytes nameBytes.val = (String.ofList nameChars).toUTF8.data.toList := by
        rw [hSlice, nameEq, utf8Name]
      apply spec_mono (parse_group_index_refines_utf8 nameBytes (String.ofList nameChars) hNameBytes)
      intro index hIndex
      rw [String.toList_ofList] at hIndex
      rw [hExtract, ← hIndex]
      cases index <;> rfl

/-- After `memchr` reports a dollar byte, the extracted kernel advances past it and reads exactly
the first byte of the remainder, including at EOF. Searching for the *first* dollar is external. -/
theorem after_dollar_refines (bytes : Slice U8) (dollar : Usize)
    (matched : bytes[dollar]? = some 36#u8) :
    GoRegexMIR.replace.after_dollar bytes dollar ⦃ out =>
      out.1.val = dollar.val + 1 ∧ out.1.val ≤ bytes.length ∧
      out.2 = prefixSpec ((bytes.val.drop out.1.val).head?.map byteChar) ⦄ := by
  have hLt : dollar.val < bytes.length := by
    exact (List.getElem?_eq_some_iff.mp matched).choose
  simp only [GoRegexMIR.replace.after_dollar]
  apply spec_bind (Usize.add_spec (Nat.le_trans hLt bytes.length_ineq))
  intro next hNext
  change next.val = dollar.val + 1 at hNext
  have hBound : next.val ≤ bytes.length := by omega
  split
  · rename_i hMore
    have i : next.val < bytes.length := by
      simpa only [UScalar.lt_equiv, Slice.len_val] using hMore
    simp only [Aeneas.Std.bind_assoc, bind_ok]
    apply spec_bind (Slice.index_usize_spec bytes next i)
    intro byte hByte
    rw [dollar_prefix_refines, bind_ok, spec_ok, List.head?_drop, List.getElem?_eq_getElem i,
      ← hByte]
    exact ⟨hNext, hBound, rfl⟩
  · rename_i hNoMore
    have i : bytes.length ≤ next.val := by
      simpa only [UScalar.lt_equiv, Slice.len_val, not_lt] using hNoMore
    have empty : bytes.val.drop next.val = [] := List.drop_eq_nil_of_le i
    simp only [GoRegexMIR.replace.dollar_prefix, bind_ok, spec_ok, empty]
    exact ⟨hNext, hBound, rfl⟩

private theorem utf8_dollar_cut (cs : List Char) (i : Nat)
    (hit : (utf8 cs)[i]? = some 36) :
    ∃ before after, cs = before ++ '$' :: after ∧ i = (utf8 before).length := by
  induction cs generalizing i with
  | nil => simp [utf8] at hit
  | cons c cs ih =>
    rw [utf8_cons] at hit
    by_cases within : i < (String.utf8EncodeChar c).length
    · rw [List.getElem?_append_left within, List.getElem?_eq_getElem within] at hit
      have isFirst : (String.utf8EncodeChar c)[i].IsUTF8FirstByte := by
        rw [Option.some.inj hit]
        decide
      have zero := UInt8.isUTF8FirstByte_getElem_utf8EncodeChar.mp isFirst
      subst i
      have hHead : (String.utf8EncodeChar c).head? = some 36 := by
        rw [List.head?_eq_getElem?, List.getElem?_eq_getElem within, hit]
      have hChar : c = '$' := Char.toNat_inj.mp ((utf8_head_ascii c 36 (by decide)).mp hHead)
      exact ⟨[], cs, by simp [hChar], rfl⟩
    · have hLen := Nat.le_of_not_gt within
      rw [List.getElem?_append_right hLen] at hit
      obtain ⟨before, after, hList, hOffset⟩ := ih _ hit
      refine ⟨c :: before, after, by simp [hList], ?_⟩
      rw [utf8_cons, List.length_append]
      omega

private theorem prefix_from_utf8 (raw : List U8) (cs : List Char)
    (encoded : encodedBytes raw = utf8 cs) :
    prefixSpec (raw.head?.map byteChar) = prefixSpec cs.head? := by
  have hAscii (c : Char) (b : U8) (hb : b.val = c.toNat) (ha : (octet b).toNat < 128) :
      raw.head?.map byteChar = some c ↔ cs.head? = some c := by
    have hu : (octet b).toNat = c.toNat := by
      change b.val % 256 = c.toNat
      exact (Nat.mod_eq_of_lt (U8.lt_succ_max b)).trans hb
    rw [← utf8_head_ascii_eq cs c (octet b) hu ha, ← encoded, List.head?_map]
    cases raw.head? with
    | none => simp
    | some first =>
      simp only [Option.map_some, Option.some.injEq, octet_injective.eq_iff]
      rw [← Char.toNat_inj, byteChar_nat, ← hb, UScalar.eq_equiv]
  have scheme (x : Option Char) : prefixSpec x =
      if x = some '$' then .Escaped else if x = some '{' then .Braced else .Bare := by
    cases x <;> simp [prefixSpec]
  simp only [scheme, hAscii '$' 36#u8 rfl (by decide), hAscii '{' 123#u8 rfl (by decide)]

/-- The shipped post-`memchr` step cuts on a real ASCII dollar and classifies the remainder's
first rune. The `memchr` search itself, including leftmostness, is not modeled. -/
theorem after_dollar_refines_utf8 (bytes : Slice U8) (dollar : Usize) (text : String)
    (encoded : encodedBytes bytes.val = text.toUTF8.data.toList)
    (matched : bytes[dollar]? = some 36#u8) :
    GoRegexMIR.replace.after_dollar bytes dollar ⦃ out =>
      ∃ before after : List Char, text.toList = before ++ '$' :: after ∧
        encodedBytes (bytes.val.take dollar.val) = utf8 before ∧
        encodedBytes (bytes.val.drop out.1.val) = utf8 after ∧
        out.1.val = dollar.val + 1 ∧ out.1.val ≤ bytes.length ∧
        out.2 = prefixSpec after.head? ⦄ := by
  rw [← utf8_string] at encoded
  have hit := (encoded_get bytes dollar 36#u8).mp matched
  rw [encoded] at hit
  obtain ⟨before, after, hList, hOffset⟩ := utf8_dollar_cut text.toList dollar.val hit
  have hBytes : encodedBytes bytes.val = utf8 before ++ (36 :: utf8 after) := by
    simp only [encoded, hList, utf8, List.flatMap_append, List.flatMap_cons]
    rfl
  apply spec_mono (after_dollar_refines bytes dollar matched)
  intro out ⟨hNext, hBound, hPrefix⟩
  have hTake : encodedBytes (bytes.val.take dollar.val) = utf8 before := by
    rw [encodedBytes, List.map_take]
    change (encodedBytes bytes.val).take dollar.val = _
    rw [hBytes, hOffset, List.take_append_length]
  have hDrop : encodedBytes (bytes.val.drop out.1.val) = utf8 after := by
    rw [encodedBytes, List.map_drop]
    change (encodedBytes bytes.val).drop out.1.val = _
    rw [hBytes, hNext, hOffset, ← List.drop_drop, List.drop_append_length]
    rfl
  exact ⟨before, after, hList, hTake, hDrop, hNext, hBound,
    hPrefix.trans (prefix_from_utf8 _ _ hDrop)⟩

#print axioms reference_bounds_refines
#print axioms extract_kernels_refine
#print axioms after_dollar_refines
#print axioms after_dollar_refines_utf8

end GoRegexSpec.Aeneas
