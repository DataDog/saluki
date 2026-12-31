/**
 * @name Iteration-local scratch buffer allocation
 * @description An unconditional loop-local buffer is mutated and only borrowed,
 *              so its allocation can potentially be reused across iterations.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/buffer-alloc-in-loop
 * @tags performance
 */

import rust
import Perf

/** A fresh empty buffer, or the standard expansion of `vec![0; n]`. */
predicate scratchInitializer(Expr init, string reset) {
  init.(Call).getStaticTarget().getCanonicalPath().regexpMatch(
      "<(alloc::(string::String|vec::Vec)|bytes::bytes_mut::BytesMut)>::(new|with_capacity)") and
  reset = "clear()"
  or
  exists(MacroExpr macro, Call c |
    init = macro and
    macro.getMacroCall().getPath().getText() = "vec" and
    c.getParentNode*() = macro.getMacroCall().getMacroCallExpansion() and
    c.getStaticTarget().getCanonicalPath() = "alloc::vec::from_elem" and
    c.getPositionalArgument(0).toString().regexpMatch("0(_u(8|16|32|64|128|size))?")
  |
    reset = "resize and reset its initialized bytes (clear() alone changes its length)"
  )
}

/**
 * Direct body statements are the deliberately conservative syntactic version
 * of upstream StringBuilderInLoop's post-dominance check. Conditional and
 * nested allocations are not attributed to an outer loop.
 */
predicate iterationBody(BlockExpr body) {
  body = any(LoopingExpr loop).getLoopBody()
  or
  exists(MethodCall call, ClosureExpr closure |
    call.getStaticTarget().getCanonicalPath().regexpMatch(
        "<core::iter::traits::iterator::Iterator>::(for_each|try_for_each|map|filter_map|flat_map|filter|any|all|find|find_map|fold|try_fold)") and
    closure = call.getAPositionalArgument() and body = closure.getBody()
  )
}

/** Mutable borrows are admitted only for APIs that retain the buffer owner. */
predicate retainsBorrowedOwner(RefExpr ref) {
  not ref.isMut()
  or
  exists(Call call |
    ref = call.getAPositionalArgument() and
    call.getStaticTarget().getCanonicalPath().regexpMatch(
        "<(alloc::io::(read::Read|buf_read::BufRead)|std::io::(Read|BufRead)|tokio::io::util::(async_read_ext::AsyncReadExt|async_buf_read_ext::AsyncBufReadExt))>::(read_to_end|read_to_string|read_line|read_until|read_exact)|serde_json::ser::to_writer(_pretty)?|ciborium::ser::into_writer")
  )
}

/**
 * A read must borrow the owner, not move it into a collection, result, channel,
 * struct, closure or alias. Pointer exposure and BytesMut allocation transfers
 * are excluded even though their receiver is borrowed.
 */
predicate borrowingUse(Expr read) {
  exists(RefExpr ref |
    ref.getExpr() = read and not ref.isRaw() and retainsBorrowedOwner(ref)
  )
  or
  exists(MethodCall call, SelfParam self |
    call.getReceiver() = read and
    self = call.getStaticTarget().getSelfParam() and self.isRef() and
    call.getStaticTarget().getCanonicalPath().regexpMatch(
        "<(alloc::(vec::Vec|string::String)|bytes::bytes_mut::BytesMut|\\[\\]|core::str)( as [^>]+)?>::.*") and
    not call.getStaticTarget().getName().getText() =
      ["as_ptr", "as_mut_ptr", "split", "split_to", "split_off", "freeze", "leak"]
  )
}

from LetStmt let, Variable buffer, BlockExpr body, string reset
where
  handWritten(let) and
  let = body.getStmtList().getAStatement() and iterationBody(body) and
  scratchInitializer(let.getInitializer(), reset) and
  buffer.getPat() = let.getPat().(IdentPat) and
  buffer.isMutable() and not buffer.isCaptured() and
  exists(buffer.getAnAccess()) and
  forall(Expr read | read = buffer.getAnAccess() | borrowingUse(read))
select let,
  "[" + scope(let) + "] Scratch buffer `" + buffer.getText() +
    "` is recreated on each iteration and only borrowed by its uses. Consider hoisting it and using " +
    reset + "."
