/**
 * @name Record encoded as many small writes to an unbuffered or generic writer
 * @description Straight-line code writes four or more scalar or literal fields
 *              to the same writer. On a raw file or socket each write is a
 *              syscall; on a generic writer, every caller passing one pays the
 *              same. `UnbufferedWrites` covers the looped case.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/unbuffered-field-writes
 * @tags performance
 */

import rust
import Perf
import WriteLib

/** Gets `raw` for an OS handle, or `generic` for a type parameter or `impl Write`. */
string writerKind(Expr receiver) {
  osHandle(receiver, _) and result = "raw"
  or
  exists(TI::TypePath path, Type t | t = TI::inferType(receiver, path) and referencePath(path) |
    (t instanceof TypeParameter or t instanceof ImplTraitType) and result = "generic"
  )
}

/**
 * Holds if `c` writes small data to `v` (through field `path`, if any). Grouped
 * by variable, not SSA definition: each `&mut` auto-borrow starts a new one.
 */
predicate fieldWrite(MethodCall c, Variable v, string path, string kind) {
  writeCall(c, ["write", "write_all"]) and
  inRepo(c) and
  smallData(c.getPositionalArgument(0)) and
  exists(Ssa::Definition def | sameDataAccess(c.getReceiver(), def, path) and v = def.getSourceVariable()) and
  kind = writerKind(c.getReceiver())
}

/** Holds if `v` is parameter `i` of function `f`. */
predicate parameter(Function f, int i, Variable v) { f.getParam(i).getPat() = v.getPat() }

/**
 * Holds if some call chain passes a raw OS handle as parameter `i` of `f`,
 * directly or by forwarding a caller's own parameter.
 */
predicate rawAt(Function f, int i) {
  exists(Call c, Expr arg |
    c.getStaticTarget() = f and arg = c.getPositionalArgument(i) and inRepo(c)
  |
    writerKind(arg) = "raw"
    or
    exists(Function g, int j, Ssa::Definition def |
      parameter(g, j, def.getSourceVariable()) and sameDataAccess(arg, def, "") and rawAt(g, j)
    )
  )
}

from Variable v, string path, string kind, int n, MethodCall first, string handle
where
  n = count(MethodCall c | fieldWrite(c, v, path, kind)) and
  n >= 4 and
  first = min(MethodCall c | fieldWrite(c, v, path, kind) | c order by c.getLocation().getStartLine()) and
  (
    kind = "raw" and handle = "unbuffered OS handle"
    or
    kind = "generic" and
    handle = "generic writer that callers instantiate with a raw OS handle" and
    exists(Function f, int i | parameter(f, i, v) and rawAt(f, i))
  )
select first,
  "[" + scope(first) + "] " + n + " small writes go to the same " + handle + " `" + v.getText() +
    path + "` in this function; each is a syscall."
