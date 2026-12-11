import Lean

open Lean System

-- Discover modules from source, just as the package's two Lake globs do. An
-- added proof must be audited even if it is not imported by another proof and
-- has no `#print axioms` command.
private def extractionModules (root : FilePath) : IO (Array Import) := do
  let mut imports := #[]
  for dir in #["Aeneas", "GoExtract"] do
    let files := (← (root / "GoRegexSpec" / dir).walkDir).filter (·.extension == some "lean")
    if files.isEmpty then
      throw (IO.userError s!"no Lean modules in GoRegexSpec.{dir}")
    for file in files do
      imports := imports.push { module := ← moduleNameOfFileName file (some root), importAll := true }
  return imports

private def audit (modules : Array Import) : CoreM (Nat × Nat) := do
  let env ← getEnv
  let allowed := #[`propext, `Classical.choice, `Quot.sound]
  let mut count := 0
  let mut failed := 0
  for mod in modules do
    let some idx := env.getModuleIdx? mod.module |
      throwError "missing extracted module {mod.module}"
    for decl in env.header.moduleData[idx.toNat]!.constNames do
      count := count + 1
      let unexpected := (← collectAxioms decl).filter (!allowed.contains ·)
      unless unexpected.isEmpty do
        failed := failed + 1
        IO.eprintln s!"{mod.module}: {decl} depends on disallowed axioms: {unexpected.toList}"
  return (count, failed)

unsafe def main : IO UInt32 := do
  let imports ← extractionModules ((← IO.currentDir) / "..")
  enableInitializersExecution
  let env ← importModules imports {} (loadExts := true)
  let (count, failed) ← (audit imports).toIO'
    { fileName := "CheckAxioms.lean", fileMap := default } { env }
  IO.println s!"Axiom audit: {count} declarations in {imports.size} modules; {failed} with disallowed axioms"
  return if count > 0 && failed == 0 then 0 else 1
