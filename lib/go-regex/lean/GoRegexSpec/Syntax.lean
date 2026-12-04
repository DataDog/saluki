import GoRegexSpec.CharClass

namespace GoRegexSpec

inductive EmptyWidth where
  | beginText | endText | beginLine | endLine | wordBoundary | noWordBoundary
  deriving Repr, BEq, Inhabited

inductive Regexp where
  | empty
  | noMatch
  /-- Last rune first, so extending a literal run need not copy its prefix. -/
  | literal (foldCase : Bool) (revRunes : List UInt32)
  | charClass (rs : CharClass)
  | emptyWidth (kind : EmptyWidth)
  | capture (index : Nat) (name : String) (body : Regexp)
  | concat (parts : List Regexp)
  | alternate (branches : List Regexp)
  | star (body : Regexp) (lazy : Bool)
  | plus (body : Regexp) (lazy : Bool)
  | quest (body : Regexp) (lazy : Bool)
  | rep (body : Regexp) (min : Nat) (max : Option Nat) (lazy : Bool)
  deriving Repr, BEq, Inhabited

namespace Regexp

mutual
def captures : Regexp → List (Nat × String)
  | .capture i name body => (i, name) :: body.captures
  | .concat parts | .alternate parts => capturesList parts
  | .star body _ | .plus body _ | .quest body _ | .rep body _ _ _ => body.captures
  | _ => []
termination_by structural r => r

private def capturesList : List Regexp → List (Nat × String)
  | [] => []
  | r :: rs => r.captures ++ capturesList rs
termination_by structural rs => rs
end

def numSubexp (r : Regexp) : Nat := r.captures.foldl (fun n (i, _) => max n i) 0

def subexpNames (r : Regexp) : Array String :=
  let caps := r.captures
  let n := caps.foldl (fun n (i, _) => max n i) 0
  caps.foldl (fun names (i, name) => if i == 0 then names else names.set! i name)
    (Array.replicate (n + 1) "")

mutual
/-- AST height after parser normalization. A non-capturing group adds no node. -/
def calcHeight : Regexp → Nat
  | .capture _ _ body | .star body _ | .plus body _ | .quest body _ | .rep body _ _ _ =>
    body.calcHeight + 1
  | .concat parts | .alternate parts => calcHeightList parts + 1
  | _ => 1
termination_by structural r => r

private def calcHeightList : List Regexp → Nat
  | [] => 0
  | r :: rs => max r.calcHeight (calcHeightList rs)
termination_by structural rs => rs
end

mutual
/-- Go's static estimate of the instruction count, before lowering repetitions. -/
def calcSize : Regexp → Nat
  | .literal _ runes => max 1 runes.length
  | .capture _ _ body | .star body _ => body.calcSize + 2
  | .plus body _ | .quest body _ => body.calcSize + 1
  | .concat parts => max 1 (calcSizeList parts)
  | .alternate parts => max 1 (calcSizeList parts + (parts.length - 1))
  | .rep body lo none _ => if lo == 0 then body.calcSize + 2 else 1 + lo * body.calcSize
  | .rep body lo (some hi) _ => max 1 (hi * body.calcSize + (hi - lo))
  | _ => 1
termination_by structural r => r

private def calcSizeList : List Regexp → Nat
  | [] => 0
  | r :: rs => r.calcSize + calcSizeList rs
termination_by structural rs => rs
end

mutual
private def repeatValid (remaining : Nat) : Regexp → Bool
  | .rep body lo hi _ =>
    let n := max 1 (hi.getD lo)
    hi == some 0 || (n ≤ remaining && repeatValid (remaining / n) body)
  | .capture _ _ body | .star body _ | .plus body _ | .quest body _ => repeatValid remaining body
  | .concat parts | .alternate parts => repeatValidList remaining parts
  | _ => true
termination_by structural r => r

private def repeatValidList (remaining : Nat) : List Regexp → Bool
  | [] => true
  | r :: rs => repeatValid remaining r && repeatValidList remaining rs
termination_by structural rs => rs
end

