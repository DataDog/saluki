/**
 * @name Repeated guarded collection lookup
 * @description A membership test guards another lookup of the same collection and key.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/double-map-lookup
 * @tags performance
 */
import rust
import Perf
import DoubleMapLookupLib
import codeql.rust.controlflow.ControlFlowGraph
import codeql.rust.internal.typeinference.TypeInference as TI
import codeql.rust.internal.typeinference.Type

/** Mutable receiver/argument calls are barriers for the collection or its owner. */
bindingset[first, mutation]
pragma[inline_late]
private predicate mutatesStorage(MethodCall first, Call mutation) {
  exists(Expr receiver |
    mutation.getEnclosingCallable() = first.getEnclosingCallable() and
    (
      receiver = mutation.(MethodCall).getReceiver() and
      mutation.getStaticTarget().getSelfParam().isMut()
      or
      receiver = mutation.getPositionalArgument(_) and
      TI::inferType(receiver) instanceof RefMutType
    ) and
    (ownsStorage(first.getReceiver(), receiver) or ownsStorage(first.getPositionalArgument(0), receiver))
  )
}

/** Assignments to the key, the collection, or an owner of either are barriers. */
bindingset[first, node]
pragma[inline_late]
private predicate assignsStorage(MethodCall first, AstNode node) {
  exists(AssignmentOperation a | a = node and a.getEnclosingCallable() = first.getEnclosingCallable() |
    ownsStorage(first.getReceiver(), a.getLhs()) or ownsStorage(first.getPositionalArgument(0), a.getLhs())
  )
}

private predicate guardLookup(MethodCall first, Expr condition) {
  collectionCall(first, "contains_key|contains") and condition = first
  or
  collectionCall(first, "get") and
  exists(MethodCall optionTest |
    optionTest.getReceiver() = first and
    optionTest.getStaticTarget().getCanonicalPath() =
      ["<core::option::Option>::is_some", "<core::option::Option>::is_none"] and
    condition = optionTest
  )
}

private predicate candidate(MethodCall first, MethodCall second) {
  exists(IfExpr branch, Expr condition |
  handWritten(first) and handWritten(second) and
  guardLookup(first, condition) and lookup(second) and
  condition.getParentNode*() = branch.getCondition() and
  first.getEnclosingCallable() = second.getEnclosingCallable() and
  (second.getParentNode*() = branch.getABranch() or alwaysAfter(branch, second)) and
  alwaysAfter(first, second) and
  sameStorage(first.getReceiver(), second.getReceiver()) and
  sameStorage(first.getPositionalArgument(0), second.getPositionalArgument(0))
  )
}

/** Reachability with mutation nodes removed, restricted to the small candidate-pair relation. */
private predicate cleanReach(MethodCall first, MethodCall second, CfgNode node) {
  candidate(first, second) and
  (
    node.getAstNode() = first
    or
    exists(CfgNode previous |
      cleanReach(first, second, previous) and node = previous.getASuccessor() and
      not exists(Call mutation |
        mutation = node.getAstNode() and mutation != second and mutatesStorage(first, mutation)
      ) and
      not assignsStorage(first, node.getAstNode())
    )
  )
}

from MethodCall first, MethodCall second, CfgNode end
where
  candidate(first, second) and cleanReach(first, second, end) and end.getAstNode() = second
select first, "[" + scope(first) + "] An unmodified path repeats this collection/key lookup at $@; consider retaining the result on that path.",
  second, "this lookup"
