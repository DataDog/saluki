/**
 * @name Iterating map keys to look up values
 * @description A map key iterator is used to repeat a lookup in the same map.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/keys-then-lookup
 * @tags performance
 */
import rust
import Perf
import DoubleMapLookupLib

private predicate iteration(MethodCall keys, MethodCall access, Variable key) {
  exists(ForExpr loop |
    loop.getIterable() = keys and key.getPat() = loop.getPat() and
    access.getParentNode*() = loop.getLoopBody()
  )
  or
  exists(MethodCall adapter, ClosureExpr closure, Param parameter |
    adapter.getReceiver() = keys and
    adapter.getStaticTarget().getCanonicalPath().regexpMatch(
      "<core::iter::traits::iterator::Iterator>::(map|filter_map|for_each|any|all|filter)"
    ) and
    adapter.getPositionalArgument(0) = closure and
    parameter = closure.getParam(0) and key.getPat() = parameter.getPat() and
    access.getParentNode*() = closure.getBody()
  )
}

from MethodCall keys, MethodCall access, Variable key
where
  handWritten(keys) and handWritten(access) and
  collectionCall(keys, "keys") and collectionCall(access, "get|get_mut|index") and
  iteration(keys, access, key) and
  sameValue(keys.getReceiver(), access.getReceiver()) and
  exists(Expr read | read = key.getAnAccess() and sameValue(read, access.getPositionalArgument(0)))
select access, "[" + scope(access) + "] This lookup repeats work already performed by $@; consider iter(), iter_mut(), or values().",
  keys, "the key iterator"
