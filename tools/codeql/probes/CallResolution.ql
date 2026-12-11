/**
 * @name Call resolution coverage
 * @description Counts first-party calls, split by origin, and how many resolve to a static target.
 * @id saluki/probe/call-resolution
 */

import rust
import codeql.rust.internal.typeinference.TypeInference as TI
import Common

string origin(AstNode n) {
  if n.isInMacroExpansion() then result = "macro-expanded" else result = "hand-written"
}

from string o, string metric, int n
where
  o = ["hand-written", "macro-expanded"] and
  (
    metric = "1 calls" and n = count(Call c | inRepo(c) and origin(c) = o)
    or
    metric = "2 calls resolved" and
    n = count(Call c | inRepo(c) and origin(c) = o and exists(c.getStaticTarget()))
    or
    metric = "3 method calls" and n = count(MethodCallExpr c | inRepo(c) and origin(c) = o)
    or
    metric = "4 method calls resolved" and
    n = count(MethodCallExpr c | inRepo(c) and origin(c) = o and exists(c.getStaticTarget()))
    or
    metric = "5 method calls resolved to a concrete impl" and
    n = count(MethodCallExpr c | inRepo(c) and origin(c) = o and exists(TI::resolveCallTarget(c, false)))
    or
    metric = "6 exprs" and n = count(Expr e | inRepo(e) and origin(e) = o)
    or
    metric = "7 exprs with inferred type" and
    n = count(Expr e | inRepo(e) and origin(e) = o and exists(TI::inferType(e)))
  )
select o, metric, n order by o, metric
