//! Tests for the v1.0 APM trace decoder.
//!
//! The primary test is a table-driven run over `testdata/v1_decoder_cases.json`, which pairs
//! base64-encoded payloads with the values they must decode to. Every payload in that file was
//! produced by the trace agent's reference encoder (`pkg/proto/pbgo/trace/idx`) using its inline
//! string-streaming `MarshalMsg`, so the fixtures exercise the encoding real tracers emit rather
//! than our reading of the format. The remaining tests exercise individual primitives and error
//! paths with small hand-built MessagePack inputs.

use std::collections::BTreeMap;

use base64::{engine::general_purpose, Engine as _};
use proptest::prelude::*;
use rmp::encode;
use saluki_common::collections::FastHashMap;
use saluki_core::data_model::event::trace::{AttributeValue, SamplingPriority, Span, Trace, TraceIngestInfo};
use serde::Deserialize;
use stringtheory::MetaString;

use super::error::DecodeError;
use super::string_table::StringTable;
use super::{
    decode_span, decode_v1_payload, first_span, read, resolve_process_tags, resolve_sdk_otlp_export, split_trace_id,
    value,
};

/// Resolved string bytes allowed per payload byte, the native trace intake's default.
pub(super) const RESOLVED_BYTES_PER_PAYLOAD_BYTE: usize = 512;

/// Fixture cases, each pairing a base64-encoded payload with the value it must decode to.
const FIXTURE_CASES_JSON: &str = include_str!("testdata/v1_decoder_cases.json");

/// Decodes one trace from each Datadog wire format, with consecutive IDs starting at `first_id`.
pub(crate) fn traces_from_priority_payloads(first_id: u64, priority: i32) -> [Trace; 6] {
    use super::v04::tests::{encode_value, s, V};
    use super::{decode_v01_json, decode_v04_json, decode_v04_payload, decode_v05_payload, decode_v07_payload};
    use crate::common::datadog::SAMPLING_PRIORITY_METRIC_KEY;

    let mut ids = first_id..;
    let mut next_id = || ids.next().unwrap();
    let mp_span_fields = |trace_id| {
        vec![
            (s("trace_id"), V::Uint(trace_id)),
            (s("span_id"), V::Uint(1)),
            (s("service"), s("svc")),
            (s("name"), s("op")),
        ]
    };
    let json_span = |trace_id| {
        serde_json::json!({
            "trace_id": trace_id, "span_id": 1, "service": "svc", "name": "op",
            "metrics": {SAMPLING_PRIORITY_METRIC_KEY: priority},
        })
    };

    let json = serde_json::json!([json_span(next_id())]);
    let v01 = decode_v01_json(json.to_string().as_bytes());
    let json = serde_json::json!([[json_span(next_id())]]);
    let v04_json = decode_v04_json(json.to_string().as_bytes());

    let mut span = mp_span_fields(next_id());
    span.push((
        s("metrics"),
        V::Map(vec![(s(SAMPLING_PRIORITY_METRIC_KEY), V::F64(priority.into()))]),
    ));
    let v04 = decode_v04_payload(&encode_value(&V::Arr(vec![V::Arr(vec![V::Map(span)])])));

    // v0.5 stores string references and the span fields in a fixed order.
    let v05_span = V::Arr(vec![
        V::Uint(1),
        V::Uint(2),
        V::Uint(0), // service, name, resource
        V::Uint(next_id()),
        V::Uint(1),
        V::Uint(0), // trace, span, parent IDs
        V::Uint(1),
        V::Uint(1),
        V::Uint(0),     // start, duration, error
        V::Map(vec![]), // meta
        V::Map(vec![(V::Uint(3), V::F64(priority.into()))]),
        V::Uint(0), // type
    ]);
    let v05 = decode_v05_payload(
        &encode_value(&V::Arr(vec![
            V::Arr(vec![s(""), s("svc"), s("op"), s(SAMPLING_PRIORITY_METRIC_KEY)]),
            V::Arr(vec![V::Arr(vec![v05_span])]),
        ])),
        RESOLVED_BYTES_PER_PAYLOAD_BYTE,
    );

    let v07 = decode_v07_payload(&encode_value(&V::Map(vec![(
        s("chunks"),
        V::Arr(vec![V::Map(vec![
            (s("priority"), V::Int(priority.into())),
            (s("spans"), V::Arr(vec![V::Map(mp_span_fields(next_id()))])),
        ])]),
    )])));

    // v1.0 stores the chunks at field 11 and the priority on each chunk, not on the span.
    let trace_id = u128::from(next_id()).to_be_bytes();
    let v1_span = V::Map(vec![
        (V::Uint(1), s("svc")),
        (V::Uint(2), s("op")),
        (V::Uint(4), V::Uint(1)),
    ]);
    let v1_chunk = V::Map(vec![
        (V::Uint(1), V::Int(priority.into())),
        (V::Uint(4), V::Arr(vec![v1_span])),
        (V::Uint(6), V::Bin(trace_id.to_vec())),
    ]);
    let v1 = decode_v1_payload(
        &encode_value(&V::Map(vec![(V::Uint(11), V::Arr(vec![v1_chunk]))])),
        RESOLVED_BYTES_PER_PAYLOAD_BYTE,
    );

    [v01, v04_json, v04, v05, v07, v1].map(|result| {
        let mut traces = result.expect("the payload should decode").traces;
        assert_eq!(traces.len(), 1);
        traces.remove(0)
    })
}

fn ms(s: &str) -> MetaString {
    MetaString::from(s)
}

#[derive(Deserialize)]
struct FixtureDoc {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    description: String,
    payload_base64: String,
    expected: ExpectedPayload,
}

