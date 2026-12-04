import GoRegexSpec.Syntax

namespace GoRegexSpec

inductive Inst where
  | fail
  | charClass (rs : CharClass) (next : Nat)
  | emptyWidth (kind : EmptyWidth) (next : Nat)
  | split (preferred fallback : Nat)
  | save (slot next : Nat)
  | accept
  deriving Repr, BEq, Inhabited

def Inst.targets : Inst → List Nat
  | .charClass _ pc | .emptyWidth _ pc | .save _ pc => [pc]
  | .split a b => [a, b]
  | .fail | .accept => []

structure Program where
  code : Array Inst
  entry : Nat
  subexpNames : Array String
  deriving Repr, BEq, Inhabited

def Program.size (p : Program) : Nat := p.code.size

def Program.numSubexp (p : Program) : Nat := p.subexpNames.size - 1

private inductive Core where
  | empty | fail
  | literal (foldCase : Bool) (revRunes : List UInt32)
  | charClass (rs : CharClass)
  | emptyWidth (kind : EmptyWidth)
  | capture (index : Nat) (body : Core)
  | concat (parts : List Core)
  | alternate (branches : List Core)
  | star (body : Core) (lazy : Bool)
  | plus (body : Core) (lazy : Bool)
  | quest (body : Core) (lazy : Bool)

private inductive Unary where
  | star | plus | quest

private def unary (op : Unary) (lazy : Bool) (body : Core) : Core :=
  match op, body with
  | _, .empty => .empty
  | .star, .star r l => if lazy == l then body else .star (.star r l) lazy
  | .plus, .plus r l => if lazy == l then body else .plus (.plus r l) lazy
  | .quest, .quest r l => if lazy == l then body else .quest (.quest r l) lazy
  | .star, _ => .star body lazy
  | .plus, _ => .plus body lazy
  | .quest, _ => .quest body lazy

private def lowerRepeat (body : Core) (lo : Nat) (hi : Option Nat) (lazy : Bool) : Core :=
  match hi with
  | none =>
    match lo with
    | 0 => unary .star lazy body
    | 1 => unary .plus lazy body
    | n + 1 => .concat (List.replicate n body ++ [unary .plus lazy body])
  | some n =>
    if n < lo then .fail
    else if n == 0 then .empty
    else if n == 1 && lo == 1 then body
    else
      let copies := List.replicate lo body
      if n == lo then .concat copies
      else
        let opts := (n - lo - 1).repeat (fun rest => unary .quest lazy (.concat [body, rest]))
          (unary .quest lazy body)
        if lo == 0 then opts else .concat (copies ++ [opts])

mutual
private def lower : Regexp → Core
  | .empty => .empty
  | .noMatch => .fail
  | .literal foldCase rs => .literal foldCase rs
  | .charClass rs => .charClass (CharClass.normalize rs)
  | .emptyWidth kind => .emptyWidth kind
  | .capture i _ body => .capture i (lower body)
  | .concat parts => .concat (lowerList parts)
  | .alternate parts => .alternate (lowerList parts)
  | .star body lazy => unary .star lazy (lower body)
  | .plus body lazy => unary .plus lazy (lower body)
  | .quest body lazy => unary .quest lazy (lower body)
  | .rep _ 0 (some 0) _ => .empty
  | .rep body lo hi lazy => lowerRepeat (lower body) lo hi lazy
termination_by structural r => r

private def lowerList : List Regexp → List Core
  | [] => []
  | r :: rs => lower r :: lowerList rs
termination_by structural rs => rs
end

mutual
private def nullable : Core → Bool
  | .empty | .emptyWidth _ | .quest .. | .star .. => true
  | .capture _ body | .plus body _ => nullable body
  | .concat parts => nullableAll parts
  | .alternate parts => nullableAny parts
  | .literal _ rs => rs.isEmpty
  | .charClass _ | .fail => false
termination_by structural r => r

private def nullableAll : List Core → Bool
  | [] => true
  | r :: rs => nullable r && nullableAll rs
termination_by structural rs => rs

private def nullableAny : List Core → Bool
  | [] => false
  | r :: rs => nullable r || nullableAny rs
termination_by structural rs => rs
end

private abbrev CodeM := StateM (Array Inst)

private def emit (inst : Inst) : CodeM Nat := fun code => (code.size, code.push inst)

private def choice (lazy : Bool) (body next : Nat) : Inst :=
  if lazy then .split next body else .split body next

