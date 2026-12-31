/**
 * @name Full sort used only for minimum or maximum
 * @description A local vector is sorted in O(n log n) time, and every subsequent
 *              read only takes an extremum (`first`, `last`, `pop`, or index `0`).
 *              Scanning with `iter().min()` / `max()` does O(n) work without mutating order.
 * @kind problem
 * @problem.severity recommendation
 * @precision high
 * @id saluki/perf/sort-for-extremum
 * @tags performance
 */
import rust
import codeql.rust.internal.typeinference.Type
import Perf

predicate sortMethod(MethodCall m) {
  m.getStaticTarget().getCanonicalPath()
      .regexpMatch("<\\[\\]>::(sort|sort_unstable|sort_by|sort_by_key|sort_unstable_by|sort_unstable_by_key)")
}

predicate nonDestructiveExtremum(Expr r) {
  exists(MethodCall m |
    m.getReceiver() = r and
    m.getStaticTarget().getCanonicalPath().regexpMatch("<\\[\\]>::(first|last)")
  )
  or
  exists(IndexExpr idx |
    idx.getBase() = r and
    idx.getIndex().(LiteralExpr).getTextValue() = "0"
  )
}

predicate singlePopExtremum(Expr r) {
  exists(MethodCall m |
    m.getReceiver() = r and
    m.getStaticTarget().getCanonicalPath() = "<alloc::vec::Vec>::pop" and
    not exists(LoopingExpr loop |
      m.getParentNode+() = loop and m.getEnclosingCfgScope() = loop.getEnclosingCfgScope()
    )
  )
}

predicate extremumRead(Expr r) { nonDestructiveExtremum(r) or singlePopExtremum(r) }

from Variable v, MethodCall sortCall
where
  handWritten(sortCall) and
  sortMethod(sortCall) and
  sortCall.getReceiver() = v.getAnAccess() and
  not v.isCaptured() and
  // Require an owned local collection (not a reference alias to borrowed storage).
  exists(LetStmt l | v.getPat() = l.getPat().(IdentPat) or v.getPat() = l.getPat()) and
  not TI::inferType(v.getAnAccess()) instanceof RefMutType and
  not TI::inferType(v.getAnAccess()) instanceof RefSharedType and
  // At least one subsequent extremum read exists after the sort.
  exists(Expr read, CfgNode sn, CfgNode rn |
    read = v.getAnAccess() and
    read != sortCall.getReceiver() and
    extremumRead(read) and
    sn.getAstNode() = sortCall and
    rn.getAstNode() = read and
    sn.getASuccessor+() = rn
  ) and
  // Every access reachable after the sort is either an extremum read or len/is_empty.
  forall(Expr read, CfgNode sn, CfgNode rn |
    read = v.getAnAccess() and
    read != sortCall.getReceiver() and
    sn.getAstNode() = sortCall and
    rn.getAstNode() = read and
    sn.getASuccessor+() = rn
  |
    extremumRead(read)
    or
    exists(MethodCall m |
      m.getReceiver() = read and
      m.getStaticTarget().getCanonicalPath().regexpMatch(".*::(len|is_empty)$")
    )
  )
select sortCall,
  "[" + scope(sortCall) + "] `" + v.getText() + "` is sorted only to read an extremum; use `min`/`max` instead of sorting."
