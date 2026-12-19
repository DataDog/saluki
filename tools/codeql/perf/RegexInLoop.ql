/**
 * @name Loop-invariant regular expression compiled inside a loop
 * @description Compiling a `Regex`, `RegexSet`, or `RegexBuilder` from a
 *              loop-invariant pattern inside a loop body rebuilds its automaton
 *              on every iteration. Hoist construction before the loop or cache
 *              constant patterns in `LazyLock`.
 * @kind problem
 * @problem.severity recommendation
 * @precision high
 * @id saluki/perf/regex-in-loop
 * @tags performance
 */

import rust
import codeql.rust.internal.typeinference.Type
import Perf

predicate regexCompile(Call c, Expr input) {
  c.getStaticTarget().getCanonicalPath()
      .regexpMatch("<regex::(regex::(string|bytes)::Regex|regexset::(string|bytes)::RegexSet)>::new") and
  input = c.getPositionalArgument(0)
  or
  exists(MethodCall m | m = c |
    m.getStaticTarget().getCanonicalPath()
        .regexpMatch("<regex::builders::(string|bytes)::RegexBuilder>::build") and
    input = m.getReceiver()
  )
}

predicate loopInvariantInput(LoopingExpr loop, Expr e) {
  e instanceof StringLiteralExpr
  or
  e instanceof LiteralExpr
  or
  loopInvariantInput(loop, e.(RefExpr).getExpr())
  or
  loopInvariantInput(loop, e.(ParenExpr).getExpr())
  or
  exists(Ssa::Definition def |
    sameDataAccess(e, def, _) and
    not def.getControlFlowNode().getAstNode().getParentNode*() = loop and
    not def.getSourceVariable().isMutable() and
    not TI::inferType(def.getARead()) instanceof RefMutType
  )
  or
  exists(Call b | b = e |
    b.getStaticTarget().getCanonicalPath()
        .regexpMatch("<regex::builders::(string|bytes)::RegexBuilder>::new") and
    loopInvariantInput(loop, b.getPositionalArgument(0))
  )
  or
  exists(MethodCall cfg | cfg = e |
    cfg.getStaticTarget().getCanonicalPath()
        .regexpMatch("<regex::builders::(string|bytes)::RegexBuilder>::.*") and
    loopInvariantInput(loop, cfg.getReceiver()) and
    forall(Expr arg | arg = cfg.getPositionalArgument(_) | loopInvariantInput(loop, arg))
  )
}

from LoopingExpr loop, Call c, Expr input
where
  handWritten(c) and
  regexCompile(c, input) and
  c.getParentNode+() = loop.getLoopBody() and
  c.getEnclosingCfgScope() = loop.getEnclosingCfgScope() and
  loopInvariantInput(loop, input)
select c,
  "[" + scope(c) + "] Loop-invariant regex compiled inside the loop at " + loc(loop) +
    "; hoist construction out of the loop or use `LazyLock`."
