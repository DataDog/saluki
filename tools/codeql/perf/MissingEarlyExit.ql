/**
 * @name Missing early termination after a monotone search result
 * @description A side-effect-free search loop keeps iterating after its only
 *              observable result has reached a value later iterations cannot change.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/missing-early-exit
 * @tags performance
 */

import rust
import Perf
import codeql.rust.internal.typeinference.Type

/** CARAMEL (ICSE 2015): a deliberately conservative effect summary, not a
 * general purity proof. Only finite ranges and known shared-collection for
 * loops are admitted: consuming a user iterator can itself perform observable work.
 */
private predicate sharedIterator(Expr e) {
  exists(MethodCall c |
    c = e and
    c.getStaticTarget().getCanonicalPath() =
      ["<[]>::iter", "<alloc::collections::vec_deque::VecDeque>::iter"]
  )
  or
  exists(RangeExpr range |
    e = range and exists(range.getEnd()) and
    TI::inferType(range.getStart()).toString().regexpMatch("[iu](8|16|32|64|128|size)")
  )
  or
  exists(RefSharedType reference, Type collectionType |
    TI::inferType(e) = reference and
    collectionType =
      TI::inferType(e, TI::TypePath::singleton(reference.getPositionalTypeParameter(0))) and
    (collectionType instanceof SliceType or collectionType instanceof ArrayType or
     collectionType.(StructType).getTypeItem().getCanonicalPath() =
       ["alloc::vec::Vec", "alloc::collections::vec_deque::VecDeque"])
  )
  or
  exists(MethodCall c |
    c = e and
    c.getStaticTarget().getCanonicalPath()
        .regexpMatch("<.*core::iter::traits::iterator::Iterator>::(enumerate|copied|rev)") and
    sharedIterator(c.getReceiver())
  )
}

/** An Option result is monotone only when Some is protected against overwrite.
 * Unconditionally assigning Some(iteration_item) is a last-match search; an
 * early exit would change its value, so it must never be reported.
 */
bindingset[assignment, variable]
pragma[inline_late]
private predicate guardedSome(AssignmentExpr assignment, Variable variable) {
  exists(TupleVariantExpr some, IfExpr guard, MethodCall isNone, Ssa::Definition def |
    some = assignment.getRhs() and
    some.getVariant().getCanonicalPath() = "core::option::Option::Some" and
    assignment.getParentNode+() = guard.getThen() and
    isNone = guard.getCondition() and
    isNone.getStaticTarget().getCanonicalPath() = "<core::option::Option>::is_none" and
    sameDataAccess(isNone.getReceiver(), def, "") and
    def.getSourceVariable() = variable
  )
}

private predicate constantResult(AssignmentExpr assignment, Variable variable, string value) {
  variable = assignment.getLhs().(VariableAccess).getVariable() and
  (
    value = assignment.getRhs().(BooleanLiteralExpr).getTextValue()
    or
    guardedSome(assignment, variable) and value = "Some (first match)"
  )
}

/** Resolved, non-mutating standard primitives. Unknown calls are effects,
 * including I/O, custom predicates, atomics, interior mutation and pushes.
 */
private predicate pureCall(Call c) {
  c.getStaticTarget().getCanonicalPath()
      .regexpMatch("<(core::)?(bool|[iu](8|16|32|64|128|size)|f(32|64)|char|str) as core::cmp::(PartialEq|PartialOrd|Eq|Ord)>::(eq|ne|lt|le|gt|ge|cmp)")
  or
  c.getStaticTarget().getCanonicalPath()
      .regexpMatch("<(core::)?(bool|[iu](8|16|32|64|128|size)) as core::ops::bit::(BitAnd|BitOr|BitXor|Not)>::(bitand|bitor|bitxor|not)")
  or
  c.getStaticTarget().getCanonicalPath() =
    ["<core::option::Option>::is_none", "<core::option::Option>::is_some",
     "<[]>::len", "<[]>::is_empty",
     "<alloc::vec::Vec>::len", "<alloc::vec::Vec>::is_empty", "<core::str>::len",
     "<core::str>::is_empty"]
}

bindingset[loop, variable]
pragma[inline_late]
private predicate otherEffect(ForExpr loop, Variable variable) {
  exists(Call c |
    c.getParentNode+() = loop.getLoopBody() and not pureCall(c)
  )
  or
  exists(AssignmentOperation assignment |
    assignment.getParentNode+() = loop.getLoopBody() and
    not assignment.getLhs().(VariableAccess).getVariable() = variable and
    not assignment.getLhs().(VariableAccess).getVariable().getPat().getParentNode+() =
      loop.getLoopBody()
  )
  or
  exists(RefExpr borrow |
    borrow.getParentNode+() = loop.getLoopBody() and borrow.isMut()
  )
  or
  exists(Expr control |
    control.getParentNode+() = loop.getLoopBody() and
    (control instanceof ReturnExpr or control instanceof BreakExpr or
     control instanceof TryExpr or control instanceof AwaitExpr or
     control instanceof LoopingExpr or control instanceof ClosureExpr)
  )
  or
  // Constructors are not Calls; user-defined Drop can make otherwise unused
  // temporary construction observable. Only the guarded Option is admitted.
  exists(Expr construction |
    construction.getParentNode+() = loop.getLoopBody() and
    (construction instanceof StructExpr or construction instanceof TupleStructExpr or
     construction instanceof TupleVariantExpr and
     construction.(TupleVariantExpr).getVariant().getCanonicalPath() != "core::option::Option::Some")
  )
  or
  // Macro expansions are not a purity summary: logging/assertion/asm macros
  // can hide observable effects even when their calls have no resolved target.
  exists(AstNode expanded |
    expanded.getParentNode+() = loop.getLoopBody() and expanded.isInMacroExpansion()
  )
}

from ForExpr loop, AssignmentExpr assignment, Variable variable, string value
where
  handWritten(loop) and
  sharedIterator(loop.getIterable()) and
  assignment.getParentNode+() = loop.getLoopBody() and
  constantResult(assignment, variable, value) and
  not variable.getPat().getParentNode*() = loop and
  not variable.isCaptured() and
  // Every write in the body must preserve the same terminal value. In
  // particular, a flag reset or a compound update disqualifies the loop.
  not exists(AssignmentOperation other |
    other.getParentNode+() = loop.getLoopBody() and
    other.getLhs().(VariableAccess).getVariable() = variable and
    not constantResult(other.(AssignmentExpr), variable, value)
  ) and
  // Two writes in the same `is_none` branch do not each have their own guard.
  (value != "Some (first match)" or
   not exists(AssignmentOperation other |
     other != assignment and other.getParentNode+() = loop.getLoopBody() and
     other.getLhs().(VariableAccess).getVariable() = variable
   )) and
  not otherEffect(loop, variable) and
  // Require an observable post-loop read; dead flags are a different problem.
  exists(VariableAccess read |
    read.getVariable() = variable and
    read.getEnclosingCfgScope() = loop.getEnclosingCfgScope() and
    read.getLocation().getStartLine() > loop.getLocation().getEndLine()
  )
select assignment,
  "[" + scope(loop) + "] After `" + variable.getText() + "` becomes " + value +
    ", later iterations cannot change the search result and have no modeled effects. " +
    "Consider `break`, `any`, or `find` in $@.", loop, "this loop"
