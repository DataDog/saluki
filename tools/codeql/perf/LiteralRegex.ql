/**
 * @name Literal regex hidden behind a helper
 * @description A regex receives a literal pattern across a function boundary and
 *              is used only by literal-compatible searches. Direct and constant
 *              constructors, including lazy initializers, belong to Clippy's
 *              trivial_regex lint and are deliberately excluded.
 * @kind problem
 * @problem.severity recommendation
 * @precision medium
 * @id saluki/perf/literal-regex
 * @tags performance
 */

import rust
import codeql.rust.dataflow.DataFlow
import Perf

predicate regexConstructor(Call c) {
  c.getStaticTarget().getCanonicalPath()
      .regexpMatch("<regex::(regex::string::Regex|builders::string::RegexBuilder)>::new")
}

/** Decode one Rust string escape; unsupported hex/Unicode escapes are omitted. */
bindingset[body, pos]
predicate rustCharacter(string body, int pos, string ch, int width) {
  pos < body.length() and
  (
    body.charAt(pos) != "\\" and ch = body.charAt(pos) and width = 1
    or
    body.charAt(pos) = "\\" and width = 2 and
    (
      body.charAt(pos + 1) = "\\" and ch = "\\"
      or body.charAt(pos + 1) = "\"" and ch = "\""
      or body.charAt(pos + 1) = "n" and ch = "\n"
      or body.charAt(pos + 1) = "r" and ch = "\r"
      or body.charAt(pos + 1) = "t" and ch = "\t"
    )
  )
}

string ordinaryBody(StringLiteralExpr literal) {
  literal.getTextValue().charAt(0) = "\"" and
  result = literal.getTextValue().substring(1, literal.getTextValue().length() - 1)
}

/** Reach token boundaries without recursively constructing new strings. */
predicate decodedPosition(StringLiteralExpr literal, int pos) {
  exists(ordinaryBody(literal)) and pos = 0
  or
  exists(int previous, int width |
    decodedPosition(literal, previous) and
    rustCharacter(ordinaryBody(literal), previous, _, width) and pos = previous + width
  )
}

string literalValue(StringLiteralExpr literal) {
  exists(string raw | raw = literal.getTextValue() |
    raw.regexpMatch("(?s)r#*\".*\"#*") and
    result = raw.regexpCapture("(?s)r#*\"(.*)\"#*", 1)
  )
  or
  exists(string body | body = ordinaryBody(literal) |
    decodedPosition(literal, body.length()) and
    result = concat(int pos, string ch |
      decodedPosition(literal, pos) and rustCharacter(body, pos, ch, _)
    | ch, "" order by pos)
  )
}

/** Literal regex tokens, including escaped punctuation and control characters. */
bindingset[body]
predicate literalBody(string body) {
  body.regexpMatch("([^\\\\.^$|?*+()\\[\\]{}]|\\\\[\\\\.^$|?*+()\\[\\]{}nrt])+")
}

bindingset[pattern]
string replacement(string pattern) {
  literalBody(pattern) and result = "str::contains/find/replace/split"
  or
  pattern.charAt(0) = "^" and
  literalBody(pattern.substring(1, pattern.length())) and result = "str::starts_with"
  or
  pattern.charAt(0) = "^" and pattern.charAt(pattern.length() - 1) = "$" and
  literalBody(pattern.substring(1, pattern.length() - 1)) and result = "str equality"
}

module PatternConfig implements DataFlow::ConfigSig {
  predicate isSource(DataFlow::Node n) { n.asExpr() instanceof StringLiteralExpr }
  predicate isSink(DataFlow::Node n) {
    n.asExpr() = any(Call c | regexConstructor(c)).getPositionalArgument(0)
  }
  DataFlow::FlowFeature getAFeature() { result instanceof DataFlow::FeatureHasSourceCallContext }
}

module PatternFlow = DataFlow::Global<PatternConfig>;

/** These operations preserve the constructed regex through Result and builders. */
predicate adapter(MethodCall m) {
  m.getStaticTarget().getCanonicalPath()
      .regexpMatch("<core::result::Result>::(unwrap|expect)")
  or
  m.getStaticTarget().getCanonicalPath() = "<regex::builders::string::RegexBuilder>::build"
}

module UseConfig implements DataFlow::ConfigSig {
  predicate isSource(DataFlow::Node n) { regexConstructor(n.asExpr()) }
  predicate isSink(DataFlow::Node n) {
    n.asExpr() = any(MethodCall m).getReceiver()
    or n.asExpr() = any(Call c).getPositionalArgument(_)
  }
  predicate isAdditionalFlowStep(DataFlow::Node before, DataFlow::Node after) {
    exists(MethodCall m | adapter(m) |
      before.asExpr() = m.getReceiver() and after.asExpr() = m
    )
  }
  DataFlow::FlowFeature getAFeature() { result instanceof DataFlow::FeatureHasSourceCallContext }
}

module UseFlow = DataFlow::Global<UseConfig>;

DataFlow::Node expressionNode(Expr expr) { result.asExpr() = expr }

DataFlow::Node parameterNode(Param parameter) { result.asParameter() = parameter }

bindingset[alternative]
predicate literalConsumer(MethodCall m, string alternative) {
  m.getStaticTarget().getCanonicalPath()
      .regexpMatch("<regex::regex::string::Regex>::(is_match|find|replace|replace_all|split)") and
  // Anchored find/replace/split need more than substituting a str method.
  (alternative = "str::contains/find/replace/split" or
    m.getStaticTarget().getName().getText() = "is_match")
}

from Call constructor, StringLiteralExpr literal, MethodCall use, string alternative
where
  regexConstructor(constructor) and handWritten(constructor) and
  alternative = replacement(literalValue(literal)) and
  // A parameter-dependent helper is outside Clippy's constant-expression check.
  // This also excludes ordinary LazyLock/OnceLock/lazy_static literal constructors.
  literal.getEnclosingCallable() != constructor.getEnclosingCallable() and
  exists(Param parameter |
    parameter.getEnclosingCallable() = constructor.getEnclosingCallable() and
    DataFlow::localFlow(parameterNode(parameter),
      expressionNode(constructor.getPositionalArgument(0)))
  ) and
  PatternFlow::flow(expressionNode(literal),
    expressionNode(constructor.getPositionalArgument(0))) and
  literalConsumer(use, alternative) and
  UseFlow::flow(expressionNode(constructor), expressionNode(use.getReceiver())) and
  not exists(MethodCall other |
    UseFlow::flow(expressionNode(constructor), expressionNode(other.getReceiver())) and
    not adapter(other) and not literalConsumer(other, alternative)
  ) and
  not exists(Call other, Expr argument |
    argument = other.getPositionalArgument(_) and
    UseFlow::flow(expressionNode(constructor), expressionNode(argument)) and
    not inRepo(other.getStaticTarget())
  )
select constructor,
  "[" + scope(constructor) + "] Literal pattern from $@ reaches a regex helper used by $@; consider " +
    alternative + ", preserving replacement and empty-match semantics.",
  literal, "this literal", use, "this search"
