import GoRegexSpec.PikeVM
import GoRegexSpec.Expand

namespace GoRegexSpec.Witnesses

-- Concrete execution checks use the same evaluator as #eval, not challenge axioms.
private def run (pattern input template : String) :
    Option (Nat × Array String × Array (Array Int) × String) := do
  let r ← (parsePerl pattern).toOption
  let p := compile r
  let rows ← (findAllSubmatchIndex p input).toOption
  return (p.numSubexp, p.subexpNames, rows, replaceSubmatches template input p.subexpNames rows)

private def targetWitness : Bool :=
  match parsePerl "(?P<x>a*)|b" with
  | .error _ => false
  | .ok r =>
    let p := compile r
    p.entry < p.size && p.code.any (fun i => i.targets.length == 2) &&
      p.code.any (fun | .save .. => true | _ => false) &&
      p.code.all (fun i => i.targets.all (fun pc => pc < p.size) &&
        (match i with | .save slot _ => slot < 2 * p.subexpNames.size | _ => true))

theorem compile_valid_targets_witness : targetWitness = true := by decide +native

private def searchWitness : Bool :=
  match parsePerl "(?P<x>é)+" with
  | .error _ => false
  | .ok r =>
    let p := compile r
    let input := "ééaéé!"
    let start := 2
    let offset (k : Nat) := (String.ofList (input.toList.take k)).utf8ByteSize
    let report := pikeSearch p input start
    match report.result with
    | .ok (some m) =>
      p.size < report.steps && report.steps ≤ 4 * p.size * (input.utf8ByteSize + 1) &&
      start ≤ input.length && offset start == 4 && offset start ≤ m.startByte &&
      m.endRune == 5 && m.endRune ≤ input.length && m.endByte == offset m.endRune &&
      m.startByte == offset 3 && m.captureSpan 0 == some (5, 9) &&
      m.slots == #[5, 9, 7, 9] && m.captureSpan 1 == some (offset 4, offset 5)
    | _ => false

theorem pikevm_steps_and_captures_witness : searchWitness = true := by decide +native

theorem ungreedy_plus :
    (run "(?U)a+" "baaa" "<$0>" ==
      some (0, #[""], #[#[1, 2], #[2, 3], #[3, 4]], "b<a><a><a>")) = true := by decide +native

theorem duplicate_name_first_participating :
    (run "(?P<x>a)|(?P<x>b)" "ab" "${x}:$$1:$01" ==
      some (2, #["", "x", "x"], #[#[0, 1, 0, 1, -1, -1], #[1, 2, -1, -1, 1, 2]],
        "a:$1:b:$1:")) = true := by decide +native

private def zeroCountWitness : Bool :=
  let body := Regexp.capture 1 "" (.literal false [97])
  let a := compile (.rep body 0 (some 0) false)
  let b := compile body.preserveZeroCaptures
  let input := "éa"
  let expected := #[#[0, 0, -1, -1], #[2, 2, -1, -1], #[3, 3, -1, -1]]
  a.numSubexp == 1 && b.numSubexp == 1 && a.subexpNames == #["", ""] &&
    b.subexpNames == #["", ""] &&
    (findAllSubmatchIndex a input).toOption == some expected &&
    (findAllSubmatchIndex b input).toOption == some expected &&
    run "(a){0}" input "<$1>" == some (1, #["", ""], expected, "<>é<>a<>")

theorem zero_count_rewrite_witness : zeroCountWitness = true := by decide +native

private def contextualZeroCountWitness : Bool :=
  match parsePerl "(a)(?P<z>b){0}(c)" with
  | .error _ => false
  | .ok r =>
    let changed := r.rewriteZeroCounts
    let p := compile r
    let q := compile changed
    let expected : Match := ⟨2, 4, 3, #[2, 4, 2, 3, -1, -1, 3, 4]⟩
    changed != r && p.numSubexp == 3 && q.numSubexp == 3 &&
      p.subexpNames == #["", "", "z", ""] && q.subexpNames == p.subexpNames &&
      (pikeSearch p "éac").result.toOption == some (some expected) &&
      (pikeSearch q "éac").result.toOption == some (some expected)

theorem contextual_zero_count_rewrite_witness : contextualZeroCountWitness = true := by decide +native

theorem word_boundary_is_ascii :
    (run "\\b" "éa K_ 😀b" "|" == some
      (0, #[""], #[#[2, 2], #[3, 3], #[7, 7], #[8, 8], #[13, 13], #[14, 14]],
        "é|a| K|_| 😀|b|")) = true := by decide +native

theorem find_all_skips_empty_match_at_previous_end :
    (run "a*" "aaé" "X" == some (0, #[""], #[#[0, 2], #[4, 4]], "XéX")) = true := by decide +native

theorem expand_no_dollar_witness : '$' ∉ "café".toList ∧
    (expand "café" "abc" #["", "x"] #[0, 3, 1, 2] == "café") = true := by decide +native

theorem expand_double_dollar_witness :
    expandPieces "$$1" = [.text '$', .text '1'] ∧
    (expand "$$1" "abc" #["", "x"] #[0, 3, 1, 2] == "$1") = true := by decide +native

theorem expand_interior_double_dollar_witness : 'x' ≠ '$' ∧
    expandPieces "x$$1" = [.text 'x', .text '$', .text '1'] ∧
    (expand "x$$1" "abc" #["", "x"] #[0, 3, 1, 2] == "x$1") = true := by decide +native

theorem zero_prefixed_name_and_index_limit :
    (run "(?P<01>x)" "x" "$01${01}-$1-$$1" == some (1, #["", "01"], #[#[0, 1, 0, 1]], "xx-x-$1")) = true ∧
    extract "999999999!" = some (.index 999999999, "!") ∧
    extract "1000000000!" = some (.name "1000000000", "!") := by decide +native

private def height (pattern : String) : Option Nat :=
  (parsePerl pattern).toOption.map calcHeight

theorem normalized_height_witness :
    height "(?:(?:abcd))" = some 1 ∧ height "a|b|c" = some 1 ∧ height "(a|b|c)" = some 2 := by decide +native

theorem subexpression_repeat_limit_witness :
    ((parsePerl "((a{1000}){0,}){2}").toOption.isNone &&
      (parsePerl "((a{1000}){0}){2}").toOption.isSome) = true := by decide +native

-- Unicode data extraction is checked on both case-fold orbits and a script.
#guard run "(?i)[ks]|\\p{Greek}" "Kſαx" "[$0]" ==
  some (0, #[""], #[#[0, 3], #[3, 5], #[5, 7]], "[K][ſ][α]x")

end GoRegexSpec.Witnesses
