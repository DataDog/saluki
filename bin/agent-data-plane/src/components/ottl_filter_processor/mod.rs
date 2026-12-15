//! OTTL filter processor component.
//!
//! Drops spans when OTTL conditions match, following the [OpenTelemetry filterprocessor] spec.
//! Only span-level conditions (`traces.span`) are implemented; span-event filtering is not.
//!
//! [OpenTelemetry filterprocessor]: https://github.com/open-telemetry/opentelemetry-collector-contrib/tree/release/v0.144.x/processor/filterprocessor

use async_trait::async_trait;
use ottl::{CallbackMap, EnumMap, ExpressionKind, OttlParser, Value};
use saluki_core::accounting::{MemoryBounds, MemoryBoundsBuilder};
use saluki_core::{
    components::{transforms::*, BuildContext},
    data_model::event::trace::{Span, Trace},
    topology::EventsBuffer,
};
use saluki_error::{generic_error, GenericError};
use tracing::{debug, error};

mod span_context;
use span_context::{SpanFilterContext, SpanFilterFamily};

use crate::components::ottl::ErrorMode;

/// Configuration for the OTTL filter processor.
#[derive(Clone, Debug)]
pub struct OttlFilterConfiguration {
    error_mode: ErrorMode,
    span_conditions: Vec<String>,
}

impl OttlFilterConfiguration {
    /// Creates a filter that drops each span matching any of `span_conditions`.
    ///
    /// `error_mode` decides what happens to a span when a condition fails to evaluate.
    pub fn new(error_mode: ErrorMode, span_conditions: Vec<String>) -> Self {
        Self {
            error_mode,
            span_conditions,
        }
    }
}

#[async_trait]
impl SynchronousTransformBuilder for OttlFilterConfiguration {
    /// Builds the OTTL filter transform from the current configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if any OTTL span condition string fails to parse, or parses as something other than a boolean
    /// expression, such as a list literal.
    async fn build(&self, _context: BuildContext) -> Result<Box<dyn SynchronousTransform + Send>, GenericError> {
        let path_resolvers = span_context::span_filter_path_resolvers();
        let editors = CallbackMap::new();
        let converters = CallbackMap::new();
        let enums = EnumMap::new();

        let mut span_parsers = Vec::new();
        for condition in &self.span_conditions {
            let condition = condition.trim();
            if condition.is_empty() {
                continue;
            }
            let parser = ottl::Parser::new(&editors, &converters, &enums, &path_resolvers, condition);

            debug!("Add new parser with condition: \"{}\"", condition);

            parser
                .is_error()
                .map_err(|e| generic_error!("OTTL filter span condition parse error: {}: {}", condition, e))?;
            if parser.expression_kind() != Some(ExpressionKind::BooleanExpression) {
                return Err(generic_error!(
                    "OTTL filter span condition is not a boolean expression: {}",
                    condition
                ));
            }
            span_parsers.push(parser);
        }

        Ok(Box::new(OttlFilter {
            error_mode: self.error_mode,
            span_parsers,
        }))
    }
}

impl MemoryBounds for OttlFilterConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder.minimum().with_single_value::<OttlFilter>("component struct");
    }
}

/// Synchronous transform that drops spans matching OTTL conditions.
pub struct OttlFilter {
    error_mode: ErrorMode,
    span_parsers: Vec<ottl::Parser<SpanFilterFamily>>,
}

impl OttlFilter {
    /// Returns true if the span should be dropped (any condition matched).
    ///
    /// Uses `self.current_trace` (set in `transform_buffer`) to access resource tags.
    fn should_drop_span(&self, trace: &Trace, span: &Span) -> bool {
        if self.span_parsers.is_empty() {
            return false;
        }

        let mut ctx = SpanFilterContext::new(span, &trace.attributes);

        for parser in &self.span_parsers {
            match parser.execute(&mut ctx) {
                Ok(Value::Bool(true)) => {
                    //debug!(span_name = %span.name(), "OTTL filter condition matched; dropping span");
                    return true;
                }
                Ok(Value::Bool(false)) => {
                    //debug!(span_name = %span.name(), "OTTL filter condition NOT matched; keeping span");
                    continue;
                }
                Ok(_) => continue,
                Err(e) => match self.error_mode {
                    ErrorMode::Ignore => {
                        error!(error = %e, "OTTL filter condition error; ignoring");
                    }
                    ErrorMode::Silent => {}
                    ErrorMode::Propagate => {
                        //propagate: The processor returns the error up the pipeline. This will result in the payload
                        // being dropped from the collector.
                        // AZH: The current API of SynchronousTransform::transform_buffer does not propagate errors;
                        //  it only logs them.
                        error!(error = %e, "OTTL filter condition error; dropping span (error_mode=propagate)");
                        return true;
                    }
                },
            }
        }
        false
    }
}

