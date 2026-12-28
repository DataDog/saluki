//! The format of a v0.x trace payload, read from its `Content-Type`.
//!
//! The media type is the part of the value before the first `;`, trimmed and in lowercase, so
//! `Application/MsgPack ; charset=utf-8` is MessagePack. Parameters are ignored.
//!
//! The trace-agent parses the value with Go's `mime.ParseMediaType`, and reads a value it can't parse as
//! `application/json`. This module doesn't check the parameters, so a malformed value such as `application/msgpack; a`
//! is MessagePack here, and JSON in the trace-agent. Tracers don't send such values.

use http::header::CONTENT_TYPE;
use http::HeaderMap;

/// How a v0.x trace payload is decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PayloadFormat {
    /// `application/msgpack`.
    MessagePack,
    /// `application/json`, `text/json`, or no media type.
    Json,
    /// Any other media type: JSON if it decodes as JSON, and MessagePack otherwise.
    Unknown,
}

/// Returns the format of a request's payload, from its first `Content-Type`.
pub(super) fn payload_format(headers: &HeaderMap) -> PayloadFormat {
    let content_type = headers
        .get(CONTENT_TYPE)
        .map(|value| value.as_bytes())
        .unwrap_or_default();
    let media_type = content_type.split(|&c| c == b';').next().unwrap_or_default();
    let media_type = media_type.trim_ascii().to_ascii_lowercase();
    match media_type.as_slice() {
        b"application/msgpack" => PayloadFormat::MessagePack,
        b"application/json" | b"text/json" | b"" => PayloadFormat::Json,
        _ => PayloadFormat::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use super::*;

    fn format_of(content_type: Option<&[u8]>) -> PayloadFormat {
        let mut headers = HeaderMap::new();
        if let Some(content_type) = content_type {
            headers.insert(CONTENT_TYPE, HeaderValue::from_bytes(content_type).unwrap());
        }
        payload_format(&headers)
    }

    #[test]
    fn content_types_select_the_format() {
        use PayloadFormat::*;

        let cases: &[(&[u8], PayloadFormat)] = &[
            (b"", Json),
            (b" ", Json),
            (b"application/json", Json),
            (b"application/json; charset=utf-8", Json),
            (b"text/json", Json),
            (b"TEXT/JSON", Json),
            (b"application/msgpack", MessagePack),
            (b"Application/MsgPack ", MessagePack),
            (b"application/msgpack; charset=utf-8", MessagePack),
            (b"application/msgpack;", MessagePack),
            (b"application/x-msgpack", Unknown),
            (b"application/vnd.msgpack", Unknown),
            (b"text/plain", Unknown),
            (b"msgpack", Unknown),
            (b"*/*", Unknown),
        ];
        for (content_type, expected) in cases {
            assert_eq!(
                format_of(Some(content_type)),
                *expected,
                "{:?}",
                String::from_utf8_lossy(content_type)
            );
        }
        assert_eq!(format_of(None), Json);
    }
}
