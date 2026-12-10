import GoRegexSpec.GoExtract.GoRegexp
import GoRegexSpec.Expand
import GoRegexSpec.PikeVM
import Lean.Elab.Command

-- These aliases refer to the existing private declarations, not copies of them.
open Lean in
run_cmd do
  for (mod, name, alias) in [
    (`GoRegexSpec.PikeVM, `GoRegexSpec.assertion, `specAssertion),
    (`GoRegexSpec.PikeVM, `GoRegexSpec.Cursor.mk, `specCursor),
    (`GoRegexSpec.Syntax, `GoRegexSpec.hex, `specHex),
    (`GoRegexSpec.Expand, `GoRegexSpec.numericName, `specNumericName),
    (`GoRegexSpec.Expand, `GoRegexSpec.extractChars, `specExtractChars),
    (`GoRegexSpec.CharClass, `GoRegexSpec.CharClass.letters, `specLetters),
    (`GoRegexSpec.CharClass, `GoRegexSpec.CharClass.decimalDigits, `specDecimalDigits)] do
    let target := (Name.num (`_private ++ mod) 0) ++ name
    modifyEnv fun env => addAlias env alias target

namespace GoRegexSpec.GoExtract

/-- Embed a nonnegative rune in Go's signed rune representation. -/
def runeValue (r : UInt32) : Int := Int.ofNat r.toNat

theorem isWordChar_refines (r : UInt32) :
    Syntax.IsWordChar (runeValue r) = CharClass.asciiWord r := by
  apply Bool.eq_iff_iff.mpr
  unfold runeValue Syntax.IsWordChar
  simp [CharClass.asciiWord, CharClass.asciiAlnum, Id.run, pure,
    UInt32.le_iff_toNat_le, ← UInt32.toNat_inj, UInt32.toNat_ofNat]
  omega

theorem isalnum_refines (r : UInt32) :
    Syntax.isalnum (runeValue r) = CharClass.asciiAlnum r := by
  apply Bool.eq_iff_iff.mpr
  unfold runeValue Syntax.isalnum
  simp [CharClass.asciiAlnum, Id.run, pure,
    UInt32.le_iff_toNat_le, UInt32.toNat_ofNat]
  omega

/-- This is the name guard in `GoRegexSpec`'s parser, before it opens the capture. -/
theorem isValidCaptureName_refines (name : List Char) :
    Syntax.isValidCaptureName name = (!name.isEmpty && name.all (fun c => CharClass.asciiWord c.val)) := by
  have h : (fun c : Char => !(c != '_' && !Syntax.isalnum (Int.ofNat c.toNat))) =
      (fun c : Char => CharClass.asciiWord c.val) := by
    funext c
    change (!(c != '_' && !Syntax.isalnum (runeValue c.val))) = _
    rw [isalnum_refines]
    apply Bool.eq_iff_iff.mpr
    simp [CharClass.asciiWord, ← Char.val_inj]
  change (if name == [] then false else
    if !(name.all (fun c => !(c != '_' && !Syntax.isalnum (Int.ofNat c.toNat)))) then false else true) = _
  rw [h]
  cases name with
  | nil => rfl
  | cons c cs =>
    change (if !(List.all (c :: cs) _) then false else true) = List.all (c :: cs) _
    cases List.all (c :: cs) (fun c => CharClass.asciiWord c.val) <;> rfl

theorem unhex_refines (c : Char) :
    (let n := Syntax.unhex (Int.ofNat c.toNat); if n == -1 then none else some n.toNat) = specHex c := by
  simp [Syntax.unhex, Id.run, pure, specHex, Char.le_def, UInt32.le_iff_toNat_le]
  repeat' split
  all_goals (simp_all [← Char.toNat_val] <;> try omega)
  all_goals (try congr 2 <;> omega)

/-- Go uses -1 on the missing side of a text boundary. -/
def runeAt : Option Char → Int
  | none => -1
  | some c => Int.ofNat c.toNat

private theorem runeAt_word (c : Option Char) :
    Syntax.IsWordChar (runeAt c) = c.any (fun x => CharClass.asciiWord x.val) := by
  cases c with
  | none => rfl
  | some c => exact isWordChar_refines c.val

private theorem runeAt_eof (c : Option Char) :
    (runeAt c == -1) = c.isNone := by
  cases c <;> simp [runeAt]

private theorem runeAt_neg (c : Option Char) :
    (runeAt c < 0) ↔ c.isNone = true := by
  cases c <;> simp [runeAt]

private theorem runeAt_nl (c : Option Char) :
    (runeAt c == 10) = (c == some '\n') := by
  cases c with
  | none => rfl
  | some c =>
    apply Bool.eq_iff_iff.mpr
    simp [runeAt, ← Char.toNat_inj]
    omega

def widthFlag : EmptyWidth → UInt8
  | .beginLine => 1
  | .endLine => 2
  | .beginText => 4
  | .endText => 8
  | .wordBoundary => 16
  | .noWordBoundary => 32

/-- Observe the Pike VM assertion at the given neighboring runes. -/
def widthAssertion (kind : EmptyWidth) (prev next : Option Char) : Bool :=
  specAssertion kind (specCursor prev next 0 0)

theorem matchEmptyWidth_refines (i : Syntax.Inst) (kind : EmptyWidth) (prev next : Option Char)
    (tag : UInt8.ofNat i.Arg.toNat = widthFlag kind) :
    i.MatchEmptyWidth (runeAt prev) (runeAt next) = some (widthAssertion kind prev next) := by
  cases kind <;> simp [Syntax.Inst.MatchEmptyWidth, Id.run, pure, tag, widthFlag, widthAssertion,
    specAssertion, runeAt_eof, runeAt_nl, runeAt_word, Bool.or_comm]

/-- Bitmap of the six assertions used by PikeVM. -/
def assertionMask (prev next : Option Char) : UInt8 :=
  (if widthAssertion .beginLine prev next then 1 else 0) |||
  (if widthAssertion .endLine prev next then 2 else 0) |||
  (if widthAssertion .beginText prev next then 4 else 0) |||
  (if widthAssertion .endText prev next then 8 else 0) |||
  (if widthAssertion .wordBoundary prev next then 16 else 32)

theorem emptyOpContext_refines (prev next : Option Char) :
    Syntax.EmptyOpContext (runeAt prev) (runeAt next) = assertionMask prev next := by
  simp only [Syntax.EmptyOpContext, Id.run, pure, runeAt_word, runeAt_nl, runeAt_neg,
    assertionMask, widthAssertion, specAssertion]
  cases prev <;> cases next <;> simp
  case none.none => decide
  case none.some b =>
    by_cases hb : b = '\n'
    · subst b; decide
    · cases CharClass.asciiWord b.val <;> simp [hb] <;> decide
  case some.none a =>
    by_cases ha : a = '\n'
    · subst a; decide
    · cases CharClass.asciiWord a.val <;> simp [ha] <;> decide
  case some.some a b =>
    by_cases ha : a = '\n' <;> by_cases hb : b = '\n'
    · subst a; subst b; decide
    · subst a
      cases CharClass.asciiWord b.val <;> simp [hb] <;> decide
    · subst b
      cases CharClass.asciiWord a.val <;> simp [ha] <;> decide
    · cases CharClass.asciiWord a.val <;> cases CharClass.asciiWord b.val <;>
        simp [ha, hb] <;> decide