/// Expected tracer payload. Every field defaults, mirroring the encoder's habit of omitting fields
/// that hold their zero value; `deny_unknown_fields` keeps a misspelled fixture key from silently
/// defaulting into a vacuous assertion.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ExpectedPayload {
    container_id: String,
    language_name: String,
    language_version: String,
    tracer_version: String,
    runtime_id: String,
    env: String,
    hostname: String,
    app_version: String,
    attributes: BTreeMap<String, AnyJson>,
    chunks: Vec<ExpectedChunk>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ExpectedChunk {
    /// Zero when the fixture omits it, as the trace-agent's chunk keeps its zero value.
    priority: i32,
    origin: String,
    dropped_trace: bool,
    sampling_mechanism: u32,
    trace_id_hex: String,
    attributes: BTreeMap<String, AnyJson>,
    spans: Vec<ExpectedSpan>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ExpectedSpan {
    service: String,
    name: String,
    resource: String,
    span_id: u64,
    parent_id: u64,
    start: u64,
    duration: u64,
    error: bool,
    #[serde(rename = "type")]
    span_type: String,
    env: String,
    version: String,
    component: String,
    /// Absent means `SPAN_KIND_UNSPECIFIED`, which `String::default` cannot express.
    kind: Option<String>,
    attributes: BTreeMap<String, AnyJson>,
    links: Vec<ExpectedLink>,
    events: Vec<ExpectedEvent>,
}

impl ExpectedSpan {
    /// The fixture's span kind name, defaulting to unspecified when the field is absent.
    fn kind(&self) -> &str {
        self.kind.as_deref().unwrap_or("SPAN_KIND_UNSPECIFIED")
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ExpectedLink {
    trace_id_hex: String,
    span_id: u64,
    tracestate: String,
    flags: u32,
    attributes: BTreeMap<String, AnyJson>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ExpectedEvent {
    time: u64,
    name: String,
    attributes: BTreeMap<String, AnyJson>,
}

/// One `AnyValue`, tagged by its `type` field. Variant fields are required, so a typo in a fixture
/// value is a parse error rather than a silent default.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnyJson {
    String { string: String },
    Bool { bool: bool },
    Double { double: f64 },
    Int { int: i64 },
    Bytes { bytes_base64: String },
    Array { array: Vec<AnyJson> },
    KeyValueList { key_values: Vec<KvJson> },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KvJson {
    key: String,
    value: AnyJson,
}

impl From<&AnyJson> for AttributeValue {
    fn from(value: &AnyJson) -> Self {
        match value {
            AnyJson::String { string } => Self::String(ms(string)),
            AnyJson::Bool { bool } => Self::Bool(*bool),
            AnyJson::Double { double } => Self::Float(*double),
            AnyJson::Int { int } => Self::Int(*int),
            AnyJson::Bytes { bytes_base64 } => Self::Bytes(
                general_purpose::STANDARD
                    .decode(bytes_base64)
                    .expect("fixture bytes_base64 should be valid base64"),
            ),
            AnyJson::Array { array } => Self::Array(array.iter().map(Self::from).collect()),
            AnyJson::KeyValueList { key_values } => Self::KeyValueList(
                key_values
                    .iter()
                    .map(|kv| (ms(&kv.key), Self::from(&kv.value)))
                    .collect(),
            ),
        }
    }
}

fn expected_attributes(attributes: &BTreeMap<String, AnyJson>) -> FastHashMap<MetaString, AttributeValue> {
    attributes.iter().map(|(k, v)| (ms(k), v.into())).collect()
}

/// Decodes a fixture's 32-hex-char `trace_id_hex` into the same (high, low) halves the decoder
/// produces, empty string mapping to (0, 0).
fn trace_id_halves(hex: &str) -> (u64, u64) {
    if hex.is_empty() {
        return (0, 0);
    }
    assert_eq!(hex.len(), 32, "fixture trace_id_hex should be 32 hex chars: {hex}");

    let mut bytes = [0u8; 16];
    faster_hex::hex_decode(hex.as_bytes(), &mut bytes).expect("valid hex trace ID fixture");
    split_trace_id(&bytes)
}

/// Maps a fixture's `SPAN_KIND_*` name to its numeric value, per the `idx` proto's `SpanKind` enum.
fn kind_value(name: &str) -> u32 {
    match name {
        "SPAN_KIND_UNSPECIFIED" => 0,
        "SPAN_KIND_INTERNAL" => 1,
        "SPAN_KIND_SERVER" => 2,
        "SPAN_KIND_CLIENT" => 3,
        "SPAN_KIND_PRODUCER" => 4,
        "SPAN_KIND_CONSUMER" => 5,
        other => panic!("fixture uses unknown span kind {other}"),
    }
}

/// Asserts `actual == expected`, labelling the failure with the fixture location and the accessor
/// that disagreed.
macro_rules! check {
    ($ctx:expr, $actual:expr, $expected:expr) => {
        assert_eq!($actual, $expected, "{}: {}", $ctx, stringify!($actual))
    };
}

/// Checks a list of same-named string fields, comparing `payload.<field>` against
/// `expected.<field>` for each.
macro_rules! check_payload_strings {
    ($ctx:expr, $payload:expr, $expected:expr, [$($field:ident),+ $(,)?]) => {
        $(assert_eq!($payload.$field.as_ref(), $expected.$field, "{}: {}", $ctx, stringify!($field));)+
    };
}

#[test]
fn fixture_cases_decode_as_expected() {
    let doc: FixtureDoc = serde_json::from_str(FIXTURE_CASES_JSON).expect("fixture JSON should parse");
    assert!(!doc.cases.is_empty(), "fixture file should define at least one case");

    for case in &doc.cases {
        check_case(case);
    }
}

fn check_case(case: &Case) {
    let Case {
        name,
        description,
        payload_base64,
        expected,
    } = case;

    let bytes = general_purpose::STANDARD
        .decode(payload_base64)
        .unwrap_or_else(|e| panic!("case {name}: payload_base64 is not valid base64: {e}"));
    let decoded = decode_v1_payload(&bytes, RESOLVED_BYTES_PER_PAYLOAD_BYTE)
        .unwrap_or_else(|e| panic!("case {name} ({description}): failed to decode: {e}"));
    let traces = decoded.traces;

    check!(name, traces.len(), expected.chunks.len());

    // Payload-level metadata is cloned onto every trace, so checking the first one covers it.
    if let Some(trace) = traces.first() {
        check_payload_strings!(
            name,
            trace.payload,
            expected,
            [
                container_id,
                language_name,
                language_version,
                tracer_version,
                runtime_id,
                env,
                hostname,
                app_version,
            ]
        );
    }

    check!(
        name,
        decoded.payload_attributes,
        expected_attributes(&expected.attributes)
    );

    for (index, (trace, chunk)) in traces.iter().zip(expected.chunks.iter()).enumerate() {
        let ctx = format!("case {name}, chunk {index}");

        check!(ctx, trace.ingest_info(), TraceIngestInfo::Datadog);
        check!(ctx, trace.origin.as_ref(), chunk.origin);
        check!(ctx, trace.priority.map(SamplingPriority::as_i32), Some(chunk.priority));
        check!(ctx, trace.dropped_trace, chunk.dropped_trace);
        check!(ctx, trace.sampling_mechanism, chunk.sampling_mechanism);

        let (want_high, want_low) = trace_id_halves(&chunk.trace_id_hex);
        check!(ctx, trace.trace_id_high, want_high);
        check!(ctx, trace.trace_id_low, want_low);

        // Traces carry their chunk's attributes only; payload attributes are returned separately.
        check!(ctx, *trace.attributes, expected_attributes(&chunk.attributes));

        check!(ctx, trace.spans().len(), chunk.spans.len());
        for (index, (span, want)) in trace.spans().iter().zip(chunk.spans.iter()).enumerate() {
            let ctx = format!("{ctx}, span {index}");

            check!(ctx, span.service(), want.service);
            check!(ctx, span.name(), want.name);
            check!(ctx, span.resource(), want.resource);
            check!(ctx, span.span_id(), want.span_id);
            check!(ctx, span.parent_id(), want.parent_id);
            check!(ctx, span.start(), want.start);
            check!(ctx, span.duration(), want.duration);
            check!(ctx, span.error(), i32::from(want.error));
            check!(ctx, span.span_type(), want.span_type);
            check!(ctx, span.env.as_ref(), want.env);
            check!(ctx, span.version.as_ref(), want.version);
            check!(ctx, span.component.as_ref(), want.component);
            check!(ctx, span.kind, kind_value(want.kind()));
            check!(ctx, span.attributes, expected_attributes(&want.attributes));

            check!(ctx, span.span_links().len(), want.links.len());
            for (index, (link, want)) in span.span_links().iter().zip(want.links.iter()).enumerate() {
                let ctx = format!("{ctx}, link {index}");

                let (want_high, want_low) = trace_id_halves(&want.trace_id_hex);
                check!(ctx, link.trace_id_high(), want_high);
                check!(ctx, link.trace_id(), want_low);
                check!(ctx, link.span_id(), want.span_id);
                check!(ctx, link.tracestate(), want.tracestate);
                check!(ctx, link.flags(), want.flags);
                check!(ctx, *link.attributes(), expected_attributes(&want.attributes));
            }

            check!(ctx, span.span_events().len(), want.events.len());
            for (index, (event, want)) in span.span_events().iter().zip(want.events.iter()).enumerate() {
                let ctx = format!("{ctx}, event {index}");

                check!(ctx, event.time_unix_nano(), want.time);
                check!(ctx, event.name(), want.name);
                check!(ctx, *event.attributes(), expected_attributes(&want.attributes));
            }
        }
    }
}

#[test]
fn streaming_string_literal_then_reference() {
    // A literal string is added to the table; a later uint32 index resolves to the same value.
    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);

    let mut buf = Vec::new();
    encode::write_str(&mut buf, "abc").unwrap();
    let mut r = buf.as_slice();
    let v = value::read_streaming_string(&mut r, &mut strings, "test").unwrap();
    assert_eq!(v.as_ref(), "abc");
    assert_eq!(strings.len(), 2, "literal should have been added to the table");

    let mut buf = Vec::new();
    encode::write_uint(&mut buf, 1).unwrap();
    let mut r = buf.as_slice();
    let v = value::read_streaming_string(&mut r, &mut strings, "test").unwrap();
    assert_eq!(
        v.as_ref(),
        "abc",
        "index 1 should resolve to the previously added string"
    );
}

#[test]
fn streaming_string_unseen_index_rejected() {
    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    let mut buf = Vec::new();
    encode::write_uint(&mut buf, 5).unwrap();
    let mut r = buf.as_slice();
    let err = value::read_streaming_string(&mut r, &mut strings, "test").unwrap_err();
    assert!(matches!(err, DecodeError::UnseenStringIndex { index: 5, .. }));
}

#[test]
fn attributes_array_not_multiple_of_three_rejected() {
    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    let mut buf = Vec::new();
    encode::write_array_len(&mut buf, 2).unwrap();
    encode::write_nil(&mut buf).unwrap();
    encode::write_nil(&mut buf).unwrap();
    let mut r = buf.as_slice();
    let err = value::read_attributes_map(&mut r, &mut strings, "test").unwrap_err();
    assert!(matches!(err, DecodeError::InvalidAttributeArrayLen { len: 2 }));
}

#[test]
fn any_value_array_not_multiple_of_two_rejected() {
    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    let mut buf = Vec::new();
    encode::write_uint(&mut buf, 6).unwrap(); // array type
    encode::write_array_len(&mut buf, 3).unwrap();
    encode::write_nil(&mut buf).unwrap();
    encode::write_nil(&mut buf).unwrap();
    encode::write_nil(&mut buf).unwrap();
    let mut r = buf.as_slice();
    let err = value::read_any_value(&mut r, &mut strings).unwrap_err();
    assert!(matches!(err, DecodeError::InvalidArrayValueLen { len: 3 }));
}

#[test]
fn any_value_unknown_type_rejected() {
    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    let mut buf = Vec::new();
    encode::write_uint(&mut buf, 99).unwrap();
    let mut r = buf.as_slice();
    let err = value::read_any_value(&mut r, &mut strings).unwrap_err();
    assert!(matches!(err, DecodeError::UnknownAnyValueType { value_type: 99 }));
}

#[test]
fn unknown_field_number_is_skipped() {
    // A span map with an unknown field (99) between known fields must still decode, proving the
    // unknown value is skipped and the stream stays aligned.
    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 3).unwrap();
    encode::write_uint(&mut buf, 1).unwrap(); // service
    encode::write_str(&mut buf, "svc").unwrap();
    encode::write_uint(&mut buf, 99).unwrap(); // unknown field
    encode::write_uint(&mut buf, 12345).unwrap(); // ...its value, to be skipped
    encode::write_uint(&mut buf, 2).unwrap(); // name
    encode::write_str(&mut buf, "op").unwrap();

    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    let mut r = buf.as_slice();
    let span = decode_span(&mut r, &mut strings).unwrap();
    assert_eq!(span.service(), "svc");
    assert_eq!(span.name(), "op");
}

#[test]
fn unknown_field_inline_string_is_harvested() {
    // An unknown field carrying an inline string still consumed a string-table slot on the encoding
    // side, so the decoder must add it. Here the unknown field's string becomes index 1, and the
    // following known field references it by index.
    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 2).unwrap();
    encode::write_uint(&mut buf, 99).unwrap(); // unknown field...
    encode::write_str(&mut buf, "harvested").unwrap(); // ...carrying a new string -> index 1
    encode::write_uint(&mut buf, 1).unwrap(); // service
    encode::write_uint(&mut buf, 1).unwrap(); // ...by reference to index 1

    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    let mut r = buf.as_slice();
    let span = decode_span(&mut r, &mut strings).unwrap();
    assert_eq!(
        span.service(),
        "harvested",
        "index 1 must resolve to the string carried by the unknown field"
    );
    assert_eq!(strings.len(), 2);
}

#[test]
fn unknown_field_nested_strings_are_harvested() {
    // Strings nested inside an unknown field's arrays and maps count too, in stream order, and map
    // keys are harvested as well as map values.
    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 3).unwrap();
    encode::write_uint(&mut buf, 99).unwrap(); // unknown field...
    encode::write_array_len(&mut buf, 3).unwrap(); // ...whose value is an array
    encode::write_str(&mut buf, "one").unwrap(); // -> index 1
    encode::write_map_len(&mut buf, 1).unwrap();
    encode::write_str(&mut buf, "two").unwrap(); // key   -> index 2
    encode::write_str(&mut buf, "three").unwrap(); // value -> index 3
    encode::write_uint(&mut buf, 7).unwrap(); // a scalar, carrying no string
    encode::write_uint(&mut buf, 1).unwrap(); // service
    encode::write_uint(&mut buf, 2).unwrap(); // ...-> "two"
    encode::write_uint(&mut buf, 2).unwrap(); // name
    encode::write_uint(&mut buf, 3).unwrap(); // ...-> "three"

    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    let mut r = buf.as_slice();
    let span = decode_span(&mut r, &mut strings).unwrap();
    assert_eq!(strings.len(), 4, "three nested strings should have been harvested");
    assert_eq!(strings.get(1).unwrap().as_ref(), "one");
    assert_eq!(span.service(), "two");
    assert_eq!(span.name(), "three");
}