/-- Bound explicit counted repetitions along each path; `{0}` does not copy its body. -/
def checkRepeatProduct (r : Regexp) (remaining : Nat := 1000) : Bool :=
  repeatValid remaining r

private def zeroCaptureInventory (caps : List (Nat × String)) : Regexp :=
  .alternate [.empty, .concat (.charClass [] :: caps.map (fun (i, name) => .capture i name .empty))]

/-- `(?:|\P{Any}<caps>)` in the AST. The unreachable branch declares the original captures. -/
def preserveZeroCaptures (r : Regexp) : Regexp :=
  zeroCaptureInventory r.captures

mutual
/-- Replace every capture-bearing exact-zero repeat, leaving dead bodies unvisited after replacement. -/
def rewriteZeroCounts : Regexp → Regexp
  | r@(.rep body 0 (some 0) _) =>
    let caps := body.captures
    if caps.isEmpty then r else zeroCaptureInventory caps
  | .rep body lo hi lazy => .rep body.rewriteZeroCounts lo hi lazy
  | .star body lazy => .star body.rewriteZeroCounts lazy
  | .plus body lazy => .plus body.rewriteZeroCounts lazy
  | .quest body lazy => .quest body.rewriteZeroCounts lazy
  | .capture i name body => .capture i name body.rewriteZeroCounts
  | .concat parts => .concat (rewriteZeroCountsList parts)
  | .alternate branches => .alternate (rewriteZeroCountsList branches)
  | r => r
termination_by structural r => r

private def rewriteZeroCountsList : List Regexp → List Regexp
  | [] => []
  | r :: rs => r.rewriteZeroCounts :: rewriteZeroCountsList rs
termination_by structural rs => rs
end

end Regexp

structure SyntaxError where
  code : String
  expr : String
  deriving Repr, BEq

def SyntaxError.message (e : SyntaxError) : String :=
  "error parsing regexp: " ++ e.code ++ ": `" ++ e.expr ++ "`"

private def failAt (code : String) (expr : List Char) : Except SyntaxError α :=
  .error ⟨code, String.ofList expr⟩

private def consumed (before after : List Char) : List Char := before.take (before.length - after.length)

private def invalidEscape (before after : List Char) : Except SyntaxError α :=
  failAt "invalid escape sequence" (consumed before after)

private def splitAtTwo (a b : Char) (input : List Char) : Option (List Char × List Char) := go input []
where
  go (xs revPre : List Char) : Option (List Char × List Char) :=
    match xs with
    | x :: rest =>
      if x == a && rest.head? == some b then some (revPre.reverse, rest.drop 1)
      else go rest (x :: revPre)
    | [] => none

private def hex (c : Char) : Option Nat :=
  if '0' ≤ c && c ≤ '9' then some (c.toNat - '0'.toNat)
  else if 'a' ≤ c && c ≤ 'f' then some (c.toNat - 'a'.toNat + 10)
  else if 'A' ≤ c && c ≤ 'F' then some (c.toNat - 'A'.toNat + 10)
  else none

private def isOctal (c : Char) : Bool := '0' ≤ c && c ≤ '7'

private def octalTail (n : Nat) (value : Nat) (xs : List Char) : UInt32 × List Char :=
  match n, xs with
  | n + 1, x :: rest => if isOctal x then octalTail n (8 * value + x.toNat - 48) rest
                        else (value.toUInt32, xs)
  | _, _ => (value.toUInt32, xs)

private def bracedHex (xs : List Char) (value : Nat) (haveDigit : Bool) :
    Except (List Char) (UInt32 × List Char) :=
  match xs with
  | '}' :: rest => if haveDigit then .ok (value.toUInt32, rest) else .error rest
  | x :: rest => match hex x with
    | none => .error rest
    | some digit =>
      let k := 16 * value + digit
      if k > CharClass.maxRune.toNat then .error rest else bracedHex rest k true
  | [] => .error []

