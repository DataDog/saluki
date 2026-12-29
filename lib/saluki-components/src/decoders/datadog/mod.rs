//! Decoders for the Datadog APM trace wire formats.
//!
//! [`decode_v04_payload`](crate::decoders::datadog::decode_v04_payload) decodes the v0.4 MessagePack `[][]Span` format,
//! [`decode_v05_payload`](crate::decoders::datadog::decode_v05_payload) the v0.5 MessagePack dictionary format,
//! [`decode_v07_payload`](crate::decoders::datadog::decode_v07_payload) the v0.7 MessagePack `TracerPayload` format,
//! [`decode_v04_json`](crate::decoders::datadog::decode_v04_json) the v0.4 format in JSON, and
//! [`decode_v01_json`](crate::decoders::datadog::decode_v01_json) the v0.1 JSON `[]Span` format, into the same output
//! as the v1.0 decoder; see their modules for how they match the trace-agent. The JSON and v0.7 decoders convert the
//! classic tracer payload model to the same output. The rest of this page covers the v1.0 format (also called the
//! `idx`/`etp`
//! format).
//!
//! The v1.0 trace API (`Content-Type: application/msgpack`, endpoint `v1.0`) sends a tracer payload
//! in a custom MessagePack layout rather than protobuf-over-msgpack. Its defining traits:
//!
//! - A **streaming string table**: a string appears once as a literal, then by `uint32` index
//!   thereafter.
//! - **Structs are maps keyed by field number** (`uint32`), not by name.
//! - **Attribute maps are flat arrays** with three slots per entry (`key`, `type`, `value`).
//! - **`AnyValue`** is a `uint32` type discriminant followed by the value.
//!
//! A string reference takes a few bytes but can stand for a string of any length. The caller bounds the bytes that the
//! references of a payload resolve to, per byte of the payload, with a floor of 1 MiB. A payload past the bound fails
//! with [`DecodeError::ResolvedStringsTooLarge`](datadog::DecodeError::ResolvedStringsTooLarge). The trace-agent has no
//! such bound, so this is a deliberate deviation. The v0.5 decoder applies the same bound.
//!
//! Every trace gets a copy of the payload's own fields and attributes, and downstream work is per trace. So the
//! decoder charges those strings once per trace.
//!
//! [`decode_v1_payload`](datadog::decode_v1_payload) decodes one tracer payload into the unified
//! `Trace` model, producing one `Trace` per trace chunk. String references are resolved to owned
//! strings during decode.

use std::sync::Arc;

use saluki_common::collections::FastHashMap;
use saluki_core::data_model::event::trace::{
    AttributeValue, PayloadFields, SamplingPriority, Span, SpanEvent, SpanLink, Trace, TraceIngestInfo,
};
use stringtheory::MetaString;

mod convert;
mod error;
mod json;
mod read;
mod string_table;
mod v04;
mod v05;
mod v07;
mod value;

#[cfg(test)]
mod tests;
pub use self::error::DecodeError;
pub(crate) use self::json::decode_v04_any;
pub use self::json::{decode_v01_json, decode_v04_json};
use self::read::ResolvedBytes;
pub(crate) use self::read::{resolved_limit, shared};
use self::string_table::StringTable;
#[cfg(test)]
pub(crate) use self::tests::traces_from_priority_payloads;
pub use self::v04::decode_v04_payload;
pub use self::v05::decode_v05_payload;
pub use self::v07::decode_v07_payload;
use crate::common::traces::{attribute_as_string, TAG_PROCESS_TAGS, TAG_SDK_OTLP_EXPORT};

/// Plausible minimum average wire size of a trace chunk containing a span list and 16-byte trace ID.
const MIN_BYTES_PER_TRACE_CHUNK: u32 = 22;

/// Plausible minimum average wire size of a span containing a random span ID and epoch-nanosecond start time.
const MIN_BYTES_PER_SPAN: u32 = 21;