#[test]
fn unknown_field_depth_cap_enforced() {
    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 1).unwrap();
    encode::write_uint(&mut buf, 99).unwrap();
    for _ in 0..70 {
        encode::write_array_len(&mut buf, 1).unwrap();
    }
    encode::write_uint(&mut buf, 0).unwrap();

    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    let mut r = buf.as_slice();
    let err = decode_span(&mut r, &mut strings).unwrap_err();
    assert!(matches!(err, DecodeError::DepthExceeded { max: 64 }));
}

#[test]
fn skip_value_depth_cap_enforced() {
    let mut buf = Vec::new();
    for _ in 0..70 {
        encode::write_array_len(&mut buf, 1).unwrap();
    }
    encode::write_uint(&mut buf, 0).unwrap();

    let mut r = buf.as_slice();
    let err = read::skip_value(&mut r, "test").unwrap_err();
    assert!(matches!(err, DecodeError::DepthExceeded { max: 64 }));
}

#[test]
fn unknown_fields_at_every_level_are_harvested() {
    // End-to-end: an unknown field at the payload, chunk, span, span link, and span event levels,
    // each carrying a new inline string, with every known string referenced by index afterwards. A
    // decoder that skipped these fields without harvesting would misresolve every reference.
    let mut buf = Vec::new();

    // Tracer payload: unknown field 99 -> "svc", then env (field 7) by reference, then chunks.
    encode::write_map_len(&mut buf, 3).unwrap();
    encode::write_uint(&mut buf, 99).unwrap();
    encode::write_str(&mut buf, "svc").unwrap(); // -> index 1
    encode::write_uint(&mut buf, 7).unwrap(); // env
    encode::write_uint(&mut buf, 1).unwrap(); // -> "svc"
    encode::write_uint(&mut buf, 11).unwrap(); // chunks
    encode::write_array_len(&mut buf, 1).unwrap();

    // Trace chunk: unknown field 99 -> "origin-x", then origin (field 2) by reference, then spans.
    encode::write_map_len(&mut buf, 3).unwrap();
    encode::write_uint(&mut buf, 99).unwrap();
    encode::write_str(&mut buf, "origin-x").unwrap(); // -> index 2
    encode::write_uint(&mut buf, 2).unwrap(); // origin
    encode::write_uint(&mut buf, 2).unwrap(); // -> "origin-x"
    encode::write_uint(&mut buf, 4).unwrap(); // spans
    encode::write_array_len(&mut buf, 1).unwrap();

    // Span: unknown field 99 -> "op", then name (field 2) by reference, then a link and an event.
    encode::write_map_len(&mut buf, 4).unwrap();
    encode::write_uint(&mut buf, 99).unwrap();
    encode::write_str(&mut buf, "op").unwrap(); // -> index 3
    encode::write_uint(&mut buf, 2).unwrap(); // name
    encode::write_uint(&mut buf, 3).unwrap(); // -> "op"

    // Span link: unknown field 99 -> "ts=9", then tracestate (field 4) by reference.
    encode::write_uint(&mut buf, 11).unwrap(); // links
    encode::write_array_len(&mut buf, 1).unwrap();
    encode::write_map_len(&mut buf, 2).unwrap();
    encode::write_uint(&mut buf, 99).unwrap();
    encode::write_str(&mut buf, "ts=9").unwrap(); // -> index 4
    encode::write_uint(&mut buf, 4).unwrap(); // tracestate
    encode::write_uint(&mut buf, 4).unwrap(); // -> "ts=9"

    // Span event: unknown field 99 -> "evt", then name (field 2) by reference.
    encode::write_uint(&mut buf, 12).unwrap(); // events
    encode::write_array_len(&mut buf, 1).unwrap();
    encode::write_map_len(&mut buf, 2).unwrap();
    encode::write_uint(&mut buf, 99).unwrap();
    encode::write_str(&mut buf, "evt").unwrap(); // -> index 5
    encode::write_uint(&mut buf, 2).unwrap(); // name
    encode::write_uint(&mut buf, 5).unwrap(); // -> "evt"

    let traces = decode_v1_payload(&buf, RESOLVED_BYTES_PER_PAYLOAD_BYTE)
        .expect("payload with unknown fields should decode")
        .traces;
    assert_eq!(traces.len(), 1);
    let t = &traces[0];
    assert_eq!(t.payload.env.as_ref(), "svc");
    assert_eq!(t.origin.as_ref(), "origin-x");
    assert_eq!(t.spans().len(), 1);
    let s = &t.spans()[0];
    assert_eq!(s.name(), "op");
    assert_eq!(s.span_links()[0].tracestate(), "ts=9");
    assert_eq!(s.span_events()[0].name(), "evt");
}