private theorem bitVecOfInt (n : Nat) (r : Int) :
    BitVec.ofNat n (r % (2 ^ n : Nat)).toNat = BitVec.ofInt n r := by
  apply BitVec.eq_of_toNat_eq
  rw [BitVec.toNat_ofNat, BitVec.toNat_ofInt, Nat.mod_eq_of_lt]
  have hp : (0 : Int) < (2 ^ n : Nat) := by have := Nat.two_pow_pos n; omega
  have h := Int.emod_lt_of_pos r hp
  omega

theorem newLazyFlag_refines (r1 r2 : Int) :
    (Regexp.newLazyFlag r1 r2).toBitVec = BitVec.ofInt 32 r1 ++ BitVec.ofInt 32 r2 := by
  simp only [Regexp.newLazyFlag, Id.run, pure, UInt64.toBitVec_or, UInt64.toBitVec_shiftLeft,
    UInt64.ofInt, UInt32.ofInt, UInt64.toBitVec_ofNat', UInt32.toNat_ofNat']
  have h : (BitVec.ofInt 64 r1).truncate 32 = BitVec.ofInt 32 r1 := by
    apply BitVec.eq_of_toNat_eq
    simp only [BitVec.truncate, BitVec.toNat_setWidth, BitVec.toNat_ofInt]
    have hn : 0 ≤ r1 % (2 ^ 64 : Nat) := Int.emod_nonneg _ (by decide)
    calc
      _ = (r1 % (2 ^ 64 : Nat) % (2 ^ 32 : Nat)).toNat :=
        (Int.toNat_emod hn (by decide : 0 ≤ ((2 ^ 32 : Nat) : Int))).symm
      _ = _ := congrArg Int.toNat (Int.emod_emod_of_dvd r1 (by decide))
  rw [← h]
  have first : BitVec.ofNat 64 (r1 % (2 ^ 64 : Int)).toNat = BitVec.ofInt 64 r1 := bitVecOfInt 64 r1
  have second : BitVec.ofNat 64 ((r2 % 2 ^ 32).toNat % 2 ^ 32) = (BitVec.ofInt 32 r2).zeroExtend 64 := by
    rw [← bitVecOfInt 32 r2, BitVec.zeroExtend, ← BitVec.ofNat_toNat, BitVec.toNat_ofNat]
    rfl
  rw [first, second]
  generalize BitVec.ofInt 64 r1 = a
  generalize BitVec.ofInt 32 r2 = b
  change a <<< (32 : Nat) ||| b.zeroExtend 64 = a.truncate 32 ++ b
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  rw [BitVec.getLsbD_append]
  by_cases h₁ : i < 32
  · simp [hi, h₁]
  · have h₂ : i - 32 < 32 := by omega
    have hb := BitVec.getLsbD_of_ge b i (Nat.le_of_not_gt h₁)
    simp [hi, h₁, h₂, hb, -BitVec.getLsbD_eq_getElem]

private theorem runeAt_int32 (c : Option Char) : (BitVec.ofInt 32 (runeAt c)).toInt = runeAt c := by
  cases c with
  | none => rfl
  | some c =>
    apply BitVec.toInt_ofInt_eq_self (by decide)
    · simp [runeAt]
    · have h := c.valid
      change c.toNat < 0xd800 ∨ 0xdfff < c.toNat ∧ c.toNat < 0x110000 at h
      simp [runeAt]; omega

private theorem unpackLazyFlag (prev next : Option Char) :
    (((Regexp.newLazyFlag (runeAt prev) (runeAt next) >>> 32).toBitVec.truncate 32).toInt = runeAt prev) ∧
    (((Regexp.newLazyFlag (runeAt prev) (runeAt next)).toBitVec.truncate 32).toInt = runeAt next) := by
  have h (a b : BitVec 32) : ((a ++ b) >>> (32 : BitVec 64)).truncate 32 = a ∧ (a ++ b).truncate 32 = b := by
    constructor <;> apply BitVec.eq_of_getLsbD_eq <;> intro i hi
    · change (((a ++ b) >>> (32 : Nat)).truncate 32).getLsbD i = _
      rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_ushiftRight, BitVec.getLsbD_append]
      simp [hi, show ¬32 + i < 32 by omega]
    · rw [BitVec.getLsbD_setWidth, BitVec.getLsbD_append]
      simp [hi]
  simp only [UInt64.toBitVec_shiftRight, newLazyFlag_refines]
  have h' := h (BitVec.ofInt 32 (runeAt prev)) (BitVec.ofInt 32 (runeAt next))
  have hs : ((32 : UInt64).toBitVec % 64) = 32 := rfl
  simp only [hs, h'.1, h'.2, runeAt_int32, and_self]

private theorem runeAt_nonneg (c : Option Char) : decide (0 ≤ runeAt c) = !c.isNone := by
  cases c <;> simp [runeAt]

/-- The lazy execution path checks whether every requested PikeVM assertion is true. -/
theorem lazyFlag_refines (prev next : Option Char) (kind : EmptyWidth) :
    (Regexp.lazyFlag.matchFlag (Regexp.newLazyFlag (runeAt prev) (runeAt next)) (widthFlag kind)) =
      widthAssertion kind prev next := by
  obtain ⟨hp, hn⟩ := unpackLazyFlag prev next
  have notNL (c : Option Char) : (runeAt c != 10) = !(c == some '\n') := by
    change (!(runeAt c == 10)) = _
    rw [runeAt_nl]
  unfold Regexp.lazyFlag.matchFlag
  simp only [Id.run, pure, hp, hn, runeAt_word, notNL, runeAt_nonneg,
    widthAssertion]
  cases kind <;> simp (config := { decide := true }) [widthFlag, specAssertion]
  case beginText => cases prev <;> rfl
  case endText => cases next <;> rfl
  case beginLine =>
    cases prev with
    | none => rfl
    | some c => by_cases h : c = '\n' <;> simp [h]
  case endLine =>
    cases next with
    | none => rfl
    | some c => by_cases h : c = '\n' <;> simp [h]
  all_goals
    cases prev.any (fun c => CharClass.asciiWord c.val) <;>
    cases next.any (fun c => CharClass.asciiWord c.val) <;> decide

/-- Model hooks for the conditional scanner refinement. -/
def unicodeLetter (c : Char) : Bool :=
  if c.val < 128 then (65 ≤ c.val && c.val ≤ 90) || (97 ≤ c.val && c.val ≤ 122)
  else CharClass.contains c.val specLetters

def unicodeDigit (c : Char) : Bool :=
  if c.val < 128 then (48 ≤ c.val && c.val ≤ 57) else CharClass.contains c.val specDecimalDigits

private theorem unicode_name_char (c : Char) :
    (!( (!unicodeLetter c && !unicodeDigit c) && (c != Char.ofNat 95))) =
      CharClass.isReplacementNameChar c := by
  have under : (c == Char.ofNat 95) = (c.val == 95) := by
    apply Bool.eq_iff_iff.mpr
    rw [beq_iff_eq, beq_iff_eq, ← Char.val_inj]
    rfl
  change (!((!unicodeLetter c && !unicodeDigit c) && !(c == Char.ofNat 95))) = _
  rw [under]
  by_cases ha : c.val < 128
  · simp only [unicodeLetter, unicodeDigit, CharClass.isReplacementNameChar, ha, ite_true,
      Bool.not_and, Bool.not_or, Bool.not_not, CharClass.asciiWord, CharClass.asciiAlnum]
    ac_rfl
  · have h : c.val ≠ 95 := by intro h; rw [h] at ha; exact ha (by decide)
    simp [unicodeLetter, unicodeDigit, CharClass.isReplacementNameChar, ha, h]

