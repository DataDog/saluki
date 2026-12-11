/** First-party call graph shared by component reuse and collection-I/O checks. */
import rust
import Perf
import codeql.rust.internal.PathResolution

/** A callback whose API executes its body, rather than merely storing it. */
predicate executingCallback(ClosureExpr closure) {
  exists(Call c |
    closure = c.getAnArgument() and
    (
      c.(MethodCallExpr).getIdentifier().getText() =
        ["map", "filter_map", "flat_map", "for_each", "try_for_each", "then", "and_then", "filter", "retain"]
      or
      c.getStaticTarget().getCanonicalPath().regexpMatch("tokio::(task::.*::)?spawn(_blocking|_local)?")
    )
  )
}

/** Collection traversal, deliberately excluding unconstrained retry/poll loops. */
predicate collectionLoop(AstNode n) {
  handWritten(n) and
  (
    n instanceof ForExpr and not n.(ForExpr).getIterable() instanceof RangeExpr
    or
    exists(WhileExpr w, MethodCallExpr next |
      n = w and next.getParentNode*() = w.getCondition() and
      next.getIdentifier().getText() = ["next", "next_entry", "try_next"]
    )
    or
    exists(ClosureExpr closure, MethodCallExpr c |
      n = closure and closure = c.getAnArgument() and
      c.getIdentifier().getText() =
        ["map", "filter_map", "flat_map", "for_each", "try_for_each", "filter", "retain"]
    )
  )
}

/** The body executed for each traversal step. */
Expr traversalBody(AstNode n) {
  result = n.(LoopingExpr).getLoopBody()
  or
  result = n.(ClosureExpr).getBody()
}

/** A resolved axum endpoint registration is explicit per-request execution evidence. */
predicate requestHandler(Function f) {
  handWritten(f) and
  exists(Call registration, PathExpr reference |
    reference.getParentNode*() = registration.getAnArgument() and
    resolvePath(reference.getPath()) = f and
    registration.getStaticTarget().getCanonicalPath()
        .regexpMatch("axum::routing::method_routing::(get|post|put|delete|patch|head|options|any)")
  )
}

class WorkNode extends AstNode {
  WorkNode() {
    handWritten(this) and
    (this instanceof Call or this instanceof Callable or this instanceof LoopingExpr)
  }
}

/** Explicit call sites make the witness path useful at both abstraction levels. */
predicate workEdge(WorkNode pred, WorkNode succ) {
  exists(Call c, Function f |
    pred = c and succ = f and f = c.getStaticTarget() and exists(f.getBody())
  )
  or
  exists(Callable f, Call c |
    pred = f and succ = c and c.getEnclosingCallable() = f
  )
  or
  exists(LoopingExpr loop, Call c |
    pred = loop and succ = c and
    c.getParentNode+() = loop.getLoopBody() and
    c.getEnclosingCallable() = loop.getEnclosingCallable()
  )
  or
  exists(ClosureExpr closure |
    succ = closure and executingCallback(closure) and
    (
      pred.(Callable) = closure.getParentNode().getEnclosingCallable()
      or
      closure.getParentNode+() = pred.(LoopingExpr).getLoopBody() and
      closure.getParentNode().getEnclosingCallable() = pred.getEnclosingCallable()
    )
  )
}

/** Known reusable components; cheap wrappers around an existing channel are not constructors. */
predicate componentTarget(Function f, string family) {
  exists(string p | p = f.getCanonicalPath() |
    p.regexpMatch("<reqwest::(async_impl|blocking)::client::(Client|ClientBuilder)>::(new|build)") and
    family = "HTTP connection pool"
    or
    p.regexpMatch("<aws_sdk_s3::client::Client>::(new|from_conf)") and family = "S3 client"
    or
    (p.regexpMatch("aws_config::load_.*") or p = "<aws_config::loader::ConfigLoader>::load") and
    family = "AWS configuration/credential chain"
    or
    p = ["<tokio::runtime::builder::Builder>::build", "<tokio::runtime::runtime::Runtime>::new"] and
    family = "Tokio runtime"
    or
    p.regexpMatch("<regex::(regex::string::)?Regex>::new") and family = "compiled regex"
    or
    p.regexpMatch("<tonic::transport::channel::(endpoint::Endpoint|Channel)>::connect(_with_connector)?") and
    family = "gRPC connection"
    or
    p.regexpMatch("hyper::client::conn::http[12]::handshake") and family = "HTTP connection"
    or
    p = "<aws_sdk_s3_transfer_manager::client::Client>::new" and family = "S3 transfer manager"
  )
}
