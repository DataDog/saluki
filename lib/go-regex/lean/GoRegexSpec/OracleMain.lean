import Lean.Data.Json
import GoRegexSpec.PikeVM
import GoRegexSpec.Expand

open Lean

namespace GoRegexSpec

private inductive Operation where
  | eval (inputs : Array String) (repl : String)
  | prog

private structure Request where
  op : Operation
  pattern : String

private def field (j : Json) (key : String) (fallback : α) [FromJson α] : Except String α :=
  match j.getObjVal? key with
  | .ok .null | .error _ => .ok fallback
  | .ok value => fromJson? value

private def decode (j : Json) : Except String Request := do
  let _ ← j.getObj?
  let op ← match ← field j "op" "eval" with
    | "eval" => pure <| .eval (← field j "inputs" #[]) (← field j "repl" "")
    | "prog" => pure Operation.prog
    | other => throw ("unknown op: " ++ other)
  return ⟨op, ← field j "pattern" ""⟩

private def errorResponse (message : String) : Json :=
  Json.mkObj [("ok", toJson false), ("err", toJson message)]

private def emptyWidthMask : EmptyWidth → Nat
  | .beginLine => 1
  | .endLine => 2
  | .beginText => 4
  | .endText => 8
  | .wordBoundary => 16
  | .noWordBoundary => 32

private def instJson (op : String) (out out1 arg : Nat) (runes : List Nat := []) : Json :=
  Json.mkObj [("op", toJson op), ("out", toJson out), ("out1", toJson out1),
    ("arg", toJson arg), ("runes", toJson runes), ("fold", toJson ([] : List Nat))]

private def dumpInst : Inst → Json
  | .fail => instJson "InstFail" 0 0 0
  | .accept => instJson "InstMatch" 0 0 0
  | .split a b => instJson "InstAlt" a b 0
  | .save slot next => instJson "InstCapture" next 0 slot
  | .emptyWidth kind next => instJson "InstEmptyWidth" next 0 (emptyWidthMask kind)
  -- The compiler already expands case folds into the character class.
  | .charClass rs next => instJson "InstRune" next 0 0 (rs.flatMap fun (lo, hi) => [lo.toNat, hi.toNat])

private def dumpProgram (p : Program) : Json :=
  Json.mkObj [("ok", toJson true), ("start", toJson p.entry),
    ("num_cap", toJson (2 * p.subexpNames.size)), ("num_subexp", toJson p.numSubexp),
    ("inst", toJson (p.code.map dumpInst))]

private def evalInputs (inputs : Array String) (repl : String) (p : Program) : Except VmError (Array Json) :=
  inputs.mapM fun input => do
    let rows ← findAllSubmatchIndex p input
    return Json.mkObj [
      ("matches", toJson rows),
      ("replaced", toJson (replaceSubmatches repl input p.subexpNames rows))]

private def respond (req : Request) : Json :=
  match parsePerl req.pattern with
  | .error e => errorResponse e.message
  | .ok r =>
    let p := compileGoString r
    match req.op with
    | .prog => dumpProgram p
    | .eval inputs repl =>
      match evalInputs inputs repl p with
      | .error e => errorResponse ("PikeVM: " ++ reprStr e)
      | .ok rows =>
        let fields := [("ok", toJson true), ("subexp_names", toJson p.subexpNames)]
        let fields := if p.numSubexp == 0 then fields else fields ++ [("num_subexp", toJson p.numSubexp)]
        let fields := if rows.isEmpty then fields else fields ++ [("results", toJson rows)]
        Json.mkObj fields

def runOracleLine (line : String) : Json :=
  match Json.parse line >>= decode with
  | .ok req => respond req
  | .error e => errorResponse e

end GoRegexSpec

def main : IO Unit := do
  let stdin ← IO.getStdin
  let stdout ← IO.getStdout
  repeat
    let line ← stdin.getLine
    if line.isEmpty then break
    stdout.putStrLn (GoRegexSpec.runOracleLine line).compress
    stdout.flush