private abbrev extractTuple := List Char × Int × List Char × Bool

private def digitStep (name : List Char) (s : Int × Nat) : LoopStep (Int × Nat) extractTuple :=
  if !(decide (s.2 < name.length)) then .stop s else
  let c := name[s.2]!
  if (decide (c < Char.ofNat 48) || decide (Char.ofNat 57 < c)) || decide (s.1 ≥ 100000000) then
    .stop (-1, s.2)
  else .next (s.1 * 10 + Int.ofNat c.toNat - 48, s.2 + 1)

private abbrev foldDigits (n : Nat) (cs : List Char) : Option Nat :=
  cs.foldlM (fun n c => if n < maxGroupIndexPrefix && c.isDigit then
    some (n * 10 + c.toNat - 48) else none) n

private def digitValue : Option Nat → Int
  | none => -1
  | some n => Int.ofNat n

private theorem digit_loop (name tail : List Char) (i n fuel : Nat)
    (drop : name.drop i = tail) (enough : tail.length < fuel) :
    ∃ j, runLoop fuel (Int.ofNat n, i) (digitStep name) =
      some (.inl (digitValue (foldDigits n tail), j)) := by
  induction tail generalizing i n fuel with
  | nil =>
    have hi := List.drop_eq_nil_iff.mp drop
    cases fuel with
    | zero => simp at enough
    | succ f => exact ⟨i, by simp [runLoop, digitStep, Nat.not_lt.mpr hi, foldDigits, digitValue]⟩
  | cons c cs ih =>
    have hlen := congrArg List.length drop
    simp only [List.length_drop, List.length_cons] at hlen
    have hi : i < name.length := by omega
    have hget : name[i]! = c := by
      have h := congrArg (fun l : List Char => l[0]?) drop
      simpa [List.getElem?_drop, List.getElem!_eq_getElem?_getD] using congrArg (fun x : Option Char => x.getD default) h
    have hval : name[i] = c := (getElem!_pos name i hi).symm.trans hget
    have htail : name.drop (i + 1) = cs := by
      rw [List.drop_eq_getElem_cons hi] at drop
      exact (List.cons.inj drop).2
    cases fuel with
    | zero => simp at enough
    | succ f =>
      have he : cs.length < f := by simp at enough; omega
      have lo : (c < Char.ofNat 48) ↔ c.toNat < 48 := by
        rw [Char.lt_def, UInt32.lt_iff_toNat_lt]; rfl
      have hi' : (Char.ofNat 57 < c) ↔ 57 < c.toNat := by
        rw [Char.lt_def, UInt32.lt_iff_toNat_lt]; rfl
      have hdigit : c.isDigit = (decide (48 ≤ c.toNat) && decide (c.toNat ≤ 57)) := by
        apply Bool.eq_iff_iff.mpr
        simp [Char.isDigit, UInt32.le_iff_toNat_le, ← Char.toNat_val]
      have guard : ((decide (c < Char.ofNat 48) || decide (Char.ofNat 57 < c)) ||
          decide ((n : Int) ≥ 100000000)) = !(decide (n < maxGroupIndexPrefix) && c.isDigit) := by
        have hd : (decide (c < Char.ofNat 48) || decide (Char.ofNat 57 < c)) = !c.isDigit := by
          rw [hdigit]
          by_cases h₁ : c.toNat < 48 <;> by_cases h₂ : 57 < c.toNat <;>
            simp [lo, hi', h₁, h₂, show 48 ≤ c.toNat ↔ ¬c.toNat < 48 by omega,
              show c.toNat ≤ 57 ↔ ¬57 < c.toNat by omega]
        have hn : decide ((n : Int) ≥ 100000000) = !decide (n < maxGroupIndexPrefix) := by
          by_cases hl : n < maxGroupIndexPrefix
          · have hr : ¬100000000 ≤ (n : Int) := by unfold maxGroupIndexPrefix at hl; omega
            simp [hl, hr]
          · have hr : 100000000 ≤ (n : Int) := by unfold maxGroupIndexPrefix at hl; omega
            simp [hl, hr]
        rw [hd, hn]
        cases c.isDigit <;> cases decide (n < maxGroupIndexPrefix) <;> rfl
      have step : digitStep name (Int.ofNat n, i) =
          if decide (n < maxGroupIndexPrefix) && c.isDigit then
            .next ((n : Int) * 10 + Int.ofNat c.toNat - 48, i + 1) else .stop (-1, i) := by
        unfold digitStep
        simp only [hi, decide_true, Bool.not_true, Bool.false_eq_true, ite_false, getElem!_pos, hval]
        simp only [Int.ofNat_eq_natCast]
        rw [guard]
        cases decide (n < maxGroupIndexPrefix) && c.isDigit <;> rfl
      by_cases h : n < maxGroupIndexPrefix ∧ c.isDigit = true
      · have hd : 48 ≤ c.toNat := by have hh := h.2; simp [hdigit] at hh; omega
        have hh : (n : Int) * 10 + Int.ofNat c.toNat - 48 = Int.ofNat (n * 10 + c.toNat - 48) := by
          simp only [Int.ofNat_eq_natCast]; omega
        simp only [Int.ofNat_eq_natCast] at hh
        obtain ⟨j, hj⟩ := ih (i + 1) (n * 10 + c.toNat - 48) f htail he
        refine ⟨j, ?_⟩
        rw [runLoop, step]
        simpa [Int.ofNat_eq_natCast, foldDigits, h, hh] using hj
      · refine ⟨i, ?_⟩
        rw [runLoop, step]
        simp [foldDigits, digitValue, h]

private def finishExtract (name rest : List Char) : extractTuple :=
  match runLoop (name.length + 1) (0, 0) (digitStep name) with
  | some (.inl (num, _)) =>
    if name[0]! == '0' && name.length > 1 then (name, -1, rest, true) else (name, num, rest, true)
  | some (.inr result) => result
  | none => (name, 0, [], false)

private def extractBody (braced : Bool) (text : List Char) : extractTuple :=
  let name := text.takeWhile CharClass.isReplacementNameChar
  let i := name.length
  let taken := text.take i
  if i == 0 then ([], 0, [], false)
  else if braced then
    if i ≥ text.length || text[i]! != '}' then (taken, 0, [], false)
    else finishExtract taken (text.drop (i + 1))
  else finishExtract taken (text.drop i)

private theorem extract_body (chars : List Char) :
    Regexp.extract unicodeLetter unicodeDigit chars =
      (match chars with | '{' :: tail => extractBody true tail | _ => extractBody false chars) := by
  cases chars with
  | nil => rfl
  | cons c cs =>
    have samePred := funext unicode_name_char
    have notEmpty : (c :: cs == []) = false := rfl
    by_cases h : c = '{'
    · have hc : (c == Char.ofNat 123) = true := by subst c; rfl
      subst c
      simp only [Regexp.extract, Id.run, pure, extractBody, List.drop_zero, Nat.zero_add,
        List.getElem!_cons_zero, List.drop_succ_cons, samePred, notEmpty, hc,
        Bool.false_eq_true, ite_false, ite_true]
      rfl
    · have hc : (c == Char.ofNat 123) = false := by simpa using h
      have hmatch : (match c :: cs with | '{' :: tail => extractBody true tail | _ => extractBody false (c :: cs)) =
          extractBody false (c :: cs) := by
        split <;> simp_all
      rw [hmatch]
      simp only [Regexp.extract, Id.run, pure, List.drop_zero, Nat.zero_add,
        List.getElem!_cons_zero, samePred, notEmpty, hc, Bool.false_eq_true, ite_false]
      rfl