/// A decoded v1.0 tracer payload.
#[derive(Debug)]
pub struct DecodedV1 {
    /// One trace per trace chunk. Each trace's attributes are its chunk's attributes only.
    pub traces: Vec<Trace>,
    /// The tracer payload's own attributes, kept apart from the chunk attributes so that payload-level values win
    /// where the trace-agent's receiver reads only the payload (process tags, SDK export mode), and so that
    /// they can be written back on the tracer payload rather than on every chunk.
    pub payload_attributes: FastHashMap<MetaString, AttributeValue>,
}

/// Decodes a single v1.0 tracer payload into unified trace events.
///
/// Each trace chunk in the payload becomes one [`Trace`]. Payload-level metadata (container ID,
/// tracer language, environment, and so on) is cloned onto every trace. Payload-level attributes
/// are returned separately, in [`DecodedV1::payload_attributes`].
///
/// # Errors
///
/// Returns a [`DecodeError`] if the input is not a well-formed v1.0 tracer payload (truncated,
/// malformed MessagePack, oversized headers, out-of-range string references, and so on), or
/// [`DecodeError::ResolvedStringsTooLarge`] if its string references resolve to more than
/// `resolved_bytes_per_payload_byte` bytes for each of its bytes.
pub fn decode_v1_payload(bytes: &[u8], resolved_bytes_per_payload_byte: usize) -> Result<DecodedV1, DecodeError> {
    // As in the trace-agent, what follows the payload is ignored.
    let payload = decode_tracer_payload(&mut &bytes[..], resolved_bytes_per_payload_byte)?;

    let payload_fields = PayloadFields {
        container_id: payload.container_id,
        language_name: payload.language_name,
        language_version: payload.language_version,
        tracer_version: payload.tracer_version,
        runtime_id: payload.runtime_id,
        env: payload.env,
        hostname: payload.hostname,
        app_version: payload.app_version,
        ..PayloadFields::default()
    };

    let mut traces = Vec::with_capacity(payload.chunks.len());
    for chunk in payload.chunks {
        let mut trace = Trace::new(chunk.spans, TraceIngestInfo::Datadog);
        trace.trace_id_high = chunk.trace_id_high;
        trace.trace_id_low = chunk.trace_id_low;
        trace.origin = chunk.origin;
        trace.payload = payload_fields.clone();
        trace.attributes = Arc::new(chunk.attributes);
        // The trace-agent keeps the chunk priority as it is, -128 (`PriorityNone`) included, and its samplers read
        // -128 as no priority. The priority is always set, so that the sampler does not fall back to the
        // `_sampling_priority_v1` metric of the spans, which the trace-agent does not read for a v1.0 chunk.
        trace.priority = Some(chunk.priority);
        trace.dropped_trace = chunk.dropped_trace;
        trace.sampling_mechanism = chunk.sampling_mechanism;
        traces.push(trace);
    }

    Ok(DecodedV1 {
        traces,
        payload_attributes: payload.attributes,
    })
}

/// Returns the first span of the first non-empty trace, as the trace-agent's receiver picks it.
pub fn first_span(traces: &[Trace]) -> Option<&Span> {
    traces.iter().find_map(|trace| trace.spans().first())
}

/// Resolves a payload's process tags for
/// [`ReceiverMetadata::process_tags`](saluki_core::data_model::event::trace::ReceiverMetadata::process_tags).
///
/// As in the trace-agent's receiver, the payload attribute wins, then the first span's attribute, then the
/// `X-Datadog-Process-Tags` header. An attribute that is present but empty still wins.
pub fn resolve_process_tags(
    payload_attributes: &FastHashMap<MetaString, AttributeValue>, first_span: Option<&Span>, header: Option<&str>,
) -> MetaString {
    payload_attributes
        .get(TAG_PROCESS_TAGS)
        .or_else(|| first_span.and_then(|span| span.attributes.get(TAG_PROCESS_TAGS)))
        .map(attribute_to_meta_string)
        .unwrap_or_else(|| header.map(MetaString::from).unwrap_or_default())
}