impl SynchronousTransform for OttlFilter {
    fn transform_buffer(&mut self, event_buffer: &mut EventsBuffer) {
        for trace in event_buffer.events_mut::<Trace>() {
            trace.remove_spans(|trace, span| self.should_drop_span(trace, span));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use datadog_agent_config::env_decode::{decode, EnvDecode};
    use saluki_common::collections::FastHashMap;
    use saluki_core::{
        components::{transforms::*, BuildContext},
        data_model::event::{trace::AttributeValue, Event},
        topology::EventsBuffer,
    };
    use stringtheory::MetaString;

    use super::*;
    use crate::components::test_support::{make_span, make_trace};

    fn span_count_in_buffer(buffer: &EventsBuffer) -> usize {
        buffer.events::<Trace>().map(|trace| trace.spans().len()).sum()
    }

    fn test_component_context() -> BuildContext {
        BuildContext::test_transform("ottl_filter")
    }

    fn test_config(value: serde_json::Value) -> OttlFilterConfiguration {
        let root = value.get("ottl_filter_config").cloned().unwrap_or_default();
        let error_mode = match root.get("error_mode").and_then(serde_json::Value::as_str) {
            Some("ignore") => ErrorMode::Ignore,
            Some("silent") => ErrorMode::Silent,
            _ => ErrorMode::Propagate,
        };
        let span_conditions = root
            .pointer("/traces/span")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect();
        OttlFilterConfiguration::new(error_mode, span_conditions)
    }

    /// When `ottl_filter_config` is absent, config defaults to empty conditions and no spans are dropped.
    #[tokio::test]
    async fn absent_configuration_leaves_spans_unchanged() {
        let ottl_config = test_config(serde_json::json!({}));
        let ctx = test_component_context();
        let mut transform = ottl_config.build(ctx).await.expect("build should succeed");
        let span = make_span(1, 1, HashMap::from([("a".into(), "b".into())]));
        let trace = make_trace(vec![span], None);
        let mut buffer = EventsBuffer::default();
        assert!(buffer.try_push(Event::Trace(trace)).is_none());
        transform.transform_buffer(&mut buffer);
        assert_eq!(span_count_in_buffer(&buffer), 1, "default config must not drop spans");
    }

    /// When a span condition string is invalid OTTL syntax, `build` returns an error.
    #[tokio::test]
    async fn build_invalid_condition_returns_error() {
        let cfg_json = serde_json::json!({
            "ottl_filter_config": {
                "traces": { "span": ["syntax error !!"] }
            }
        });
        let ottl_config = test_config(cfg_json);
        let ctx = test_component_context();
        let result = ottl_config.build(ctx).await;
        assert!(result.is_err(), "invalid OTTL condition must make build fail");
    }

    /// A condition that starts with a list literal is valid OTTL, so `build` accepts it.
    #[tokio::test]
    async fn build_accepts_condition_that_starts_with_a_list_literal() {
        for condition in [
            r#"["prod"]==[attributes["env"]]"#,
            r#"["a"] != attributes["x"]"#,
            r#"[1,2] == attributes["y"]"#,
        ] {
            let ottl_config = test_config(serde_json::json!({
                "ottl_filter_config": { "traces": { "span": [condition] } }
            }));
            let result = ottl_config.build(test_component_context()).await;
            assert!(result.is_ok(), "condition `{condition}` must parse: {:?}", result.err());
        }
    }

    /// A condition that is not a boolean expression makes `build` fail and names the condition. Such a value is a typo,
    /// for example a JSON array with a trailing comma. If it built, the filter would ignore the non-boolean result and
    /// keep every span.
    #[tokio::test]
    async fn build_rejects_a_condition_that_is_not_a_boolean_expression() {
        for condition in [
            r#"["true", ]"#,
            r#"["a","b"]"#,
            "[true]",
            "[]",
            r#""probe""#,
            "5",
            "nil",
            r#"attributes["a"] + 1"#,
            r#"set(attributes["a"], "b")"#,
        ] {
            let ottl_config = test_config(serde_json::json!({
                "ottl_filter_config": { "traces": { "span": [condition] } }
            }));
            let error = match ottl_config.build(test_component_context()).await {
                Ok(_) => panic!("`{condition}` must make build fail"),
                Err(error) => format!("{error:#}"),
            };
            let expected = format!("is not a boolean expression: {condition}");
            assert!(
                error.contains(&expected),
                "`{condition}` must fail with `{expected}`, got: {error}"
            );
        }
    }

    /// A malformed list that does not parse at all makes `build` fail too.
    #[tokio::test]
    async fn build_rejects_a_malformed_list() {
        let ottl_config = test_config(serde_json::json!({
            "ottl_filter_config": { "traces": { "span": [r#"["a" "b"]"#] } }
        }));
        assert!(ottl_config.build(test_component_context()).await.is_err());
    }

    /// Every form of boolean expression builds: a literal, a comparison, `and`, `or`, `not` and parentheses.
    #[tokio::test]
    async fn build_accepts_boolean_expressions() {
        for condition in [
            "true",
            r#"attributes["a"] == "x""#,
            r#"attributes["a"] == "x" or attributes["b"] == "y""#,
            r#"attributes["a"] == "x" and attributes["b"] != "y""#,
            r#"not (attributes["a"] == "x")"#,
            r#"(attributes["a"] == "x" or attributes["b"] == "y") and resource.attributes["c"] == "z""#,
        ] {
            let ottl_config = test_config(serde_json::json!({
                "ottl_filter_config": { "traces": { "span": [condition] } }
            }));
            let result = ottl_config.build(test_component_context()).await;
            assert!(result.is_ok(), "condition `{condition}` must build: {:?}", result.err());
        }
    }

    /// The environment examples of the README build. The JSON array has two conditions, and the bare value has one with
    /// spaces.
    #[tokio::test]
    async fn the_environment_examples_of_the_readme_build() {
        let json_array = r#"["attributes[\"http.route\"] == \"GET /x\"", "attributes[\"probe\"] == \"drop\""]"#;
        let bare = r#"attributes["http.route"] == "GET /x""#;
        for (raw, expected) in [
            (
                json_array,
                vec![
                    r#"attributes["http.route"] == "GET /x""#,
                    r#"attributes["probe"] == "drop""#,
                ],
            ),
            (bare, vec![bare]),
        ] {
            let decoded = decode(raw, EnvDecode::JsonArrayOrSingleString).unwrap();
            let conditions: Vec<String> = serde_json::from_value(decoded).unwrap();
            assert_eq!(conditions, expected);

            let result = OttlFilterConfiguration::new(ErrorMode::Propagate, conditions)
                .build(test_component_context())
                .await;
            assert!(result.is_ok(), "`{raw}` must build: {:?}", result.err());
        }
    }

    /// Multiple valid conditions in `traces.span` are all parsed; filter uses OR semantics (any match drops the span).
    #[tokio::test]
    async fn build_multiple_conditions_all_parsed() {
        let cfg_json = serde_json::json!({
            "ottl_filter_config": {
                "traces": {
                    "span": [
                        "attributes[\"a\"] == \"x\"",
                        "resource.attributes[\"host.name\"] == \"localhost\""
                    ]
                }
            }
        });
        let ottl_config = test_config(cfg_json);
        let ctx = test_component_context();
        let mut transform = ottl_config.build(ctx).await.expect("build must succeed");
        let span_match_first = make_span(1, 1, HashMap::from([("a".into(), "x".into())]));
        let trace1 = make_trace(vec![span_match_first], None);
        let mut buffer = EventsBuffer::default();
        assert!(buffer.try_push(Event::Trace(trace1)).is_none());
        transform.transform_buffer(&mut buffer);
        assert_eq!(
            span_count_in_buffer(&buffer),
            0,
            "first condition matches -> span dropped"
        );
        let span_match_second = make_span(2, 1, HashMap::new());
        let trace2 = make_trace(vec![span_match_second], Some(vec!["host.name:localhost"]));
        assert!(buffer.try_push(Event::Trace(trace2)).is_none());
        transform.transform_buffer(&mut buffer);
        assert_eq!(
            span_count_in_buffer(&buffer),
            0,
            "second condition matches -> span dropped"
        );
    }

    /// With no conditions configured, no span is dropped.
    #[tokio::test]
    async fn should_drop_span_empty_parsers_returns_false() {
        let ottl_config = test_config(serde_json::json!({}));
        let ctx = test_component_context();
        let mut transform = ottl_config.build(ctx).await.unwrap();
        let span = make_span(1, 1, HashMap::from([("drop".into(), "me".into())]));
        let trace = make_trace(vec![span], None);
        let mut buffer = EventsBuffer::default();
        assert!(buffer.try_push(Event::Trace(trace)).is_none());
        transform.transform_buffer(&mut buffer);
        assert_eq!(span_count_in_buffer(&buffer), 1);
    }

    /// When the condition evaluates to true for a span, that span is dropped.
    #[tokio::test]
    async fn should_drop_span_condition_true_drops() {
        let cfg_json = serde_json::json!({
            "ottl_filter_config": { "traces": { "span": ["attributes[\"env\"] == \"drop\""] } }
        });
        let ottl_config = test_config(cfg_json);
        let ctx = test_component_context();
        let mut transform = ottl_config.build(ctx).await.unwrap();
        let span = make_span(1, 1, HashMap::from([("env".into(), "drop".into())]));
        let trace = make_trace(vec![span], None);
        let mut buffer = EventsBuffer::default();
        assert!(buffer.try_push(Event::Trace(trace)).is_none());
        transform.transform_buffer(&mut buffer);
        assert_eq!(span_count_in_buffer(&buffer), 0);
    }

    /// When the condition evaluates to false for a span, that span is kept.
    #[tokio::test]
    async fn should_drop_span_condition_false_keeps() {
        let cfg_json = serde_json::json!({
            "ottl_filter_config": { "traces": { "span": ["attributes[\"env\"] == \"drop\""] } }
        });
        let ottl_config = test_config(cfg_json);
        let ctx = test_component_context();
        let mut transform = ottl_config.build(ctx).await.unwrap();
        let span = make_span(1, 1, HashMap::from([("env".into(), "keep".into())]));
        let trace = make_trace(vec![span], None);
        let mut buffer = EventsBuffer::default();
        assert!(buffer.try_push(Event::Trace(trace)).is_none());
        transform.transform_buffer(&mut buffer);
        assert_eq!(span_count_in_buffer(&buffer), 1);
    }

    /// Conditions on `resource.attributes` match trace resource tags; matching span is dropped, non-matching kept.
    #[tokio::test]
    async fn should_drop_span_resource_attributes() {
        let cfg_json = serde_json::json!({
            "ottl_filter_config": { "traces": { "span": ["resource.attributes[\"host.name\"] == \"localhost\""] } }
        });
        let ottl_config = test_config(cfg_json);
        let ctx = test_component_context();
        let mut transform = ottl_config.build(ctx).await.unwrap();
        let span = make_span(1, 1, HashMap::new());
        let trace = make_trace(vec![span], Some(vec!["host.name:localhost"]));
        let mut buffer = EventsBuffer::default();
        assert!(buffer.try_push(Event::Trace(trace)).is_none());
        transform.transform_buffer(&mut buffer);
        assert_eq!(span_count_in_buffer(&buffer), 0);
        let span2 = make_span(2, 1, HashMap::new());
        let trace2 = make_trace(vec![span2], Some(vec!["host.name:other"]));
        assert!(buffer.try_push(Event::Trace(trace2)).is_none());
        transform.transform_buffer(&mut buffer);
        assert_eq!(span_count_in_buffer(&buffer), 1);
    }

    /// Multiple conditions are combined with OR: span is dropped if any condition is true; kept only if all are false.
    #[tokio::test]
    async fn should_drop_span_or_semantics() {
        let cfg_json = serde_json::json!({
            "ottl_filter_config": {
                "traces": {
                    "span": [
                        "attributes[\"first\"] == \"no\"",
                        "attributes[\"second\"] == \"yes\""
                    ]
                }
            }
        });
        let ottl_config = test_config(cfg_json);
        let ctx = test_component_context();
        let mut transform = ottl_config.build(ctx).await.unwrap();
        let span_first_false_second_true = make_span(
            1,
            1,
            HashMap::from([("first".into(), "no".into()), ("second".into(), "yes".into())]),
        );
        let trace = make_trace(vec![span_first_false_second_true], None);
        let mut buffer = EventsBuffer::default();
        assert!(buffer.try_push(Event::Trace(trace)).is_none());
        transform.transform_buffer(&mut buffer);
        assert_eq!(span_count_in_buffer(&buffer), 0);
        let span_both_false = make_span(
            2,
            1,
            HashMap::from([("first".into(), "x".into()), ("second".into(), "y".into())]),
        );
        let trace2 = make_trace(vec![span_both_false], None);
        assert!(buffer.try_push(Event::Trace(trace2)).is_none());
        transform.transform_buffer(&mut buffer);
        assert_eq!(span_count_in_buffer(&buffer), 1);
    }

    /// Path used as condition returns non-bool → OTTL errors; with `error_mode: ignore` the span is kept.
    #[tokio::test]
    async fn should_drop_span_non_bool_result_keeps() {
        let cfg_json = serde_json::json!({
            "ottl_filter_config": {
                "error_mode": "ignore",
                "traces": { "span": ["attributes[\"x\"]"] }
            }
        });
        let ottl_config = test_config(cfg_json);
        let ctx = test_component_context();
        let mut transform = ottl_config.build(ctx).await.unwrap();
        let span = make_span(1, 1, HashMap::from([("x".into(), "value".into())]));
        let trace = make_trace(vec![span], None);
        let mut buffer = EventsBuffer::default();
        assert!(buffer.try_push(Event::Trace(trace)).is_none());
        transform.transform_buffer(&mut buffer);
        assert_eq!(
            span_count_in_buffer(&buffer),
            1,
            "path returning non-bool errors; ignore keeps span"
        );
    }

    /// When a condition errors, `error_mode` decides the span's fate: ignore/silent keep it, propagate drops
    /// it. One case per `ErrorMode` arm.
    #[tokio::test]
    async fn error_mode_controls_span_fate_when_a_condition_errors() {
        struct Case {
            error_mode: &'static str,
            expected_span_count: usize,
        }

        let cases = [
            Case {
                error_mode: "ignore",
                expected_span_count: 1,
            },
            Case {
                error_mode: "silent",
                expected_span_count: 1,
            },
            Case {
                error_mode: "propagate",
                expected_span_count: 0,
            },
        ];

        for case in cases {
            let cfg_json = serde_json::json!({
                "ottl_filter_config": {
                    "error_mode": case.error_mode,
                    // `x` is a string, so `attributes["x"] > 1` errors during evaluation.
                    "traces": { "span": ["attributes[\"x\"] > 1"] }
                }
            });
            let ottl_config = test_config(cfg_json);
            let mut transform = ottl_config.build(test_component_context()).await.unwrap();
            let span = make_span(1, 1, HashMap::from([("x".into(), "string".into())]));
            let trace = make_trace(vec![span], None);
            let mut buffer = EventsBuffer::default();
            assert!(buffer.try_push(Event::Trace(trace)).is_none());
            transform.transform_buffer(&mut buffer);
            assert_eq!(
                span_count_in_buffer(&buffer),
                case.expected_span_count,
                "error_mode={}",
                case.error_mode
            );
        }
    }

    /// `transform_buffer` removes only spans that match the condition; remaining spans are unchanged and in order.
    #[tokio::test]
    async fn transform_buffer_trace_spans_filtered() {
        let cfg_json = serde_json::json!({
            "ottl_filter_config": { "traces": { "span": ["attributes[\"drop\"] == \"yes\""] } }
        });
        let ottl_config = test_config(cfg_json);
        let ctx = test_component_context();
        let mut transform = ottl_config.build(ctx).await.unwrap();
        let keep1 = make_span(
            1,
            1,
            HashMap::from([("drop".into(), "no".into()), ("label".into(), "keep1".into())]),
        );
        let drop1 = make_span(
            1,
            2,
            HashMap::from([("drop".into(), "yes".into()), ("label".into(), "drop1".into())]),
        );
        let keep2 = make_span(1, 3, HashMap::from([("label".into(), "keep2".into())]));
        let trace = make_trace(vec![keep1, drop1, keep2], None);
        let mut buffer = EventsBuffer::default();
        assert!(buffer.try_push(Event::Trace(trace)).is_none());
        transform.transform_buffer(&mut buffer);
        assert_eq!(span_count_in_buffer(&buffer), 2);
        let remaining_labels: Vec<String> = buffer
            .into_iter()
            .filter_map(|e| match e {
                Event::Trace(t) => Some(t.spans().to_vec()),
                _ => None,
            })
            .flatten()
            .filter_map(|s| {
                s.attributes
                    .iter()
                    .find(|(k, _)| k.as_ref() == "label")
                    .and_then(|(_, v)| match v {
                        AttributeValue::String(sv) => Some(sv.as_ref().to_string()),
                        _ => None,
                    })
            })
            .collect();
        assert_eq!(
            remaining_labels,
            ["keep1", "keep2"],
            "only spans that did not match the condition must remain"
        );
    }

    /// When all spans in a trace match the condition, the trace ends up with zero spans.
    #[tokio::test]
    async fn transform_buffer_all_spans_dropped_trace_empty() {
        let cfg_json = serde_json::json!({
            "ottl_filter_config": { "traces": { "span": ["attributes[\"env\"] == \"drop\""] } }
        });
        let ottl_config = test_config(cfg_json);
        let ctx = test_component_context();
        let mut transform = ottl_config.build(ctx).await.unwrap();
        let s1 = make_span(1, 1, HashMap::from([("env".into(), "drop".into())]));
        let s2 = make_span(1, 2, HashMap::from([("env".into(), "drop".into())]));
        let trace = make_trace(vec![s1, s2], None);
        let mut buffer = EventsBuffer::default();
        assert!(buffer.try_push(Event::Trace(trace)).is_none());
        transform.transform_buffer(&mut buffer);
        assert_eq!(span_count_in_buffer(&buffer), 0);
    }

    /// Returns a span whose attribute `k` holds `value`, which can be of any type.
    fn span_with_attribute(value: AttributeValue) -> Span {
        let mut attributes = FastHashMap::default();
        attributes.insert(MetaString::from("k"), value);
        make_span(1, 1, HashMap::new()).with_attributes(attributes)
    }

    /// Runs a filter with `condition` over a trace of `span`, and returns the number of spans that remain.
    async fn spans_left_by(condition: &str, span: Span) -> usize {
        let cfg_json = serde_json::json!({ "ottl_filter_config": { "traces": { "span": [condition] } } });
        let mut transform = test_config(cfg_json).build(test_component_context()).await.unwrap();
        let mut buffer = EventsBuffer::default();
        assert!(buffer.try_push(Event::Trace(make_trace(vec![span], None))).is_none());
        transform.transform_buffer(&mut buffer);
        span_count_in_buffer(&buffer)
    }

    /// A condition reads the string attributes of a span only. An integer, a float or a boolean attribute has no value
    /// for it, so a condition that equals the value of that attribute is false, and the span stays. The same value as a
    /// string drops the span.
    ///
    /// This pins the gap in #3566: the collector compares the typed value, and drops the typed span. When ADP reads
    /// typed attributes, this test fails on purpose: flip the typed assertion to 0.
    #[tokio::test]
    async fn a_condition_does_not_see_an_attribute_that_is_not_a_string() {
        struct Case {
            name: &'static str,
            condition: &'static str,
            typed: AttributeValue,
            as_string: &'static str,
        }

        let cases = [
            Case {
                name: "int",
                condition: "attributes[\"k\"] == 5",
                typed: AttributeValue::Int(5),
                as_string: "5",
            },
            Case {
                name: "float",
                condition: "attributes[\"k\"] == 1.5",
                typed: AttributeValue::Float(1.5),
                as_string: "1.5",
            },
            Case {
                name: "bool",
                condition: "attributes[\"k\"] == true",
                typed: AttributeValue::Bool(true),
                as_string: "true",
            },
        ];

        for case in cases {
            // TODO(#3566): the collector drops this span.
            assert_eq!(
                spans_left_by(case.condition, span_with_attribute(case.typed)).await,
                1,
                "{}: a typed attribute stays",
                case.name
            );
            // The string compares with a string literal. The condition above compares with a literal of its type.
            let string_condition = format!("attributes[\"k\"] == \"{}\"", case.as_string);
            assert_eq!(
                spans_left_by(
                    &string_condition,
                    span_with_attribute(AttributeValue::String(case.as_string.into()))
                )
                .await,
                0,
                "{}: the same value as a string is dropped",
                case.name
            );
        }
    }

    /// A path other than `attributes` and `resource.attributes` has no resolver, so the condition fails to parse and the
    /// component does not build. No correctness case can use a span name, a kind or a status in a condition.
    ///
    /// Each condition compares with a number or a string, not an enum name, because the component has no enums. An enum
    /// name fails to parse for that reason, and the test would pass without the resolver. The test checks that the error
    /// names the missing resolver.
    ///
    /// This pins the gap in #3568. When the resolvers for these fields land, this test fails on purpose: test what each
    /// condition matches instead.
    // TODO(#3568): the collector reads these fields.
    #[tokio::test]
    async fn a_condition_on_a_span_field_other_than_the_attributes_fails_at_build() {
        for (condition, path) in [
            ("name == \"x\"", "name"),
            ("kind == 2", "kind"),
            ("status.code == 2", "status.code"),
            (
                "resource.dropped_attributes_count == 0",
                "resource.dropped_attributes_count",
            ),
        ] {
            let cfg_json = serde_json::json!({ "ottl_filter_config": { "traces": { "span": [condition] } } });
            let error = match test_config(cfg_json).build(test_component_context()).await {
                Ok(_) => panic!("{condition} must make build fail"),
                Err(error) => format!("{error:#}"),
            };
            let missing_resolver = format!("No PathResolver provided for path \"{path}\"");
            assert!(
                error.contains(&missing_resolver),
                "{condition} must fail on the missing resolver, got: {error}"
            );
        }
    }

    /// The condition of the `adp-config-otlp` integration case has no space, because a list in the environment splits on
    /// whitespace (#3600). It drops the span that it matches.
    #[tokio::test]
    async fn a_condition_with_no_space_builds_and_drops() {
        let condition = "attributes[\"probe\"]==\"drop\"";
        let span = make_span(1, 1, HashMap::from([("probe".into(), "drop".into())]));

        assert_eq!(spans_left_by(condition, span).await, 0);
    }

    /// The conditions of `otlp-traces-ottl-filtering`, which the Agent's collector runs too: a string condition on a
    /// span attribute, a typed one, and one on a resource attribute.
    ///
    /// The typed probe pins the gap in #3566: the collector drops the integer probe of 5, and ADP keeps it.
    #[tokio::test]
    async fn the_conditions_of_the_correctness_case_build_and_drop_the_string_probes_only() {
        let conditions = [
            "attributes[\"container.name\"] == \"app_container_1\"",
            "resource.attributes[\"deployment.environment\"] == \"production\"",
            "attributes[\"probe.drop\"] == \"yes\"",
            "attributes[\"probe.n\"] == 5",
        ];
        let cfg_json = serde_json::json!({
            "ottl_filter_config": { "error_mode": "ignore", "traces": { "span": conditions } }
        });
        let mut transform = test_config(cfg_json).build(test_component_context()).await.unwrap();

        let typed = |key: &str, value: AttributeValue| {
            let mut attributes = FastHashMap::default();
            attributes.insert(MetaString::from(key), value);
            make_span(1, 1, HashMap::new()).with_attributes(attributes)
        };
        let string = |key: &str, value: &str| make_span(1, 1, HashMap::from([(key.into(), value.into())]));
        let probes = [
            // The string probes: dropped and kept.
            (string("probe.drop", "yes"), 0),
            (string("probe.drop", "no"), 1),
            (string("container.name", "app_container_1"), 0),
            (string("container.name", "app_container_2"), 1),
            // The integer probes: the condition on the number is false for both, so neither drops.
            // TODO(#3566): the collector drops this span. Flip it to 0 when ADP reads typed attributes.
            (typed("probe.n", AttributeValue::Int(5)), 1),
            (typed("probe.n", AttributeValue::Int(6)), 1),
        ];
        for (span, expected) in probes {
            let mut buffer = EventsBuffer::default();
            assert!(buffer.try_push(Event::Trace(make_trace(vec![span], None))).is_none());
            transform.transform_buffer(&mut buffer);
            assert_eq!(span_count_in_buffer(&buffer), expected);
        }

        // A resource in the environment of the condition drops its spans, and one without it keeps them.
        for (resource, expected) in [(Some(vec!["deployment.environment:production"]), 0), (None, 1)] {
            let mut buffer = EventsBuffer::default();
            let trace = make_trace(vec![make_span(1, 1, HashMap::new())], resource);
            assert!(buffer.try_push(Event::Trace(trace)).is_none());
            transform.transform_buffer(&mut buffer);
            assert_eq!(span_count_in_buffer(&buffer), expected);
        }
    }
}