/-- Discard the Go named results on failure, and interpret the -1 name sentinel. -/
def extractedReference (r : extractTuple) : Option (GroupRef × List Char) :=
  let (name, num, rest, ok) := r
  if ok then some (if num == -1 then .name (String.ofList name) else .index num.toNat, rest)
  else none

private def specReference (name : List Char) : GroupRef :=
  match specNumericName name with
  | some n => .index n
  | none => .name (String.ofList name)

private theorem finish_refines (name rest : List Char) (nonempty : name ≠ []) :
    extractedReference (finishExtract name rest) = some (specReference name, rest) := by
  obtain ⟨j, hj⟩ := digit_loop name name 0 0 (name.length + 1) (by simp) (by omega)
  unfold finishExtract
  rw [show (0 : Int) = Int.ofNat 0 from rfl, hj]
  cases name with
  | nil => contradiction
  | cons c cs =>
    have zeroGuard : ((c :: cs)[0]! == '0' && decide ((c :: cs).length > 1)) =
        ((c :: cs).head? == some '0' && decide ((c :: cs).length > 1)) := rfl
    rw [zeroGuard]
    unfold specReference specNumericName
    change _ = some ((match (if (c :: cs).head? == some '0' && (c :: cs).length > 1
      then none else foldDigits 0 (c :: cs)) with
      | some n => GroupRef.index n | none => GroupRef.name (String.ofList (c :: cs))), rest)
    by_cases hz : ((c :: cs).head? == some '0' && decide ((c :: cs).length > 1)) = true
    · simp only [hz, ite_true, extractedReference]
      rfl
    · cases foldDigits 0 (c :: cs) <;> simp only [hz, digitValue, extractedReference]
      · rfl
      · simp

private theorem body_refines (braced : Bool) (text : List Char) :
    extractedReference (extractBody braced text) =
      (do
        let name := text.takeWhile CharClass.isReplacementNameChar
        if name.isEmpty then none else
          let tail := text.drop name.length
          let rest ← if braced then match tail with | '}' :: cs => some cs | _ => none else some tail
          some (specReference name, rest)) := by
  let name := text.takeWhile CharClass.isReplacementNameChar
  have hprefix : name <+: text := List.takeWhile_prefix _
  have htake : text.take name.length = name := by
    obtain ⟨rest, eq⟩ := hprefix
    rw [← eq, List.take_left]
  change extractedReference (if name.length == 0 then ([], 0, [], false)
    else if braced then
      if name.length ≥ text.length || text[name.length]! != '}' then (text.take name.length, 0, [], false)
      else finishExtract (text.take name.length) (text.drop (name.length + 1))
    else finishExtract (text.take name.length) (text.drop name.length)) = _
  rw [htake]
  change _ = (if name.isEmpty then none else _)
  by_cases he : name = []
  · simp [he, extractedReference]
  · have hlen : name.length ≠ 0 := by simpa using he
    simp only [beq_iff_eq, hlen, ite_false, List.isEmpty_iff, he]
    cases braced
    · exact finish_refines _ _ he
    · cases htail : text.drop name.length with
      | nil =>
        simp [List.drop_eq_nil_iff.mp htail, extractedReference]
      | cons c cs =>
        have hb : name.length < text.length := by
          have h := congrArg List.length htail
          simp at h; omega
        have hc : text[name.length]! = c := by
          have h := congrArg (fun l : List Char => l[0]?) htail
          simpa [List.getElem?_drop, List.getElem!_eq_getElem?_getD]
            using congrArg (fun x : Option Char => x.getD default) h
        have hs : text.drop (name.length + 1) = cs := by
          rw [List.drop_eq_getElem_cons hb] at htail
          exact (List.cons.inj htail).2
        by_cases hz : c = '}'
        · have helem := hc.trans hz
          simp [Nat.not_le.mpr hb, hz, helem, hs, finish_refines _ _ he]
          rfl
        · simp [Nat.not_le.mpr hb, hc, hz, extractedReference]

theorem extract_refines (s : String) :
    (extractedReference (Regexp.extract unicodeLetter unicodeDigit s.toList)).map
      (fun p => (p.1, String.ofList p.2)) = GoRegexSpec.extract s := by
  rw [extract_body]
  unfold GoRegexSpec.extract
  apply congrArg (Option.map (fun p : GroupRef × List Char => (p.1, String.ofList p.2)))
  unfold specExtractChars
  generalize s.toList = cs
  let view := match cs with | '{' :: tail => (true, tail) | _ => (false, cs)
  have viewBody : (match cs with | '{' :: tail => extractBody true tail | _ => extractBody false cs) =
      extractBody view.1 view.2 := by
    unfold view
    split <;> rfl
  rw [viewBody]
  simpa [view, specReference] using! body_refines view.1 view.2

/-- A single Go literal, in its non-folding instruction form, uses the same
singleton membership as the Rust `Rune1` instruction. -/
theorem astLiteral_refines (literal r : UInt32) :
    Syntax.matchRune ⟨3, [runeValue literal]⟩ (runeValue r) =
      CharClass.contains r (CharClass.singleton literal) := by
  apply Bool.eq_iff_iff.mpr
  simp [Syntax.matchRune, Id.run, pure, CharClass.singleton, CharClass.contains, runeValue,
    UInt32.lt_iff_toNat_lt, UInt32.le_iff_toNat_le]
  omega

theorem astAny_refines (r : UInt32) :
    Syntax.matchRune ⟨6, []⟩ (runeValue r) = true ∧
    Syntax.matchRune ⟨5, []⟩ (runeValue r) = (r != 10) := by
  constructor
  · rfl
  · apply Bool.eq_iff_iff.mpr
    simp [Syntax.matchRune, Id.run, pure, runeValue, ← UInt32.toNat_inj, UInt32.toNat_ofNat]
    omega

theorem makePatchList_refines (link : UInt32) :
    (Syntax.makePatchList link).head = link ∧ (Syntax.makePatchList link).tail = link := by
  exact ⟨rfl, rfl⟩

theorem matchRunePos_literal_refines (literal r : UInt32) :
    (Syntax.Inst.MatchRunePos id ⟨7, 0, 0, [runeValue literal]⟩ (runeValue r)) =
      (if CharClass.contains r (CharClass.singleton literal) then 0 else -1) := by
  rw [← astLiteral_refines]
  have flip : (runeValue r == runeValue literal) = (runeValue literal == runeValue r) := BEq.comm
  simp [Syntax.Inst.MatchRunePos, Syntax.matchRune, Id.run, pure, flip]