/// Resolves a payload's SDK export mode for
/// [`ReceiverMetadata::sdk_otlp_export`](saluki_core::data_model::event::trace::ReceiverMetadata::sdk_otlp_export).
///
/// As in the trace-agent's receiver, the payload attribute wins, then the first span's attribute. The span attribute
/// is left in place.
pub fn resolve_sdk_otlp_export(
    payload_attributes: &FastHashMap<MetaString, AttributeValue>, first_span: Option<&Span>,
) -> MetaString {
    payload_attributes
        .get(TAG_SDK_OTLP_EXPORT)
        .or_else(|| first_span.and_then(|span| span.attributes.get(TAG_SDK_OTLP_EXPORT)))
        .map(attribute_to_meta_string)
        .unwrap_or_default()
}

/// Renders an attribute as a string, keeping string values shared rather than copying them.
fn attribute_to_meta_string(value: &AttributeValue) -> MetaString {
    match value {
        AttributeValue::String(s) => s.clone(),
        other => MetaString::from(attribute_as_string(other).into_owned()),
    }
}

/// Intermediate representation of a decoded tracer payload before chunks are lifted into `Trace`s.
struct DecodedPayload {
    container_id: MetaString,
    language_name: MetaString,
    language_version: MetaString,
    tracer_version: MetaString,
    runtime_id: MetaString,
    env: MetaString,
    hostname: MetaString,
    app_version: MetaString,
    attributes: FastHashMap<MetaString, AttributeValue>,
    chunks: Vec<DecodedChunk>,
}

/// Intermediate representation of a decoded trace chunk.
struct DecodedChunk {
    /// Zero when the payload omits it, as the trace-agent's chunk keeps its zero value.
    priority: SamplingPriority,
    origin: MetaString,
    attributes: FastHashMap<MetaString, AttributeValue>,
    spans: Vec<Span>,
    dropped_trace: bool,
    trace_id_high: u64,
    trace_id_low: u64,
    sampling_mechanism: u32,
}

/// Splits a big-endian trace ID byte string into its high and low 64-bit halves.
///
/// IDs longer than 16 bytes use the final 16 bytes, matching `normalizeTraceChunkV1` in the
/// reference decoder; shorter IDs are right-aligned (high-order bytes treated as zero).
fn split_trace_id(id: &[u8]) -> (u64, u64) {
    let mut buf = [0u8; 16];
    if id.len() >= 16 {
        buf.copy_from_slice(&id[id.len() - 16..]);
    } else {
        buf[16 - id.len()..].copy_from_slice(id);
    }
    let high = u64::from_be_bytes(buf[0..8].try_into().unwrap());
    let low = u64::from_be_bytes(buf[8..16].try_into().unwrap());
    (high, low)
}