private def patch (pc : Nat) (inst : Inst) : CodeM Unit :=
  modify fun code => code.set! pc inst

mutual
private def compileCore (next : Nat) : Core → CodeM Nat
  | .empty => pure next
  | .fail => pure 0
  | .literal f rs => rs.foldlM (fun pc r =>
      emit (.charClass (if f then CharClass.foldRune r else CharClass.singleton r) pc)) next
  | .charClass rs => emit (.charClass rs next)
  | .emptyWidth kind => emit (.emptyWidth kind next)
  | .capture i body => do
    let close ← emit (.save (2*i + 1) next)
    let body ← compileCore close body
    emit (.save (2*i) body)
  | .concat parts => compileConcat next parts
  | .alternate parts => compileAlt next parts
  | .quest body lazy => do
    let entry ← compileCore next body
    emit (choice lazy entry next)
  | .star body lazy => do
    let loop ← emit .fail
    let entry ← compileCore loop body
    patch loop (choice lazy entry next)
    -- A nullable star needs (body+)? to give the first empty iteration priority.
    if nullable body then emit (choice lazy entry next) else pure loop
  | .plus body lazy => do
    let loop ← emit .fail
    let entry ← compileCore loop body
    patch loop (choice lazy entry next)
    pure entry
termination_by structural r => r

private def compileConcat (next : Nat) : List Core → CodeM Nat
  | [] => pure next
  | r :: rs => do
    let tail ← compileConcat next rs
    compileCore tail r
termination_by structural rs => rs

private def compileAlt (next : Nat) : List Core → CodeM Nat
  | [] => pure 0
  | [r] => compileCore next r
  | r :: rs => do
    let a ← compileCore next r
    let b ← compileAlt next rs
    emit (.split a b)
termination_by structural rs => rs
end

def compile (r : Regexp) : Program :=
  let (entry, code) := (compileCore 1 (lower r)).run #[.fail, .accept]
  ⟨code, entry, r.subexpNames⟩

structure Match where
  startByte : Nat
  endByte : Nat
  endRune : Nat
  slots : Array Int
  deriving Repr, BEq, Inhabited

/-- Go uses -1 for both endpoints of a nonparticipating capture. -/
def Match.captureSpan (m : Match) (i : Nat) : Option (Nat × Nat) := do
  let a ← m.slots[2*i]?
  let b ← m.slots[2*i + 1]?
  if a < 0 || b < 0 then none else some (a.toNat, b.toNat)

inductive VmError where
  | budgetExceeded
  | invalidProgram
  deriving Repr, BEq, DecidableEq

structure SearchReport where
  result : Except VmError (Option Match)
  steps : Nat
  deriving Repr

private structure Input where
  runes : Array Char
  offsets : Array Nat  -- Includes the end of text.

