/**
 * @name Repeated traversal of an invariant collection
 * @description A loop repeatedly linearly searches the same unchanged collection
 *              with a varying probe, directly or through a first-party helper.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/repeated-collection-scan
 * @tags performance
 */

import rust
import Perf

/** CLARITY (PLDI 2015), and Green CodeQL's avoid-list-contains-in-loop.
 * Unlike the latter's lexical check, require an invariant collection and a
 * varying probe. The bound is O(n*m), not necessarily O(n^2). This is not
 * Clippy's manual_contains: equality-only iter().any() is excluded below.
 */
private class Iteration extends Expr {
  Iteration() {
    this instanceof LoopingExpr
    or
    exists(Call c |
      this = c.getAPositionalArgument() and
      this instanceof ClosureExpr and
      (
        c.getStaticTarget().getCanonicalPath()
            .regexpMatch("<.*core::iter::traits::iterator::Iterator>::(for_each|try_for_each|filter|filter_map|map|flat_map|any|all|find|find_map|position)")
        or
        c.getStaticTarget().getCanonicalPath() =
          ["<alloc::vec::Vec>::retain", "<alloc::vec::Vec>::retain_mut",
           "<alloc::collections::vec_deque::VecDeque>::retain"]
      )
    )
  }

  Expr getBody() {
    result = this.(LoopingExpr).getLoopBody()
    or
    result = this.(ClosureExpr).getBody()
  }
}

/** A terminal scan rooted in a slice/Vec/VecDeque shared iterator. */
private predicate iteratorRoot(Expr iterator, Expr collection) {
  exists(MethodCall c |
    c = iterator and
    c.getStaticTarget().getCanonicalPath() =
      ["<[]>::iter", "<alloc::collections::vec_deque::VecDeque>::iter"] and
    collection = c.getReceiver()
  )
  or
  exists(MethodCall c |
    c = iterator and
    c.getStaticTarget().getCanonicalPath()
        .regexpMatch("<.*core::iter::traits::iterator::Iterator>::(copied|cloned|enumerate|rev|filter|map)") and
    iteratorRoot(c.getReceiver(), collection)
  )
}

/** Restrict the Clippy exclusion to whole-element equality, not `x.id == key`.
 * Empty braces and parentheses do not make a manual_contains rewrite new.
 */
private Expr predicateValue(Expr e) {
  result = e and not e instanceof BlockExpr and not e instanceof ParenExpr
  or
  result = predicateValue(e.(ParenExpr).getExpr())
  or
  exists(BlockExpr block |
    block = e and not exists(block.getStmtList().getAStatement()) and
    result = predicateValue(block.getStmtList().getTailExpr())
  )
}

private predicate wholeElement(Expr e, ClosureExpr closure) {
  e.(VariableAccess).getVariable().getParameter().getCallable() = closure
  or
  wholeElement(e.(DerefExpr).getExpr(), closure)
  or
  wholeElement(e.(RefExpr).getExpr(), closure)
  or
  wholeElement(e.(ParenExpr).getExpr(), closure)
}

private predicate manualContains(Expr probe) {
  exists(ClosureExpr closure, EqualsOperation equality, Expr operand |
    closure = probe and equality = predicateValue(closure.getBody()) and
    operand = [equality.getLhs(), equality.getRhs()] and
    wholeElement(operand, closure)
  )
}

/** A scan and its probe (the predicate for iterator consumers). */
private predicate linearScan(Call scan, Expr collection, Expr probe) {
  handWritten(scan) and
  (
    scan.getStaticTarget().getCanonicalPath() =
      ["<[]>::contains", "<alloc::collections::vec_deque::VecDeque>::contains"] and
    collection = scan.(MethodCall).getReceiver() and
    probe = scan.getPositionalArgument(0)
    or
    scan.getStaticTarget().getCanonicalPath()
        .regexpMatch("<.*core::iter::traits::iterator::Iterator>::(find|find_map|position|any|all)") and
    iteratorRoot(scan.(MethodCall).getReceiver(), collection) and
    probe = scan.getPositionalArgument(0) and
    // Clippy's manual_contains owns exactly `iter().any(|x| x == key)`.
    not (
      scan.getStaticTarget().getCanonicalPath().matches("%::any") and
      manualContains(probe)
    ) and
    // An all-of selector list using an existing binary-search index is not
    // a linear membership lookup. Its varying input is the indexed owner,
    // rather than a varying scalar key into this list.
    not (
      scan.getStaticTarget().getCanonicalPath().matches("%::all") and
      exists(Call lookup |
        lookup.getParentNode+() = probe and
        lookup.getStaticTarget().getCanonicalPath()
            .regexpMatch("<\\[\\]>::binary_search(_by(_key)?)?")
      )
    )
    or
    scan.getStaticTarget().getCanonicalPath()
        .regexpMatch("<.*core::iter::traits::iterator::Iterator>::count") and
    exists(MethodCall filter |
      filter = scan.(MethodCall).getReceiver() and
      filter.getStaticTarget().getCanonicalPath() =
        "<core::iter::traits::iterator::Iterator>::filter" and
      iteratorRoot(filter.getReceiver(), collection) and
      probe = filter.getPositionalArgument(0)
    )
  )
}

