/**
 * @name Async mutex guard held across unrelated or repeated awaits
 * @description A `tokio::sync::Mutex` guard stays live across an await that
 *              does not use the guarded value, or across awaits repeated by a
 *              loop, so every other task needing the lock waits for that I/O.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/async-lock-across-await
 * @tags performance
 *       concurrency
 */

import rust
import Perf
import LockGuardLib

/** Holds if `w` is the guard or a variable initialized, while it is live, from a guard-derived value. */
predicate derived(GuardBinding g, Variable w) {
  w = g.getGuard()
  or
  exists(LetStmt s, Variable u |
    derived(g, u) and g.covers(s) and w.getPat() = s.getPat() and
    u.getAnAccess().getParentNode*() = s.getInitializer()
  )
}

/** Holds if awaiting `a` uses the guarded value. */
predicate usesGuard(GuardBinding g, AwaitExpr a) {
  exists(Variable w | derived(g, w) and w.getAnAccess().getParentNode+() = a)
}

/** Holds if `a` is covered by `g` and repeated by a loop that is itself covered. */
predicate inCoveredLoop(GuardBinding g, AwaitExpr a) {
  exists(LoopingExpr l |
    g.covers(l) and a.getParentNode+() = l.getLoopBody() and
    a.getEnclosingCfgScope() = l.getEnclosingCfgScope()
  )
}

from GuardBinding g, int unrelated, int looped, AwaitExpr example, string what
where
  g.getKind() = "tokio" and
  unrelated = count(AwaitExpr a | g.covers(a) and not usesGuard(g, a)) and
  looped = count(AwaitExpr a | g.covers(a) and inCoveredLoop(g, a)) and
  (
    unrelated > 0 and
    example = min(AwaitExpr a | g.covers(a) and not usesGuard(g, a) | a order by a.getLocation().getStartLine()) and
    what = "an await that does not use the guard"
    or
    unrelated = 0 and looped > 0 and
    example = min(AwaitExpr a | g.covers(a) and inCoveredLoop(g, a) | a order by a.getLocation().getStartLine()) and
    what = "a looped await"
  )
select g,
  "[" + scope(g) + "] Async guard `" + g.getGuard().getText() + "` is live across " + unrelated +
    " await(s) that do not use it and " + looped + " await(s) inside loops; first: $@.", example,
  what
