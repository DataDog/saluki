/**
 * @name Remote or filesystem operation for each collection item
 * @description A collection loop reaches remote or filesystem I/O through first-party calls; review batching and the lifetime of the I/O owner.
 * @kind path-problem
 * @problem.severity recommendation
 * @precision low
 * @id saluki/perf/io-in-loop
 * @tags performance
 */
import rust
import Perf
import ComponentRebuildLib

private predicate ioTarget(Function f, string family, string batching) {
  exists(string p | p = f.getCanonicalPath() |
    p.regexpMatch("<aws_sdk_s3::operation::.*>::send") and family = "S3 request" and
    (if p.matches("%::delete_object::%") then batching = " S3 DeleteObjects can batch deletions."
     else if p.matches("%::put_object::%") then batching = " For directory uploads, the transfer-manager upload_objects API is available."
     else batching = " S3 GET/HEAD has no equivalent general multi-object request.")
    or
    p.regexpMatch("<aws_sdk_s3_transfer_manager::operation::.*>::(initiate|send)") and
    family = "S3 transfer" and batching = " The transfer manager already offers upload_objects/directory batching; check the enclosing owner's scope."
    or
    p.regexpMatch("<reqwest::(async_impl|blocking)::(request::RequestBuilder|client::Client)>::(send|execute)") and
    family = "HTTP request" and batching = " A batch endpoint, if any, is service-specific."
    or
    (
      p.regexpMatch("<tonic::client::grpc::Grpc>::(unary|server_streaming|client_streaming|streaming)")
      or
      // Generated clients live outside first-party bodies, so name their resolved RPCs.
      p.regexpMatch("<containerd_client::services::v1::(tasks_client::TasksClient|containers_client::ContainersClient)>::(get|kill|pause|resume|list_pids|wait)")
      or
      p.regexpMatch("<k8s_cri::v1::runtime_service_client::RuntimeServiceClient>::(version|stop_pod_sandbox|remove_pod_sandbox|list_pod_sandbox|stop_container|remove_container|list_containers)")
    ) and
    family = "gRPC request" and batching = " Check whether the service exposes a batch/streaming RPC."
    or
    (
      p.regexpMatch("(std::fs::|tokio::fs::(read::|read_to_string::|write::|metadata::)?)(read|read_to_string|write|metadata)")
      or
      p.regexpMatch("<(std::fs::(File|OpenOptions)|tokio::fs::(file::File|open_options::OpenOptions))>::(open|metadata|sync_all)")
      or
      p.regexpMatch("<std::fs::File as (alloc::io::read::Read|core::io::write::Write)>::(read|read_to_end|read_to_string|write|write_all)")
    ) and family = "filesystem operation" and
    batching = " Distinct files usually require per-item I/O; check repeated paths, buffering, and the file owner's scope."
  )
}

/** Calls influencing an explicit break are not N+1 traversal candidates. */
bindingset[c, loop]
pragma[inline_late]
private predicate controlsTraversal(Call c, AstNode loop) {
  exists(Expr guard, Expr branch, Expr exit, Expr input, DataFlow::Node value, DataFlow::Node use |
    (
      exists(IfExpr condition | guard = condition.getCondition() and branch = condition.getABranch())
      or
      exists(MatchExpr condition | guard = condition.getScrutinee() and branch = condition.getAnArm().getExpr())
    ) and
    (
      exit.(BreakExpr).getTarget() = loop
      or
      exit instanceof ReturnExpr and exit.getEnclosingCallable() = loop.getEnclosingCallable()
    ) and
    guard.getParentNode+() = traversalBody(loop) and
    exit.getParentNode*() = branch and input.getParentNode*() = guard and
    value.asExpr() = c and use.asExpr() = input and DataFlow::localFlow(value, use)
  )
}

private predicate source(WorkNode n) { collectionLoop(n) }
private predicate sink(WorkNode n, string family, string batching) {
  ioTarget(n.(Call).getStaticTarget(), family, batching)
}

query predicate edges(WorkNode pred, WorkNode succ) {
  workEdge(pred, succ) and
  exists(WorkNode start, WorkNode finish |
    source(start) and sink(finish, _, _) and workEdge*(start, pred) and workEdge*(succ, finish)
  )
}

from WorkNode start, WorkNode finish, string family, string batching
where
  source(start) and sink(finish, family, batching) and workEdge+(start, finish) and
  // Avoid a second alert for each enclosing collection traversal.
  not exists(WorkNode inner |
    source(inner) and inner.getParentNode+() = traversalBody(start) and workEdge+(inner, finish)
  ) and
  // Check both the operation and the first-party call at the traversal boundary.
  not exists(Call boundary |
    boundary.getParentNode+() = traversalBody(start) and
    workEdge*(boundary, finish) and controlsTraversal(boundary, start)
  ) and
  not controlsTraversal(finish.(Call), start)
select start, start, finish,
  "[" + scope(start) + "] This collection traversal reaches a " + family + " at $@ through the shown call chain." + batching,
  finish, "this I/O call"