/-- `parseEscape` after `\`, excluding assertions, quoting, and class escapes. -/
private def parseEscape (xs : List Char) : Except SyntaxError (UInt32 × List Char) := do
  let before := '\\' :: xs
  match xs with
  | [] => failAt "trailing backslash at end of expression" []
  | 'x' :: '{' :: rest =>
    match bracedHex rest 0 false with
    | .ok result => return result
    | .error tgt => invalidEscape before tgt
  | 'x' :: a :: b :: rest =>
    match hex a, hex b with
    | some x, some y => return ((16 * x + y).toUInt32, rest)
    | _, _ => invalidEscape before rest
  | 'x' :: _ => invalidEscape before []
  | c :: rest =>
    let cp := c.val
    if c == '0' || (isOctal c && rest.head?.any isOctal) then
      return octalTail 2 (c.toNat - 48) rest
    else
      match c with
      | 'a' => return (7, rest)
      | 'f' => return (12, rest)
      | 'n' => return (10, rest)
      | 'r' => return (13, rest)
      | 't' => return (9, rest)
      | 'v' => return (11, rest)
      | _ =>
        if cp < 128 && !CharClass.asciiAlnum cp then return (cp, rest)
        else invalidEscape before rest

private def takeSign (name : List Char) : Bool × List Char :=
  match name with | '^' :: rest => (true, rest) | _ => (false, name)

private def parseUnicodeClass (negative foldCase : Bool) (xs : List Char) :
    Except SyntaxError (CharClass × List Char) := do
  let before := '\\' :: (if negative then 'P' else 'p') :: xs
  let (name, rest) ← match xs with
    | '{' :: more =>
      let name := more.takeWhile (· != '}')
      match more.dropWhile (· != '}') with
      | _ :: tail => pure (name, tail)
      | [] => failAt "invalid character class range" before
    | c :: rest => pure ([c], rest)
    | [] => pure ([], [])
  let (flip, name) := takeSign name
  match CharClass.unicode (String.ofList name) foldCase (negative != flip) with
  | some cls => return (cls, rest)
  | none => failAt "invalid character class range" (consumed before rest)

private def classGroup (foldCase : Bool) (xs : List Char) :
    Except SyntaxError (Option (CharClass × List Char)) := do
  match xs with
  | '[' :: ':' :: rest =>
    match splitAtTwo ':' ']' rest with
    | none => return none
    | some (name, tail) =>
      let (negative, key) := takeSign name
      match CharClass.posix (String.ofList key) foldCase negative with
      | some cls => return some (cls, tail)
      | none => failAt "invalid character class range" (['[', ':'] ++ name ++ [':', ']'])
  | '\\' :: 'p' :: rest => return some (← parseUnicodeClass false foldCase rest)
  | '\\' :: 'P' :: rest => return some (← parseUnicodeClass true foldCase rest)
  | '\\' :: c :: rest => return (CharClass.perl c foldCase).map (·, rest)
  | _ => return none

private def classChar (whole : List Char) (xs : List Char) : Except SyntaxError (UInt32 × List Char) :=
  match xs with
  | '\\' :: rest => parseEscape rest
  | c :: rest => .ok (c.val, rest)
  | [] => failAt "missing closing ]" whole

private def parseClass (foldCase : Bool) (fuel : Nat) (tail : List Char) :
    Except SyntaxError (CharClass × List Char) :=
  let (negative, rest) := takeSign tail
  go ('[' :: tail) foldCase negative fuel true [] rest
where
  go (whole : List Char) (foldCase negative : Bool) (fuel : Nat) (first : Bool)
      (revRanges : CharClass) (xs : List Char) : Except SyntaxError (CharClass × List Char) := do
    match fuel, xs with
    | 0, _ | _, [] => failAt "missing closing ]" whole
    | fuel + 1, c :: rest =>
      if c == ']' && !first then
        return (CharClass.signed negative (CharClass.normalize revRanges), rest)
      if let some (cls, tail) ← classGroup foldCase xs then
        go whole foldCase negative fuel false (cls ++ revRanges) tail
      else
        let (lo, tail) ← classChar whole xs
        let (hi, tail) ← match tail with
          | '-' :: c :: rest => if c == ']' then pure (lo, tail) else classChar whole (c :: rest)
          | _ => pure (lo, tail)
        if hi < lo then failAt "invalid character class range" (consumed xs tail)
        else
          let cls := CharClass.applyFold foldCase [(lo, hi)]
          go whole foldCase negative fuel false (cls ++ revRanges) tail

private structure Flags where
  foldCase : Bool := false
  multiLine : Bool := false
  dotNL : Bool := false
  ungreedy : Bool := false

private def scanFlags (before : List Char) (xs : List Char) (flags : Flags)
    (negative seen : Bool) : Except SyntaxError (Flags × Bool × List Char) :=
  match xs with
  | c :: rest => match c with
    | 'i' => scanFlags before rest { flags with foldCase := !negative } negative true
    | 'm' => scanFlags before rest { flags with multiLine := !negative } negative true
    | 's' => scanFlags before rest { flags with dotNL := !negative } negative true
    | 'U' => scanFlags before rest { flags with ungreedy := !negative } negative true
    | '-' => if negative then failAt "invalid or unsupported Perl syntax" (consumed before rest)
             else scanFlags before rest flags true false
    | ':' | ')' =>
      if negative && !seen then failAt "invalid or unsupported Perl syntax" (consumed before rest)
      else .ok (flags, c == ':', rest)
    | _ => failAt "invalid or unsupported Perl syntax" (consumed before rest)
  | [] => failAt "invalid or unsupported Perl syntax" before

private def decimal (xs : List Char) : Option (Nat × List Char) := do
  let c ← xs.head?
  if !c.isDigit || (c == '0' && (xs.drop 1).head?.any Char.isDigit) then none
  else
    let ds := xs.takeWhile Char.isDigit
    -- Values greater than 1000 all produce the same repeat-size error.
    return (ds.foldl (fun n x => min 1001 (10 * n + x.toNat - 48)) 0, xs.drop ds.length)

private def countRange (xs : List Char) : Option (Nat × Option Nat × List Char) := do
  let (lo, tail) ← decimal xs
  match tail with
  | '}' :: rest => return (lo, some lo, rest)
  | ',' :: '}' :: rest => return (lo, none, rest)
  | ',' :: rest =>
    let (hi, tail) ← decimal rest
    match tail with | '}' :: rest => return (lo, some hi, rest) | _ => none
  | _ => none

private def literal (flags : Flags) (r : UInt32) : Regexp :=
  .literal flags.foldCase [if flags.foldCase then CharClass.minFoldRune r else r]

/-- The parser makes a singleton class a literal, or a two-element fold orbit a folded literal. -/
private def classAtom (rs : CharClass) : Regexp :=
  match rs with
  | [(a, b)] =>
    if a == b then .literal false [a]
    else if a + 1 == b && CharClass.foldRune a == rs then .literal true [a]
    else .charClass rs
  | [(a, b), (c, d)] =>
    if a == b && c == d && CharClass.foldRune a == rs then .literal true [a] else .charClass rs
  | _ => .charClass rs

private def classOf : Regexp → Option CharClass
  | .charClass cls => some cls
  | .literal foldCase [r] => some (if foldCase then CharClass.foldRune r else CharClass.singleton r)
  | _ => none

private def mergeAlternatives (a b : Regexp) : Option Regexp := do
  let ac ← classOf a
  let bc ← classOf b
  return if a == b then a else .charClass (CharClass.union ac bc)

private def mergeTopLiterals : List Regexp → List Regexp
  | xs@(.literal f rs :: .literal g qs :: rest) =>
    if f == g then .literal f (rs ++ qs) :: rest else xs
  | xs => xs

private def mkConcat : List Regexp → Regexp
  | [] => .empty
  | [r] => r
  | xs => .concat (xs.flatMap fun r => match r with | .concat ys => ys | _ => [r])

private def leading (r : Regexp) : Regexp :=
  match r with | .concat (a :: _) => a | _ => r

private def stripLeading (r replacement : Regexp) : Regexp :=
  match r with
  | .concat (_ :: rest) =>
    mkConcat (if replacement == .empty then rest else replacement :: rest)
  | _ => replacement

private def leadingLiteral (r : Regexp) : Option (Bool × List UInt32) :=
  match leading r with | .literal f rs => some (f, rs.reverse) | _ => none

private def commonPrefix : List UInt32 → List UInt32 → List UInt32
  | a :: as, b :: bs => if a == b then a :: commonPrefix as bs else []
  | _, _ => []

private def mergePrefixes (a b : Bool × List UInt32) : Option (Bool × List UInt32) := do
  let rs := if a.1 == b.1 then commonPrefix a.2 b.2 else []
  if rs.isEmpty then none else some (a.1, rs)

private def leadingSimple (r : Regexp) : Option Regexp :=
  let a := leading r
  if (classOf a).isSome then some a else
    match a with
    | .rep b lo (some hi) _ => if lo == hi && (classOf b).isSome then some a else none
    | _ => none

private def runs (key : Regexp → Option α) (merge : α → α → Option α)
    (xs : List Regexp) : List (Option α × List Regexp) :=
  let (current, group, done) := xs.foldl (fun (current, group, done) x =>
    let k := key x
    match current, k with
    | some a, some b => match merge a b with
      | some c => (some c, x :: group, done)
      | none => (k, [x], (current, group.reverse) :: done)
    | _, _ => (k, [x], if group.isEmpty then done else (current, group.reverse) :: done)
    ) (none, [], [])
  if group.isEmpty then done.reverse else ((current, group.reverse) :: done).reverse

private def mergeAdjacent : List Regexp → List Regexp :=
  fun xs => (xs.foldl (fun acc r => match acc with
    | a :: rest => match mergeAlternatives a r with
      | some cls => cls :: rest
      | none => if a == .empty && r == .empty then acc else r :: acc
    | [] => [r]) []).reverse

private def maxHeight : Nat := 1000
private def maxSize : Nat := 128 * 1024 * 1024 / 40
private def maxRunes : Nat := 128 * 1024 * 1024 / 4

def calcHeight := Regexp.calcHeight

def checkRepeatProduct := Regexp.checkRepeatProduct

private def nesting (whole : String) : Except SyntaxError α := .error ⟨"expression nests too deeply", whole⟩
private def tooLarge (whole : String) : Except SyntaxError α := .error ⟨"expression too large", whole⟩

/-- Factor the same side-effect-free prefixes that Go factors. Adjacent branches retain order. -/
private def factor (whole : String) (fuel : Nat) (xs : List Regexp) : Except SyntaxError Regexp := do
  match xs with
  | [] => return .noMatch
  | [r] => return r
  | _ =>
    match fuel with
    | 0 => nesting whole
    | fuel + 1 =>
      let xs := xs.flatMap fun r => match r with | .alternate rs => rs | _ => [r]
      let xs ← (runs leadingLiteral mergePrefixes xs).mapM fun (key, rs) => do
        match key, rs with
        | some (f, pre), _ :: _ :: _ =>
          let suffix ← factor whole fuel (rs.map fun r =>
            let tail := (leadingLiteral r).toList.flatMap (fun p => p.2.drop pre.length)
            stripLeading r (if tail.isEmpty then .empty else .literal f tail.reverse))
          return [.concat [.literal f pre.reverse, suffix]]
        | _, _ => return rs
      let xs ← (runs leadingSimple (fun a b => if a == b then some a else none) xs.flatten).mapM
        fun (key, rs) => do
          match key, rs with
          | some pre, _ :: _ :: _ =>
            let suffix ← factor whole fuel (rs.map (fun r => stripLeading r .empty))
            return [.concat [pre, suffix]]
          | _, _ => return rs
      match mergeAdjacent xs.flatten with
      | [] => return .noMatch
      | [r] => return r
      | rs => return .alternate rs

private structure Frame where
  flags : Flags := {}
  atoms : List Regexp := []    -- Most recent first, and still subject to a quantifier.
  branches : List Regexp := [] -- Most recent first.

private structure ParseState where
  frame : Frame := {}
  parents : List (Frame × Option (Nat × String)) := []
  ncap : Nat := 0
  runes : Nat := 0
  lastRepeat : Option (List Char) := none

private def checkLimits (whole : String) (r : Regexp) : Except SyntaxError Unit := do
  if r.calcSize > maxSize then tooLarge whole
  else if r.calcHeight > maxHeight then nesting whole

private def push (whole : String) (st : ParseState) (r : Regexp)
    (runes : Nat := 0) : Except SyntaxError ParseState := do
  let runes := st.runes + runes
  if runes > maxRunes then tooLarge whole
  checkLimits whole r
  let frame := { st.frame with atoms := r :: mergeTopLiterals st.frame.atoms }
  return { st with runes := runes, lastRepeat := none, frame := frame }

private def pushClass (whole : String) (st : ParseState) (rs : CharClass) : Except SyntaxError ParseState :=
  push whole st (classAtom rs) (2 * rs.length)

private def pushLiteral (whole : String) (st : ParseState) (c : UInt32) : Except SyntaxError ParseState :=
  push whole st (literal st.frame.flags c) 1

private def branch (whole : String) (st : ParseState) : Except SyntaxError (List Regexp) := do
  let r := mkConcat (mergeTopLiterals st.frame.atoms).reverse
  checkLimits whole r
  match st.frame.branches with
  | a :: rest => return match mergeAlternatives a r with
    | some cls => cls :: rest
    | none => r :: a :: rest
  | [] => return [r]

private def finishFrame (whole : String) (st : ParseState) : Except SyntaxError Regexp := do
  let rs ← branch whole st
  let r ← factor whole (maxHeight + 1) rs.reverse
  checkLimits whole r
  return r

private def openGroup (st : ParseState) (flags : Flags) (name : Option String) : ParseState :=
  let (ncap, cap) := match name with
    | some name => (st.ncap + 1, some (st.ncap + 1, name))
    | none => (st.ncap, none)
  { st with ncap, lastRepeat := none, frame := { flags }, parents := (st.frame, cap) :: st.parents }

private def namedGroup (before xs : List Char) (st : ParseState) :
    Except SyntaxError (ParseState × List Char) := do
  let name := xs.takeWhile (· != '>')
  match xs.dropWhile (· != '>') with
  | [] => failAt "invalid named capture" before
  | _ :: rest =>
    if name.isEmpty || !name.all (fun c => CharClass.asciiWord c.val) then
      failAt "invalid named capture" (consumed before rest)
    else return (openGroup st st.frame.flags (some (String.ofList name)), rest)

private def perlGroup (before xs : List Char) (st : ParseState) :
    Except SyntaxError (ParseState × List Char) := do
  match xs with
  | 'P' :: '<' :: tail@(_ :: _) | '<' :: tail@(_ :: _) => namedGroup before tail st
  | _ =>
    let (flags, isScope, rest) ← scanFlags before xs st.frame.flags false false
    if isScope then return (openGroup st flags none, rest)
    else return ({ st with lastRepeat := none, frame := { st.frame with flags } }, rest)

private def applyRepeat (whole : String) (st : ParseState) (before tail : List Char)
    (build : Regexp → Bool → Regexp) : Except SyntaxError (ParseState × List Char) := do
  let flip := tail.head? == some '?'
  let rest := if flip then tail.drop 1 else tail
  if let some prev := st.lastRepeat then
    failAt "invalid nested repetition operator" (consumed prev rest)
  else match st.frame.atoms with
    | [] => failAt "missing argument to repetition operator" (consumed before rest)
    | r :: rs =>
      let r := build r (st.frame.flags.ungreedy != flip)
      checkLimits whole r
      if let .rep _ lo hi _ := r then
        if (lo ≥ 2 || hi.any (· ≥ 2)) && !r.checkRepeatProduct then
          failAt "invalid repeat count" (consumed before rest)
      return ({ st with lastRepeat := some before, frame := { st.frame with atoms := r :: rs } }, rest)

private def atom (whole : String) (st : ParseState) (fuel : Nat) (c : Char) (tail : List Char) :
    Except SyntaxError (ParseState × List Char) := do
  let before := c :: tail
  match c, tail with
  | '(', '?' :: more => perlGroup before more st
  | '(', _ => return (openGroup st st.frame.flags (some ""), tail)
  | ')', _ =>
    let r ← finishFrame whole st
    match st.parents with
    | [] => .error ⟨"unexpected )", whole⟩
    | (frame, cap) :: parents =>
      let st := { st with frame, parents }
      let st ← match cap with
        | some (i, name) => push whole st (.capture i name r)
        | none => match r with
          | .charClass rs => pushClass whole st rs
          | .literal _ rs => push whole st r rs.length
          | _ => push whole st r
      return (st, tail)
  | '|', _ =>
    let branches ← branch whole st
    return ({ st with lastRepeat := none, frame := { st.frame with atoms := [], branches } }, tail)
  | '^', _ => return (← push whole st (.emptyWidth (if st.frame.flags.multiLine then .beginLine else .beginText)), tail)
  | '$', _ => return (← push whole st (.emptyWidth (if st.frame.flags.multiLine then .endLine else .endText)), tail)
  | '.', _ =>
    let rs := if st.frame.flags.dotNL then CharClass.runeUniverse else [(0, 9), (11, CharClass.maxRune)]
    return (← push whole st (.charClass rs), tail)
  | '[', _ =>
    let (rs, rest) ← parseClass st.frame.flags.foldCase fuel tail
    return (← pushClass whole st rs, rest)
  | '*', _ => applyRepeat whole st before tail Regexp.star
  | '+', _ => applyRepeat whole st before tail Regexp.plus
  | '?', _ => applyRepeat whole st before tail Regexp.quest
  | '{', _ =>
    match countRange tail with
    | none => return (← pushLiteral whole st c.val, tail)
    | some (lo, hi, rest) =>
      if lo > 1000 || hi.any (fun n => n > 1000 || n < lo) then
        failAt "invalid repeat count" (consumed before rest)
      else applyRepeat whole st before rest (fun r lazy => .rep r lo hi lazy)
  | '\\', 'Q' :: more =>
    let (quoted, rest) := (splitAtTwo '\\' 'E' more).getD (more, [])
    let st ← quoted.foldlM (fun s x => pushLiteral whole s x.val) st
    return ({ st with lastRepeat := none }, rest)
  | '\\', 'A' :: more => return (← push whole st (.emptyWidth .beginText), more)
  | '\\', 'z' :: more => return (← push whole st (.emptyWidth .endText), more)
  | '\\', 'b' :: more => return (← push whole st (.emptyWidth .wordBoundary), more)
  | '\\', 'B' :: more => return (← push whole st (.emptyWidth .noWordBoundary), more)
  | '\\', _ =>
    if let some (rs, rest) ← classGroup st.frame.flags.foldCase before then
      return (← pushClass whole st rs, rest)
    else
      let (r, rest) ← parseEscape tail
      return (← pushLiteral whole st r, rest)
  | _, _ => return (← pushLiteral whole st c.val, tail)

private def parseLoop (whole : String) (fuel : Nat) (xs : List Char) (st : ParseState) :
    Except SyntaxError Regexp := do
  match xs, fuel with
  | [], _ =>
    let r ← finishFrame whole st
    if st.parents.isEmpty then return r else .error ⟨"missing closing )", whole⟩
  | _ :: _, 0 => .error ⟨"regexp/syntax: internal error", whole⟩
  | c :: rest, fuel + 1 =>
    let (st, xs) ← atom whole st fuel c rest
    parseLoop whole fuel xs st

def parsePerl (pattern : String) : Except SyntaxError Regexp :=
  let xs := pattern.toList
  parseLoop pattern (xs.length + 1) xs {}

end GoRegexSpec