#[test]
fn any_value_depth_cap_enforced() {
    // Nest arrays past the depth cap: each level is `[type=6, arraylen=2, <inner element>]`.
    let mut buf = Vec::new();
    for _ in 0..70 {
        encode::write_uint(&mut buf, 6).unwrap();
        encode::write_array_len(&mut buf, 2).unwrap();
    }
    encode::write_uint(&mut buf, 4).unwrap(); // innermost: int
    encode::write_sint(&mut buf, 0).unwrap();

    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    let mut r = buf.as_slice();
    let err = value::read_any_value(&mut r, &mut strings).unwrap_err();
    assert!(matches!(err, DecodeError::DepthExceeded { max: 64 }));
}

#[test]
fn oversize_array_header_rejected() {
    let mut buf = Vec::new();
    encode::write_array_len(&mut buf, read::MAX_COLLECTION_SIZE + 1).unwrap();
    let mut r = buf.as_slice();
    let err = read::read_array_len(&mut r, "test").unwrap_err();
    assert!(matches!(err, DecodeError::OversizeHeader { .. }));
}

#[test]
fn collections_are_limited_as_the_reference_limits_them() {
    // The trace-agent checks a count against its limit before the bytes that remain, at 500,000 for every collection
    // but the string table, which allows 25,000,000 strings. Over the limit is a decoding error, under it but past the
    // bytes that remain is short input.
    let over = read::MAX_COLLECTION_SIZE + 1;
    let mut map = Vec::new();
    encode::write_map_len(&mut map, over).unwrap();
    let err = read::read_map_len(&mut map.as_slice(), "test").unwrap_err();
    assert!(matches!(err, DecodeError::OversizeHeader { .. }), "{err:?}");
    let mut array = Vec::new();
    encode::write_array_len(&mut array, over).unwrap();
    let err = read::read_array_len(&mut array.as_slice(), "test").unwrap_err();
    assert!(matches!(err, DecodeError::OversizeHeader { .. }), "{err:?}");

    // A string table of more strings than that, in a payload too short for them.
    let mut payload = vec![0x81, 0x01];
    payload.extend(array);
    let err = decode_v1_payload(&payload, RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap_err();
    assert!(matches!(err, DecodeError::ShortBytes { .. }), "{err:?}");
}

#[test]
fn array_count_beyond_remaining_bytes_is_short_input() {
    // Under MAX_COLLECTION_SIZE, but more elements than bytes remain: the trace-agent reports short input.
    let mut buf = Vec::new();
    encode::write_array_len(&mut buf, 1000).unwrap();
    encode::write_uint(&mut buf, 0).unwrap();
    let mut r = buf.as_slice();
    let err = read::read_array_len(&mut r, "test").unwrap_err();
    assert!(matches!(err, DecodeError::ShortBytes { context: "test" }), "{err:?}");
}

#[test]
fn implausible_array_count_rejected() {
    // Fewer elements than bytes remain, but more than the per-element minimum allows.
    let mut buf = Vec::new();
    encode::write_array_len(&mut buf, 3).unwrap();
    buf.extend_from_slice(&[0; 10]);
    let mut r = buf.as_slice();
    let err = read::read_array_len_with_minimum(&mut r, 4, "test").unwrap_err();
    assert!(
        matches!(err, DecodeError::ImplausibleHeaderCount { len: 3, .. }),
        "{err:?}"
    );
}

#[test]
fn implausibly_small_trace_chunks_rejected() {
    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 1).unwrap(); // tracer payload
    encode::write_uint(&mut buf, 11).unwrap(); // chunks
    encode::write_array_len(&mut buf, 2).unwrap();
    encode::write_map_len(&mut buf, 0).unwrap();
    encode::write_map_len(&mut buf, 0).unwrap();

    let err = decode_v1_payload(&buf, RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap_err();
    assert!(matches!(
        err,
        DecodeError::ImplausibleHeaderCount {
            context: "trace chunk list",
            len: 2,
            remaining: 2,
        }
    ));
}

#[test]
fn implausibly_small_spans_rejected() {
    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 1).unwrap(); // tracer payload
    encode::write_uint(&mut buf, 11).unwrap(); // chunks
    encode::write_array_len(&mut buf, 1).unwrap();
    encode::write_map_len(&mut buf, 2).unwrap(); // trace chunk
    encode::write_uint(&mut buf, 4).unwrap(); // spans
    encode::write_array_len(&mut buf, 2).unwrap();
    encode::write_map_len(&mut buf, 0).unwrap();
    encode::write_map_len(&mut buf, 0).unwrap();
    encode::write_uint(&mut buf, 6).unwrap(); // traceID; makes the chunk itself large enough
    encode::write_bin(&mut buf, &[0; 16]).unwrap();

    let err = decode_v1_payload(&buf, RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap_err();
    assert!(matches!(
        err,
        DecodeError::ImplausibleHeaderCount {
            context: "span list",
            len: 2,
            ..
        }
    ));
}

#[test]
fn map_counts_are_checked_against_the_remaining_bytes_only() {
    // As in the trace-agent, more entries than bytes remain is short input, and fewer is left
    // to the entries themselves to fail.
    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 1000).unwrap();
    encode::write_uint(&mut buf, 0).unwrap();
    let err = read::read_map_len(&mut buf.as_slice(), "test").unwrap_err();
    assert!(matches!(err, DecodeError::ShortBytes { context: "test" }), "{err:?}");

    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 2).unwrap();
    buf.extend_from_slice(&[0; 3]);
    assert_eq!(read::read_map_len(&mut buf.as_slice(), "test").unwrap(), 2);
}

