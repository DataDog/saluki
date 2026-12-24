/**
 * @name Expensive work in repeatedly evaluated ordering keys
 * @description A slice ordering callback or BinaryHeap comparison performs
 *              allocating, parsing, hashing or filesystem work, directly or
 *              through a first-party helper.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/expensive-sort-key
 * @tags performance
 */

import rust
import codeql.rust.internal.PathResolution as PathResolution
import codeql.rust.internal.typeinference.Type
import Perf

/** Cost-bearing library operations; pointer/refcount clones are not heap copies. */
predicate expensiveTarget(Function target, string kind) {
  exists(string family, int pos |
    primitive(target, kind, family, pos)
  )
  or
  exists(string path | path = target.getCanonicalPath() |
    path = ["alloc::fmt::format", "<_ as alloc::string::ToString>::to_string",
      "<alloc::string::ToString>::to_string", "<[]>::to_vec",
      "<core::str as alloc::borrow::ToOwned>::to_owned",
      "<std::path::Path>::to_path_buf", "<std::fs::DirEntry>::file_name",
      "<tokio::fs::read_dir::DirEntry>::file_name",
      "<std::path::Path>::to_string_lossy", "<std::ffi::os_str::OsStr>::to_string_lossy",
      "<core::iter::traits::iterator::Iterator>::collect"] and kind = "allocation or conversion"
    or
    path.regexpMatch("<(alloc::(string::String|vec::Vec|boxed::Box|collections::[\\w:]+)|std::(path::PathBuf|ffi::os_str::OsString|collections::[\\w:]+)) as core::clone::Clone>::clone") and
    kind = "heap clone"
    or
    path = ["<core::str>::parse", "<nom::internal::Parser>::parse", "<url::Url>::parse"] and
    kind = "parsing"
    or
    path.regexpMatch("<.* as core::hash::Hash>::hash|<.* as core::hash::Hasher>::(write|finish)|<std::hash::[\\w:]+>::hash_one") and
    kind = "hashing"
  )
}

/** Resolve an inline closure or a named callback; no method-name guesses. */
Callable callback(Expr expr) {
  result = expr.(ClosureExpr)
  or
  result = PathResolution::resolvePath(expr.(PathExpr).getPath()).(Function)
  or
  result = callback(expr.(RefExpr).getExpr())
}

/**
 * Keep call-graph expansion within first-party function bodies. A closure
 * merely created by a helper is not assumed to execute when the helper runs.
 */
predicate firstPartyEdge(Callable caller, Callable callee) {
  exists(Call call |
    call.getEnclosingCallable() = caller and
    callee = call.getStaticTarget() and inRepo(callee) and callee.hasBody()
  )
}

predicate costlyCallback(Callable cb, string kind) {
  expensiveTarget(cb, kind)
  or
  exists(Call cost |
    expensiveTarget(cost.getStaticTarget(), kind) and
    firstPartyEdge*(cb, cost.getEnclosingCallable())
  )
}

/**
 * Leave single-expression `|a, b| key(a).cmp(&key(b))` rewrites to Clippy's
 * unnecessary_sort_by. This deliberately also drops asymmetric direct cmp
 * expressions; multi-statement and named comparators remain in scope.
 */
predicate directComparisonClosure(Callable cb) {
  exists(ClosureExpr closure, MethodCall comparison |
    cb = closure and
    (comparison = closure.getBody()
     or comparison = closure.getBody().(BlockExpr).getTailExpr() and
        not exists(closure.getBody().(BlockExpr).getStmtList().getAStatement())) and
    comparison.getStaticTarget().getCanonicalPath().matches("% as core::cmp::Ord>::cmp")
  )
}

/** Repeatedly invoked callbacks, excluding already-cached sorts. */
predicate orderingCallback(Call ordering, Callable cb, string mode) {
  ordering.getStaticTarget().getCanonicalPath().regexpMatch(
      "<\\[\\]>::sort(_unstable)?_by(_key)?") and
  cb = callback(ordering.getPositionalArgument(0)) and mode = "slice sort"
  or
  exists(Function cmp, TypeItem item |
    ordering.getStaticTarget().getCanonicalPath() = "<alloc::collections::binary_heap::BinaryHeap>::push" and
    item = TI::inferType(ordering.getPositionalArgument(0)).(DataType).getTypeItem() and
    cmp.getCanonicalPath() = "<" + item.getCanonicalPath() + " as core::cmp::Ord>::cmp" and
    inRepo(cmp) and cb = cmp and mode = "heap comparison"
  )
}

bindingset[mode]
string recommendation(string mode) {
  if mode = "slice sort"
  then result = "Consider sort_by_cached_key or precomputed keys; cached sorting allocates and may not win for small inputs."
  else result = "Consider storing a precomputed ordering key in each heap entry."
}

// Iterator::min_by_key/max_by_key already evaluate the key once per element.
// BinaryHeap::push has no key closure: its user-defined Ord::cmp is modeled above.
// Cheap direct field comparisons (Clippy unnecessary_sort_by) have no cost witness.
from Call ordering, Callable cb, string mode
where
  handWritten(ordering) and orderingCallback(ordering, cb, mode) and
  not directComparisonClosure(cb) and
  exists(string kind | costlyCallback(cb, kind))
select ordering,
  "[" + scope(ordering) + "] This " + mode + " repeatedly invokes `" + cb.toString() +
    "`, which reaches " +
    concat(string kind | costlyCallback(cb, kind) | kind, ", ") +
    ". " + recommendation(mode)
