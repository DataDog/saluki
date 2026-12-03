//! Tests for the v0.4 and v0.1 JSON decoders.
//!
//! The primary tests are table-driven runs over `testdata/v04_json_cases.json` and `testdata/v01_json_cases.json`. Each
//! case's expected value is what the trace-agent's receiver decodes from the same body: the fixtures were produced by
//! running its decoder (Go 1.26.11, the Go version the Agent pins) on each body, and dumping the resulting tracer
//! payload or classifying the error as the receiver does. The remaining tests cover deep nesting, trailing bytes, and
//! allocation bounds.

use base64::{engine::general_purpose, Engine as _};
use proptest::prelude::*;
use saluki_common::collections::FastHashMap;
use saluki_core::data_model::event::trace::{AttributeValue, Span};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use stringtheory::MetaString;

use super::{decode_v01_json, decode_v04_any, decode_v04_json, DecodeError, DecodedV1};
use crate::decoders::datadog::v04::tests::alloc_tracking;

const FIXTURE_CASES_JSON: &str = include_str!("../testdata/v04_json_cases.json");
const V01_FIXTURE_CASES_JSON: &str = include_str!("../testdata/v01_json_cases.json");

#[derive(Deserialize)]
struct Fixture {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    format: String,
    #[serde(default)]
    #[allow(dead_code)]
    description: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    body_b64: Option<String>,
    expected: Expected,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Expected {
    Payload(Value),
    Error { tag: String, reason: String },
}

/// Classifies an error as the trace-agent's receiver tags it and as it counts the dropped traces.
pub(in crate::decoders::datadog) fn classify(error: &DecodeError) -> (&'static str, &'static str) {
    match error {
        DecodeError::UnexpectedEof => ("unexpected-eof", "unexpected_eof"),
        DecodeError::ShortBytes { .. } => ("decoding-error", "msgp_short_bytes"),
        _ => ("decoding-error", "decoding_error"),
    }
}

/// Renders decoded traces in the fixtures' form.
pub(in crate::decoders::datadog) fn dump(decoded: &DecodedV1) -> Value {
    let payload = decoded
        .traces
        .first()
        .map(|trace| trace.payload.clone())
        .unwrap_or_default();
    let chunks: Vec<Value> = decoded
        .traces
        .iter()
        .map(|trace| {
            json!({
                "priority": trace.priority.unwrap_or(i32::from(i8::MIN)),
                "origin": trace.origin.as_ref(),
                "sampling_mechanism": trace.sampling_mechanism,
                "dropped_trace": trace.dropped_trace,
                "trace_id": format!("{:016x}{:016x}", trace.trace_id_high, trace.trace_id_low),
                "attributes": dump_attributes(&trace.attributes),
                "spans": trace.spans().iter().map(dump_span).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "env": payload.env.as_ref(),
        "hostname": payload.hostname.as_ref(),
        "app_version": payload.app_version.as_ref(),
        "language_name": payload.language_name.as_ref(),
        "language_version": payload.language_version.as_ref(),
        "tracer_version": payload.tracer_version.as_ref(),
        "container_id": payload.container_id.as_ref(),
        "runtime_id": payload.runtime_id.as_ref(),
        "attributes": dump_attributes(&decoded.payload_attributes),
        "chunks": chunks,
    })
}

fn dump_span(span: &Span) -> Value {
    json!({
        "service": span.service(),
        "name": span.name(),
        "resource": span.resource(),
        "type": span.span_type(),
        "span_id": span.span_id(),
        "parent_id": span.parent_id(),
        "start": span.start(),
        "duration": span.duration(),
        "error": span.error() != 0,
        "env": span.env.as_ref(),
        "version": span.version.as_ref(),
        "component": span.component.as_ref(),
        "kind": span.kind,
        "attributes": dump_attributes(&span.attributes),
        "links": span.span_links().iter().map(|link| json!({
            "trace_id": format!("{:016x}{:016x}", link.trace_id_high(), link.trace_id()),
            "span_id": link.span_id(),
            "flags": link.flags(),
            "tracestate": link.tracestate(),
            "attributes": dump_attributes(link.attributes()),
        })).collect::<Vec<_>>(),
        "events": span.span_events().iter().map(|event| json!({
            "time": event.time_unix_nano(),
            "name": event.name(),
            "attributes": dump_attributes(event.attributes()),
        })).collect::<Vec<_>>(),
    })
}

fn dump_attributes(attributes: &FastHashMap<MetaString, AttributeValue>) -> Value {
    Value::Object(
        attributes
            .iter()
            .map(|(key, value)| (key.to_string(), dump_value(value)))
            .collect(),
    )
}

fn dump_value(value: &AttributeValue) -> Value {
    match value {
        AttributeValue::String(s) => json!({ "string": s.as_ref() }),
        AttributeValue::Bool(b) => json!({ "bool": b }),
        AttributeValue::Int(i) => json!({ "int": i }),
        AttributeValue::Float(f) => json!({ "double": f }),
        AttributeValue::Bytes(b) => json!({ "bytes": general_purpose::STANDARD.encode(b) }),
        AttributeValue::Array(values) => json!({ "array": values.iter().map(dump_value).collect::<Vec<_>>() }),
        AttributeValue::KeyValueList(entries) => {
            let entries: Vec<_> = entries
                .iter()
                .map(|(key, value)| json!([key.as_ref(), dump_value(value)]))
                .collect();
            json!({ "key_value_list": entries })
        }
    }
}

/// Turns the fixtures' doubles, which are Go's text for them, into numbers.
pub(in crate::decoders::datadog) fn parse_doubles(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if let (1, Some(Value::String(text))) = (map.len(), map.get("double")) {
                let parsed: f64 = text.parse().expect("a fixture double parses");
                map.insert("double".to_string(), json!(parsed));
                return;
            }
            map.values_mut().for_each(parse_doubles);
        }
        Value::Array(values) => values.iter_mut().for_each(parse_doubles),
        _ => {}
    }
}

fn case_body(case: &Case) -> Vec<u8> {
    match (&case.body, &case.body_b64) {
        (Some(body), None) => body.as_bytes().to_vec(),
        (None, Some(body)) => general_purpose::STANDARD.decode(body).unwrap(),
        _ => panic!("{}: exactly one of body and body_b64", case.name),
    }
}

/// A decoded payload, or an error as [`classify`] classifies it.
pub(in crate::decoders::datadog) type Outcome = Result<(), (&'static str, &'static str)>;

/// The fixture cases this decoder decodes differently from the trace-agent, and what it decodes them to.
///
/// Each difference comes from the decoder's single pass, or from the MessagePack fallback that reads the whole body.
/// See the [module documentation](super) for why each one is acceptable.
const V04_DIFFERENCES: &[(&str, Outcome)] = &[
    // `serde_json` reads strings as bytes, and doesn't reject raw control characters in them.
    ("control_character_in_string", Ok(())),
    ("raw_tab_in_string", Ok(())),
    // The type error comes first, and ends decoding.
    (
        "type_error_before_truncation",
        Err(("decoding-error", "decoding_error")),
    ),
    // The MessagePack fallback reads the whole body, not what the JSON decoder left of it.
    ("any_short_msgpack", Ok(())),
    ("any_long_msgpack", Ok(())),
    (
        "any_msgpack_after_512_bytes_of_garbage",
        Err(("decoding-error", "decoding_error")),
    ),
    (
        "any_msgpack_after_a_type_error",
        Err(("decoding-error", "decoding_error")),
    ),
    (
        "any_msgpack_after_1536_bytes",
        Err(("decoding-error", "decoding_error")),
    ),
    ("any_truncated_json", Err(("decoding-error", "decoding_error"))),
];

/// The v0.1 fixture cases this decoder decodes differently from the trace-agent, for the reasons of
/// [`V04_DIFFERENCES`].
const V01_DIFFERENCES: &[(&str, Outcome)] = &[(
    "type_error_before_truncation",
    Err(("decoding-error", "decoding_error")),
)];

/// Checks that each fixture case decodes, with `decode`, as the trace-agent decoded it, or as `differences` lists. With
/// `any_chunk_order`, the chunks are compared in any order, as the trace-agent's own order is random.
pub(in crate::decoders::datadog) fn check_fixture(
    fixture: &str, decode: impl Fn(&str, &[u8]) -> Result<DecodedV1, DecodeError>, differences: &[(&str, Outcome)],
    any_chunk_order: bool,
) {
    let fixture: Fixture = serde_json::from_str(fixture).unwrap();
    assert!(fixture.cases.len() > 30);
    for case in &fixture.cases {
        let body = case_body(case);
        let decoded = decode(&case.format, &body);
        if let Some((_, ours)) = differences.iter().find(|(name, _)| *name == case.name) {
            let actual = decoded.as_ref().map(|_| ()).map_err(classify);
            assert_eq!(
                actual, *ours,
                "{}: an intended difference from the trace-agent",
                case.name
            );
            continue;
        }
        match (&case.expected, decoded) {
            (Expected::Payload(expected), Ok(decoded)) => {
                let mut expected = expected.clone();
                parse_doubles(&mut expected);
                let mut actual = dump(&decoded);
                if any_chunk_order {
                    sort_chunks(&mut expected);
                    sort_chunks(&mut actual);
                }
                assert_eq!(
                    actual,
                    expected,
                    "{}:\nactual:   {}\nexpected: {}",
                    case.name,
                    serde_json::to_string(&actual).unwrap(),
                    serde_json::to_string(&expected).unwrap()
                );
            }
            (Expected::Payload(_), Err(error)) => panic!("{}: expected a payload, got {error:?}", case.name),
            (Expected::Error { tag, reason }, Ok(decoded)) => {
                panic!("{}: expected {tag}/{reason}, got {}", case.name, dump(&decoded))
            }
            (Expected::Error { tag, reason }, Err(error)) => {
                assert_eq!(
                    classify(&error),
                    (tag.as_str(), reason.as_str()),
                    "{}: {error}",
                    case.name
                );
            }
        }
    }
}

/// Sorts a dumped payload's chunks by their rendering.
pub(in crate::decoders::datadog) fn sort_chunks(payload: &mut Value) {
    if let Some(Value::Array(chunks)) = payload.get_mut("chunks") {
        chunks.sort_by_cached_key(|chunk| chunk.to_string());
    }
}

#[test]
fn fixture_cases_decode_as_the_reference_decodes_them() {
    let decode = |format: &str, body: &[u8]| match format {
        "json" => decode_v04_json(body),
        "any" => decode_v04_any(body),
        format => panic!("unknown format {format}"),
    };
    check_fixture(FIXTURE_CASES_JSON, decode, V04_DIFFERENCES, false);
}

#[test]
fn v01_fixture_cases_decode_as_the_reference_decodes_them() {
    // The reference decodes a v0.1 body as JSON whatever its media type.
    check_fixture(
        V01_FIXTURE_CASES_JSON,
        |_, body| decode_v01_json(body),
        V01_DIFFERENCES,
        true,
    );
}

#[test]
fn v01_traces_come_in_the_order_their_ids_first_appear() {
    let body = br#"[{"trace_id":3,"span_id":1},null,{"trace_id":1,"span_id":2},{"trace_id":3,"span_id":3},{"trace_id":2,"span_id":4},{"trace_id":1,"span_id":5}]"#;
    let decoded = decode_v01_json(body).unwrap();
    let traces: Vec<(u64, Vec<u64>)> = decoded
        .traces
        .iter()
        .map(|trace| (trace.trace_id_low, trace.spans().iter().map(Span::span_id).collect()))
        .collect();
    assert_eq!(traces, [(3, vec![1, 3]), (1, vec![2, 5]), (2, vec![4])]);
}

#[test]
fn v01_payloads_of_distinct_trace_ids_allocate_in_proportion_to_their_size() {
    // Each span is its own trace, so grouping makes one chunk and one map entry per span.
    let count = 20_000;
    let body = format!(
        "[{}]",
        (0..count)
            .map(|id| format!(r#"{{"trace_id":{id}}}"#))
            .collect::<Vec<_>>()
            .join(",")
    );
    let (decoded, peak) = alloc_tracking::peak_during(|| decode_v01_json(body.as_bytes()).unwrap());
    assert_eq!(decoded.traces.len(), count);
    // A classic span, the chunk holding it and its map entry, then a unified span and the trace holding it.
    let per_span = std::mem::size_of::<datadog_protos::traces::Span>()
        + std::mem::size_of::<datadog_protos::traces::TraceChunk>()
        + std::mem::size_of::<Span>()
        + std::mem::size_of::<saluki_core::data_model::event::trace::Trace>()
        + 128;
    let bound = 2 * count * per_span;
    assert!(peak <= bound, "peak {peak} bytes (bound {bound})");
}

/// `[[{"x": [[...]]}]]`, with arrays and objects nested `depth` deep in all.
fn nested(depth: usize) -> Vec<u8> {
    let inner = depth - 3;
    let mut body = b"[[{\"x\":".to_vec();
    body.extend(std::iter::repeat_n(b'[', inner));
    body.extend(std::iter::repeat_n(b']', inner));
    body.extend_from_slice(b"}]]");
    body
}

#[test]
fn deep_nesting_in_skipped_fields_decodes() {
    // Go's scanner rejects more than 10,000 levels. `serde_json` skips unknown values without recursion, so deeper
    // nesting decodes without a stack overflow.
    let decoded = decode_v04_json(&nested(100_000)).unwrap();
    assert_eq!(decoded.traces.len(), 1);
}

#[test]
fn bytes_after_the_first_value_are_ignored() {
    assert_eq!(decode_v04_json(b"[[{}]] x").unwrap().traces.len(), 1);
    let mut body = b"[]".to_vec();
    body.extend(nested(20_000));
    assert!(decode_v04_json(&body).unwrap().traces.is_empty());
}

#[test]
fn null_heavy_payloads_allocate_in_proportion_to_their_size() {
    // About 600 KB of `null` spans, links, events and array values, which decode to one span with nothing in it.
    let nulls = |count: usize| vec!["null"; count].join(",");
    let body = format!(
        r#"[[{nulls},{{"span_links":[{nulls}],"span_events":[{{"attributes":{{"a":{{"type":4,"array_value":{{"values":[{nulls}]}}}}}}}},{nulls}]}}],{nulls}]"#,
        nulls = nulls(30_000)
    );
    let (decoded, peak) = alloc_tracking::peak_during(|| decode_v04_json(body.as_bytes()).unwrap());
    assert_eq!(decoded.traces.len(), 1);
    // A `null` is kept as one pointer until its list is done, as Go keeps it, and a list's buffer at most doubles.
    let bound = 4 * body.len();
    assert!(
        peak <= bound,
        "peak {peak} bytes for a {}-byte payload (bound {bound})",
        body.len()
    );
}

#[test]
fn empty_span_payloads_allocate_in_proportion_to_their_size() {
    let body = format!("[[{}]]", vec!["{}"; 20_000].join(","));
    let (decoded, peak) = alloc_tracking::peak_during(|| decode_v04_json(body.as_bytes()).unwrap());
    assert_eq!(decoded.traces[0].spans().len(), 20_000);
    // Each 3-byte span is a classic span, then a unified one: the cost of the data model, as in the trace-agent.
    let per_span = std::mem::size_of::<datadog_protos::traces::Span>() + std::mem::size_of::<Span>() + 64;
    let bound = 2 * 20_000 * per_span;
    assert!(peak <= bound, "peak {peak} bytes (bound {bound})");
}

/// Arbitrary JSON values, including the field names the decoder looks for.
pub(in crate::decoders::datadog) fn json_strategy() -> impl Strategy<Value = Value> {
    let key = prop_oneof![
        Just("service".to_string()),
        Just("trace_id".to_string()),
        Just("span_id".to_string()),
        Just("start".to_string()),
        Just("error".to_string()),
        Just("meta".to_string()),
        Just("metrics".to_string()),
        Just("meta_struct".to_string()),
        Just("span_links".to_string()),
        Just("span_events".to_string()),
        Just("attributes".to_string()),
        Just("type".to_string()),
        Just("array_value".to_string()),
        Just("values".to_string()),
        Just("_dd.p.dm".to_string()),
        Just("_dd.p.tid".to_string()),
        "[a-z_.]{0,8}",
    ];
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        any::<f64>().prop_map(Value::from),
        "[ -~]{0,12}".prop_map(Value::from),
    ];
    leaf.prop_recursive(6, 64, 8, move |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Value::Array),
            prop::collection::vec((key.clone(), inner), 0..6)
                .prop_map(|entries| Value::Object(entries.into_iter().collect::<Map<_, _>>())),
        ]
    })
}