#[test]
fn a_payload_cut_short_after_a_field_is_short_input() {
    // Four fields declared, the container ID given, then nothing. The trace-agent reads the fields until the bytes run
    // out, and reports short input.
    let err = decode_v1_payload(&[0x84, 0x03, 0xa2, b'g', b'o'], RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap_err();
    assert!(matches!(err, DecodeError::ShortBytes { .. }), "{err:?}");
}

#[test]
fn split_trace_id_short_is_zero_padded() {
    // Fewer than 16 bytes: right-aligned, high bytes zero.
    let (high, low) = split_trace_id(&[0xaa, 0xbb]);
    assert_eq!(high, 0);
    assert_eq!(low, 0xaabb);

    // Exactly 16 bytes.
    let id: Vec<u8> = (0..16).collect();
    let (high, low) = split_trace_id(&id);
    assert_eq!(high, 0x0001_0203_0405_0607);
    assert_eq!(low, 0x0809_0a0b_0c0d_0e0f);
}

#[test]
fn split_trace_id_overlong_keeps_final_16_bytes() {
    // 17 bytes: the leading byte must be dropped, not the trailing one.
    let id: Vec<u8> = (0..17).collect();
    let (high, low) = split_trace_id(&id);
    assert_eq!(high, 0x0102_0304_0506_0708);
    assert_eq!(low, 0x090a_0b0c_0d0e_0f10);
}

#[test]
fn overlong_trace_id_in_chunk_uses_final_16_bytes() {
    let id: Vec<u8> = (0..17).collect();

    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 1).unwrap(); // tracer payload
    encode::write_uint(&mut buf, 11).unwrap(); // chunks
    encode::write_array_len(&mut buf, 1).unwrap();
    encode::write_map_len(&mut buf, 2).unwrap(); // trace chunk
    encode::write_uint(&mut buf, 6).unwrap(); // traceID
    encode::write_bin(&mut buf, &id).unwrap();
    encode::write_uint(&mut buf, 5).unwrap(); // droppedTrace; keeps the chunk above its plausible minimum
    encode::write_bool(&mut buf, true).unwrap();

    let traces = decode_v1_payload(&buf, RESOLVED_BYTES_PER_PAYLOAD_BYTE)
        .expect("payload with overlong trace ID should decode")
        .traces;
    assert_eq!(traces.len(), 1);
    let (expected_high, expected_low) = split_trace_id(&id[1..]);
    assert_eq!(traces[0].trace_id_high, expected_high);
    assert_eq!(traces[0].trace_id_low, expected_low);
}

#[test]
fn overlong_trace_id_in_span_link_uses_final_16_bytes() {
    let id: Vec<u8> = (0..17).collect();

    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 1).unwrap(); // span
    encode::write_uint(&mut buf, 11).unwrap(); // links
    encode::write_array_len(&mut buf, 1).unwrap();
    encode::write_map_len(&mut buf, 1).unwrap(); // span link
    encode::write_uint(&mut buf, 1).unwrap(); // traceID
    encode::write_bin(&mut buf, &id).unwrap();

    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    let mut r = buf.as_slice();
    let span = decode_span(&mut r, &mut strings).unwrap();
    let (expected_high, expected_low) = split_trace_id(&id[1..]);
    assert_eq!(span.span_links()[0].trace_id_high(), expected_high);
    assert_eq!(span.span_links()[0].trace_id(), expected_low);
}

