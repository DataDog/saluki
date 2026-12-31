/**
 * @name Independent awaits serialized by a collection loop
 * @description A `for` loop awaits an async first-party call or async I/O for
 *              each item before starting the next, although the call depends
 *              only on per-iteration values: no loop-carried state, no
 *              exclusive borrow of outer state, and no early exit.
 * @kind problem
 * @problem.severity recommendation
 * @precision low
 * @id saluki/perf/sequential-await-in-loop
 * @tags performance
 *       concurrency
 */

import rust
import Perf

/** Async targets that do remote, filesystem, or first-party asynchronous work. */
predicate asyncWork(Function t, string what) {
  inRepo(t) and t.isAsync() and what = "first-party async call"
  or
  exists(string p | p = t.getCanonicalPath() |
    // Free functions and handle operations that do I/O; not cursors (`next_entry`) or conversions (`into_std`).
    (
      p.regexpMatch("tokio::fs::.*")
      or
      p.regexpMatch("<tokio::fs::(file::File|open_options::OpenOptions)>::(open|create|create_new|sync_all|sync_data|set_len|metadata)")
    ) and
    what = "tokio filesystem call"
    or
    p.regexpMatch("<reqwest::async_impl::.*>::(send|execute|text|bytes|json)") and what = "HTTP request"
    or
    p.regexpMatch("<aws_sdk_.*::operation::.*>::send") and what = "AWS request"
    or
    p.regexpMatch("<tokio::process::(Command|Child)>::(output|status|wait|wait_with_output)") and
    what = "child process"
  )
}

/** Gets the receiver or an argument of `c`. */
Expr operand(Call c) { result = argAt(c, _) }

/** Holds if `v` is bound by the loop pattern or inside the loop body. */
predicate iterationLocal(ForExpr loop, Variable v) {
  v.getPat().getParentNode+() = [loop.getPat().(AstNode), loop.getLoopBody()]
  or
  v.getPat() = loop.getPat()
}

/**
 * Holds if the loop assigns `v`, declared outside it. Mutation through `&mut`
 * borrows is not counted. Read-only use of a shared accumulator can occur in
 * independent loops, so excluding it would hide those candidates.
 */
predicate loopCarried(ForExpr loop, Variable v) {
  not iterationLocal(loop, v) and
  exists(VariableWriteAccess w | w.getVariable() = v and w.getParentNode+() = loop.getLoopBody())
}

/** Holds if `c` exclusively borrows state declared outside `loop`. */
predicate exclusiveOuterBorrow(ForExpr loop, Call c) {
  exists(RefExpr r, Variable v |
    r = operand(c).getParentNode*() and r.isMut() and
    r.getExpr().(VariableAccess).getVariable() = v and not iterationLocal(loop, v)
  )
  or
  exists(SelfParam s, Variable v |
    s = c.getStaticTarget().getParamList().getSelfParam() and s.isMut() and
    c.(MethodCall).getReceiver().(VariableAccess).getVariable() = v and not iterationLocal(loop, v)
  )
  or
  exists(SelfParam s |
    s = c.getStaticTarget().getParamList().getSelfParam() and s.isMut() and
    c.(MethodCall).getReceiver().(PathExpr).getPath().getText() = "self"
  )
}

/**
 * Holds if `loop` has an explicit `break` targeting it or a hand-written
 * `return` in its body. Error exits (`?`, `bail!`, `ensure!`) do not count.
 */
predicate earlyExit(ForExpr loop) {
  exists(BreakExpr b | b.getTarget() = loop)
  or
  exists(ReturnExpr r |
    r.getParentNode+() = loop.getLoopBody() and
    r.getEnclosingCfgScope() = loop.getEnclosingCfgScope() and
    not r.isInMacroExpansion()
  )
}

/** Holds if awaiting `a` in `loop` runs `c`, an independent per-item operation. */
predicate independentAwait(ForExpr loop, AwaitExpr a, Call c, string what) {
  handWritten(a) and
  c = a.getExpr() and
  asyncWork(c.getStaticTarget(), what) and
  a.getParentNode+() = loop.getLoopBody() and
  a.getEnclosingCfgScope() = loop.getEnclosingCfgScope() and
  // Report the innermost loop only.
  not exists(ForExpr inner |
    inner.getParentNode+() = loop.getLoopBody() and a.getParentNode+() = inner.getLoopBody() and
    a.getEnclosingCfgScope() = inner.getEnclosingCfgScope()
  ) and
  // The call depends on the item, and on no state the loop itself mutates.
  exists(Variable v | iterationLocal(loop, v) and v.getAnAccess().getParentNode*() = operand(c)) and
  not exists(Variable v | loopCarried(loop, v) and v.getAnAccess().getParentNode*() = operand(c)) and
  not exclusiveOuterBorrow(loop, c) and
  not earlyExit(loop)
}

from ForExpr loop, AwaitExpr first, Call c, string what, int n
where
  n = count(AwaitExpr a | independentAwait(loop, a, _, _)) and
  first = min(AwaitExpr a | independentAwait(loop, a, _, _) | a order by a.getLocation().getStartLine(), a.getLocation().getStartColumn()) and
  independentAwait(loop, first, c, what)
select loop,
  "[" + scope(loop) + "] Each iteration awaits " + n + " per-item async operation(s), first $@, before the next item starts; inputs are per-iteration values, so check whether items can overlap within the owner's admitted capacity.",
  first, what + " `" + c.getStaticTarget().getName().getText() + "`"
