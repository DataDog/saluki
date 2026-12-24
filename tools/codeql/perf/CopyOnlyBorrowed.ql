/**
 * @name Owned copy that is only borrowed
 * @description A local binds an owned copy (`clone`, `to_vec`, `to_owned`,
 *              `to_path_buf`, `to_string` of text) of data that cannot change
 *              meanwhile, and every use of the local only borrows it. Borrowing
 *              the original avoids the allocation and copy. Clippy's
 *              `redundant_clone` misses this when the original is used again.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/copy-only-borrowed
 * @tags performance
 */

import rust
import codeql.rust.internal.typeinference.Type
import Perf

/** Types whose `clone` is a reference-count bump or a bit copy. */
bindingset[path]
predicate cheapClone(string path) {
  path.regexpMatch("<(core::(u8|u16|u32|u64|u128|usize|i8|i16|i32|i64|i128|isize|f32|f64|bool|char)|&|&mut|alloc::sync::(Arc|Weak)|alloc::rc::(Rc|Weak)|bytes::bytes::Bytes|core::num::nonzero::NonZero|core::time::Duration|std::time::Instant|blake3::Hash|tokio::sync::[\\w:]+) as core::clone::Clone>::clone")
}

/** Holds if `c` makes an owned heap copy of its receiver. */
predicate ownedCopy(MethodCall c) {
  exists(string p | p = c.getStaticTarget().getCanonicalPath() |
    p =
      [
        "<[]>::to_vec", "<core::str as alloc::borrow::ToOwned>::to_owned",
        "<std::path::Path>::to_path_buf", "<std::path::Path as alloc::borrow::ToOwned>::to_owned",
        "<[] as alloc::borrow::ToOwned>::to_owned"
      ]
    or
    // `to_string` copies only when the receiver is already text; on other types it formats.
    p = "<_ as alloc::string::ToString>::to_string" and
    TI::inferType(c.getReceiver()).toString() = ["str", "String"]
    or
    p.matches("% as core::clone::Clone>::clone") and not cheapClone(p)
  )
}

/** Holds if the use `r` only takes a shared borrow of the value. */
predicate sharedBorrowUse(Expr r) {
  exists(RefExpr re | re.getExpr() = r and not re.isMut() and not re.isRaw())
  or
  exists(MethodCall m, SelfParam sp |
    m.getReceiver() = r and sp = m.getStaticTarget().getSelfParam() and sp.isRef() and not sp.isMut()
  )
}

/**
 * Holds if the read `r` leaves its value in place: it projects a field, takes
 * a shared borrow, or reads a shared reference (copying the reference only).
 */
predicate nonMovingRead(Expr r) {
  r = any(FieldExpr fe).getContainer()
  or
  sharedBorrowUse(r)
  or
  TI::inferType(r) instanceof RefSharedType
}

/** Holds if `e` is a plain access of `def` at field path `path`, without borrows or view calls. */
predicate plainAccess(Expr e, Ssa::Definition def, string path) {
  e = def.getARead() and path = ""
  or
  exists(FieldExpr fe, string p |
    fe = e and plainAccess(fe.getContainer(), def, p) and path = p + "." + fe.getIdentifier().getText()
  )
}

/**
 * Holds if `def` is a parameter, so a shared reference it holds cannot
 * conflict with a mutable borrow taken elsewhere in the function.
 */
predicate parameterDefinition(Ssa::Definition def) {
  def.getSourceVariable().getPat() = any(Param p).getPat()
  or
  exists(def.getSourceVariable().getSelfParam())
}

/**
 * Holds if `e` reads data at `path` from an immutable local or parameter, and
 * no access to that data, an enclosing field, or a field within it moves or
 * mutably borrows it. The original then stays valid and unchanged for as
 * long as a copy of it could be borrowed instead. A shared reference counts
 * only when it is a parameter: a local reference may come from a variable
 * that is mutated while the copy is alive.
 */
predicate stableSource(Expr e) {
  exists(Ssa::Definition def, string path |
    sameDataAccess(e, def, path) and
    not def.getSourceVariable().isMutable() and
    (TI::inferType(def.getARead()) instanceof RefSharedType implies parameterDefinition(def)) and
    forall(Expr acc, string q | plainAccess(acc, def, q) and overlaps(path, q) |
      nonMovingRead(acc) and not TI::inferType(acc) instanceof RefMutType
    )
  )
}

/** Holds if field path `p` equals `q` or one encloses the other. */
bindingset[p, q]
predicate overlaps(string p, string q) {
  p = q or p.prefix(q.length() + 1) = q + "." or q.prefix(p.length() + 1) = p + "."
}

from LetStmt let, MethodCall copy, Ssa::WriteDefinition def, Variable v
where
  handWritten(let) and
  copy = let.getInitializer() and
  ownedCopy(copy) and
  stableSource(copy.getReceiver()) and
  def.getWriteAccess() = let.getPat().(IdentPat).getName() and
  v = def.getSourceVariable() and
  not v.isMutable() and
  not v.isCaptured() and
  exists(def.getARead()) and
  forall(Expr r | r = def.getARead() | sharedBorrowUse(r)) and
  not exists(Ssa::PhiDefinition phi | phi.getAnInput() = def)
select copy,
  "[" + scope(copy) + "] `" + v.getText() + "` owns a copy (" +
    copy.getStaticTarget().getCanonicalPath() + ") but every use only borrows it."
