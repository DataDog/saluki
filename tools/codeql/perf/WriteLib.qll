/** Resolved writes, OS-handle receivers, and record-sized buffers for the unbuffered-write queries. */

import rust
import Perf

/** Only unwrap references, never a BufWriter's generic type argument. */
bindingset[path]
predicate referencePath(TI::TypePath path) {
  forall(int i | exists(path.getElement(i)) | path.getElement(i) = getRefTypeParameter(_))
}

predicate osHandle(Expr receiver, string name) {
  exists(TI::TypePath path, StructType t |
    t = TI::inferType(receiver, path) and referencePath(path) and
    name = t.getTypeItem().getCanonicalPath() and
    name = [
      "std::fs::File", "std::net::tcp::TcpStream", "std::os::unix::net::stream::UnixStream",
      "tokio::fs::file::File", "tokio::net::tcp::stream::TcpStream"
    ]
  )
}

predicate writeCall(MethodCall c, string method) {
  exists(string p | p = c.getStaticTarget().getCanonicalPath() |
    method = ["write", "write_all", "write_fmt"] and
    (p = "<core::io::write::Write>::" + method or
     p = "<std::io::Write>::" + method or
     p.matches("% as core::io::write::Write>::" + method) or
     p = "<tokio::io::util::async_write_ext::AsyncWriteExt>::" + method)
  )
}

/** Literal/scalar buffers, not arbitrary bulk buffers or slices of them. */
predicate smallData(Expr data) {
  data instanceof LiteralExpr or data instanceof ArrayListExpr
  or
  smallData(data.(RefExpr).getExpr())
  or
  smallData(data.(ParenExpr).getExpr())
  or
  exists(MethodCallExpr bytes | bytes = data |
    bytes.getIdentifier().getText() = ["to_le_bytes", "to_be_bytes", "to_ne_bytes"]
    or
    bytes.getIdentifier().getText() = ["as_bytes", "as_slice"] and
    smallData(bytes.getReceiver())
  )
}

/** Formatting is record-at-a-time; its runtime size is deliberately not claimed. */
bindingset[c, method]
predicate recordWrite(MethodCall c, string method) {
  method = "write_fmt" or smallData(c.getPositionalArgument(0))
}
