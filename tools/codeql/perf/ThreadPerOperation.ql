/**
 * @name OS thread spawned and immediately joined
 * @description A function spawns one OS thread and joins it before doing any
 *              other work, so each call pays a thread create and teardown and
 *              the caller still blocks for the whole operation.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/thread-per-operation
 * @tags performance
 */

import rust
import Perf

predicate spawnCall(Call c) {
  c.getStaticTarget().getCanonicalPath() =
    [
      "std::thread::functions::spawn", "<std::thread::builder::Builder>::spawn",
      "<std::thread::scoped::Scope>::spawn", "<std::thread::builder::Builder>::spawn_scoped"
    ]
}

predicate joinCall(MethodCall c) {
  c.getStaticTarget().getCanonicalPath() =
    ["<std::thread::join_handle::JoinHandle>::join", "<std::thread::scoped::ScopedJoinHandle>::join"]
}

/** Strips `?`, `unwrap`, `expect`, and parentheses from a handle expression. */
Expr handleSource(Expr e) {
  result = e
  or
  result = handleSource(e.(TryExpr).getExpr())
  or
  result = handleSource(e.(ParenExpr).getExpr())
  or
  exists(MethodCall m | m = e and m.getStaticTarget().getName().getText() = ["unwrap", "expect"] |
    result = handleSource(m.getReceiver())
  )
}

/** Gets the statement or tail expression that runs right after statement `i` of `block`. */
AstNode nextInBlock(StmtList block, int i) {
  result = block.getStatement(i + 1)
  or
  exists(block.getStatement(i)) and i + 1 = block.getNumberOfStatements() and result = block.getTailExpr()
}

/** Holds if `join` waits on the thread created by `spawn` with nothing in between, in the same scope. */
predicate immediateJoin(Call spawn, MethodCall join) {
  join.getEnclosingCfgScope() = spawn.getEnclosingCfgScope() and
  (
    handleSource(join.getReceiver()) = spawn
    or
    exists(StmtList block, int i, LetStmt s, Variable h |
      s = block.getStatement(i) and h.getPat() = s.getPat() and
      handleSource(s.getInitializer()) = spawn and
      join.getReceiver() = h.getAnAccess() and
      join.getParentNode*() = nextInBlock(block, i)
    )
  )
}

from Call spawn, MethodCall join
where
  handWritten(spawn) and
  spawnCall(spawn) and
  joinCall(join) and
  immediateJoin(spawn, join) and
  not exists(LoopingExpr l | spawn.getParentNode+() = l.getLoopBody())
select spawn,
  "[" + scope(spawn) + "] This thread is joined at " + loc(join) +
    " before the caller does anything else; each call pays thread creation and still blocks the caller."
