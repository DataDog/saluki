import GoRegexSpec.Proofs.PikeVMProofs
import GoRegexSpec.Expand

namespace GoRegexSpec.Proofs

-- Use the frozen definitions and invariants without changing their exports.
open Lean Elab Command in
local elab "open_frozen" mod:ident ns:ident : command => do
  let hidden := Name.num (`_private.GoRegexSpec ++ mod.getId) 0 ++ ns.getId
  modifyScope fun scope => { scope with openDecls := .simple hidden [] :: scope.openDecls }

section Pike

open_frozen PikeVM GoRegexSpec
open_frozen Proofs.PikeVMProofs GoRegexSpec.Proofs

/-- The actual PikeVM search succeeds within the byte-length-indexed step bound. -/
theorem pikeSearch_steps_input_bounded (r : Regexp) (input : String) (start : Nat) :
    (∃ answer, (pikeSearch (compile r) input start).result = .ok answer) ∧
      (pikeSearch (compile r) input start).steps ≤ 4 * (compile r).size * (input.utf8ByteSize + 1) :=
  pikevm_bounded_steps r input start

/-- Live entries in the two actual decoded-input scratch arrays (runes and byte offsets).
    This counts logical entries, not allocator capacity or native Rust scratch bytes. -/
def decodedScratchEntries (text : String) : Nat :=
  (Input.runes (decodeInput text)).size + (Input.offsets (decodeInput text)).size

theorem decodedScratch_input_bounded (text : String) :
    decodedScratchEntries text ≤ 2 * text.utf8ByteSize + 1 := by
  have h := (decodeFold text.toList [] #[] rfl (by simp)).2.1
  simp only [List.nil_append] at h
  have offsets : (Input.offsets (decodeInput text)).size = text.length + 1 := by
    change ((text.toList.foldl decodeStep (#[], #[], 0)).2.1.push
      (text.toList.foldl decodeStep (#[], #[], 0)).2.2).size = text.length + 1
    change (text.toList.foldl decodeStep (#[], #[], 0)).2.1.size = text.toList.length at h
    rw [Array.size_push, h, String.length_toList]
  have runes : (Input.runes (decodeInput text)).size = text.length := by
    rw [(decode_correct text).1, List.size_toArray, String.length_toList]
  unfold decodedScratchEntries
  rw [offsets, runes]
  have := length_le_bytes text
  omega

#guard decodedScratchEntries "é" == 3

private theorem offset_strict (text : String) {lo hi : Nat} (hlt : lo < hi) (hhi : hi ≤ text.length) :
    offset text lo < offset text hi := by
  have hidx : lo < text.toList.length := by rw [String.length_toList]; omega
  have hs : offset text lo < offset text (lo + 1) := by
    change byteCount (text.toList.take lo) < byteCount (text.toList.take (lo + 1))
    rw [List.take_succ_eq_append_getElem hidx, byteCount_append, byteCount_singleton]
    have := Char.utf8Size_pos text.toList[lo]
    omega
  exact Nat.lt_of_lt_of_le hs (offset_mono text (by omega))

private theorem search_endRune_ge (r : Regexp) (input : String) (pos : Nat) (m : Match)
    (hpos : pos ≤ input.length) (hm : (pikeSearch (compile r) input pos).result = .ok (some m)) :
    pos ≤ m.endRune := by
  obtain ⟨hspan, _, _, hend, hstart, _⟩ := pikevm_captures_well_formed r input pos m hpos hm
  change m.endByte = offset input m.endRune at hend
  change offset input pos ≤ m.startByte at hstart
  by_cases hlt : m.endRune < pos
  · have := offset_strict input hlt hpos
    omega
  · omega

private theorem decoded_size (text : String) : (Input.runes (decodeInput text)).size = text.length := by
  rw [(decode_correct text).1, List.size_toArray, String.length_toList]

-- Each search consumes a unit of fuel. Even when a match is suppressed, the
-- next cursor strictly advances, so fuel covers all remaining rune boundaries.
private theorem findAll_loop_bounded (r : Regexp) (text : String) (fuel pos : Nat)
    (prevEnd remaining : Option Nat) (rows : Array (Array Int)) (hfuel : text.length + 1 - pos ≤ fuel) :
    ∃ result, findAll (compile r) (decodeInput text) fuel pos prevEnd remaining rows = .ok result ∧
      result.size ≤ rows.size + fuel := by
  induction fuel generalizing pos prevEnd remaining rows with
  | zero =>
    rw [findAll.eq_1, decoded_size]
    have hend : text.length < pos := by omega
    exact ⟨rows, by simp [hend]; rfl, by simp⟩
  | succ fuel ih =>
    rw [findAll.eq_2, decoded_size]
    split
    · exact ⟨rows, rfl, by omega⟩
    · rename_i hcont
      have hpos : pos ≤ text.length := by
        by_cases hend : text.length < pos
        · simp [hend] at hcont
        · omega
      obtain ⟨answer, hans⟩ := (pikevm_bounded_steps r text pos).1
      change (searchFrom (compile r) (decodeInput text) pos).result = .ok answer at hans
      rw [hans]
      cases answer with
      | none => exact ⟨rows, rfl, by omega⟩
      | some m =>
        have hend := search_endRune_ge r text pos m hpos hans
        let emptyHere := m.endRune == pos
        let accept := !(emptyHere && prevEnd == some m.startByte)
        let next := if emptyHere then pos + 1 else m.endRune
        let remaining' := if accept then remaining.map (· - 1) else remaining
        let rows' := if accept then rows.push m.slots else rows
        have hnext : pos < next := by
          by_cases heq : m.endRune = pos <;> simp [next, emptyHere, heq] <;> omega
        have hrows : rows'.size ≤ rows.size + 1 := by
          dsimp only [rows']
          split <;> simp
        obtain ⟨result, hresult, hsize⟩ := ih next (some m.endByte) remaining' rows' (by omega)
        exact ⟨result, hresult, by omega⟩

/-- The engine returns successfully with at most one result per rune boundary,
    including EOF. This also covers any nonnegative result limit. -/
theorem findAllSubmatchIndex_bounded (r : Regexp) (input : String) (count : Int := -1) :
    ∃ rows, findAllSubmatchIndex (compile r) input count = .ok rows ∧ rows.size ≤ input.length + 1 := by
  rw [findAllSubmatchIndex, decoded_size]
  simpa only [Array.size_empty, Nat.zero_add] using
    findAll_loop_bounded r input (input.length + 1) 0 none
      (if count < 0 then none else some count.toNat) #[] (by simp)

-- Reach EOF with an empty match; this attains the bound on multibyte text.
example : findAllSubmatchIndex (compile .empty) "é" = .ok #[#[0, 0], #[2, 2]] := rfl

-- The loop has enough fuel even after it suppresses the empty match at byte 1.
example : findAllSubmatchIndex (compile (.quest (.literal false [97]) false)) "aé" =
    .ok #[#[0, 1], #[3, 3]] := rfl

end Pike

/-- List projection of successful FindAll rows. Errors contribute no rows; on a
    compiled program `findAllSubmatchIndex_bounded` rules out this case. -/
def findAll (p : Program) (input : String) : List (Array Int) :=
  match findAllSubmatchIndex p input with
  | .ok rows => rows.toList
  | .error _ => []

theorem findAll_match_count_bounded (r : Regexp) (input : String) :
    (findAll (compile r) input).length ≤ input.length + 1 := by
  obtain ⟨rows, hr, hsize⟩ := findAllSubmatchIndex_bounded r input
  simpa [findAll, hr] using hsize

section Expansion

open_frozen Expand GoRegexSpec

private theorem extractChars_tail_length_le (cs : List Char) {ref : GroupRef} {tail : List Char}
    (h : extractChars cs = some (ref, tail)) : tail.length ≤ cs.length := by
  unfold extractChars at h
  split at h
  rename_i braced rest hrest
  have hlen : rest.length ≤ cs.length := by
    split at hrest
    · cases hrest
      simp
    · cases hrest
      exact Nat.le_refl _
  dsimp only at h
  split at h
  · contradiction
  split at h
  · split at h
    · rename_i suffix hsuffix
      have ht : suffix = tail := congrArg Prod.snd (Option.some.inj h)
      subst tail
      have hs := congrArg List.length hsuffix
      simp only [List.length_drop, List.length_cons] at hs
      omega
    · contradiction
  · have ht : rest.drop (rest.takeWhile CharClass.isReplacementNameChar).length = tail :=
      congrArg Prod.snd (Option.some.inj h)
    rw [← ht, List.length_drop]
    omega

private theorem pieces_length_le (fuel : Nat) (cs : List Char) : (pieces fuel cs).length ≤ cs.length := by
  induction fuel, cs using pieces.induct with
  | case1 n rest ih => rw [pieces.eq_1]; simp only [List.length_cons]; omega
  | case2 n rest hprefix ref tail hextract ih =>
    rw [pieces.eq_2 _ _ hprefix, hextract]
    simp only [List.length_cons]
    have := extractChars_tail_length_le rest hextract
    omega
  | case3 n rest hprefix hextract ih =>
    rw [pieces.eq_2 _ _ hprefix, hextract]
    exact Nat.succ_le_succ ih
  | case4 n c rest hprefix hc ih =>
    rw [pieces.eq_3 _ _ _ hprefix hc]
    exact Nat.succ_le_succ ih
  | case5 n cs hpair hdollar hcons =>
    simp only [pieces.eq_4 _ _ hpair hdollar hcons, List.length_map, Nat.le_refl]

/-- The replacement scanner emits at most one piece per input character. -/
theorem expandPieces_length_le (template : String) : (expandPieces template).length ≤ template.length := by
  simpa only [expandPieces, String.length_toList] using pieces_length_le template.toList.length template.toList

example : extractChars "{1}!".toList = some (.index 1, ['!']) ∧
    expandPieces "$$${1}!" = [.text '$', .lookup (.index 1), .text '!'] := ⟨rfl, rfl⟩

end Expansion

#print axioms pikeSearch_steps_input_bounded
#print axioms decodedScratch_input_bounded
#print axioms findAllSubmatchIndex_bounded
#print axioms findAll_match_count_bounded
#print axioms expandPieces_length_le

end GoRegexSpec.Proofs