private predicate inIteration(Iteration iteration, AstNode n) {
  n.getParentNode*() = iteration.getBody() and
  n.getEnclosingCfgScope() = iteration.getBody().getEnclosingCfgScope()
}

/** A probe reads an iteration binding or another per-iteration definition. */
bindingset[iteration, probe]
pragma[inline_late]
private predicate varies(Iteration iteration, Expr probe) {
  exists(VariableAccess read, Variable v |
    read.getParentNode*() = probe and v = read.getVariable() and
    (
      v.getPat().getParentNode*() = iteration.(ForExpr).getPat()
      or
      v.getParameter().getCallable() = iteration.(ClosureExpr)
      or
      v.getPat().getParentNode+() = iteration.getBody()
      or
      exists(Ssa::WriteDefinition def |
        def.getSourceVariable() = v and
        def.getWriteAccess().getParentNode+() = iteration.getBody()
      )
    )
  )
}

/** Writes are checked per variable: mutable borrows create new SSA definitions. */
private predicate mutation(Expr target) {
  target = any(AssignmentOperation a).getLhs()
  or
  target = any(RefExpr r | r.isMut()).getExpr()
  or
  exists(MethodCall m, SelfParam self |
    self = m.getStaticTarget().getSelfParam() and self.isMut() and
    target = m.getReceiver()
  )
  or
  target = any(IndexExpr indexed | mutation(indexed)).getBase()
  or
  target = any(DerefExpr dereference | mutation(dereference)).getExpr()
}

/** Literal lookup tables have no input-sized collection dimension. Do not
 * propose a dynamically allocated index for fixed schema keyword tables.
 */
private predicate literalTable(Expr e) {
  e instanceof ArrayExpr
  or
  literalTable(e.(RefExpr).getExpr())
  or
  literalTable(e.(ParenExpr).getExpr())
  or
  literalTable(e.(BlockExpr).getStmtList().getTailExpr())
  or
  exists(IfExpr conditional |
    conditional = e and literalTable(conditional.getThen()) and literalTable(conditional.getElse())
  )
}

bindingset[iteration, collection]
pragma[inline_late]
private predicate invariant(Iteration iteration, Expr collection) {
  exists(Ssa::Definition def, string field |
    sameDataAccess(collection, def, field) and
    not def.getAnUltimateDefinition().getControlFlowNode().getAstNode().getParentNode*() = iteration and
    not def.getSourceVariable().getPat().getParentNode*() = iteration and
    not exists(Expr init |
      field = "" and
      (init = def.getSourceVariable().getInitializer() or
       def.getAnUltimateDefinition().(Ssa::WriteDefinition).assigns(init)) and
      literalTable(init)
    ) and
    not exists(Expr target |
      mutation(target) and target.getParentNode*() = iteration.getBody() and
      (
        exists(Ssa::Definition editDef, string editField |
          sameDataAccess(target, editDef, editField) and
          editDef.getSourceVariable() = def.getSourceVariable() and
          (field = editField or field.matches(editField + ".%") or editField.matches(field + ".%"))
        )
        or
        target.(VariableAccess).getVariable() = def.getSourceVariable()
      )
    )
  )
}

/** Bounded one-level call summary: preserve collection/parameter identity,
 * including field paths. The scan predicate must read a separate parameter
 * supplied by a varying argument, not merely an unrelated varying argument.
 */
private predicate helperScan(Call invocation, Call scan, Expr collection, Expr callerProbe) {
  exists(Function helper, Expr innerCollection, Expr probe, Ssa::Definition def,
         VariableAccess probeRead, int collectionIndex, int probeIndex |
    helper = invocation.getStaticTarget() and handWritten(helper) and
    linearScan(scan, innerCollection, probe) and
    scan.getEnclosingCallable() = helper and
    sameDataAccess(innerCollection, def, _) and
    (
      def.getSourceVariable().getParameter() = helper.getParam(collectionIndex)
      or
      collectionIndex = -1 and
      def.getSourceVariable().getParameter() = helper.getSelfParam()
    ) and
    collection = argAt(invocation, collectionIndex) and
    not exists(Expr edit, Ssa::Definition editDef |
      mutation(edit) and edit.getEnclosingCallable() = helper and
      sameDataAccess(edit, editDef, _) and
      editDef.getSourceVariable() = def.getSourceVariable()
    ) and
    probeRead.getParentNode*() = probe and
    probeRead.getVariable().getParameter() = helper.getParam(probeIndex) and
    collectionIndex != probeIndex and
    callerProbe = invocation.getPositionalArgument(probeIndex)
  )
}

from Iteration iteration, Call site, Call scan, Expr collection, Expr probe
where
  (
    site = scan and linearScan(scan, collection, probe)
    or
    helperScan(site, scan, collection, probe)
  ) and
  handWritten(site) and inIteration(iteration, site) and
  varies(iteration, probe) and invariant(iteration, collection) and
  // One diagnostic per scan: prefer its innermost relevant iteration.
  not exists(Iteration inner |
    inIteration(inner, site) and inner.getParentNode+() = iteration.getBody() and
    varies(inner, probe) and invariant(inner, collection)
  )
select site,
  "[" + scope(site) + "] Repeated linear search of an unchanged collection with a varying probe " +
    "is an O(n*m) candidate. Consider a HashSet/BTreeSet, an index, or the existing owner. " +
    "The scan is $@ inside $@.", scan, "here", iteration, "this iteration"
