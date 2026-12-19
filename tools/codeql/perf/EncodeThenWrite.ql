/**
 * @name Owned encoding whose only consumer is a write
 * @description A JSON, YAML, or protobuf encoding is materialized in an owned
 *              buffer, but all observed uses only forward it to write sinks.
 *              Writer-based encoding can avoid the intermediate buffer when
 *              the codec and destination support it. Streaming changes error
 *              timing and partial-write behavior and needs review.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/encode-then-write
 * @tags performance
 */

import rust
import codeql.rust.dataflow.TaintTracking
import codeql.rust.dataflow.internal.Node as FlowNode
import Perf

/*
 * Adapted from go-critic preferFprint and PMD's materialize-then-stream
 * family, with Rust ownership and whole-use checks instead of a syntactic
 * formatting rewrite. format! and HTTP body construction are not sources.
 */

/** Known external digest programs also consume bytes by writing to stdin. */
predicate externalDigestHelper(Function f) {
  exists(Call command |
    command.getEnclosingCallable() = f and
    command.getStaticTarget().getCanonicalPath() =
      ["<std::process::Command>::new", "<tokio::process::Command>::new"] and
    command.getPositionalArgument(0).(StringLiteralExpr).getTextValue() =
      ["\"sha256sum\"", "\"sha512sum\"", "\"sha1sum\"", "\"md5sum\"", "\"b3sum\""]
  )
}

/** Reuse the shared primitive catalog, but select only owned-buffer encoders. */
predicate ownedEncoder(Call c, string family) {
  primitiveCall(c, "encode", family, _) and handWritten(c) and
  not externalDigestHelper(c.getEnclosingCallable()) and
  c.getStaticTarget().getCanonicalPath().regexpMatch(
    "serde_json::ser::to_(vec|string|vec_pretty|string_pretty)|serde_norway::ser::to_(string|vec)|<prost::message::Message>::encode_to_vec"
  )
}

/** The data operand, not the file name or the writer receiver. */
predicate writeData(Call c, Expr data) {
  c.getStaticTarget().getCanonicalPath() = ["std::fs::write", "tokio::fs::write::write"] and
  data = c.getPositionalArgument(1)
  or
  exists(string p | p = c.getStaticTarget().getCanonicalPath() |
    p = ["<core::io::write::Write>::write_all", "<std::io::Write>::write_all",
      "<tokio::io::util::async_write_ext::AsyncWriteExt>::write_all"] or
    p.matches("% as core::io::write::Write>::write_all")
  ) and data = c.getPositionalArgument(0)
}

/**
 * Every call boundary is checked, even if no flow model propagates through
 * that call. Thus len/hash/comparison/body constructors and unresolved calls
 * reject a source rather than silently looking like write-only consumers.
 */
predicate callUse(Expr data, Call c) {
  data = c.getPositionalArgument(_) or data = c.(MethodCall).getReceiver()
}

/** Buffer views and Result adapters preserve the encoded bytes. */
predicate forwardingCall(Call c, Expr data) {
  data = c.(MethodCall).getReceiver() and
  c.getStaticTarget().getCanonicalPath().regexpMatch(
    "<(alloc::vec::Vec|alloc::string::String|core::str)>::as_(slice|bytes|str)|<core::result::Result>::(unwrap|expect|map_err)|<core::result::Result as anyhow::Context>::(context|with_context)|<_ as core::convert::AsRef>::as_ref"
  )
}

/**
 * First-party helpers are followed interprocedurally. Unknown or declaration-only
 * targets are not assumed to be forwarding helpers.
 */
predicate firstPartyHelper(Call c) {
  inRepo(c.getStaticTarget()) and c.getStaticTarget().hasBody() and
  not externalDigestHelper(c.getStaticTarget())
}

predicate forbiddenUse(Expr data) {
  exists(Call c | callUse(data, c) |
    not writeData(c, data) and not forwardingCall(c, data) and not firstPartyHelper(c)
  )
  or
  // Do not infer an owned buffer is disposable when it escapes or is retained.
  FlowNode::isReturnedValue(data)
  or
  data.getParentNode() instanceof StructExpr
  or
  data.getParentNode() instanceof StructExprField
  or
  data.getParentNode() instanceof TupleExpr
  or
  data.getParentNode() instanceof ArrayExpr
  or
  exists(AssignmentOperation a |
    a.getRhs() = data and not a.getLhs() instanceof PathExpr
  )
  or
  data.(VariableAccess).getVariable().isCaptured()
}

module EncodingConfig implements DataFlow::ConfigSig {
  predicate isSource(DataFlow::Node n) { ownedEncoder(n.asExpr(), _) }

  predicate isSink(DataFlow::Node n) {
    callUse(n.asExpr(), _) or forbiddenUse(n.asExpr())
  }

  // Writes consume bytes, not a new byte representation in their Result.
  predicate isBarrier(DataFlow::Node n) { writeData(n.asExpr(), _) }

  DataFlow::FlowFeature getAFeature() { result instanceof DataFlow::FeatureHasSourceCallContext }
}

module EncodingFlow = TaintTracking::Global<EncodingConfig>;

/**
 * Reusing the encoding for two writes is useful work: streaming each one can
 * serialize twice. Reject multiple consuming call sites within any reached
 * callable, including two calls to the same forwarding helper. This is
 * deliberately conservative for mutually exclusive output branches.
 */
bindingset[source]
pragma[inline_late]
predicate reusedEncoding(DataFlow::Node source) {
  exists(Call c1, Call c2, DataFlow::Node n1, DataFlow::Node n2 |
    c1 != c2 and c1.getEnclosingCallable() = c2.getEnclosingCallable() and
    callUse(n1.asExpr(), c1) and not forwardingCall(c1, n1.asExpr()) and
    callUse(n2.asExpr(), c2) and not forwardingCall(c2, n2.asExpr()) and
    EncodingFlow::flow(source, n1) and EncodingFlow::flow(source, n2)
  )
}

from Call encoder, string family, DataFlow::Node source
where
  ownedEncoder(encoder, family) and
  source.asExpr() = encoder and
  not reusedEncoding(source) and
  exists(DataFlow::Node dst |
    writeData(_, dst.asExpr()) and EncodingFlow::flow(source, dst)
  ) and
  not exists(DataFlow::Node bad |
    forbiddenUse(bad.asExpr()) and EncodingFlow::flow(source, bad)
  )
select encoder,
  "[" + scope(encoder) + "] The owned " + family +
    " encoding only flows to write sinks. Review writer-based encoding (JSON/YAML to_writer; protobuf needs a compatible BufMut destination), preserving error and publication semantics."
