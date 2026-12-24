/**
 * @name Repeated computation on unchanged data
 * @description An expensive primitive (encode, decode, digest, compression,
 *              file read, path resolution), or a first-party function that
 *              applies one to its argument, runs twice on the same unchanged
 *              value in one function. The second call can reuse the first result.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/repeated-computation
 * @tags performance
 */

import rust
import codeql.rust.dataflow.TaintTracking
import codeql.rust.internal.PathResolution as PathResolution
import codeql.rust.internal.typeinference.Type
import Perf

/**
 * Parameters of first-party functions that reach the data of a primitive
 * inside that function or its callees, never through a return to a caller.
 */
module WrapperConfig implements DataFlow::ConfigSig {
  predicate isSource(DataFlow::Node n) { inRepo(n.asParameter()) }

  predicate isSink(DataFlow::Node n) { primitiveCall(_, _, _, n.asExpr()) }

  DataFlow::FlowFeature getAFeature() { result instanceof DataFlow::FeatureHasSourceCallContext }
}

module WrapperFlow = TaintTracking::Global<WrapperConfig>;

predicate paramPos(Function f, ParamBase p, int pos) {
  p = f.getParam(pos)
  or
  p = f.getSelfParam() and pos = -1
}

/** Holds if first-party `f` applies a `kind`/`family` primitive to its parameter at `pos`. */
predicate wrapper(Function f, int pos, string kind, string family) {
  exists(DataFlow::Node src, DataFlow::Node sink |
    WrapperFlow::flow(src, sink) and
    primitiveCall(_, kind, family, sink.asExpr()) and
    paramPos(f, src.asParameter(), pos)
  )
}

/** Holds if `c` does `kind`/`family` work on `data`, directly or through a wrapper. */
predicate computeCall(Call c, string kind, string family, Expr data, string via) {
  primitiveCall(c, kind, family, data) and
  via = c.getStaticTarget().getCanonicalPath()
  or
  exists(Function f, int pos |
    f = c.getStaticTarget() and
    wrapper(f, pos, kind, family) and
    data = argAt(c, pos) and
    via = f.getName().getText()
  )
}

/**
 * Holds if no code can change the value of `def` in place: the variable is not
 * `mut` and is never read as a mutable reference.
 */
predicate unchangedValue(Ssa::Definition def) {
  not def.getSourceVariable().isMutable() and
  not TI::inferType(def.getARead()) instanceof RefMutType
}

/** Holds if `a` and `b` denote the same value: the same unchanged data, literal, or named item. */
bindingset[a, b]
pragma[inline_late]
predicate sameValue(Expr a, Expr b) {
  exists(Ssa::Definition def, string path |
    sameDataAccess(a, def, path) and sameDataAccess(b, def, path) and unchangedValue(def)
  )
  or
  a.(LiteralExpr).getTextValue() = b.(LiteralExpr).getTextValue()
  or
  exists(PathResolution::ItemNode i |
    i = PathResolution::resolvePath(a.(PathExpr).getPath()) and
    i = PathResolution::resolvePath(b.(PathExpr).getPath())
  )
}

/** Holds if `c1` and `c2` call the same target with the same value at every argument position. */
bindingset[c1, c2]
pragma[inline_late]
predicate identicalCalls(Call c1, Call c2) {
  c1.getStaticTarget() = c2.getStaticTarget() and
  c1.getNumberOfPositionalArguments() = c2.getNumberOfPositionalArguments() and
  forall(int pos, Expr a | a = argAt(c1, pos) | sameValue(a, argAt(c2, pos)))
}

/**
 * Holds if a filesystem read between `first` and `second` may observe a
 * change the enclosing function makes itself.
 */
predicate writesFilesystem(Callable scope) {
  exists(Call w |
    w.getEnclosingCallable() = scope and
    w.getStaticTarget()
        .getCanonicalPath()
        .regexpMatch(".*(std|tokio)::fs::.*(write|create|remove|rename|copy|set_permissions|hard_link).*|.*::(write_all|write|set_len|sync_all)")
  )
}

from
  Call first, Call second, string kind, string family, Expr d1, Expr d2, Ssa::Definition def,
  string path, string via1, string via2
where
  computeCall(first, kind, family, d1, via1) and
  computeCall(second, kind, family, d2, via2) and
  first != second and
  handWritten(first) and
  handWritten(second) and
  // Streaming hasher updates accumulate state; only one-shot work repeats.
  not via1.matches("%::update") and
  not via2.matches("%::update") and
  sameDataAccess(d1, def, path) and
  sameDataAccess(d2, def, path) and
  unchangedValue(def) and
  alwaysAfter(first, second) and
  // Different primitives or options (`to_vec` and `to_vec_pretty`, compression levels) produce
  // different results, so only the same target with the same value at every argument repeats work.
  identicalCalls(first, second) and
  (kind = ["fs-read", "canonicalize"] implies not writesFilesystem(second.getEnclosingCallable()))
select second,
  "[" + scope(second) + "] " + kind + " (" + family + ") of `" + def.getSourceVariable().getText() +
    path + "` via " + via2 + " repeats the same work done at $@ via " + via1 + ".", first,
  loc(first)
