/**
 * @name Quadratic string concatenation in a loop
 * @description Reassigning a `String` local via `format!` referencing itself
 *              inside a loop allocates and copies the accumulated prefix on
 *              every iteration. Use `push_str` or `std::fmt::Write::write_fmt`
 *              in place.
 * @kind problem
 * @problem.severity recommendation
 * @precision high
 * @id saluki/perf/string-concat-in-loop
 * @tags performance
 */

import rust
import Perf

predicate formatsFromSelf(Expr rhs, Variable v) {
  exists(Call fmt |
    fmt.getStaticTarget().getCanonicalPath() = "alloc::fmt::format" and
    (rhs = fmt or fmt.getParentNode+() = rhs) and
    exists(Expr r | r = v.getAnAccess() and r.getParentNode+() = fmt)
  )
}

from LoopingExpr loop, AssignmentExpr assign, Variable v
where
  handWritten(assign) and
  assign.getParentNode+() = loop.getLoopBody() and
  assign.getEnclosingCfgScope() = loop.getEnclosingCfgScope() and
  assign.getLhs() = v.getAnAccess() and
  not v.getPat().getParentNode+() = loop and
  TI::inferType(assign.getLhs()).toString() = "String" and
  formatsFromSelf(assign.getRhs(), v)
select assign,
  "[" + scope(assign) + "] `" + v.getText() + "` is reallocated via `format!` in the loop at " +
    loc(loop) + "; append in place with `push_str` or `write!`."
