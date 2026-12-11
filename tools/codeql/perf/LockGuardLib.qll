/**
 * Lexical live ranges of mutex guards bound by `let`.
 *
 * A guard is live from the statement after its binding to the end of the
 * enclosing block, unless an explicit `drop(guard)` statement in that block
 * ends it earlier. Temporaries such as `lock().unwrap().insert(..)` and
 * guards moved into another owner are not modeled. Nested closures and async
 * blocks are separate execution scopes and are never covered.
 */

import rust
import Perf

/** Holds if `t` is the canonical path of a guard type, and `kind` names its lock family. */
private predicate guardTypePath(string t, string kind) {
  t = "std::sync::poison::mutex::MutexGuard" and kind = "std"
  or
  t = ["tokio::sync::mutex::MutexGuard", "tokio::sync::mutex::OwnedMutexGuard"] and kind = "tokio"
}

/**
 * Holds if `s` binds a guard of lock family `kind`, by the inferred type of the
 * initializer, so never-read bindings such as `let _guard = ..` count too.
 */
private predicate guardInitializer(LetStmt s, string kind) {
  exists(StructType t |
    t = TI::inferType(s.getInitializer()) and
    guardTypePath(t.getTypeItem().getCanonicalPath(), kind)
  )
}

/** Holds if statement `index` of `block` is `drop(v)` or `std::mem::drop(v)`. */
private predicate dropStatement(StmtList block, int index, Variable v) {
  exists(ExprStmt s, Call c |
    s = block.getStatement(index) and c = s.getExpr() and
    c.getStaticTarget().getCanonicalPath().regexpMatch("(core|std)::mem::drop") and
    c.getPositionalArgument(0) = v.getAnAccess()
  )
}

/** A `let` statement binding a mutex guard to a single variable. */
class GuardBinding extends LetStmt {
  Variable guard;
  StmtList block;
  int index;
  string kind;

  GuardBinding() {
    handWritten(this) and
    guard.getPat() = this.getPat() and
    block.getStatement(index) = this and
    guardInitializer(this, kind)
  }

  Variable getGuard() { result = guard }

  /** Gets `std` or `tokio`. */
  string getKind() { result = kind }

  /** Holds if some statement after the binding and before `limit` drops the guard. */
  bindingset[limit]
  private predicate droppedBefore(int limit) {
    exists(int k | k > index and k < limit and dropStatement(block, k, guard))
  }

  /** Gets a top-level statement or tail expression of the block during which the guard is live. */
  AstNode getALiveRoot() {
    exists(int j | j > index and result = block.getStatement(j) and not this.droppedBefore(j))
    or
    result = block.getTailExpr() and not this.droppedBefore(block.getNumberOfStatements())
  }

  /** Holds if `n` executes in the binding's scope while the guard is live. */
  pragma[nomagic]
  predicate covers(AstNode n) {
    n.getParentNode*() = this.getALiveRoot() and
    n.getEnclosingCfgScope() = this.getEnclosingCfgScope()
  }
}
