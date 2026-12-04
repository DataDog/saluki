import GoRegexSpec.CharClass

namespace GoRegexSpec

def maxGroupIndexPrefix : Nat := 100_000_000

inductive GroupRef where
  | index (group : Nat)
  | name (group : String)
  deriving Repr, BEq, DecidableEq

private def numericName (cs : List Char) : Option Nat := do
  if cs.head? == some '0' && cs.length > 1 then none else
    cs.foldlM (fun n c =>
      if n < maxGroupIndexPrefix && c.isDigit then some (n * 10 + c.toNat - 48) else none) 0

private def extractChars (cs : List Char) : Option (GroupRef × List Char) := do
  let (braced, cs) := match cs with | '{' :: tail => (true, tail) | _ => (false, cs)
  let name := cs.takeWhile CharClass.isReplacementNameChar
  if name.isEmpty then none else
    let tail := cs.drop name.length
    let rest ← if braced then
      match tail with | '}' :: rest => some rest | _ => none
    else some tail
    let ref := match numericName name with
      | some n => GroupRef.index n
      | none => GroupRef.name (String.ofList name)
    return (ref, rest)

/-- Read the maximal Go replacement name after `$`. The suffix is not part of the name. -/
def extract (s : String) : Option (GroupRef × String) :=
  (extractChars s.toList).map fun (ref, rest) => (ref, String.ofList rest)

inductive ExpandPiece where
  | text (c : Char)
  | lookup (ref : GroupRef)
  deriving Repr, BEq, DecidableEq

private def pieces : Nat → List Char → List ExpandPiece
  | n + 2, '$' :: '$' :: rest => .text '$' :: pieces n rest
  | n + 1, '$' :: rest =>
    match extractChars rest with
    | some (ref, tail) => .lookup ref :: pieces n tail
    | none => .text '$' :: pieces n rest
  | n + 1, c :: rest => .text c :: pieces n rest
  | _, cs => cs.map .text

/-- This token stream is also the lookup trace: only `.lookup` can query captures. -/
def expandPieces (template : String) : List ExpandPiece :=
  let cs := template.toList
  pieces cs.length cs

private def byteSlice (src : ByteArray) (start stop : Nat) : String :=
  (String.fromUTF8? (src.extract start stop)).getD ""

private def captureText (src : ByteArray) (slots : Array Int) (i : Nat) : Option String := do
  let start ← slots[2*i]?
  let stop ← slots[2*i + 1]?
  if start < 0 || stop < start || stop.toNat > src.size then none
  else some (byteSlice src start.toNat stop.toNat)

private def lookupName (src : ByteArray) (slots : Array Int) (name : String) :
    Nat → List String → Option String
  | _, [] => none
  | i, n :: rest =>
    if n == name then (captureText src slots i).orElse (fun _ => lookupName src slots name (i+1) rest)
    else lookupName src slots name (i+1) rest

private def lookup (src : ByteArray) (names : List String) (slots : Array Int) : GroupRef → String
  | .index i => (captureText src slots i).getD ""
  | .name name => (lookupName src slots name 0 names).getD ""

private def appendPieces (tokens : List ExpandPiece) (resolve : GroupRef → String) (out : String) : String :=
  tokens.foldl (fun out piece => match piece with
    | .text c => out.push c
    | .lookup ref => out ++ resolve ref) out

def expand (template input : String) (names : Array String) (slots : Array Int) : String :=
  appendPieces (expandPieces template) (lookup input.toUTF8 names.toList slots) ""

/-- Rows are the accepted, ordered FindAll results. Unmatched text stays byte-for-byte intact. -/
def replaceSubmatches (template input : String) (names : Array String)
    (rows : Array (Array Int)) : String :=
  let src := input.toUTF8
  let names := names.toList
  let tokens := expandPieces template
  let (out, last) := rows.foldl (fun (out, last) slots =>
    let start := slots[0]!.toNat
    let stop := slots[1]!.toNat
    let out := out ++ byteSlice src last start
    (appendPieces tokens (lookup src names slots) out, stop)) ("", 0)
  out ++ byteSlice src last src.size

end GoRegexSpec