#[test]
fn bytes_after_the_payload_are_ignored() {
    // The trace-agent decodes the tracer payload and ignores what follows it.
    for trailing in [&[0xc1][..], &[0x2a], &[0x91, 0x01]] {
        let mut buf = Vec::new();
        encode::write_map_len(&mut buf, 1).unwrap();
        encode::write_uint(&mut buf, 2).unwrap(); // container ID
        encode::write_str(&mut buf, "abc").unwrap();
        buf.extend_from_slice(trailing);

        let decoded = decode_v1_payload(&buf, RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap();
        assert!(decoded.traces.is_empty(), "{trailing:?}");
    }
}

fn attrs(key: &str, value: &str) -> FastHashMap<MetaString, AttributeValue> {
    let mut map = FastHashMap::default();
    map.insert(ms(key), AttributeValue::String(ms(value)));
    map
}

#[test]
fn first_span_skips_empty_traces() {
    let traces = vec![
        Trace::new(Vec::new(), TraceIngestInfo::Datadog),
        Trace::new(vec![Span::default().with_span_id(7)], TraceIngestInfo::Datadog),
    ];
    assert_eq!(first_span(&traces).map(Span::span_id), Some(7));
    assert!(first_span(&[]).is_none());
}

#[test]
fn process_tags_resolve_payload_then_first_span_then_header() {
    let none = FastHashMap::default();
    let span = Span::default().with_attributes(attrs("_dd.tags.process", "from-span"));
    let payload = attrs("_dd.tags.process", "from-payload");

    assert_eq!(
        resolve_process_tags(&payload, Some(&span), Some("from-header")),
        "from-payload"
    );
    assert_eq!(
        resolve_process_tags(&none, Some(&span), Some("from-header")),
        "from-span"
    );
    assert_eq!(resolve_process_tags(&none, None, Some("from-header")), "from-header");
    assert_eq!(resolve_process_tags(&none, None, None), "");

    // A present but empty attribute still wins over the header, as in the trace-agent.
    let empty = attrs("_dd.tags.process", "");
    assert_eq!(resolve_process_tags(&empty, Some(&span), Some("from-header")), "");
}

/// Writes a one-entry attributes map whose string value is a literal. Its key is the literal `key`, or with `None` a
/// reference to the first string of the table.
fn write_string_attribute(buf: &mut Vec<u8>, key: Option<&str>, value: &str) {
    encode::write_array_len(buf, 3).unwrap();
    match key {
        Some(key) => encode::write_str(buf, key).unwrap(),
        None => encode::write_uint(buf, 1).map(|_| ()).unwrap(),
    }
    encode::write_uint(buf, 1).unwrap(); // AnyValue string
    encode::write_str(buf, value).unwrap();
}

#[test]
fn decoded_payload_attributes_stay_apart_from_chunk_attributes() {
    let mut buf = Vec::new();
    // Tracer payload: attributes (field 10), then one chunk (field 11).
    encode::write_map_len(&mut buf, 2).unwrap();
    encode::write_uint(&mut buf, 10).unwrap();
    write_string_attribute(&mut buf, Some("_dd.tags.process"), "from-payload");
    encode::write_uint(&mut buf, 11).unwrap();
    encode::write_array_len(&mut buf, 1).unwrap();
    // Trace chunk: attributes (field 3), then one span (field 4).
    encode::write_map_len(&mut buf, 2).unwrap();
    encode::write_uint(&mut buf, 3).unwrap();
    write_string_attribute(&mut buf, None, "from-chunk");
    encode::write_uint(&mut buf, 4).unwrap();
    encode::write_array_len(&mut buf, 1).unwrap();
    // Span: service (field 1), then attributes (field 9).
    encode::write_map_len(&mut buf, 2).unwrap();
    encode::write_uint(&mut buf, 1).unwrap();
    encode::write_str(&mut buf, "checkout-service").unwrap();
    encode::write_uint(&mut buf, 9).unwrap();
    write_string_attribute(&mut buf, None, "from-span");

    let decoded = decode_v1_payload(&buf, RESOLVED_BYTES_PER_PAYLOAD_BYTE).expect("payload should decode");

    assert_eq!(decoded.payload_attributes, attrs("_dd.tags.process", "from-payload"));
    assert_eq!(*decoded.traces[0].attributes, attrs("_dd.tags.process", "from-chunk"));
    // The chunk-level value must not win over the payload-level one.
    assert_eq!(
        resolve_process_tags(&decoded.payload_attributes, first_span(&decoded.traces), None),
        "from-payload"
    );
}

#[test]
fn sdk_otlp_export_resolves_payload_then_first_span() {
    let none = FastHashMap::default();
    let span = Span::default().with_attributes(attrs("_dd.sdk.otlp_export", "false"));

    assert_eq!(
        resolve_sdk_otlp_export(&attrs("_dd.sdk.otlp_export", "true"), Some(&span)),
        "true"
    );
    assert_eq!(resolve_sdk_otlp_export(&none, Some(&span)), "false");
    assert_eq!(resolve_sdk_otlp_export(&none, None), "");

    // Non-string attributes render as strings, as in the trace-agent.
    let mut bool_attr = FastHashMap::default();
    bool_attr.insert(ms("_dd.sdk.otlp_export"), AttributeValue::Bool(true));
    assert_eq!(resolve_sdk_otlp_export(&bool_attr, None), "true");
}

#[test]
fn references_that_resolve_to_too_many_bytes_are_rejected() {
    // One chunk of 100,000 spans whose string fields all reference one 256 KiB string, sent once: 3 MB whose
    // references would resolve to 100 GB.
    let large = "x".repeat(256 << 10);
    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 1).unwrap();
    encode::write_uint(&mut buf, 11).unwrap();
    encode::write_array_len(&mut buf, 1).unwrap();
    encode::write_map_len(&mut buf, 1).unwrap();
    encode::write_uint(&mut buf, 4).unwrap();
    encode::write_array_len(&mut buf, 100_000).unwrap();
    for i in 0..100_000u64 {
        encode::write_map_len(&mut buf, 6).unwrap();
        encode::write_uint(&mut buf, 1).unwrap();
        if i == 0 {
            encode::write_str(&mut buf, &large).unwrap();
        } else {
            encode::write_uint(&mut buf, 1).unwrap();
        }
        for field in [2, 3, 10] {
            encode::write_uint(&mut buf, field).unwrap();
            encode::write_uint(&mut buf, 1).unwrap();
        }
        encode::write_uint(&mut buf, 4).unwrap();
        encode::write_u64(&mut buf, i).unwrap();
        encode::write_uint(&mut buf, 5).unwrap();
        encode::write_u64(&mut buf, i).unwrap();
    }

    let start = std::time::Instant::now();
    let error = decode_v1_payload(&buf, RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap_err();
    let elapsed = start.elapsed();
    let budget = buf.len() * RESOLVED_BYTES_PER_PAYLOAD_BYTE;
    assert!(
        matches!(error, DecodeError::ResolvedStringsTooLarge { limit } if limit == budget),
        "{error:?}"
    );
    assert!(elapsed < std::time::Duration::from_secs(5), "took {elapsed:?}");

    // A small table resolves at least `MIN_RESOLVED_BYTES`, however small the payload.
    let strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    for _ in 0..read::MIN_RESOLVED_BYTES {
        strings.get(0).unwrap();
    }
    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    let index = strings
        .add_streaming("x".repeat(read::MIN_RESOLVED_BYTES).as_bytes())
        .unwrap();
    strings.get(index).unwrap();
    assert!(matches!(
        strings.get(index),
        Err(DecodeError::ResolvedStringsTooLarge { .. })
    ));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]
    #[test]
    fn property_test_arbitrary_bytes_never_panic(input in prop::collection::vec(any::<u8>(), 0..2048)) {
        // The decoder must never panic on malformed input; it returns Ok or Err. This is not
        // exhaustive but catches simple robustness regressions on every test run.
        let _ = decode_v1_payload(&input, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    }
}

#[test]
fn truncated_v1_payload_is_short_input() {
    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 2).unwrap();
    encode::write_uint(&mut buf, 2).unwrap(); // container ID
    buf.extend_from_slice(&[0xa5, b'a', b'b']); // a 5-byte string cut after 2 bytes
    let err = decode_v1_payload(&buf, RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap_err();
    assert!(
        matches!(
            err,
            DecodeError::ShortBytes {
                context: "container ID"
            }
        ),
        "{err:?}"
    );

    // A wrong type is still a decoding error.
    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 1).unwrap();
    encode::write_uint(&mut buf, 2).unwrap();
    encode::write_bool(&mut buf, true).unwrap();
    let err = decode_v1_payload(&buf, RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap_err();
    assert!(matches!(err, DecodeError::Msgpack { .. }), "{err:?}");
}

/// Encodes a v1.0 payload with `hostname` and a `_dd.git.commit.sha` payload attribute of `sha`, sent once as
/// literals, and `chunks` chunks of a trace ID and a priority.
fn fan_out_v1_payload(hostname: &str, sha: &str, chunks: u32) -> Vec<u8> {
    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 3).unwrap();
    encode::write_uint(&mut buf, 8).unwrap();
    encode::write_str(&mut buf, hostname).unwrap();
    encode::write_uint(&mut buf, 10).unwrap();
    encode::write_array_len(&mut buf, 3).unwrap();
    encode::write_str(&mut buf, "_dd.git.commit.sha").unwrap();
    encode::write_uint(&mut buf, 1).unwrap();
    encode::write_str(&mut buf, sha).unwrap();
    encode::write_uint(&mut buf, 11).unwrap();
    encode::write_array_len(&mut buf, chunks).unwrap();
    for chunk in 0..chunks {
        encode::write_map_len(&mut buf, 2).unwrap();
        encode::write_uint(&mut buf, 6).unwrap();
        encode::write_bin(&mut buf, &(u128::from(chunk) + 1).to_be_bytes()).unwrap();
        encode::write_uint(&mut buf, 1).unwrap();
        encode::write_sint(&mut buf, 1).unwrap();
    }
    buf
}