/// Decodes the top-level `TracerPayload` map.
fn decode_tracer_payload(r: &mut &[u8], resolved_bytes_per_payload_byte: usize) -> Result<DecodedPayload, DecodeError> {
    let mut strings = StringTable::new(r.len(), resolved_bytes_per_payload_byte);
    let mut payload = DecodedPayload {
        container_id: MetaString::empty(),
        language_name: MetaString::empty(),
        language_version: MetaString::empty(),
        tracer_version: MetaString::empty(),
        runtime_id: MetaString::empty(),
        env: MetaString::empty(),
        hostname: MetaString::empty(),
        app_version: MetaString::empty(),
        attributes: FastHashMap::default(),
        chunks: Vec::new(),
    };

    let num_fields = read::read_map_len(r, "tracer payload")?;
    for _ in 0..num_fields {
        let field = read::read_u32(r, "tracer payload field")?;
        match field {
            1 => {
                // The string table must arrive first so later references resolve. Anything beyond
                // the seeded empty string means fields were decoded before it.
                if strings.len() > 1 {
                    return Err(DecodeError::StringsNotFirst);
                }
                decode_string_table(r, &mut strings)?;
            }
            2 => payload.container_id = value::read_streaming_string(r, &mut strings, "container ID")?,
            3 => payload.language_name = value::read_streaming_string(r, &mut strings, "language name")?,
            4 => payload.language_version = value::read_streaming_string(r, &mut strings, "language version")?,
            5 => payload.tracer_version = value::read_streaming_string(r, &mut strings, "tracer version")?,
            6 => payload.runtime_id = value::read_streaming_string(r, &mut strings, "runtime ID")?,
            7 => payload.env = value::read_streaming_string(r, &mut strings, "env")?,
            8 => payload.hostname = value::read_streaming_string(r, &mut strings, "hostname")?,
            9 => payload.app_version = value::read_streaming_string(r, &mut strings, "app version")?,
            10 => payload.attributes = value::read_attributes_map(r, &mut strings, "tracer payload attributes")?,
            11 => payload.chunks = decode_chunk_list(r, &mut strings)?,
            _ => value::harvest_unknown_field(r, &mut strings, "tracer payload field")?,
        }
    }

    let fields = [
        &payload.container_id,
        &payload.language_name,
        &payload.language_version,
        &payload.tracer_version,
        &payload.runtime_id,
        &payload.env,
        &payload.hostname,
        &payload.app_version,
    ];
    charge_per_trace(strings.resolved(), &fields, &payload.attributes, payload.chunks.len())?;

    Ok(payload)
}

/// Charges a payload's own fields and attributes once per trace against its resolved-bytes budget.
///
/// They resolve once, but every trace carries them, and downstream work is per trace: the encoder writes them into
/// each trace's payload, and stats key each trace by them. Without the charge, one large hostname or version sent once
/// and a payload of many small chunks would cost work out of all proportion to its size.
fn charge_per_trace(
    resolved: &ResolvedBytes, fields: &[&MetaString], attributes: &FastHashMap<MetaString, AttributeValue>,
    traces: usize,
) -> Result<(), DecodeError> {
    let per_trace = fields.iter().map(|field| field.len()).sum::<usize>()
        + attributes
            .iter()
            .map(|(key, value)| key.len() + attribute_string_bytes(value))
            .sum::<usize>();
    resolved.charge(per_trace.saturating_mul(traces))
}

/// Returns the bytes of the strings and byte strings an attribute value holds.
pub(crate) fn attribute_string_bytes(value: &AttributeValue) -> usize {
    match value {
        AttributeValue::String(s) => s.len(),
        AttributeValue::Bytes(bytes) => bytes.len(),
        AttributeValue::Array(values) => values.iter().map(attribute_string_bytes).sum(),
        AttributeValue::KeyValueList(entries) => entries
            .iter()
            .map(|(key, value)| key.len() + attribute_string_bytes(value))
            .sum(),
        AttributeValue::Bool(_) | AttributeValue::Int(_) | AttributeValue::Float(_) => 0,
    }
}

/// Decodes the string table array (field 1 of the tracer payload).
///
/// Each entry is a streaming string, so a duplicate entry is an error. As in the trace-agent, a leading empty string
/// takes no index, because index 0 already holds it. An empty string at any other position is a duplicate.
fn decode_string_table(r: &mut &[u8], strings: &mut StringTable) -> Result<(), DecodeError> {
    let num_strings = read::v0_read_dictionary_len(r, "string table")?;
    for position in 0..num_strings {
        let raw = read::read_str_bytes(r, "string table entry")?;
        if position == 0 && raw.is_empty() {
            continue;
        }
        strings.add_streaming(raw)?;
    }
    Ok(())
}

