/**
 * @name Rebuilding reusable components for repeated work
 * @description A loop or registered request handler reaches construction of a reusable pool, runtime, connection, or compiled regex through first-party calls.
 * @kind path-problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/component-rebuild
 * @tags performance
 */
import rust
import Perf
import ComponentRebuildLib

private predicate source(WorkNode n) {
  collectionLoop(n) or n instanceof LoopingExpr or requestHandler(n.(Function))
}

private predicate sink(WorkNode n, string family) {
  componentTarget(n.(Call).getStaticTarget(), family) and
  // Clippy handles lexical regex construction in loops. Keep hidden helper/handler rebuilds.
  not (family = "compiled regex" and n.getParentNode+() instanceof LoopingExpr)
}

query predicate edges(WorkNode pred, WorkNode succ) {
  workEdge(pred, succ) and
  exists(WorkNode start, WorkNode finish |
    source(start) and sink(finish, _) and workEdge*(start, pred) and workEdge*(succ, finish)
  )
}

from WorkNode start, WorkNode finish, string family
where
  source(start) and sink(finish, family) and workEdge+(start, finish) and
  // Report the reusable first-party owner, not each pool/config it builds internally.
  not exists(WorkNode wrapper |
    sink(wrapper, _) and workEdge+(start, wrapper) and workEdge+(wrapper, finish)
  ) and
  // Nested traversals share a witness; retain the nearest repeated execution scope.
  not exists(WorkNode inner |
    source(inner) and inner.getParentNode+() = traversalBody(start) and
    workEdge+(inner, finish)
  )
select finish, start, finish,
  "[" + scope(start) + "] Repeated execution of $@ reaches construction of a reusable " + family +
    " at $@. Consider retaining it in the caller/request owner's state; confirm distinct configurations or lifetimes do not require rebuilding.",
  start, "this loop or request handler", finish, "this constructor"