theorem matchRune_literal_refines (literal r : UInt32) :
    Syntax.Inst.MatchRune id ⟨7, 0, 0, [runeValue literal]⟩ (runeValue r) =
      CharClass.contains r (CharClass.singleton literal) := by
  simp only [Syntax.Inst.MatchRune, Id.run, pure, matchRunePos_literal_refines]
  cases CharClass.contains r (CharClass.singleton literal) <;> rfl

theorem matchRunePos_interval_refines (arg lo hi r : UInt32) :
    Syntax.Inst.MatchRunePos id ⟨7, 0, arg, [runeValue lo, runeValue hi]⟩ (runeValue r) =
      (if CharClass.contains r [(lo, hi)] then 0 else -1) := by
  unfold runeValue
  simp [Syntax.Inst.MatchRunePos, Id.run, pure, CharClass.contains,
    UInt32.lt_iff_toNat_lt, UInt32.le_iff_toNat_le]
  repeat' split
  all_goals (simp_all <;> omega)

theorem matchRune_interval_refines (arg lo hi r : UInt32) :
    Syntax.Inst.MatchRune id ⟨7, 0, arg, [runeValue lo, runeValue hi]⟩ (runeValue r) =
      CharClass.contains r [(lo, hi)] := by
  simp only [Syntax.Inst.MatchRune, Id.run, pure, matchRunePos_interval_refines]
  cases CharClass.contains r [(lo, hi)] <;> rfl

/-- The boundary representation of an interval class in `regexp/syntax.Inst.Rune`. -/
def classRunes (rs : CharClass) : List Int :=
  rs.flatMap fun p => [runeValue p.1, runeValue p.2]

private theorem classRunes_length (rs : CharClass) : (classRunes rs).length = 2 * rs.length := by
  induction rs with
  | nil => rfl
  | cons p ps ih => simp [classRunes] at *; omega

private theorem classRunes_pair (rs : CharClass) (i : Nat) (hi : i < rs.length) :
    (classRunes rs)[2 * i]! = runeValue rs[i].1 ∧
      (classRunes rs)[2 * i + 1]! = runeValue rs[i].2 := by
  induction rs generalizing i with
  | nil => simp at hi
  | cons p ps ih =>
    cases i with
    | zero => simp [classRunes]
    | succ i =>
      have h₀ : 2 * (i + 1) = (2 * i) + 1 + 1 := by omega
      have h₁ : 2 * (i + 1) + 1 = (2 * i + 1) + 1 + 1 := by omega
      simpa only [classRunes, List.flatMap_cons, List.cons_append, List.nil_append,
        Nat.succ_eq_add_one, h₀, h₁, List.getElem!_cons_succ, List.getElem_cons_succ]
        using ih i (by simpa using hi)

private theorem runeValue_lt (a b : UInt32) : runeValue a < runeValue b ↔ a < b := by
  simp [runeValue, UInt32.lt_iff_toNat_lt]

private theorem runeValue_le (a b : UInt32) : runeValue a ≤ runeValue b ↔ a ≤ b := by
  simp [runeValue, UInt32.le_iff_toNat_le]

