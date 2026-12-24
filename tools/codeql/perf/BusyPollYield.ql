/**
 * @name Busy poll through yield_now
 * @description A loop waits for external state by re-reading it (a file,
 *              an atomic, or a non-blocking try operation) and calling
 *              `tokio::task::yield_now`, with no await that sleeps on a
 *              notification, timer, channel, or readiness event. It occupies
 *              the executor thread for the whole wait. Loops that yield
 *              between productive steps, such as VM turns or chunked hashing,
 *              do not probe state and are not reported.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/busy-poll-yield
 * @tags performance
 */

import rust
import Perf

/** Holds if `a` awaits a call to `tokio::task::yield_now`. */
predicate yieldAwait(AwaitExpr a) {
  a.getExpr().(Call).getStaticTarget().getCanonicalPath() = "tokio::task::yield_now::yield_now"
}

/** A call that only reads state another actor changes. */
predicate stateProbe(Call c) {
  exists(string p | p = c.getStaticTarget().getCanonicalPath() |
    p.regexpMatch("tokio::fs::(read|read_to_string|metadata|try_exists)::.*|std::fs::(read|read_to_string|metadata|exists)")
    or
    p.regexpMatch("<core::sync::atomic::Atomic\\w+>::load")
    or
    p.regexpMatch("<.*>::(try_recv|try_lock|try_wait|try_join_next|is_finished|try_exists)")
  )
}

/** Holds if `n` lies anywhere in `loop`, including its condition, and executes in the loop's scope. */
bindingset[loop]
predicate inLoop(LoopingExpr loop, AstNode n) {
  n.getParentNode+() = loop and n.getEnclosingCfgScope() = loop.getEnclosingCfgScope()
}

from LoopingExpr loop, AwaitExpr y, Call probe
where
  handWritten(y) and
  yieldAwait(y) and
  inLoop(loop, y) and
  not exists(LoopingExpr inner | inLoop(loop, inner) and inLoop(inner, y)) and
  stateProbe(probe) and
  inLoop(loop, probe) and
  // Every other await in the loop is itself a probe: nothing suspends on an event.
  forall(AwaitExpr w | inLoop(loop, w) and not yieldAwait(w) | stateProbe(w.getExpr()))
select y,
  "[" + scope(y) + "] The loop at " + loc(loop) + " re-reads state with $@ and reschedules with `yield_now`; it spins on the executor until another actor changes that state.",
  probe, probe.getStaticTarget().getCanonicalPath()
