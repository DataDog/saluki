/**
 * @name Loop-invariant expensive computation
 * @description An expensive one-shot primitive (encode, decode, digest,
 *              compression, file read, path resolution) inside a loop consumes
 *              only data defined before the loop and unchanged by it, so every
 *              iteration repeats the same work. Hoist it out of the loop.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/loop-invariant-computation
 * @tags performance
 */

import rust
import codeql.rust.internal.typeinference.Type
import Perf

from LoopingExpr loop, Call c, string kind, string family, Expr data, Ssa::Definition def, string path
where
  primitiveCall(c, kind, family, data) and
  handWritten(c) and
  // Streaming updates accumulate per-iteration state; a re-read file may be polled on purpose.
  not c.getStaticTarget().getCanonicalPath().matches("%::update") and
  kind != "fs-read" and
  c.getParentNode+() = loop.getLoopBody() and
  sameDataAccess(data, def, path) and
  not def.getControlFlowNode().getAstNode().getParentNode*() = loop and
  not def.getSourceVariable().isMutable() and
  not TI::inferType(def.getARead()) instanceof RefMutType and
  // No closure or nested function boundary between the loop and the call.
  c.getEnclosingCfgScope() = loop.getEnclosingCfgScope()
select c,
  "[" + scope(c) + "] " + kind + " (" + family + ") of loop-invariant `" +
    def.getSourceVariable().getText() + path + "` runs on every iteration of $@.", loop, "this loop"