proptest! {
    /// Arbitrary bytes decode or fail, without panicking.
    #[test]
    fn property_test_arbitrary_bytes_never_panic(bytes in prop::collection::vec(any::<u8>(), 0..2048)) {
        let _ = decode_v04_json(&bytes);
        let _ = decode_v04_any(&bytes);
    }

    /// Arbitrary JSON, shaped like traces or not, and truncated or mutated, decodes or fails without panicking, and
    /// within a loose allocation ceiling.
    #[test]
    fn property_test_arbitrary_json_never_panics(
        traces in prop::collection::vec(prop::collection::vec(json_strategy(), 0..4), 0..4),
        truncate_at in any::<prop::sample::Index>(),
        flips in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..3),
    ) {
        let mut body = serde_json::to_vec(&traces).unwrap();
        // Complete JSON never ends early, whatever its shape.
        prop_assert!(!matches!(decode_v04_json(&body), Err(DecodeError::UnexpectedEof)));
        for (index, byte) in &flips {
            let i = index.index(body.len());
            body[i] = *byte;
        }
        body.truncate(truncate_at.index(body.len() + 1));
        let (_, peak) = alloc_tracking::peak_during(|| decode_v04_json(&body));
        let bound = 1024 * 1024 + 2048 * body.len();
        prop_assert!(peak <= bound, "peak {} bytes for {} bytes (bound {})", peak, body.len(), bound);
        let _ = decode_v04_any(&body);
    }
}
