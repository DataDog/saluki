/**
 * @name Blocking operations reachable from async code
 * @description An async entry executes blocking I/O through synchronous first-party
 *              calls, without crossing an explicit blocking-worker boundary.
 * @kind path-problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/blocking-in-async
 * @tags performance
 */

import rust
import Perf

/** Functions and blocks are separate scopes: creating a future does not run it. */
predicate asyncEntry(AstNode n) {
  n.(Function).isAsync()
  or
  n instanceof AsyncBlockExpr
  or
  n.(ClosureExpr).isAsync()
}

/** Only callbacks documented to execute inline on the calling thread. */
predicate inlineCallback(ClosureExpr closure, Call call) {
  closure = call.getPositionalArgument(_) and
  exists(string p | p = call.getStaticTarget().getCanonicalPath() |
    p.regexpMatch("<core::(option::Option|result::Result)>::(map|map_err|map_or|map_or_else|and_then|or_else|unwrap_or_else|inspect|inspect_err)")
    or
    p.regexpMatch("<core::iter::traits::iterator::Iterator>::(for_each|try_for_each|fold|try_fold|any|all|find|find_map|position)")
  )
}

/** A path node is an execution scope or a relevant call site. */
class ExecutionNode extends AstNode {
  ExecutionNode() {
    inRepo(this) and
    (
      this instanceof Function
      or this instanceof ClosureExpr
      or this instanceof AsyncBlockExpr
      or this instanceof Call
    )
  }
}

/**
 * The call graph deliberately never enters a dependency's implementation or a
 * deferred callback. In particular spawn_blocking, block_in_place, thread::spawn,
 * and rayon callbacks have no incoming execution edge.
 */
query predicate edges(ExecutionNode pred, ExecutionNode succ) {
  exists(Call c |
    c = succ and c.getEnclosingCfgScope() = pred and
    (blocking(c) or inRepo(c.getStaticTarget()) and not c.getStaticTarget().isAsync())
  )
  or
  exists(Call c, Function target |
    c = pred and target = succ and target = c.getStaticTarget() and not target.isAsync()
  )
  or
  exists(ClosureExpr closure, Call call |
    closure = succ and not closure.isAsync() and inlineCallback(closure, call) and
    call.getEnclosingCfgScope() = pred
  )
}

from ExecutionNode source, ExecutionNode sink, Call operation
where
  asyncEntry(source) and blocking(operation) and sink = operation and
  edges+(source, sink)
select source, source, sink,
  "[" + scope(source) + "] Async entry reaches blocking $@ through synchronous calls; check the executor and whether this work needs a blocking worker.",
  operation, operation.getStaticTarget().getCanonicalPath()