private def classHit (r : UInt32) (rs : CharClass) (lo hi : Nat) : Prop :=
  ∃ (i : Nat) (hi' : i < rs.length), lo ≤ i ∧ i < hi ∧ rs[i].1 ≤ r ∧ r ≤ rs[i].2

private theorem classHit_narrow {r : UInt32} {rs : CharClass} {lo hi lo' hi' : Nat}
    (hlo : lo ≤ lo') (hhi : hi' ≤ hi)
    (excluded : ∀ i (h : i < rs.length), lo ≤ i → i < hi → (i < lo' ∨ hi' ≤ i) →
      ¬ (rs[i].1 ≤ r ∧ r ≤ rs[i].2)) :
    classHit r rs lo' hi' ↔ classHit r rs lo hi := by
  constructor
  · rintro ⟨i, hib, hl, hh, hp⟩
    exact ⟨i, hib, by omega, by omega, hp⟩
  · rintro ⟨i, hib, hl, hh, hp⟩
    have keep : ¬ (i < lo' ∨ hi' ≤ i) := fun out => excluded i hib hl hh out hp
    exact ⟨i, hib, by omega, by omega, hp⟩

private theorem classHit_before {r : UInt32} {rs : CharClass} {i m : Nat}
    (valid : ∀ p ∈ rs, p.1 ≤ p.2) (ordered : rs.Pairwise (fun a b => a.2 < b.1))
    (hi : i < rs.length) (hm : m < rs.length) (h : i ≤ m) (below : rs[m].2 < r) :
    ¬ r ≤ rs[i].2 := by
  obtain he | hl := Nat.eq_or_lt_of_le h
  · subst i; exact UInt32.not_le.mpr below
  · have sep := List.pairwise_iff_getElem.mp ordered i m hi hm hl
    exact UInt32.not_le.mpr (UInt32.lt_trans
      (UInt32.lt_of_lt_of_le sep (valid _ (List.getElem_mem hm))) below)

private theorem classHit_after {r : UInt32} {rs : CharClass} {i m : Nat}
    (valid : ∀ p ∈ rs, p.1 ≤ p.2) (ordered : rs.Pairwise (fun a b => a.2 < b.1))
    (hi : i < rs.length) (hm : m < rs.length) (h : m ≤ i) (below : r < rs[m].1) :
    ¬ rs[i].1 ≤ r := by
  obtain he | hl := Nat.eq_or_lt_of_le h
  · subst i; exact UInt32.not_le.mpr below
  · have sep := List.pairwise_iff_getElem.mp ordered m i hm hi hl
    exact UInt32.not_le.mpr (UInt32.lt_trans below
      (UInt32.lt_of_le_of_lt (valid _ (List.getElem_mem hm)) sep))

private def loopFound {σ : Type} : Option (σ ⊕ Int) → Bool
  | some (.inr x) => x != -1
  | _ => false

private def classLinear (r : Int) (xs : List Int) (j : Nat) : LoopStep Nat Int :=
  if j < xs.length then
    if r < xs[j]! then .ret (-1)
    else if r ≤ xs[j + 1]! then .ret (Int.ofNat (j / 2)) else .next (j + 2)
  else .stop j

private theorem classLinear_correct (r : UInt32) (rs : CharClass)
    (valid : ∀ p ∈ rs, p.1 ≤ p.2) (ordered : rs.Pairwise (fun a b => a.2 < b.1))
    (fuel i : Nat) (enough : rs.length - i < fuel) :
    loopFound (runLoop fuel (2 * i) (classLinear (runeValue r) (classRunes rs))) = true ↔
      classHit r rs i rs.length := by
  cases fuel with
  | zero => omega
  | succ fuel =>
    rw [runLoop]
    simp only [classLinear, classRunes_length]
    by_cases hi : i < rs.length
    · have atR : 2 * i < 2 * rs.length := by omega
      obtain ⟨lower, upper⟩ := classRunes_pair rs i hi
      rw [ite_eq_left atR, lower, upper]
      by_cases low : r < rs[i].1
      · rw [ite_eq_left ((runeValue_lt _ _).mpr low)]
        simp only [loopFound, bne_self_eq_false, Bool.false_eq_true, false_iff]
        rintro ⟨j, hj, hji, _, hlow, _⟩
        exact classHit_after valid ordered hj hi hji low hlow
      · rw [ite_eq_right (fun h => low ((runeValue_lt _ _).mp h))]
        by_cases high : r ≤ rs[i].2
        · rw [ite_eq_left ((runeValue_le _ _).mpr high)]
          have neq : Int.ofNat (2 * i / 2) ≠ -1 := Int.ne_of_gt (Int.lt_of_lt_of_le (by decide) (Int.natCast_nonneg _))
          simp only [loopFound, bne, beq_eq_false_iff_ne.mpr neq, Bool.not_false, true_iff]
          exact ⟨i, hi, Nat.le_refl _, hi, UInt32.not_lt.mp low, high⟩
        · rw [ite_eq_right (fun h => high ((runeValue_le _ _).mp h))]
          have next : 2 * i + 2 = 2 * (i + 1) := by omega
          rw [next, classLinear_correct r rs valid ordered fuel (i+1) (by omega)]
          apply classHit_narrow (Nat.le_succ i) (Nat.le_refl _)
          intro j hj jl _ out hit
          have eq : j = i := by omega
          subst j
          exact high hit.2
    · rw [if_neg (by omega : ¬ 2 * i < 2 * rs.length)]
      simp only [loopFound, Bool.false_eq_true, false_iff]
      rintro ⟨j, _, hji, hj, _⟩
      omega

private def classBinary (r : Int) (xs : List Int) (window : Nat × Nat) : LoopStep (Nat × Nat) Int :=
  let (lo, hi) := window
  if lo < hi then
    let m := (lo + hi) >>> 1
    if xs[2 * m]! ≤ r then
      if r ≤ xs[2 * m + 1]! then .ret (Int.ofNat m) else .next (m + 1, hi)
    else .next (lo, m)
  else .stop (lo, hi)

private theorem classBinary_correct (r : UInt32) (rs : CharClass)
    (valid : ∀ p ∈ rs, p.1 ≤ p.2) (ordered : rs.Pairwise (fun a b => a.2 < b.1))
    (fuel lo hi : Nat) (bound : hi ≤ rs.length) (enough : hi - lo < fuel) :
    loopFound (runLoop fuel (lo, hi) (classBinary (runeValue r) (classRunes rs))) = true ↔
      classHit r rs lo hi := by
  cases fuel with
  | zero => omega
  | succ fuel =>
    rw [runLoop]
    dsimp only [classBinary]
    by_cases h : lo < hi
    · rw [if_pos h]
      let m := (lo + hi) >>> 1
      have hm : m = (lo + hi) / 2 := by simp [m, Nat.shiftRight_eq_div_pow]
      have hml : lo ≤ m := by omega
      have hmh : m < hi := by omega
      have hmb : m < rs.length := by omega
      obtain ⟨lower, upper⟩ := classRunes_pair rs m hmb
      rw [lower, upper]
      by_cases low : rs[m].1 ≤ r
      · rw [ite_eq_left ((runeValue_le _ _).mpr low)]
        by_cases high : r ≤ rs[m].2
        · rw [ite_eq_left ((runeValue_le _ _).mpr high)]
          have neq : Int.ofNat m ≠ -1 := Int.ne_of_gt (Int.lt_of_lt_of_le (by decide) (Int.natCast_nonneg _))
          change loopFound (some (Sum.inr (Int.ofNat m) : (Nat × Nat) ⊕ Int)) = true ↔ _
          simp only [loopFound, bne, beq_eq_false_iff_ne.mpr neq, Bool.not_false, true_iff]
          exact ⟨m, hmb, hml, hmh, low, high⟩
        · rw [ite_eq_right (fun h => high ((runeValue_le _ _).mp h)),
            classBinary_correct r rs valid ordered fuel (m+1) hi bound (by omega)]
          apply classHit_narrow (by omega) (Nat.le_refl _)
          intro i hib _ hih out hit
          exact classHit_before valid ordered hib hmb (by omega) (UInt32.not_le.mp high) hit.2
      · rw [ite_eq_right (fun h => low ((runeValue_le _ _).mp h)),
          classBinary_correct r rs valid ordered fuel lo m (by omega) (by omega)]
        apply classHit_narrow (Nat.le_refl _) (by omega)
        intro i hib hlo _ out hit
        exact classHit_after valid ordered hib hmb (by omega) (UInt32.not_le.mp low) hit.1
    · rw [if_neg h]
      simp only [loopFound, Bool.false_eq_true, false_iff]
      rintro ⟨i, _, hl, hh, _⟩
      omega

theorem class_contains_iff (r : UInt32) (rs : CharClass)
    (valid : ∀ p ∈ rs, p.1 ≤ p.2) (ordered : rs.Pairwise (fun a b => a.2 < b.1)) :
    CharClass.contains r rs = true ↔ ∃ p ∈ rs, p.1 ≤ r ∧ r ≤ p.2 := by
  induction rs with
  | nil => simp [CharClass.contains]
  | cons p ps ih =>
    rcases p with ⟨lo, hi⟩
    obtain ⟨sep, ordered⟩ := List.pairwise_cons.mp ordered
    have h := valid _ List.mem_cons_self
    have tail := ih (fun p hp => valid p (List.mem_cons_of_mem _ hp)) ordered
    by_cases hlo : r < lo
    · simp only [CharClass.contains, if_pos hlo, Bool.false_eq_true, false_iff]
      rintro ⟨p, hp, hl, _⟩
      rcases List.mem_cons.mp hp with rfl | hp
      · exact UInt32.not_le.mpr hlo hl
      · exact UInt32.not_le.mpr (UInt32.lt_trans (UInt32.lt_of_lt_of_le hlo h) (sep p hp)) hl
    · by_cases hhi : r ≤ hi
      · simpa only [CharClass.contains, if_neg hlo, if_pos hhi, true_iff]
          using (show ∃ p ∈ (lo, hi) :: ps, p.1 ≤ r ∧ r ≤ p.2 from
            ⟨(lo, hi), List.mem_cons_self, UInt32.not_lt.mp hlo, hhi⟩)
      · simp only [CharClass.contains, if_neg hlo, if_neg hhi, tail, List.mem_cons]
        constructor
        · rintro ⟨p, hp, hit⟩; exact ⟨p, Or.inr hp, hit⟩
        · rintro ⟨p, rfl | hp, hl, hh⟩
          · exact (hhi hh).elim
          · exact ⟨p, hp, hl, hh⟩

private theorem classHit_contains (r : UInt32) (rs : CharClass)
    (valid : ∀ p ∈ rs, p.1 ≤ p.2) (ordered : rs.Pairwise (fun a b => a.2 < b.1)) :
    classHit r rs 0 rs.length ↔ CharClass.contains r rs = true := by
  rw [class_contains_iff r rs valid ordered]
  constructor
  · rintro ⟨i, h, _, _, hit⟩; exact ⟨rs[i], List.getElem_mem h, hit⟩
  · rintro ⟨p, hp, hit⟩
    obtain ⟨i, h, rfl⟩ := List.getElem_of_mem hp
    exact ⟨i, h, Nat.zero_le _, h, hit⟩

/-- Includes the 2–4 interval linear scan and the binary search for larger classes. -/
theorem matchRune_class_refines (r : UInt32) (rs : CharClass)
    (valid : ∀ p ∈ rs, p.1 ≤ p.2) (ordered : rs.Pairwise (fun a b => a.2 < b.1)) :
    Syntax.Inst.MatchRune id ⟨7, 0, 0, classRunes rs⟩ (runeValue r) = CharClass.contains r rs := by
  cases rs with
  | nil => rfl
  | cons p rs =>
  rcases p with ⟨lo, hi⟩
  cases rs with
  | nil => exact matchRune_interval_refines 0 lo hi r
  | cons p tail =>
    let rs : CharClass := (lo, hi) :: p :: tail
    have large : 2 ≤ rs.length := by simp [rs]
    have len : (classRunes rs).length / 2 = rs.length := by rw [classRunes_length]; omega
    have not0 : ((classRunes rs).length == 0) = false := by
      apply beq_eq_false_iff_ne.mpr; rw [classRunes_length]; omega
    have not1 : ((classRunes rs).length == 1) = false := by
      apply beq_eq_false_iff_ne.mpr; rw [classRunes_length]; omega
    have not2 : ((classRunes rs).length == 2) = false := by
      apply beq_eq_false_iff_ne.mpr; rw [classRunes_length]; omega
    change Syntax.Inst.MatchRune id ⟨7, 0, 0, classRunes rs⟩ (runeValue r) = _
    simp only [Syntax.Inst.MatchRune, Syntax.Inst.MatchRunePos, Id.run, pure,
      not0, not1, not2, Bool.false_eq_true, ite_false]
    simp only [decide_eq_true_eq, len]
    split
    · have stepEq : (fun j => if !(decide (j < (classRunes rs).length)) then LoopStep.stop j else
          if runeValue r < (classRunes rs)[j]! then .ret (-1)
          else if runeValue r ≤ (classRunes rs)[j + 1]! then .ret (Int.ofNat (j / 2))
          else .next (j + 2)) = classLinear (runeValue r) (classRunes rs) := by
        funext j
        by_cases h : j < (classRunes rs).length <;> simp [classLinear, h]
      rw [stepEq]
      have linear := Bool.eq_iff_iff.mpr
        ((classLinear_correct r rs valid ordered (rs.length + 1) 0 (by omega)).trans
          (classHit_contains r rs valid ordered))
      revert linear
      cases runLoop (rs.length + 1) 0 (classLinear (runeValue r) (classRunes rs)) with
      | none => exact id
      | some out => cases out <;> exact id
    · have stepEq : (fun (w : Nat × Nat) => if !(decide (w.1 < w.2)) then LoopStep.stop (w.1,w.2) else
          let m := (w.1 + w.2) >>> 1
          if (classRunes rs)[(2 * Int.ofNat m).toNat]! ≤ runeValue r then
            if runeValue r ≤ (classRunes rs)[(2 * Int.ofNat m + 1).toNat]! then .ret (Int.ofNat m)
            else .next (m+1, w.2)
          else .next (w.1, m)) = classBinary (runeValue r) (classRunes rs) := by
        funext ⟨a,b⟩
        have lower (m : Nat) : (2 * Int.ofNat m).toNat = 2 * m := by
          change (((2 : Nat) : Int) * (m : Int)).toNat = _
          rw [← Int.natCast_mul, Int.toNat_natCast]
        have upper (m : Nat) : (2 * Int.ofNat m + 1).toNat = 2 * m + 1 := by
          change (((2 : Nat) : Int) * (m : Int) + 1).toNat = _
          rw [← Int.natCast_mul, Int.toNat_natCast_add_one]
        by_cases h : a < b <;> simp only [classBinary, Prod.fst, Prod.snd, h, decide_true,
          decide_false, Bool.not_true, Bool.not_false, Bool.false_eq_true, ite_false, ite_true,
          lower, upper]
      rw [stepEq]
      have binary := Bool.eq_iff_iff.mpr
        ((classBinary_correct r rs valid ordered (rs.length + 1) 0 rs.length (Nat.le_refl _) (by omega)).trans
          (classHit_contains r rs valid ordered))
      revert binary
      cases runLoop (rs.length + 1) (0, rs.length) (classBinary (runeValue r) (classRunes rs)) with
      | none => exact id
      | some out => cases out with
        | inr v => exact id
        | inl state => cases state; exact id

#print axioms class_contains_iff
#print axioms classLinear_correct
#print axioms classBinary_correct
#print axioms matchRune_class_refines

private def foldLookup (rows : List (Nat × Nat)) (r : Nat) : Nat :=
  (Std.TreeMap.ofList rows).getD r r

/-- The sparse table observed by calling Go's `unicode.SimpleFold` on every rune. -/
def goSimpleFold (r : Nat) : Nat := foldLookup goSimpleFoldRows r

private def increasingKeys : List Nat → Bool
  | x :: y :: ys => decide (x < y) && increasingKeys (y :: ys)
  | _ => true

private theorem increasingKeys_pairwise (keys : List Nat) (h : increasingKeys keys = true) :
    keys.Pairwise (· < ·) := by
  induction keys with
  | nil => exact .nil
  | cons x xs ih =>
    cases xs with
    | nil => simp
    | cons y ys =>
      simp only [increasingKeys, Bool.and_eq_true, decide_eq_true_eq] at h
      have tail := ih h.2
      refine .cons ?_ tail
      intro z hz
      rcases List.mem_cons.mp hz with rfl | hz
      · exact h.1
      · exact Nat.lt_trans h.1 ((List.pairwise_cons.mp tail).1 z hz)

set_option maxRecDepth 12000 in
set_option maxHeartbeats 2000000 in
private theorem goFoldKeys_ordered : increasingKeys (goSimpleFoldRows.map Prod.fst) = true := by
  decide +kernel

theorem goSimpleFoldRows_ordered : goSimpleFoldRows.Pairwise (fun a b => a.1 < b.1) :=
  List.pairwise_map.mp (increasingKeys_pairwise _ goFoldKeys_ordered)

theorem goSimpleFold_of_mem {r s : Nat} (h : (r, s) ∈ goSimpleFoldRows) : goSimpleFold r = s := by
  unfold goSimpleFold foldLookup
  have distinct : goSimpleFoldRows.Pairwise (fun a b => ¬ compare a.1 b.1 = .eq) :=
    goSimpleFoldRows_ordered.imp fun hab heq => (Nat.ne_of_lt hab) (Nat.compare_eq_eq.mp heq)
  exact Std.TreeMap.getD_ofList_of_mem (l := goSimpleFoldRows) (k := r) (k' := r)
    (fallback := r) (Nat.compare_eq_eq.mpr rfl) distinct h

theorem goSimpleFold_of_missing {r : Nat} (h : ∀ s, (r, s) ∉ goSimpleFoldRows) : goSimpleFold r = r := by
  unfold goSimpleFold foldLookup
  refine Std.TreeMap.getD_ofList_of_contains_eq_false (l := goSimpleFoldRows) (k := r)
    (fallback := r) ?_
  apply Bool.eq_false_iff.mpr
  intro hit
  have mem : r ∈ goSimpleFoldRows.map Prod.fst := List.contains_iff_mem.mp hit
  obtain ⟨⟨a, b⟩, hab, ha⟩ := List.mem_map.mp mem
  change a = r at ha
  subst a
  exact h b hab

private def orbitCloses (r : Nat) : Bool :=
  let a := goSimpleFold r
  let b := goSimpleFold a
  let c := goSimpleFold b
  let d := goSimpleFold c
  a == r || b == r || c == r || d == r

set_option maxRecDepth 12000 in
set_option maxHeartbeats 8000000 in
private theorem goFoldRows_valid : goSimpleFoldRows.all
    (fun p => p.1 < 0x110000 && p.2 < 0x110000 && orbitCloses p.1) = true := by decide +kernel

theorem goSimpleFoldRows_bound {p : Nat × Nat} (h : p ∈ goSimpleFoldRows) :
    p.1 < 0x110000 ∧ p.2 < 0x110000 := by
  have valid := List.all_eq_true.mp goFoldRows_valid p h
  simp only [Bool.and_eq_true, decide_eq_true_eq] at valid
  exact valid.1

theorem goSimpleFold_bound {r : Nat} (h : r < 0x110000) : goSimpleFold r < 0x110000 := by
  by_cases hm : ∃ s, (r, s) ∈ goSimpleFoldRows
  · obtain ⟨s, hm⟩ := hm
    rw [goSimpleFold_of_mem hm]
    exact (goSimpleFoldRows_bound hm).2
  · rw [goSimpleFold_of_missing (fun s hs => hm ⟨s, hs⟩)]
    exact h

/-- Every orbit returns after at most four successors; this includes singleton defaults. -/
theorem goSimpleFold_returns (r : Nat) :
    let a := goSimpleFold r
    let b := goSimpleFold a
    let c := goSimpleFold b
    let d := goSimpleFold c
    a = r ∨ b = r ∨ c = r ∨ d = r := by
  have closed : orbitCloses r = true := by
    by_cases hm : ∃ s, (r, s) ∈ goSimpleFoldRows
    · obtain ⟨s, hm⟩ := hm
      have valid := List.all_eq_true.mp goFoldRows_valid (r, s) hm
      simp only [Bool.and_eq_true, decide_eq_true_eq] at valid
      exact valid.2
    · have fixed := goSimpleFold_of_missing (fun s hs => hm ⟨s, hs⟩)
      simp [orbitCloses, fixed]
  simpa only [orbitCloses, Bool.or_eq_true, beq_iff_eq, or_assoc] using closed

/-- Supply the actual Go successor table to the extracted signed-rune loop. -/
def goRuneFold (r : Int) : Int := if r < 0 then r else Int.ofNat (goSimpleFold r.toNat)

@[simp] theorem goRuneFold_nat (r : Nat) : goRuneFold (Int.ofNat r) = Int.ofNat (goSimpleFold r) := by
  have nonnegative : ¬ Int.ofNat r < 0 := Int.not_lt.mpr (Int.ofNat_nonneg r)
  simp only [goRuneFold, nonnegative, ite_false]
  rfl

#print axioms increasingKeys_pairwise
#print axioms goSimpleFoldRows_ordered
#print axioms goSimpleFold_of_mem
#print axioms goSimpleFold_of_missing
#print axioms goSimpleFoldRows_bound
#print axioms goSimpleFold_bound
#print axioms goSimpleFold_returns
#print axioms goRuneFold_nat

/-- `tail` enumerates precisely the rest of the cycle of `first`, in successor order. -/
def FoldChain (fold : Int → Int) (first : Int) : Int → List Int → Prop
  | cur, [] => cur = first
  | cur, x :: xs => cur = x ∧ x ≠ first ∧ FoldChain fold first (fold x) xs

private def foldStep (fold : Int → Int) (first r cur : Int) : LoopStep Int Int :=
  if cur = first then .stop cur else if r = cur then .ret 0 else .next (fold cur)

private def foldResult : Option (Int ⊕ Int) → Int
  | some (.inr value) => value
  | _ => -1

private theorem foldLoop_refines (fold : Int → Int) (first r : Int) (tail : List Int)
    (current : Int) (fuel : Nat) (enough : tail.length < fuel)
    (chain : FoldChain fold first current tail) :
    foldResult (runLoop fuel current (foldStep fold first r)) = (if r ∈ tail then 0 else -1) := by
  induction tail generalizing current fuel with
  | nil =>
    cases fuel with
    | zero => simp at enough
    | succ n =>
      change current = first at chain
      subst current
      simp [runLoop.eq_2, foldStep, foldResult]
  | cons x xs ih =>
    obtain ⟨hc, ne, next⟩ := chain
    subst current
    cases fuel with
    | zero => simp at enough
    | succ n =>
      by_cases h : r = x
      · simp [runLoop, foldStep, foldResult, ne, h]
      · simpa [runLoop.eq_2, foldStep, ne, h] using
          ih (fold x) n (by simpa using enough) next

/-- The FoldCase flag is set. The extracted Go loop must visit the entire
    supplied orbit, rather than degenerating to singleton comparison. -/
theorem matchRune_fold_refines (fold : Int → Int) (first r : Int) (tail : List Int)
    (small : tail.length < 0x110001) (chain : FoldChain fold first (fold first) tail) :
    Syntax.Inst.MatchRune fold ⟨7, 0, 1, [first]⟩ r = (r == first || tail.contains r) := by
  by_cases he : r = first
  · simp [he, Syntax.Inst.MatchRune, Syntax.Inst.MatchRunePos, Id.run, pure]
  · have loop := foldLoop_refines fold first r tail (fold first) 0x110001 small chain
    have hb : (r == first) = false := beq_eq_false_iff_ne.mpr he
    rw [hb, Bool.false_or]
    unfold Syntax.Inst.MatchRune Syntax.Inst.MatchRunePos
    simp only [Id.run, pure, List.length_singleton, List.getElem!_cons_zero, hb,
      show ((1 : Nat) == 0) = false by decide,
      show ((1 : Nat) == 1) = true by decide,
      show ((UInt16.ofNat (UInt32.toNat 1) &&& 1) != 0) = true by decide,
      Bool.false_eq_true, ↓reduceIte]
    have same : (fun cur : Int => if !(cur != first) then LoopStep.stop cur
      else if r == cur then LoopStep.ret (0 : Int) else .next (fold cur)) = foldStep fold first r := by
      funext cur
      by_cases h : cur = first <;> simp [foldStep, h]
    rw [same]
    generalize runLoop 0x110001 (fold first) (foldStep fold first r) = outcome at loop ⊢
    cases outcome with
    | none =>
      by_cases h : r ∈ tail <;> simp_all [foldResult]
    | some x =>
      cases x <;> by_cases h : r ∈ tail <;> simp_all [foldResult]

#print axioms foldLoop_refines
#print axioms matchRune_fold_refines

#print axioms isWordChar_refines
#print axioms isalnum_refines
#print axioms isValidCaptureName_refines
#print axioms unhex_refines
#print axioms runeAt_word
#print axioms runeAt_eof
#print axioms runeAt_neg
#print axioms runeAt_nl
#print axioms matchEmptyWidth_refines
#print axioms emptyOpContext_refines
#print axioms bitVecOfInt
#print axioms newLazyFlag_refines
#print axioms runeAt_int32
#print axioms unpackLazyFlag
#print axioms runeAt_nonneg
#print axioms lazyFlag_refines
#print axioms unicode_name_char
#print axioms digit_loop
#print axioms extract_body
#print axioms finish_refines
#print axioms body_refines
#print axioms extract_refines
#print axioms astLiteral_refines
#print axioms astAny_refines
#print axioms makePatchList_refines
#print axioms matchRunePos_literal_refines
#print axioms matchRune_literal_refines
#print axioms matchRunePos_interval_refines
#print axioms matchRune_interval_refines

end GoRegexSpec.GoExtract
