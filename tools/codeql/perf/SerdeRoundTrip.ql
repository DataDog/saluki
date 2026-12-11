/**
 * @name Serialization round trip
 * @description A value is encoded and then decoded again with the same codec,
 *              decoded and re-encoded with the same codec, or detoured through
 *              a `serde_json::Value` tree on the way to or from bytes. The
 *              intermediate representation does work the consumer does not need.
 * @kind path-problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/serde-round-trip
 * @tags performance
 */

import rust
import codeql.rust.dataflow.TaintTracking
import Perf

/** Codec steps that produce a representation another step consumes. */
predicate producer(Call c, string kind, string family) {
  primitiveCall(c, kind, family, _) and kind = ["encode", "decode", "to-value"]
}

predicate consumer(Call c, string kind, string family, Expr data) {
  primitiveCall(c, kind, family, data) and kind = ["encode", "decode", "from-value"]
}

/** The round trips worth reporting, with a short description of each. */
bindingset[src, dst]
string roundTrip(string src, string dst) {
  src = "encode" and dst = "decode" and result = "encoded then decoded back"
  or
  src = "decode" and dst = "encode" and result = "decoded then re-encoded"
  or
  src = "to-value" and dst = "encode" and result = "built a Value tree only to encode it"
  or
  src = "to-value" and dst = "from-value" and result = "converted through a Value tree"
  or
  src = "decode" and dst = "from-value" and result = "decoded to a Value tree, then converted"
}

module RoundTripConfig implements DataFlow::StateConfigSig {
  /** The producing step's kind and family. */
  class FlowState = string;

  predicate isSource(DataFlow::Node n, FlowState s) {
    exists(Call c, string kind, string family |
      producer(c, kind, family) and n.asExpr() = c and s = kind + "/" + family
    )
  }

  predicate isSink(DataFlow::Node n, FlowState s) {
    exists(string src, string dst, string family |
      consumer(_, dst, family, n.asExpr()) and
      src = ["encode", "decode", "to-value"] and
      exists(roundTrip(src, dst)) and
      s = src + "/" + family
    )
  }

  /**
   * An edit turns the round trip into a transformation: a value decoded,
   * changed through `&mut` or rebuilt by a first-party `self` method, and
   * re-encoded is new data.
   */
  predicate isBarrier(DataFlow::Node n) {
    exists(MethodCall m | mutatesReceiver(m) | readOrUpdate(n, m.getReceiver()))
    or
    exists(RefExpr arg | arg = any(Call c).getPositionalArgument(_) and arg.isMut() |
      readOrUpdate(n, [arg, arg.getExpr()])
    )
    or
    exists(MethodCall m, SelfParam sp |
      sp = m.getStaticTarget().getSelfParam() and not sp.isRef() and inRepo(sp)
    |
      n.asExpr() = m
    )
  }
}

predicate mutatesReceiver(MethodCall m) {
  exists(SelfParam sp | sp = m.getStaticTarget().getSelfParam() | sp.isRef() and sp.isMut())
}

/**
 * Holds if variable `v` is edited in place: a `&mut self` call, `&mut` borrow,
 * or field assignment. A mutable borrow starts a new SSA definition, so the
 * edit is tracked per variable rather than per definition.
 */
predicate edited(Variable v) {
  exists(Expr target, Ssa::Definition def |
    target = any(MethodCall m | mutatesReceiver(m)).getReceiver()
    or
    target = any(RefExpr r | r.isMut()).getExpr()
    or
    target = any(AssignmentOperation a).getLhs()
  |
    sameDataAccess(target, def, _) and v = def.getSourceVariable()
  )
}

/** Holds if `e` is the producing call `p`, possibly under `?` and result adapters (`expect`, `context`, ...). */
predicate wrapsProducer(Expr e, Call p) {
  e = p and producer(p, _, _)
  or
  wrapsProducer(e.(TryExpr).getExpr(), p)
  or
  exists(MethodCallExpr m | m = e |
    m.getIdentifier().getText() = ["expect", "unwrap", "context", "with_context", "map_err"] and
    wrapsProducer(m.getReceiver(), p)
  )
}

/** Holds if the local the producing call `p` initializes is edited in place. */
predicate editedAfterProduction(Call p) {
  exists(Ssa::WriteDefinition def, Expr init |
    def.assigns(init) and wrapsProducer(init, p) and edited(def.getSourceVariable())
  )
}

/** Holds if the local the consumer reads as `data` is edited in place. */
predicate editedBeforeConsumption(Expr data) {
  exists(Ssa::Definition def | sameDataAccess(data, def, _) and edited(def.getSourceVariable()))
}

module RoundTripFlow = TaintTracking::GlobalWithState<RoundTripConfig>;

import RoundTripFlow::PathGraph

from
  RoundTripFlow::PathNode source, RoundTripFlow::PathNode sink, Call producerCall, Call consumerCall,
  string src, string dst, string family, string origin
where
  RoundTripFlow::flowPath(source, sink) and
  source.getNode().asExpr() = producerCall and
  producer(producerCall, src, family) and
  consumer(consumerCall, dst, family, sink.getNode().asExpr()) and
  exists(roundTrip(src, dst)) and
  producerCall != consumerCall and
  handWritten(consumerCall) and
  // SSA flow reaches later reads directly from a definition, so barriers on
  // an editing read alone do not cut an edited value; reject it at both ends.
  not editedAfterProduction(producerCall) and
  not editedBeforeConsumption(sink.getNode().asExpr()) and
  // A round trip that starts or ends in a test is usually the test's subject.
  if inTestCode(producerCall) or inTestCode(consumerCall) then origin = "test" else origin = "production"
select consumerCall, source, sink,
  "[" + origin + "] " + family + " data " + roundTrip(src, dst) + ": produced by $@.", producerCall,
  producerCall.getStaticTarget().getCanonicalPath()
