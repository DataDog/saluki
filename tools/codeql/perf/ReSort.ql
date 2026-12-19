/**
 * @name Sort of already ordered data
 * @description A slice sort whose input comes from a BTree in key order, or
 *              from an earlier sort with the same order, with no reordering or
 *              insertion in between. The data is already in that order.
 * @kind path-problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/re-sort
 * @tags performance
 */

import rust
import codeql.rust.dataflow.TaintTracking
import codeql.rust.internal.PathResolution as PathResolution
import Perf

/**
 * A BTree call whose items are in natural order: set iteration, or map keys.
 * Map entry iteration is excluded because taint cannot tell keys from values.
 */
predicate keyOrderedCall(Call c) {
  c.getStaticTarget()
      .getCanonicalPath()
      .regexpMatch("<alloc::collections::btree::set::BTreeSet( as core::iter::traits::collect::IntoIterator)?>::(iter|into_iter|range)|<alloc::collections::btree::map::BTreeMap>::(keys|into_keys)")
}

/** The order a sort call imposes: `natural` or the comparator function's path. */
string sortOrder(Call c) {
  exists(string ord | sortTarget(c.getStaticTarget(), ord) |
    ord = "natural" and result = "natural"
    or
    // Only a named comparator has a comparable identity; closures do not.
    ord = "custom" and
    result =
      PathResolution::resolvePath(c.getPositionalArgument(0).(PathExpr).getPath())
          .(Function)
          .getCanonicalPath()
  )
}

/** Iterator adapters whose output order or values differ from their input. */
predicate reorderingAdapter(string m) {
  m = ["map", "flat_map", "filter_map", "chain", "rev", "zip", "flatten", "scan", "map_while", "cycle"]
}

/** `&mut self` methods that keep a sorted slice sorted. Sorts impose their own order. */
bindingset[m]
predicate orderPreserving(string m) { m.regexpMatch("dedup(_by(_key)?)?|retain(_mut)?|truncate|sort.*") }

/** Holds if `m` may reorder or insert into its receiver. */
predicate mutatesOrder(MethodCall m) {
  exists(SelfParam sp | sp = m.getStaticTarget().getSelfParam() |
    sp.isRef() and sp.isMut() and not orderPreserving(m.getStaticTarget().getName().getText())
  )
  or
  not exists(m.getStaticTarget()) and
  m.(MethodCallExpr).getIdentifier().getText().regexpMatch("push.*|insert|extend.*|append|swap|clear|resize|splice|iter_mut|as_mut_slice|get_mut")
  or
  // A sort by closure imposes an order with no comparable identity.
  sortTarget(m.getStaticTarget(), _) and not exists(sortOrder(m))
}

/** Holds if first-party `f` sorts the `&mut` collection it receives at `pos`. */
predicate sortingHelper(Function f, int pos) {
  exists(Variable v, Call s |
    v.getPat() = f.getParam(pos).getPat() and
    exists(sortOrder(s)) and
    s.(MethodCall).getReceiver() = v.getAnAccess()
  )
}

module ReSortConfig implements DataFlow::StateConfigSig {
  class FlowState = string;

  predicate isSource(DataFlow::Node n, FlowState ord) {
    keyOrderedCall(n.asExpr()) and ord = "natural"
    or
    exists(Call s | ord = sortOrder(s) |
      n.(DataFlow::PostUpdateNode).getPreUpdateNode().asExpr() = s.(MethodCall).getReceiver()
    )
  }

  predicate isSink(DataFlow::Node n, FlowState ord) {
    exists(Call s | ord = sortOrder(s) | n.asExpr() = s.(MethodCall).getReceiver())
  }

  predicate isBarrier(DataFlow::Node n) {
    n.asExpr().(MethodCallExpr).getIdentifier().getText() = any(string m | reorderingAdapter(m))
    or
    exists(MethodCall m | mutatesOrder(m) | readOrUpdate(n, m.getReceiver()))
    or
    // A callee that receives `&mut` may rewrite the collection, unless it is a sorting helper.
    exists(Call c, RefExpr arg, int pos |
      arg = c.getPositionalArgument(pos) and
      arg.isMut() and
      not sortingHelper(c.getStaticTarget(), pos)
    |
      readOrUpdate(n, [arg, arg.getExpr()])
    )
  }

  /** A later sort replaces any earlier order with its own. */
  predicate isBarrier(DataFlow::Node n, FlowState ord) {
    exists(Call s, string own | own = sortOrder(s) and ord = sortOrder(_) and ord != own |
      readOrUpdate(n, s.(MethodCall).getReceiver())
    )
  }
}

module ReSortFlow = TaintTracking::GlobalWithState<ReSortConfig>;

import ReSortFlow::PathGraph

from ReSortFlow::PathNode source, ReSortFlow::PathNode sink, Call sort
where
  ReSortFlow::flowPath(source, sink) and
  sink.getNode().asExpr() = sort.(MethodCall).getReceiver() and
  handWritten(sort) and
  // The library has a direct step from a sort's own post-update back to its receiver.
  not ReSortFlow::PathGraph::edges(source, sink, _, _)
select sort, source, sink,
  "[" + scope(sort) + "] " + sort.getStaticTarget().getName().getText() + " sorts data already in " +
    sink.getState() + " order from $@.", source.getNode(), source.getNode().toString()
