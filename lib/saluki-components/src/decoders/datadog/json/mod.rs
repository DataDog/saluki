//! Decoders for the Datadog v0.4 APM trace format in JSON, the `[][]Span` body that tracers send to `/v0.4/traces`,
//! `/v0.3/traces` and `/v0.2/traces` with a JSON media type, and for the v0.1 format, the `[]Span` body of
//! `/v0.1/spans` and `/spans`.
//!
//! [`decode_v04_json`] decodes these bodies as the trace-agent's receiver does: `json.NewDecoder(body).Decode` into
//! `pb.Traces`, then a conversion to the v1.0 model. It decodes in two steps:
//!
//! 1. [Deserialization](de) into the classic protobuf types, as `encoding/json` decodes into `pb.Traces`. Bytes after
//!    the first value are ignored, as `json.Decoder` ignores them, and a body that ends before its first value is
//!    complete is [`DecodeError::UnexpectedEof`], as Go's `io.EOF` and `io.ErrUnexpectedEOF`.
//! 2. [Conversion](super::convert) into unified traces.
//!
//! [`decode_v04_any`] is the trace-agent's "do our best" branch for any other media type: JSON first, then MessagePack.
//!
//! [`decode_v01_json`] decodes v0.1 bodies the same way, grouping the spans into chunks by trace ID. The trace-agent
//! decodes a v0.1 body as JSON whatever its media type.
//!
//! # Differences from the trace-agent
//!
//! The decoders make one `serde_json` pass over the body, and stops at the first error. Go's decoder first checks the
//! syntax of the whole first value, then decodes it. So:
//!
//! - A type error before the point where the body ends early is a [`DecodeError::Json`], where Go reports
//!   `io.ErrUnexpectedEOF`.
//! - Arrays and objects in skipped fields have no nesting limit. Go's scanner rejects more than 10,000 levels.
//! - A raw control character in a string, such as a tab, is accepted. Go rejects it as a syntax error. Strings are
//!   read as bytes so that lone surrogate escapes become U+FFFD as in Go, and `serde_json` doesn't check bytes for
//!   control characters. JSON encoders always escape control characters.
//!
//! The decoders also read the body as a whole, where Go's reads only as far as the first value: a body whose first
//! value is complete but whose trailing bytes reach `max_request_bytes` is rejected here, and accepted there.

use std::borrow::Cow;

use datadog_protos::traces::{TraceChunk, TracerPayload};

use super::convert::convert_tracer_payload;
use super::error::DecodeError;
use super::{decode_v04_payload, read, DecodedV1};

mod de;

#[cfg(test)]
pub(super) mod tests;

/// Decodes a v0.4 JSON trace payload into unified trace events.
///
/// Each trace with at least one span becomes one [`Trace`](saluki_core::data_model::event::trace::Trace). As for
/// [`decode_v04_payload`], the payload fields that come from the request headers are left for the caller to set.
///
/// # Errors
///
/// Returns [`DecodeError::UnexpectedEof`] if the body ends before its first JSON value is complete, and
/// [`DecodeError::Json`] if that value isn't valid JSON or isn't a list of lists of spans.
pub fn decode_v04_json(body: &[u8]) -> Result<DecodedV1, DecodeError> {
    let chunks = decode_json_value(body, de::decode_traces)?;
    Ok(convert_chunks(chunks, "v04-json"))
}

/// Decodes a v0.4 trace payload of an unknown media type, as JSON if it is JSON, and as MessagePack otherwise.
///
/// The trace-agent gives the MessagePack decoder only what its JSON decoder did not read, so it rejects most
/// MessagePack bodies of an unknown media type. This decoder gives the MessagePack decoder the whole body.
///
/// # Errors
///
/// Returns the MessagePack decoder's error if the body is neither.
pub(crate) fn decode_v04_any(body: &[u8]) -> Result<DecodedV1, DecodeError> {
    decode_v04_json(body).or_else(|_| decode_v04_payload(body))
}

/// Decodes a v0.1 JSON span list into unified trace events, one per trace ID.
///
/// The spans of each trace keep their order in the list, and the traces come in the order their IDs first appear. As
/// for [`decode_v04_json`], the payload fields that come from the request headers are left for the caller to set.
///
/// # Errors
///
/// Returns [`DecodeError::UnexpectedEof`] if the body ends before its first JSON value is complete, and
/// [`DecodeError::Json`] if that value isn't valid JSON or isn't a list of spans.
pub fn decode_v01_json(body: &[u8]) -> Result<DecodedV1, DecodeError> {
    let chunks = decode_json_value(body, de::decode_spans)?;
    Ok(convert_chunks(chunks, "v01-json"))
}

/// Decodes the first JSON value of the body into chunks with `decode`, as `json.Decoder.Decode` reads it.
fn decode_json_value(
    body: &[u8], decode: fn(&[u8]) -> Result<Vec<TraceChunk>, serde_json::Error>,
) -> Result<Vec<TraceChunk>, DecodeError> {
    // Go's decoder replaces each invalid byte in a string with U+FFFD. Outside a string, U+FFFD is still a syntax error.
    let body = match simdutf8::basic::from_utf8(body) {
        Ok(_) => Cow::Borrowed(body),
        Err(_) => Cow::Owned(read::repair_utf8(body).into_bytes()),
    };
    decode(&body).map_err(|error| {
        if error.is_eof() {
            DecodeError::UnexpectedEof
        } else {
            DecodeError::Json { source: error }
        }
    })
}

fn convert_chunks(chunks: Vec<TraceChunk>, converted_from: &'static str) -> DecodedV1 {
    let payload = TracerPayload {
        chunks,
        ..TracerPayload::default()
    };
    convert_tracer_payload(payload, converted_from)
}