/// Decodes the list of trace chunks (field 11 of the tracer payload).
fn decode_chunk_list(r: &mut &[u8], strings: &mut StringTable) -> Result<Vec<DecodedChunk>, DecodeError> {
    let num_chunks = read::read_array_len_with_minimum(r, MIN_BYTES_PER_TRACE_CHUNK, "trace chunk list")?;
    let mut chunks = Vec::with_capacity(read::preallocation(num_chunks));
    for _ in 0..num_chunks {
        chunks.push(decode_chunk(r, strings)?);
    }
    Ok(chunks)
}

/// Decodes a single `TraceChunk` map.
fn decode_chunk(r: &mut &[u8], strings: &mut StringTable) -> Result<DecodedChunk, DecodeError> {
    let mut priority = SamplingPriority::AutoDrop;
    let mut origin = MetaString::empty();
    let mut attributes = FastHashMap::default();
    let mut spans = Vec::new();
    let mut dropped_trace = false;
    let mut trace_id_high = 0;
    let mut trace_id_low = 0;
    let mut sampling_mechanism = 0;

    let num_fields = read::read_map_len(r, "trace chunk")?;
    for _ in 0..num_fields {
        let field = read::read_u32(r, "trace chunk field")?;
        match field {
            1 => priority = read::read_i32(r, "trace chunk priority")?.into(),
            2 => origin = value::read_streaming_string(r, strings, "trace chunk origin")?,
            3 => attributes = value::read_attributes_map(r, strings, "trace chunk attributes")?,
            4 => spans = decode_span_list(r, strings)?,
            5 => dropped_trace = read::read_bool(r, "trace chunk droppedTrace")?,
            6 => {
                let id = read::read_bytes(r, "trace chunk traceID")?;
                (trace_id_high, trace_id_low) = split_trace_id(&id);
            }
            7 => sampling_mechanism = read::read_u32(r, "trace chunk samplingMechanism")?,
            _ => value::harvest_unknown_field(r, strings, "trace chunk field")?,
        }
    }

    Ok(DecodedChunk {
        priority,
        origin,
        attributes,
        spans,
        dropped_trace,
        trace_id_high,
        trace_id_low,
        sampling_mechanism,
    })
}

/// Decodes the list of spans within a trace chunk (field 4).
fn decode_span_list(r: &mut &[u8], strings: &mut StringTable) -> Result<Vec<Span>, DecodeError> {
    let num_spans = read::read_array_len_with_minimum(r, MIN_BYTES_PER_SPAN, "span list")?;
    let mut spans = Vec::with_capacity(read::preallocation(num_spans));
    for _ in 0..num_spans {
        spans.push(decode_span(r, strings)?);
    }
    Ok(spans)
}

/// Decodes a single `Span` map.
fn decode_span(r: &mut &[u8], strings: &mut StringTable) -> Result<Span, DecodeError> {
    let mut service = MetaString::empty();
    let mut name = MetaString::empty();
    let mut resource = MetaString::empty();
    let mut span_id = 0;
    let mut parent_id = 0;
    let mut start = 0;
    let mut duration = 0;
    let mut error = 0;
    let mut attributes = FastHashMap::default();
    let mut span_type = MetaString::empty();
    let mut links = Vec::new();
    let mut events = Vec::new();
    let mut env = MetaString::empty();
    let mut version = MetaString::empty();
    let mut component = MetaString::empty();
    let mut kind = 0;

    let num_fields = read::read_map_len(r, "span")?;
    for _ in 0..num_fields {
        let field = read::read_u32(r, "span field")?;
        match field {
            1 => service = value::read_streaming_string(r, strings, "span service")?,
            2 => name = value::read_streaming_string(r, strings, "span name")?,
            3 => resource = value::read_streaming_string(r, strings, "span resource")?,
            4 => span_id = read::read_u64(r, "span spanID")?,
            5 => parent_id = read::read_u64(r, "span parentID")?,
            6 => start = read::read_u64(r, "span start")?,
            7 => duration = read::read_u64(r, "span duration")?,
            8 => error = i32::from(read::read_bool(r, "span error")?),
            9 => attributes = value::read_attributes_map(r, strings, "span attributes")?,
            10 => span_type = value::read_streaming_string(r, strings, "span type")?,
            11 => links = decode_span_link_list(r, strings)?,
            12 => events = decode_span_event_list(r, strings)?,
            13 => env = value::read_streaming_string(r, strings, "span env")?,
            14 => version = value::read_streaming_string(r, strings, "span version")?,
            15 => component = value::read_streaming_string(r, strings, "span component")?,
            16 => kind = read::read_u32(r, "span kind")?,
            _ => value::harvest_unknown_field(r, strings, "span field")?,
        }
    }

    Ok(Span::new(
        service, name, resource, span_type, span_id, parent_id, start, duration, error,
    )
    .with_attributes(attributes)
    .with_span_links(links)
    .with_span_events(events)
    .with_env(env)
    .with_version(version)
    .with_component(component)
    .with_kind(kind))
}

