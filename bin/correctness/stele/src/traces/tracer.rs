use datadog_protos::traces as proto;
use datadog_protos::traces::idx as etp_proto;
use ordered_float::OrderedFloat;
use saluki_common::collections::FastHashMap;
use serde::{Deserialize, Serialize};
use stringtheory::MetaString;

#[derive(Clone, Debug, Eq, PartialEq)]
struct WrappedFloat(OrderedFloat<f64>);

impl From<f64> for WrappedFloat {
    fn from(value: f64) -> Self {
        WrappedFloat(OrderedFloat(value))
    }
}

impl<'de> Deserialize<'de> for WrappedFloat {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = f64::deserialize(deserializer)?;
        Ok(WrappedFloat(OrderedFloat(value)))
    }
}

impl Serialize for WrappedFloat {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.0 .0.serialize(serializer)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct AgentMetadata {
    hostname: MetaString,
    env: MetaString,
    tags: FastHashMap<MetaString, MetaString>,
    agent_version: MetaString,
    target_tps: WrappedFloat,
    error_tps: WrappedFloat,
    rare_sampler_enabled: bool,
}

impl From<&proto::AgentPayload> for AgentMetadata {
    fn from(payload: &proto::AgentPayload) -> Self {
        Self {
            hostname: (*payload.hostName).into(),
            env: (*payload.env).into(),
            tags: payload.tags.iter().map(|(k, v)| ((**k).into(), (**v).into())).collect(),
            agent_version: (*payload.agentVersion).into(),
            target_tps: payload.targetTPS.into(),
            error_tps: payload.errorTPS.into(),
            rare_sampler_enabled: payload.rareSamplerEnabled,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct TracerMetadata {
    container_id: MetaString,
    language_name: MetaString,
    language_version: MetaString,
    tracer_version: MetaString,
    runtime_id: MetaString,
    tags: FastHashMap<MetaString, MetaString>,
    env: MetaString,
    hostname: MetaString,
    app_version: MetaString,
}

impl From<&proto::TracerPayload> for TracerMetadata {
    fn from(payload: &proto::TracerPayload) -> Self {
        Self {
            container_id: (*payload.containerID).into(),
            language_name: (*payload.languageName).into(),
            language_version: (*payload.languageVersion).into(),
            tracer_version: (*payload.tracerVersion).into(),
            runtime_id: (*payload.runtimeID).into(),
            tags: normalize_tracer_tags(payload.tags.iter().map(|(k, v)| ((**k).into(), (**v).into())).collect()),
            env: (*payload.env).into(),
            hostname: (*payload.hostname).into(),
            app_version: (*payload.appVersion).into(),
        }
    }
}

impl TracerMetadata {
    fn from_etp_payload(payload: &etp_proto::TracerPayload) -> Self {
        let strings = &payload.strings;
        Self {
            container_id: resolve_ref(strings, payload.containerIDRef),
            language_name: resolve_ref(strings, payload.languageNameRef),
            language_version: resolve_ref(strings, payload.languageVersionRef),
            tracer_version: resolve_ref(strings, payload.tracerVersionRef),
            runtime_id: resolve_ref(strings, payload.runtimeIDRef),
            tags: normalize_tracer_tags(string_attrs_from_etp(&payload.attributes, strings)),
            env: resolve_ref(strings, payload.envRef),
            hostname: resolve_ref(strings, payload.hostnameRef),
            app_version: resolve_ref(strings, payload.appVersionRef),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct TraceChunkMetadata {
    priority: i32,
    origin: MetaString,
    tags: FastHashMap<MetaString, MetaString>,
    dropped_trace: bool,
}

impl From<&proto::TraceChunk> for TraceChunkMetadata {
    fn from(value: &proto::TraceChunk) -> Self {
        Self {
            priority: value.priority,
            origin: (*value.origin).into(),
            tags: value.tags.iter().map(|(k, v)| ((**k).into(), (**v).into())).collect(),
            dropped_trace: value.droppedTrace,
        }
    }
}

impl TraceChunkMetadata {
    fn from_etp_chunk(chunk: &etp_proto::TraceChunk, strings: &[String]) -> Self {
        Self {
            priority: chunk.priority,
            origin: resolve_ref(strings, chunk.originRef),
            tags: string_attrs_from_etp(&chunk.attributes, strings),
            dropped_trace: chunk.droppedTrace,
        }
    }
}

/// A simplified span representation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Span {
    agent_metadata: AgentMetadata,
    tracer_metadata: TracerMetadata,
    trace_chunk_metadata: TraceChunkMetadata,
    service: MetaString,
    name: MetaString,
    resource: MetaString,
    trace_id: u64,
    span_id: u64,
    parent_id: u64,
    start: i64,
    duration: i64,
    error: i32,
    meta: FastHashMap<MetaString, MetaString>,
    metrics: FastHashMap<MetaString, WrappedFloat>,
    type_: MetaString,
    meta_struct: FastHashMap<MetaString, Vec<u8>>,
    span_links: Vec<SpanLink>,
    span_events: Vec<SpanEvent>,
}

impl Span {
    /// Returns the trace ID this span belongs to.
    pub fn trace_id(&self) -> u64 {
        self.trace_id
    }

    /// Returns the ID of this span.
    pub fn span_id(&self) -> u64 {
        self.span_id
    }

    /// Returns the name of the service that emitted this span.
    pub fn service(&self) -> &str {
        &self.service
    }

    /// Returns the operation name of this span.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the resource name of this span.
    pub fn resource(&self) -> &str {
        &self.resource
    }

    /// Returns the value of the metadata entry of the given key, if it exists.
    pub fn get_meta_field(&self, meta_key: &str) -> Option<&str> {
        self.meta.get(meta_key).map(|s| &**s)
    }

    /// Returns the value of the numeric metric of the given key, if it exists.
    pub fn get_metrics_field(&self, metrics_key: &str) -> Option<f64> {
        self.metrics.get(metrics_key).map(|value| value.0 .0)
    }

    /// Returns the sampling priority of the trace chunk that holds this span.
    pub fn priority(&self) -> i32 {
        self.trace_chunk_metadata.priority
    }

    /// Returns whether the trace chunk that holds this span is marked as dropped.
    ///
    /// A chunk marked as dropped still reaches the intake when it holds only the spans of analytics events, or when
    /// error tracking standalone mode forwards a trace without an error.
    pub fn dropped_trace(&self) -> bool {
        self.trace_chunk_metadata.dropped_trace
    }

    /// Returns the value of the tag of the given key on the trace chunk that holds this span, if it exists.
    pub fn chunk_tag(&self, tag_key: &str) -> Option<&str> {
        self.trace_chunk_metadata.tags.get(tag_key).map(|s| &**s)
    }

    /// Returns the environment of the Agent payload that holds this span.
    pub fn agent_env(&self) -> &str {
        &self.agent_metadata.env
    }

    /// Returns the environment of the tracer payload that holds this span.
    pub fn tracer_env(&self) -> &str {
        &self.tracer_metadata.env
    }

    /// Gets all spans from the classic and indexed tracer payloads in the given `AgentPayload`.
    pub fn get_spans_from_agent_payload(payload: &proto::AgentPayload) -> Vec<Self> {
        let agent_metadata = AgentMetadata::from(payload);

        let mut spans = Vec::new();
        for tracer_payload in payload.tracerPayloads() {
            let tracer_metadata = TracerMetadata::from(tracer_payload);

            for trace_chunk in tracer_payload.chunks() {
                let trace_chunk_metadata = TraceChunkMetadata::from(trace_chunk);

                for span in trace_chunk.spans() {
                    let span = Self::from_proto(
                        agent_metadata.clone(),
                        tracer_metadata.clone(),
                        trace_chunk_metadata.clone(),
                        span,
                    );
                    spans.push(span);
                }
            }
        }

        for tracer_payload in payload.idxTracerPayloads() {
            let strings = &tracer_payload.strings;
            let tracer_metadata = TracerMetadata::from_etp_payload(tracer_payload);

            for chunk in &tracer_payload.chunks {
                let trace_chunk_metadata = TraceChunkMetadata::from_etp_chunk(chunk, strings);
                let trace_id = trace_id_low_from_bytes(&chunk.traceID);

                for span in &chunk.spans {
                    spans.push(Self::from_etp_proto(
                        agent_metadata.clone(),
                        tracer_metadata.clone(),
                        trace_chunk_metadata.clone(),
                        span,
                        trace_id,
                        strings,
                    ));
                }
            }
        }

        spans
    }

    fn from_proto(
        agent_metadata: AgentMetadata, tracer_metadata: TracerMetadata, trace_chunk_metadata: TraceChunkMetadata,
        value: &proto::Span,
    ) -> Self {
        let mut span_links = value.spanLinks.iter().map(SpanLink::from).collect::<Vec<_>>();
        span_links.sort_by_key(|link| (link.trace_id, link.trace_id_high, link.span_id));

        let mut span_events = value.spanEvents.iter().map(SpanEvent::from).collect::<Vec<_>>();
        span_events.sort_by_key(|event| event.time_unix_nano);

        Self {
            agent_metadata,
            tracer_metadata,
            trace_chunk_metadata,
            service: (*value.service).into(),
            name: (*value.name).into(),
            resource: (*value.resource).into(),
            trace_id: value.traceID,
            span_id: value.spanID,
            parent_id: value.parentID,
            start: value.start,
            duration: value.duration,
            error: value.error,
            meta: value.meta.iter().map(|(k, v)| ((**k).into(), (**v).into())).collect(),
            metrics: value.metrics.iter().map(|(k, v)| ((**k).into(), (*v).into())).collect(),
            type_: (*value.type_).into(),
            meta_struct: value
                .meta_struct
                .iter()
                .map(|(k, v)| ((**k).into(), v.to_vec()))
                .collect(),
            span_links,
            span_events,
        }
    }

    fn from_etp_proto(
        agent_metadata: AgentMetadata, tracer_metadata: TracerMetadata, trace_chunk_metadata: TraceChunkMetadata,
        span: &etp_proto::Span, trace_id: u64, strings: &[String],
    ) -> Self {
        let (meta, metrics, meta_struct) = split_etp_span_attributes(&span.attributes, strings);

        let mut span_links = span
            .links
            .iter()
            .map(|l| SpanLink::from_etp(l, strings))
            .collect::<Vec<_>>();
        span_links.sort_by_key(|link| (link.trace_id, link.trace_id_high, link.span_id));

        let mut span_events = span
            .events
            .iter()
            .map(|e| SpanEvent::from_etp(e, strings))
            .collect::<Vec<_>>();
        span_events.sort_by_key(|event| event.time_unix_nano);

        Self {
            agent_metadata,
            tracer_metadata,
            trace_chunk_metadata,
            service: resolve_ref(strings, span.serviceRef),
            name: resolve_ref(strings, span.nameRef),
            resource: resolve_ref(strings, span.resourceRef),
            trace_id,
            span_id: span.spanID,
            parent_id: span.parentID,
            start: span.start as i64,
            duration: span.duration as i64,
            error: i32::from(span.error),
            meta,
            metrics,
            type_: resolve_ref(strings, span.typeRef),
            meta_struct,
            span_links,
            span_events,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct SpanLink {
    trace_id: u64,
    trace_id_high: u64,
    span_id: u64,
    attributes: FastHashMap<MetaString, MetaString>,
    tracestate: MetaString,
    flags: u32,
}

impl From<&proto::SpanLink> for SpanLink {
    fn from(value: &proto::SpanLink) -> Self {
        Self {
            trace_id: value.traceID,
            trace_id_high: value.traceID_high,
            span_id: value.spanID,
            attributes: value
                .attributes
                .iter()
                .map(|(k, v)| ((**k).into(), (**v).into()))
                .collect(),
            tracestate: (*value.tracestate).into(),
            flags: value.flags,
        }
    }
}

impl SpanLink {
    fn from_etp(link: &etp_proto::SpanLink, strings: &[String]) -> Self {
        let (trace_id, trace_id_high) = trace_id_parts_from_bytes(&link.traceID);
        Self {
            trace_id,
            trace_id_high,
            span_id: link.spanID,
            attributes: string_attrs_from_etp(&link.attributes, strings),
            tracestate: resolve_ref(strings, link.tracestateRef),
            flags: link.flags,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct SpanEvent {
    time_unix_nano: u64,
    name: MetaString,
    attributes: FastHashMap<MetaString, AttributeAnyValue>,
}

impl From<&proto::SpanEvent> for SpanEvent {
    fn from(value: &proto::SpanEvent) -> Self {
        Self {
            time_unix_nano: value.time_unix_nano,
            name: (*value.name).into(),
            attributes: value
                .attributes
                .iter()
                .map(|(k, v)| ((**k).into(), AttributeAnyValue::from(v)))
                .collect(),
        }
    }
}

impl SpanEvent {
    fn from_etp(event: &etp_proto::SpanEvent, strings: &[String]) -> Self {
        Self {
            // The ETP proto renamed `time_unix_nano` to `time` (same semantics).
            time_unix_nano: event.time,
            name: resolve_ref(strings, event.nameRef),
            attributes: event
                .attributes
                .iter()
                .filter_map(|(k_ref, v)| {
                    let attr = etp_anyvalue_to_event_attr(v, strings)?;
                    Some((resolve_ref(strings, *k_ref), attr))
                })
                .collect(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum AttributeAnyValue {
    String(MetaString),
    Boolean(bool),
    Integer(i64),
    Double(WrappedFloat),
    Array(Vec<AttributeArrayValue>),
}

impl From<&proto::AttributeAnyValue> for AttributeAnyValue {
    fn from(value: &proto::AttributeAnyValue) -> Self {
        let maybe_proto_value_type = value.type_.enum_value().expect("unknown/invalid anyvalue type");
        match maybe_proto_value_type {
            proto::AttributeAnyValueType::STRING_VALUE => AttributeAnyValue::String((*value.string_value).into()),
            proto::AttributeAnyValueType::BOOL_VALUE => AttributeAnyValue::Boolean(value.bool_value),
            proto::AttributeAnyValueType::INT_VALUE => AttributeAnyValue::Integer(value.int_value),
            proto::AttributeAnyValueType::DOUBLE_VALUE => AttributeAnyValue::Double(value.double_value.into()),
            proto::AttributeAnyValueType::ARRAY_VALUE => {
                let mut values = Vec::new();
                if let Some(array_value) = value.array_value.as_ref() {
                    for value in array_value.values.iter() {
                        values.push(AttributeArrayValue::from(value));
                    }
                }
                AttributeAnyValue::Array(values)
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum AttributeArrayValue {
    String(MetaString),
    Boolean(bool),
    Integer(i64),
    Double(WrappedFloat),
}

impl From<&proto::AttributeArrayValue> for AttributeArrayValue {
    fn from(value: &proto::AttributeArrayValue) -> Self {
        let maybe_proto_value_type = value.type_.enum_value().expect("unknown/invalid arrayvalue type");
        match maybe_proto_value_type {
            proto::AttributeArrayValueType::STRING_VALUE => AttributeArrayValue::String((*value.string_value).into()),
            proto::AttributeArrayValueType::BOOL_VALUE => AttributeArrayValue::Boolean(value.bool_value),
            proto::AttributeArrayValueType::INT_VALUE => AttributeArrayValue::Integer(value.int_value),
            proto::AttributeArrayValueType::DOUBLE_VALUE => AttributeArrayValue::Double(value.double_value.into()),
        }
    }
}

// ---------------------------------------------------------------------------
// ETP (Efficient Trace Payload) helpers
// ---------------------------------------------------------------------------

/// Split return type for [`split_etp_span_attributes`]: (meta, metrics, meta struct).
type SpanAttributeSplit = (
    FastHashMap<MetaString, MetaString>,
    FastHashMap<MetaString, WrappedFloat>,
    FastHashMap<MetaString, Vec<u8>>,
);

/// Resolves a string table reference to a `MetaString`.
fn resolve_ref(strings: &[String], r: u32) -> MetaString {
    strings
        .get(r as usize)
        .map(|s| MetaString::from(s.as_str()))
        .unwrap_or_default()
}

/// Extracts the low and high 64-bit halves from a 16-byte big-endian trace ID.
///
/// Returns `(trace_id_low, trace_id_high)`. Both are zero when the byte slice is not 16 bytes.
fn trace_id_parts_from_bytes(bytes: &[u8]) -> (u64, u64) {
    if bytes.len() == 16 {
        let high = u64::from_be_bytes(bytes[..8].try_into().unwrap_or([0u8; 8]));
        let low = u64::from_be_bytes(bytes[8..].try_into().unwrap_or([0u8; 8]));
        (low, high)
    } else {
        (0, 0)
    }
}

/// Returns only the low 64 bits of a 16-byte big-endian trace ID.
fn trace_id_low_from_bytes(bytes: &[u8]) -> u64 {
    trace_id_parts_from_bytes(bytes).0
}

/// Tracer payload tag holding the container's tags as a comma-separated list.
const CONTAINER_TAGS_KEY: &str = "_dd.tags.container";

/// Normalizes tracer payload tags whose encoding doesn't define an order.
///
/// The trace-agent builds `_dd.tags.container` from its tagger, which doesn't return a container's tags in a stable
/// order, so the list is sorted to compare it as a set.
fn normalize_tracer_tags(mut tags: FastHashMap<MetaString, MetaString>) -> FastHashMap<MetaString, MetaString> {
    if let Some(container_tags) = tags.get_mut(CONTAINER_TAGS_KEY) {
        let mut sorted = container_tags.split(',').collect::<Vec<_>>();
        sorted.sort_unstable();
        *container_tags = sorted.join(",").into();
    }
    tags
}

/// Collects only the string-valued entries from a string interned attribute map.
fn string_attrs_from_etp(
    attrs: &std::collections::HashMap<u32, etp_proto::AnyValue>, strings: &[String],
) -> FastHashMap<MetaString, MetaString> {
    attrs
        .iter()
        .filter_map(|(k_ref, v)| {
            let val = match &v.value {
                Some(etp_proto::any_value::Value::StringValueRef(r)) => resolve_ref(strings, *r),
                _ => return None,
            };
            Some((resolve_ref(strings, *k_ref), val))
        })
        .collect()
}

/// Splits a string interned span attribute map into the three stele maps: meta (string), metrics (float),
/// and `meta_struct` (bytes).
fn split_etp_span_attributes(
    attrs: &std::collections::HashMap<u32, etp_proto::AnyValue>, strings: &[String],
) -> SpanAttributeSplit {
    let mut meta = FastHashMap::default();
    let mut metrics = FastHashMap::default();
    let mut meta_struct = FastHashMap::default();

    for (k_ref, v) in attrs {
        let key = resolve_ref(strings, *k_ref);
        match &v.value {
            Some(etp_proto::any_value::Value::StringValueRef(r)) => {
                meta.insert(key, resolve_ref(strings, *r));
            }
            Some(etp_proto::any_value::Value::DoubleValue(f)) => {
                metrics.insert(key, WrappedFloat(OrderedFloat(*f)));
            }
            Some(etp_proto::any_value::Value::IntValue(i)) => {
                metrics.insert(key, WrappedFloat(OrderedFloat(*i as f64)));
            }
            Some(etp_proto::any_value::Value::BoolValue(b)) => {
                meta.insert(key, MetaString::from(if *b { "true" } else { "false" }));
            }
            Some(etp_proto::any_value::Value::BytesValue(b)) => {
                meta_struct.insert(key, b.clone());
            }
            _ => {}
        }
    }
    (meta, metrics, meta_struct)
}

/// Converts an `AnyValue` to a stele `AttributeAnyValue` for use in span events.
fn etp_anyvalue_to_event_attr(v: &etp_proto::AnyValue, strings: &[String]) -> Option<AttributeAnyValue> {
    match &v.value {
        Some(etp_proto::any_value::Value::StringValueRef(r)) => {
            Some(AttributeAnyValue::String(resolve_ref(strings, *r)))
        }
        Some(etp_proto::any_value::Value::BoolValue(b)) => Some(AttributeAnyValue::Boolean(*b)),
        Some(etp_proto::any_value::Value::IntValue(i)) => Some(AttributeAnyValue::Integer(*i)),
        Some(etp_proto::any_value::Value::DoubleValue(f)) => {
            Some(AttributeAnyValue::Double(WrappedFloat(OrderedFloat(*f))))
        }
        Some(etp_proto::any_value::Value::ArrayValue(arr)) => {
            let values = arr
                .values
                .iter()
                .filter_map(|inner| etp_anyvalue_to_array_attr(inner, strings))
                .collect();
            Some(AttributeAnyValue::Array(values))
        }
        _ => None,
    }
}

/// Converts an `AnyValue` to a stele `AttributeArrayValue` for use inside array-typed
/// span event attributes.
fn etp_anyvalue_to_array_attr(v: &etp_proto::AnyValue, strings: &[String]) -> Option<AttributeArrayValue> {
    match &v.value {
        Some(etp_proto::any_value::Value::StringValueRef(r)) => {
            Some(AttributeArrayValue::String(resolve_ref(strings, *r)))
        }
        Some(etp_proto::any_value::Value::BoolValue(b)) => Some(AttributeArrayValue::Boolean(*b)),
        Some(etp_proto::any_value::Value::IntValue(i)) => Some(AttributeArrayValue::Integer(*i)),
        Some(etp_proto::any_value::Value::DoubleValue(f)) => {
            Some(AttributeArrayValue::Double(WrappedFloat(OrderedFloat(*f))))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use saluki_common::collections::FastHashMap;
    use serde_json::json;
    use stringtheory::MetaString;

    use super::{normalize_tracer_tags, Span, CONTAINER_TAGS_KEY};

    fn tags(pairs: &[(&str, &str)]) -> FastHashMap<MetaString, MetaString> {
        pairs.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()
    }

    #[test]
    fn container_tags_compare_regardless_of_order() {
        let a = normalize_tracer_tags(tags(&[(
            CONTAINER_TAGS_KEY,
            "short_image:a,image_tag:latest,container_id:1",
        )]));
        let b = normalize_tracer_tags(tags(&[(
            CONTAINER_TAGS_KEY,
            "container_id:1,short_image:a,image_tag:latest",
        )]));

        assert_eq!(a, b);
        assert_eq!(a[CONTAINER_TAGS_KEY], "container_id:1,image_tag:latest,short_image:a");
    }

    #[test]
    fn other_tags_are_left_alone() {
        let original = tags(&[("_dd.p.dm", "b,a")]);

        assert_eq!(normalize_tracer_tags(original.clone()), original);
    }

    fn span_in_chunk(priority: i32, dropped_trace: bool, tags: &serde_json::Value) -> Span {
        serde_json::from_value(json!({
            "agent_metadata": {
                "hostname": "", "env": "", "tags": {}, "agent_version": "", "target_tps": 10.0, "error_tps": 10.0,
                "rare_sampler_enabled": false,
            },
            "tracer_metadata": {
                "container_id": "", "language_name": "", "language_version": "", "tracer_version": "",
                "runtime_id": "", "tags": {}, "env": "", "hostname": "", "app_version": "",
            },
            "trace_chunk_metadata": {"priority": priority, "origin": "", "tags": tags, "dropped_trace": dropped_trace},
            "service": "svc", "name": "op", "resource": "res", "trace_id": 1, "span_id": 2, "parent_id": 0,
            "start": 0, "duration": 1, "error": 0, "meta": {}, "metrics": {}, "type_": "", "meta_struct": {},
            "span_links": [], "span_events": [],
        }))
        .unwrap()
    }

    #[test]
    fn a_span_reports_its_metrics_apart_from_its_tags() {
        let mut span = span_in_chunk(1, false, &json!({}));
        span.metrics.insert("_top_level".into(), 1.0.into());
        span.meta.insert("_dd.origin".into(), "rum".into());

        assert_eq!(span.get_metrics_field("_top_level"), Some(1.0));
        assert_eq!(span.get_metrics_field("_dd.measured"), None);
        // A tag is not a metric, and a metric is not a tag.
        assert_eq!(span.get_metrics_field("_dd.origin"), None);
        assert_eq!(span.get_meta_field("_top_level"), None);
    }

    #[test]
    fn a_span_reports_the_priority_the_drop_mark_and_the_tags_of_its_chunk() {
        let span = span_in_chunk(-1, true, &json!({"_dd.p.dm": "-4", "_dd.otlp_sr": "0.50"}));

        assert_eq!(span.priority(), -1);
        assert!(span.dropped_trace());
        assert_eq!(span.chunk_tag("_dd.p.dm"), Some("-4"));
        assert_eq!(span.chunk_tag("_dd.otlp_sr"), Some("0.50"));
        assert_eq!(span.chunk_tag("_dd.missing"), None);
        // A chunk tag is not a tag of the span.
        assert_eq!(span.get_meta_field("_dd.p.dm"), None);
    }
}
