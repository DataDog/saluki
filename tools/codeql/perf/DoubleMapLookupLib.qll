import rust
import Perf
import codeql.rust.dataflow.Ssa

/** Canonical resolved collection operations; never classify user methods by name. */
bindingset[operation]
predicate collectionCall(MethodCall c, string operation) {
  c.getStaticTarget().getCanonicalPath().regexpMatch(
    "<(std::collections::hash::(map::HashMap|set::HashSet)|alloc::collections::btree::(map::BTreeMap|set::BTreeSet)|indexmap::map::IndexMap)( as core::ops::index::Index)?>::(" + operation + ")"
  )
}

private Expr unwrapped(Expr e) {
  result = e and not e instanceof RefExpr and not e instanceof ParenExpr
  or result = unwrapped(e.(RefExpr).getExpr())
  or result = unwrapped(e.(ParenExpr).getExpr())
}

bindingset[a, b]
pragma[inline_late]
predicate sameValue(Expr a, Expr b) {
  exists(Ssa::Definition d, string p | sameDataAccess(a, d, p) and sameDataAccess(b, d, p))
  or
  unwrapped(a) instanceof LiteralExpr and unwrapped(b) instanceof LiteralExpr and
  unwrapped(a).toString() = unwrapped(b).toString()
}

predicate lookup(MethodCall c) {
  collectionCall(c, "get|get_mut|index|remove|entry")
}

/** Storage identity across SSA updates, used only with an intervening-mutation barrier. */
bindingset[a, b]
pragma[inline_late]
predicate sameStorage(Expr a, Expr b) {
  exists(Ssa::Definition da, Ssa::Definition db, string p |
    sameDataAccess(a, da, p) and sameDataAccess(b, db, p) and
    da.getSourceVariable() = db.getSourceVariable()
  )
  or sameValue(a, b)
}

/** A mutable receiver can mutate the collection itself or its containing owner. */
bindingset[collection, receiver]
pragma[inline_late]
predicate ownsStorage(Expr collection, Expr receiver) {
  exists(Ssa::Definition dc, Ssa::Definition dr, string pc, string pr |
    sameDataAccess(collection, dc, pc) and sameDataAccess(receiver, dr, pr) and
    dc.getSourceVariable() = dr.getSourceVariable() and
    (pc = pr or pc.matches(pr + ".%"))
  )
}