#[test]
fn payload_fields_and_attributes_are_charged_once_per_trace() {
    // A 1 MiB hostname and commit SHA sent once, then carried by 100,000 traces: a 4 MB payload whose traces would
    // carry 200 GB of them downstream.
    let large = "x".repeat(1 << 20);
    for (hostname, sha) in [(large.as_str(), "abc"), ("web-1", large.as_str())] {
        let bytes = fan_out_v1_payload(hostname, sha, 100_000);
        let budget = bytes.len() * RESOLVED_BYTES_PER_PAYLOAD_BYTE;
        let error = decode_v1_payload(&bytes, RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap_err();
        assert!(
            matches!(error, DecodeError::ResolvedStringsTooLarge { limit } if limit == budget),
            "{error:?}"
        );
    }

    // Many traces with the usual sizes of hostname and commit SHA are well within the bound.
    let sha = "4f0e7c2a9b1d3e5f60718293a4b5c6d7e8f90123";
    let decoded = decode_v1_payload(
        &fan_out_v1_payload("web-1.us-east-1.example.com", sha, 100_000),
        RESOLVED_BYTES_PER_PAYLOAD_BYTE,
    )
    .unwrap();
    assert_eq!(decoded.traces.len(), 100_000);
    assert_eq!(decoded.traces[99_999].payload.hostname, "web-1.us-east-1.example.com");
    assert_eq!(
        decoded.payload_attributes.get("_dd.git.commit.sha"),
        Some(&AttributeValue::String(ms(sha)))
    );
}

#[test]
fn every_reference_to_a_string_shares_it() {
    // A long service name sent once, then referenced by a second span.
    let service = "checkout-service-".repeat(8);
    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 1).unwrap();
    encode::write_uint(&mut buf, 11).unwrap();
    encode::write_array_len(&mut buf, 1).unwrap();
    encode::write_map_len(&mut buf, 1).unwrap();
    encode::write_uint(&mut buf, 4).unwrap();
    encode::write_array_len(&mut buf, 2).unwrap();
    for i in 0..2 {
        encode::write_map_len(&mut buf, 1).unwrap();
        encode::write_uint(&mut buf, 1).unwrap();
        if i == 0 {
            encode::write_str(&mut buf, &service).unwrap();
        } else {
            encode::write_uint(&mut buf, 1).unwrap();
        }
    }

    let decoded = decode_v1_payload(&buf, RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap();
    let spans = decoded.traces[0].spans();
    assert_eq!(spans[1].service(), service);
    assert_eq!(spans[0].service().as_ptr(), spans[1].service().as_ptr());
}

#[test]
fn a_chunk_without_a_priority_has_priority_zero() {
    // The trace-agent's chunk keeps its zero value when the payload omits the field.
    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 1).unwrap(); // tracer payload
    encode::write_uint(&mut buf, 11).unwrap(); // chunks
    encode::write_array_len(&mut buf, 1).unwrap();
    encode::write_map_len(&mut buf, 2).unwrap(); // trace chunk
    encode::write_uint(&mut buf, 6).unwrap(); // traceID
    encode::write_bin(&mut buf, &[1; 16]).unwrap();
    encode::write_uint(&mut buf, 2).unwrap(); // origin
    encode::write_str(&mut buf, "synthetics").unwrap();

    let decoded = decode_v1_payload(&buf, RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap();
    assert_eq!(decoded.traces[0].priority, Some(SamplingPriority::AutoDrop));
}

#[test]
fn invalid_utf8_strings_are_repaired_rather_than_rejected() {
    // The trace-agent reads strings without validating them, so it accepts the payload and keeps the bytes. Each
    // invalid byte becomes U+FFFD, as for the v0.7 format's strings.
    for (field, value) in [(1u64, &b"\xe3heckout"[..]), (2, &b"op\xff\xfe"[..])] {
        let mut buf = Vec::new();
        encode::write_map_len(&mut buf, 1).unwrap(); // tracer payload
        encode::write_uint(&mut buf, 11).unwrap(); // chunks
        encode::write_array_len(&mut buf, 1).unwrap();
        encode::write_map_len(&mut buf, 2).unwrap(); // trace chunk
        encode::write_uint(&mut buf, 6).unwrap(); // traceID
        encode::write_bin(&mut buf, &[1; 16]).unwrap();
        encode::write_uint(&mut buf, 4).unwrap(); // spans
        encode::write_array_len(&mut buf, 1).unwrap();
        encode::write_map_len(&mut buf, 3).unwrap(); // span
        encode::write_uint(&mut buf, 4).unwrap(); // spanID
        encode::write_u64(&mut buf, 7).unwrap();
        encode::write_uint(&mut buf, 3).unwrap(); // resource
        encode::write_str(&mut buf, "GET /checkout").unwrap();
        encode::write_uint(&mut buf, field).unwrap(); // service or name
        encode::write_str_len(&mut buf, value.len() as u32).unwrap();
        buf.extend_from_slice(value);

        let decoded = decode_v1_payload(&buf, RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap();
        let span = &decoded.traces[0].spans()[0];
        let actual = if field == 1 { span.service() } else { span.name() };
        assert_eq!(actual, read::repair_utf8(value), "{value:?}");
    }
}

#[test]
fn a_payload_that_ends_where_a_string_is_expected_is_a_decoding_error() {
    // The trace-agent reports its own error, not short input, when no byte is left where a string is expected, so the
    // payload is dropped as `decoding_error`. A string cut short is still short input.
    let err = decode_v1_payload(&[0x81, 0x07], RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap_err();
    assert!(matches!(err, DecodeError::Msgpack { context: "env", .. }), "{err:?}");

    let err = decode_v1_payload(&[0x81, 0x07, 0xa5, b'p', b'r'], RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap_err();
    assert!(matches!(err, DecodeError::ShortBytes { .. }), "{err:?}");
}

#[test]
fn attribute_doubles_are_read_as_the_reference_reads_them() {
    // `msgp.ReadFloat64Bytes` checks the length before the marker, so a double cut short is short input whatever its
    // marker, and it also takes a `float32`.
    let attribute = |value: &[u8]| {
        let mut buf = Vec::new();
        encode::write_array_len(&mut buf, 3).unwrap();
        encode::write_str(&mut buf, "k").unwrap();
        encode::write_uint(&mut buf, 3).unwrap(); // double
        buf.extend_from_slice(value);
        value::read_attributes_map(
            &mut buf.as_slice(),
            &mut StringTable::new(64, RESOLVED_BYTES_PER_PAYLOAD_BYTE),
            "test",
        )
    };
    let err = attribute(&[0xc9]).unwrap_err();
    assert!(matches!(err, DecodeError::ShortBytes { .. }), "{err:?}");
    let attributes = attribute(&[0xca, 0x40, 0x20, 0x00, 0x00]).unwrap();
    assert_eq!(attributes.get("k"), Some(&AttributeValue::Float(2.5)));
}

/// Encodes a v1.0 payload of one chunk and one span, whose span map has `num_fields` fields that `fields` writes, after
/// a span ID and a start time.
fn span_payload(num_fields: u32, fields: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 1).unwrap(); // tracer payload
    encode::write_uint(&mut buf, 11).unwrap(); // chunks
    encode::write_array_len(&mut buf, 1).unwrap();
    encode::write_map_len(&mut buf, 2).unwrap(); // trace chunk
    encode::write_uint(&mut buf, 6).unwrap(); // traceID
    encode::write_bin(&mut buf, &[1; 16]).unwrap();
    encode::write_uint(&mut buf, 4).unwrap(); // spans
    encode::write_array_len(&mut buf, 1).unwrap();
    encode::write_map_len(&mut buf, num_fields + 2).unwrap(); // span
    encode::write_uint(&mut buf, 4).unwrap(); // spanID
    encode::write_u64(&mut buf, 7).unwrap();
    encode::write_uint(&mut buf, 5).unwrap(); // start
    encode::write_u64(&mut buf, 1_700_000_000_000_000_000).unwrap();
    fields(&mut buf);
    buf
}

/// Asserts that `payload` fails as a duplicate streaming string at `index`, first seen at `first`.
fn assert_duplicate(payload: &[u8], index: u32, first: u32) {
    let err = decode_v1_payload(payload, RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap_err();
    assert!(
        matches!(err, DecodeError::DuplicateStreamingString { index: i, first: f } if i == index && f == first),
        "{err:?}"
    );
    assert_eq!(
        err.to_string(),
        format!("duplicate streaming string at index {index} (first seen at index {first})")
    );
}

#[test]
fn repeated_literals_are_rejected() {
    // As in the trace-agent, a literal that the table already holds would shift every later index, so the payload
    // fails. The empty string is at index 0 from the start.
    let repeated = span_payload(2, |buf| {
        encode::write_uint(buf, 1).unwrap(); // service: index 1
        encode::write_str(buf, "checkout").unwrap();
        encode::write_uint(buf, 2).unwrap(); // name: the same literal again
        encode::write_str(buf, "checkout").unwrap();
    });
    assert_duplicate(&repeated, 2, 1);

    let empty = span_payload(1, |buf| {
        encode::write_uint(buf, 10).unwrap(); // type: the empty literal
        encode::write_str(buf, "").unwrap();
    });
    assert_duplicate(&empty, 1, 0);

    // A string sent once and then referenced is accepted.
    let referenced = span_payload(2, |buf| {
        encode::write_uint(buf, 1).unwrap(); // service: index 1
        encode::write_str(buf, "checkout").unwrap();
        encode::write_uint(buf, 2).unwrap(); // name: index 1
        encode::write_uint(buf, 1).unwrap();
    });
    let decoded = decode_v1_payload(&referenced, RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap();
    let span = &decoded.traces[0].spans()[0];
    assert_eq!((span.service(), span.name()), ("checkout", "checkout"));
}

#[test]
fn repeated_literals_in_unknown_fields_are_rejected() {
    // Strings in an unknown field are streaming strings too, so the same rule applies to them.
    let within = span_payload(1, |buf| {
        encode::write_uint(buf, 99).unwrap(); // unknown field
        encode::write_array_len(buf, 2).unwrap();
        encode::write_str(buf, "x").unwrap(); // index 1
        encode::write_str(buf, "x").unwrap(); // the same literal again
    });
    assert_duplicate(&within, 2, 1);

    let after = span_payload(2, |buf| {
        encode::write_uint(buf, 99).unwrap(); // unknown field
        encode::write_str(buf, "checkout").unwrap(); // index 1
        encode::write_uint(buf, 1).unwrap(); // service: the same literal again
        encode::write_str(buf, "checkout").unwrap();
    });
    assert_duplicate(&after, 2, 1);

    let empty = span_payload(1, |buf| {
        encode::write_uint(buf, 99).unwrap(); // unknown field
        encode::write_map_len(buf, 1).unwrap();
        encode::write_str(buf, "").unwrap(); // the empty literal, as a key
        encode::write_uint(buf, 1).unwrap();
    });
    assert_duplicate(&empty, 1, 0);
}

/// Encodes a v1.0 payload of `table` as its string table, then one chunk of `priority` and one span whose service and
/// name are references `service` and `name`.
fn table_payload(table: &[&str], priority: i64, service: u32, name: u32) -> Vec<u8> {
    let mut buf = Vec::new();
    encode::write_map_len(&mut buf, 2).unwrap(); // tracer payload
    encode::write_uint(&mut buf, 1).unwrap(); // string table
    encode::write_array_len(&mut buf, table.len() as u32).unwrap();
    for s in table {
        encode::write_str(&mut buf, s).unwrap();
    }
    encode::write_uint(&mut buf, 11).unwrap(); // chunks
    encode::write_array_len(&mut buf, 1).unwrap();
    encode::write_map_len(&mut buf, 3).unwrap(); // trace chunk
    encode::write_uint(&mut buf, 1).unwrap(); // priority
    encode::write_sint(&mut buf, priority).unwrap();
    encode::write_uint(&mut buf, 6).unwrap(); // traceID
    encode::write_bin(&mut buf, &[1; 16]).unwrap();
    encode::write_uint(&mut buf, 4).unwrap(); // spans
    encode::write_array_len(&mut buf, 1).unwrap();
    encode::write_map_len(&mut buf, 4).unwrap(); // span
    encode::write_uint(&mut buf, 1).unwrap(); // service
    encode::write_uint(&mut buf, u64::from(service)).unwrap();
    encode::write_uint(&mut buf, 2).unwrap(); // name
    encode::write_uint(&mut buf, u64::from(name)).unwrap();
    encode::write_uint(&mut buf, 3).unwrap(); // resource
    encode::write_str(&mut buf, "GET /checkout/cart").unwrap();
    encode::write_uint(&mut buf, 4).unwrap(); // spanID
    encode::write_u64(&mut buf, 7).unwrap();
    buf
}

#[test]
fn string_table_entries_are_streaming_strings() {
    // As in the trace-agent, each entry takes the next index. A leading empty string takes none, because index 0
    // already holds it.
    for (table, service, name) in [(&["a", "b"][..], 2, 1), (&["", "a", "b"][..], 2, 1)] {
        let decoded =
            decode_v1_payload(&table_payload(table, 1, service, name), RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap();
        let span = &decoded.traces[0].spans()[0];
        assert_eq!((span.service(), span.name()), ("b", "a"), "{table:?}");
    }

    // A duplicate entry is rejected, and so is an empty string at any other position.
    assert_duplicate(&table_payload(&["a", "b", "a"], 1, 1, 1), 3, 1);
    assert_duplicate(&table_payload(&["a", "", "b"], 1, 1, 1), 2, 0);
    assert_duplicate(&table_payload(&["", ""], 1, 0, 0), 1, 0);

    // A literal that repeats an entry is rejected too.
    let mut payload = Vec::new();
    encode::write_map_len(&mut payload, 2).unwrap(); // tracer payload
    encode::write_uint(&mut payload, 1).unwrap(); // string table
    encode::write_array_len(&mut payload, 2).unwrap();
    encode::write_str(&mut payload, "a").unwrap();
    encode::write_str(&mut payload, "b").unwrap();
    encode::write_uint(&mut payload, 7).unwrap(); // env: the literal "a"
    encode::write_str(&mut payload, "a").unwrap();
    assert_duplicate(&payload, 3, 1);
}

#[test]
fn literals_that_repair_to_the_same_text_are_distinct() {
    // As in the trace-agent, the table tells literals apart by the bytes sent: two literals that are equal only after
    // UTF-8 repair each take an index, and both resolve to the repaired text.
    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    assert_eq!(strings.add_streaming(b"a\xff").unwrap(), 1);
    assert_eq!(strings.add_streaming(b"a\xfe").unwrap(), 2);
    assert_eq!(strings.get(1).unwrap(), "a\u{FFFD}");
    assert_eq!(strings.get(2).unwrap(), "a\u{FFFD}");

    // A repaired literal whose text a valid literal already sent is distinct as well.
    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    assert_eq!(strings.add_streaming("b\u{FFFD}".as_bytes()).unwrap(), 1);
    assert_eq!(strings.add_streaming(b"b\xff").unwrap(), 2);
    assert_eq!(strings.get(2).unwrap(), "b\u{FFFD}");
}

#[test]
fn a_repeated_invalid_literal_is_rejected() {
    // The same invalid bytes sent again are a duplicate, even though repair hides them.
    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    assert_eq!(strings.add_streaming(b"a\xff").unwrap(), 1);
    assert_eq!(strings.add_streaming(b"z").unwrap(), 2);
    let err = strings.add_streaming(b"a\xff").unwrap_err();
    assert!(
        matches!(err, DecodeError::DuplicateStreamingString { index: 3, first: 1 }),
        "{err:?}"
    );

    let payload = span_payload(2, |buf| {
        encode::write_uint(buf, 1).unwrap(); // service: index 1
        encode::write_str_len(buf, 2).unwrap();
        buf.extend_from_slice(b"a\xff");
        encode::write_uint(buf, 2).unwrap(); // name: the same bytes again
        encode::write_str_len(buf, 2).unwrap();
        buf.extend_from_slice(b"a\xff");
    });
    assert_duplicate(&payload, 2, 1);
}

#[test]
fn a_valid_literal_after_its_repaired_copy_is_accepted_once() {
    // The first valid copy of a text whose first copy was repaired collides with it rather than repeats it, so it
    // takes an index. A second valid copy repeats the first valid one.
    let mut strings = StringTable::new(0, RESOLVED_BYTES_PER_PAYLOAD_BYTE);
    assert_eq!(strings.add_streaming(b"a\xff").unwrap(), 1);
    assert_eq!(strings.add_streaming("a\u{FFFD}".as_bytes()).unwrap(), 2);
    assert_eq!(strings.get(2).unwrap(), "a\u{FFFD}");
    let err = strings.add_streaming("a\u{FFFD}".as_bytes()).unwrap_err();
    assert!(
        matches!(err, DecodeError::DuplicateStreamingString { index: 3, first: 2 }),
        "{err:?}"
    );
}

#[test]
fn a_chunk_of_priority_none_keeps_its_priority() {
    // The reference keeps -128 on the chunk. Its samplers, and ours, read it as no priority.
    let decoded = decode_v1_payload(&table_payload(&["svc"], -128, 1, 1), RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap();
    assert_eq!(decoded.traces[0].priority, Some(SamplingPriority::NoPriority));
    let decoded = decode_v1_payload(&table_payload(&["svc"], 2, 1, 1), RESOLVED_BYTES_PER_PAYLOAD_BYTE).unwrap();
    assert_eq!(decoded.traces[0].priority, Some(SamplingPriority::UserKeep));
}

#[test]
fn oracle_cases_decode_as_the_reference_decodes_them() {
    // `testdata/v1_cases.json` holds what the trace-agent's own decoder made of each body, where
    // `testdata/v1_decoder_cases.json` holds payloads of the reference encoder.
    crate::decoders::datadog::json::tests::check_fixture(
        include_str!("testdata/v1_cases.json"),
        |_, body| decode_v1_payload(body, RESOLVED_BYTES_PER_PAYLOAD_BYTE),
        &[],
        false,
    );
}
