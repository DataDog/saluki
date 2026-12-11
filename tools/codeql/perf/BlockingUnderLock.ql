/**
 * @name Blocking work while a std mutex guard is live
 * @description A `std::sync::Mutex` guard stays live across file, process,
 *              socket, or sleep calls, directly or through synchronous
 *              first-party calls, so every other user of the lock waits for
 *              that I/O.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/blocking-under-lock
 * @tags performance
 *       concurrency
 */

import rust
import Perf
import LockGuardLib

/** Blocking calls plus process creation, which forks and execs under the lock. */
predicate lockBlocking(Call c) {
  blocking(c)
  or
  c.getStaticTarget().getCanonicalPath() = "<std::process::Command>::spawn"
}

/** Holds if `f` reaches blocking `op` through synchronous first-party calls in its own body. */
predicate reachesBlocking(Function f, Call op) {
  inRepo(f) and
  not f.isAsync() and
  exists(Call c | c.getEnclosingCfgScope() = f |
    lockBlocking(c) and op = c
    or
    reachesBlocking(c.getStaticTarget(), op)
  )
}

from GuardBinding g, Call c, Call op, string via
where
  g.getKind() = "std" and
  g.covers(c) and
  (
    lockBlocking(c) and op = c and via = "directly"
    or
    reachesBlocking(c.getStaticTarget(), op) and
    via = "through " + c.getStaticTarget().getCanonicalPath()
  )
select c,
  "[" + scope(g) + "] Mutex guard `" + g.getGuard().getText() + "` (bound at " + loc(g) +
    ") is live while this call reaches blocking $@ " + via +
    "; other users of the lock wait for this I/O.", op, op.getStaticTarget().getCanonicalPath()