private def decodeInput (s : String) : Input :=
  let (rs, offsets, stop) := s.toList.foldl (fun (rs, offsets, pos) c =>
    (rs.push c, offsets.push pos, pos + c.utf8Size)) (#[], #[], 0)
  ⟨rs, offsets.push stop⟩

private structure Cursor where
  prevRune : Option Char
  nextRune : Option Char
  runeIndex : Nat
  byteIndex : Nat

private def Input.cursor (input : Input) (pos : Nat) : Cursor :=
  let prev := if pos == 0 then none else input.runes[pos-1]?
  ⟨prev, input.runes[pos]?, pos, input.offsets[pos]!⟩

private def assertion (kind : EmptyWidth) (p : Cursor) : Bool :=
  let prevWord := p.prevRune.any fun c => CharClass.asciiWord c.val
  let nextWord := p.nextRune.any fun c => CharClass.asciiWord c.val
  match kind with
  | .beginText => p.prevRune.isNone
  | .endText => p.nextRune.isNone
  | .beginLine => p.prevRune.isNone || p.prevRune == some '\n'
  | .endLine => p.nextRune.isNone || p.nextRune == some '\n'
  | .wordBoundary => prevWord != nextWord
  | .noWordBoundary => prevWord == nextWord

private structure Thread where
  pc : Nat
  startByte : Nat
  slots : Array Int

private structure PositionReport where
  result : Except VmError (Option Match × List Thread)
  steps : Nat

/-- Drain priority-ordered seeds at one rune boundary. The first visit to each instruction
    wins; an accept drops lower-priority paths but preserves earlier consuming paths. -/
private def advance (p : Program) (here : Cursor) (fuel : Nat) (pending : List Thread)
    (seen : Array Bool) (revNext : List Thread) (steps : Nat) : PositionReport :=
  match fuel, pending with
  | _, [] => ⟨.ok (none, revNext.reverse), steps⟩
  | 0, _ :: _ => ⟨.error .budgetExceeded, steps⟩
  | fuel + 1, t :: pending =>
    let steps := steps + 1
    if seen[t.pc]? == some true then advance p here fuel pending seen revNext steps
    else
      let seen := seen.set! t.pc true
      match p.code[t.pc]? with
      | none => ⟨.error .invalidProgram, steps⟩
      | some .fail => advance p here fuel pending seen revNext steps
      | some .accept =>
        let slots := (t.slots.set! 0 (Int.ofNat t.startByte)).set! 1 (Int.ofNat here.byteIndex)
        let m : Match := ⟨t.startByte, here.byteIndex, here.runeIndex, slots⟩
        ⟨.ok (some m, revNext.reverse), steps⟩
      | some (.split a b) =>
        advance p here fuel ({ t with pc := a } :: { t with pc := b } :: pending) seen revNext steps
      | some (.save slot pc) =>
        let slots := t.slots.set! slot (Int.ofNat here.byteIndex)
        advance p here fuel ({ t with pc := pc, slots := slots } :: pending) seen revNext steps
      | some (.emptyWidth kind pc) =>
        let pending := if assertion kind here then { t with pc := pc } :: pending else pending
        advance p here fuel pending seen revNext steps
      | some (.charClass rs pc) =>
        let revNext := if here.nextRune.any (fun c => CharClass.contains c.val rs) then
          { t with pc := pc } :: revNext else revNext
        advance p here fuel pending seen revNext steps

/-- At most `P + 1` seeds enter a boundary, and each of the `P` distinct
    instructions enqueues at most two additional local paths. -/
def positionBudget (p : Program) : Nat := 3 * p.size + 1

private def search (p : Program) (input : Input) (blank : Array Int) (positions pos : Nat)
    (seeds : List Thread) (best : Option Match) (steps : Nat) : SearchReport :=
  match positions with
  | 0 => ⟨.ok best, steps⟩
  | n + 1 =>
    if best.isSome && seeds.isEmpty then ⟨.ok best, steps⟩ else
      let here := input.cursor pos
      let seeds := if best.isSome then seeds else seeds ++ [⟨p.entry, here.byteIndex, blank⟩]
      let tick := advance p here (positionBudget p) seeds (Array.replicate p.size false) [] steps
      match tick.result with
      | .error err => ⟨.error err, tick.steps⟩
      | .ok (m, next) => search p input blank n (pos+1) next (m.or best) tick.steps

private def searchFrom (p : Program) (input : Input) (start : Nat) : SearchReport :=
  let blank := Array.replicate (2 * p.subexpNames.size) (-1)
  search p input blank (input.runes.size + 1 - start) start [] none 0

/-- Search from a rune index, returning UTF-8 byte spans. `steps` counts dequeued paths,
    including deduplicated ones. Exhaustion is distinct from an honest no-match result. -/
def pikeSearch (p : Program) (input : String) (start : Nat := 0) : SearchReport :=
  searchFrom p (decodeInput input) start

private def findAll (p : Program) (input : Input) (fuel pos : Nat) (prevEnd : Option Nat)
    (remaining : Option Nat) (rows : Array (Array Int)) : Except VmError (Array (Array Int)) := do
  if pos > input.runes.size || remaining == some 0 then return rows
  match fuel with
  | 0 => throw .budgetExceeded
  | fuel + 1 =>
    match (← (searchFrom p input pos).result) with
    | none => return rows
    | some m =>
      let emptyHere := m.endRune == pos
      let accept := !(emptyHere && prevEnd == some m.startByte)
      let next := if emptyHere then pos + 1 else m.endRune
      findAll p input fuel next (some m.endByte)
        (if accept then remaining.map (· - 1) else remaining)
        (if accept then rows.push m.slots else rows)

/-- Negative count means all matches. An empty match at the current cursor moves by
    one rune (or past EOF); an empty match abutting the previous match is suppressed. -/
def findAllSubmatchIndex (p : Program) (s : String) (count : Int := -1) :
    Except VmError (Array (Array Int)) :=
  let input := decodeInput s
  let remaining := if count < 0 then none else some count.toNat
  findAll p input (input.runes.size + 1) 0 none remaining #[]

end GoRegexSpec
