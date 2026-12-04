import Std.Data.TreeMap
import GoRegexSpec.UnicodeData

namespace GoRegexSpec

abbrev Interval := UInt32 × UInt32
abbrev CharClass := List Interval

namespace CharClass

def maxRune : UInt32 := 0x10FFFF

def runeUniverse : CharClass := [(0, maxRune)]

def scalarUniverse : CharClass := [(0, 0xD7FF), (0xE000, maxRune)]

def singleton (c : UInt32) : CharClass := [(c, c)]

def contains (c : UInt32) : CharClass → Bool
  | [] => false
  | (lo, hi) :: rest => if c < lo then false else if c ≤ hi then true else contains c rest

/-- Clip, sort and coalesce closed intervals. The Go rune universe includes surrogates;
    the matcher consumes only scalars, so no surrogate can match an input rune. -/
def normalize (ranges : CharClass) : CharClass :=
  let sorted := (ranges.filterMap fun (lo, hi) =>
    let hi := min hi maxRune
    if lo ≤ hi then some (lo, hi) else none).mergeSort (fun a b => a.1 ≤ b.1)
  (sorted.foldl (fun acc (lo, hi) => match acc with
    | (a, b) :: rest => if lo ≤ b + 1 then (a, max b hi) :: rest else (lo, hi) :: acc
    | [] => [(lo, hi)]) []).reverse

def union (a b : CharClass) : CharClass := normalize (a ++ b)

/-- The input is normalized. `maxRune + 1` marks the end of the universe. -/
def complement (rs : CharClass) : CharClass := gaps 0 rs
where
  gaps (start : UInt32) : CharClass → CharClass
    | [] => if start ≤ maxRune then [(start, maxRune)] else []
    | (lo, hi) :: rest =>
      if start < lo then (start, lo - 1) :: gaps (hi + 1) rest else gaps (hi + 1) rest

def signed (negative : Bool) (rs : CharClass) : CharClass :=
  if negative then complement rs else rs

private def decodeRanges (s : String) : CharClass :=
  (s.splitOn ",").filterMap fun word => match word.splitOn ":" with
    | [a] => a.toNat?.map fun n => (n.toUInt32, n.toUInt32)
    | [a, b] => do return ((← a.toNat?).toUInt32, (← b.toNat?).toUInt32)
    | _ => none

private def foldOrbits : List (List UInt32) :=
  UnicodeData.simpleFold.flatMap fun line => (line.splitOn ";").map fun cycle =>
    (cycle.splitOn ",").filterMap fun x => x.toNat?.map Nat.toUInt32

private def foldMap : Std.TreeMap UInt32 CharClass :=
  foldOrbits.foldl (fun m orbit =>
    let cls := normalize (orbit.map fun c => (c, c))
    orbit.foldl (fun m c => m.insert c cls) m) {}

def foldRune (r : UInt32) : CharClass := (foldMap.get? r).getD (singleton r)

def minFoldRune (r : UInt32) : UInt32 := ((foldRune r).head?).map Prod.fst |>.getD r

def closeFold (rs : CharClass) : CharClass :=
  if rs == [] || rs == runeUniverse then rs
  else normalize (foldOrbits.foldl (fun acc orbit =>
    if orbit.any (fun c => contains c rs) then
      orbit.foldl (fun acc c => (c, c) :: acc) acc
    else acc) rs)

def applyFold (foldCase : Bool) (rs : CharClass) : CharClass :=
  if foldCase then closeFold rs else rs

def asciiAlnum (c : UInt32) : Bool :=
  (0x30 ≤ c && c ≤ 0x39) || (0x41 ≤ c && c ≤ 0x5A) || (0x61 ≤ c && c ≤ 0x7A)

def asciiWord (c : UInt32) : Bool := c == 0x5F || asciiAlnum c

def digit : CharClass := [(0x30, 0x39)]

def word : CharClass := [(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)]

def perlSpace : CharClass := [(9, 10), (12, 13), (32, 32)]

def perl (c : Char) (foldCase : Bool) : Option CharClass := do
  let (negative, rs) ← match c with
    | 'd' => some (false, digit) | 'D' => some (true, digit)
    | 'w' => some (false, word) | 'W' => some (true, word)
    | 's' => some (false, perlSpace) | 'S' => some (true, perlSpace)
    | _ => none
  return signed negative (applyFold foldCase rs)

def posix (name : String) (foldCase negative : Bool) : Option CharClass := do
  let rs ← match name with
    | "alnum" => some [(0x30, 0x39), (0x41, 0x5A), (0x61, 0x7A)]
    | "alpha" => some [(0x41, 0x5A), (0x61, 0x7A)]
    | "ascii" => some [(0, 0x7F)]
    | "blank" => some [(9, 9), (32, 32)]
    | "cntrl" => some [(0, 31), (127, 127)]
    | "digit" => some digit
    | "graph" => some [(33, 126)]
    | "lower" => some [(0x61, 0x7A)]
    | "print" => some [(32, 126)]
    | "punct" => some [(33, 47), (58, 64), (91, 96), (123, 126)]
    | "space" => some [(9, 13), (32, 32)]
    | "upper" => some [(0x41, 0x5A)]
    | "word" => some word
    | "xdigit" => some [(0x30, 0x39), (0x41, 0x46), (0x61, 0x66)]
    | _ => none
  return signed negative (applyFold foldCase rs)

private def canonical (name : String) : String :=
  String.ofList (name.toList.filterMap fun c =>
    if c == '_' || c == '-' || c == ' ' then none else some c.toLower)

private def propertyMap : Std.TreeMap String (String × String) :=
  UnicodeData.properties.foldl (fun m (name, rs, fold) => m.insert name (rs, fold)) {}

private def aliasMap : Std.TreeMap String String :=
  UnicodeData.aliases.foldl (fun m (name, key) => m.insert name key) {}

private def propertyRaw (key : String) (foldCase : Bool) : Option CharClass := do
  let (rs, fold) ← propertyMap.get? ((aliasMap.get? key).getD key)
  let rs := decodeRanges rs
  return if foldCase && !fold.isEmpty then union rs (decodeRanges fold) else rs

private def unassigned : CharClass := (propertyRaw "cn" false).getD []

def unicode (name : String) (foldCase negative : Bool) : Option CharClass := do
  match canonical name with
  | "any" => return signed negative runeUniverse
  | "assigned" => return signed (!negative) unassigned
  | "ascii" => return signed negative (applyFold foldCase [(0, 127)])
  | k => return signed negative (← propertyRaw k foldCase)

private def letters : CharClass := (propertyRaw "l" false).getD []
private def decimalDigits : CharClass := (propertyRaw "nd" false).getD []

def isReplacementNameChar (c : Char) : Bool :=
  if c.val < 128 then asciiWord c.val
  else contains c.val letters || contains c.val decimalDigits

end CharClass
end GoRegexSpec