/// Decodes the list of span links within a span (field 11).
fn decode_span_link_list(r: &mut &[u8], strings: &mut StringTable) -> Result<Vec<SpanLink>, DecodeError> {
    let num_links = read::read_array_len(r, "span link list")?;
    let mut links = Vec::with_capacity(read::preallocation(num_links));
    for _ in 0..num_links {
        links.push(decode_span_link(r, strings)?);
    }
    Ok(links)
}

/// Decodes a single `SpanLink` map.
fn decode_span_link(r: &mut &[u8], strings: &mut StringTable) -> Result<SpanLink, DecodeError> {
    let mut trace_id_high = 0;
    let mut trace_id_low = 0;
    let mut span_id = 0;
    let mut attributes = FastHashMap::default();
    let mut tracestate = MetaString::empty();
    let mut flags = 0;

    let num_fields = read::read_map_len(r, "span link")?;
    for _ in 0..num_fields {
        let field = read::read_u32(r, "span link field")?;
        match field {
            1 => {
                let id = read::read_bytes(r, "span link traceID")?;
                (trace_id_high, trace_id_low) = split_trace_id(&id);
            }
            2 => span_id = read::read_u64(r, "span link spanID")?,
            3 => attributes = value::read_attributes_map(r, strings, "span link attributes")?,
            4 => tracestate = value::read_streaming_string(r, strings, "span link tracestate")?,
            5 => flags = read::read_u32(r, "span link flags")?,
            _ => value::harvest_unknown_field(r, strings, "span link field")?,
        }
    }

    Ok(SpanLink::new(trace_id_low, span_id)
        .with_trace_id_high(trace_id_high)
        .with_attributes(attributes)
        .with_tracestate(tracestate)
        .with_flags(flags))
}

/// Decodes the list of span events within a span (field 12).
fn decode_span_event_list(r: &mut &[u8], strings: &mut StringTable) -> Result<Vec<SpanEvent>, DecodeError> {
    let num_events = read::read_array_len(r, "span event list")?;
    let mut events = Vec::with_capacity(read::preallocation(num_events));
    for _ in 0..num_events {
        events.push(decode_span_event(r, strings)?);
    }
    Ok(events)
}

/// Decodes a single `SpanEvent` map.
fn decode_span_event(r: &mut &[u8], strings: &mut StringTable) -> Result<SpanEvent, DecodeError> {
    let mut time = 0;
    let mut name = MetaString::empty();
    let mut attributes = FastHashMap::default();

    let num_fields = read::read_map_len(r, "span event")?;
    for _ in 0..num_fields {
        let field = read::read_u32(r, "span event field")?;
        match field {
            1 => time = read::read_u64(r, "span event time")?,
            2 => name = value::read_streaming_string(r, strings, "span event name")?,
            3 => attributes = value::read_attributes_map(r, strings, "span event attributes")?,
            _ => value::harvest_unknown_field(r, strings, "span event field")?,
        }
    }

    Ok(SpanEvent::new(time, name).with_attributes(attributes))
}
