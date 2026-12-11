/**
 * @name Repeated small writes to an unbuffered OS handle
 * @description A loop writes individual records or scalar-sized buffers directly
 *              to a file or socket rather than through a reusable BufWriter.
 *              Unlike Clippy's unbuffered_bytes, this checks writes, not reads.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/unbuffered-writes
 * @tags performance
 */

import rust
import codeql.rust.internal.typeinference.Type
import Perf
import WriteLib

/*
 * Inspired by java/inefficient-output-stream's avoidable per-write overhead,
 * not a literal translation: the upstream query checks an OutputStream
 * subclass that fails to override bulk write. Rust's analogue here combines
 * resolved Write/AsyncWriteExt calls, an exact OS-handle type, lexical loop
 * repetition, and an SSA receiver declared outside the loop. It does not
 * infer a minimum trip count or a maximum formatted-record size.
 */

/** The handle is declared outside the loop, not a new file per iteration. */
bindingset[call, loop]
predicate reusedHandle(MethodCall call, LoopingExpr loop) {
  exists(Ssa::Definition def |
    sameDataAccess(call.getReceiver(), def, _) and
    not loop = def.getSourceVariable().getPat().getParentNode*()
  )
}
from MethodCall call, LoopingExpr loop, string method, string handle
where
  writeCall(call, method) and
  inRepo(call) and
  // Keep macro expansions: writeln!/write! lower to the resolved write_fmt
  // call. Its default location is the first-party macro invocation.
  osHandle(call.getReceiver(), handle) and
  recordWrite(call, method) and
  loop.getLoopBody() = call.getParentNode+() and
  loop.getEnclosingCallable() = call.getEnclosingCallable() and
  reusedHandle(call, loop)
select call,
  "[" + scope(call) + "] Repeated `" + method + "` records go directly to `" + handle +
    "` inside this loop; consider a reusable buffered writer if immediate visibility is not required."
