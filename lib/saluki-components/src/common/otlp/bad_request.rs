//! Errors for OTLP requests that the client sent wrong.
//!
//! A handler returns a [`BadRequestError`] inside its [`OtlpHandlerError`](super::handler_error::OtlpHandlerError) when
//! the request itself is at fault. The HTTP routes of every signal answer such a request with `400`, and the gRPC traces
//! route answers it with `InvalidArgument`.

use snafu::Snafu;

/// An OTLP request that the client must not retry unchanged.
#[derive(Debug, Snafu)]
#[snafu(context(suffix(false)))]
pub enum BadRequestError {
    /// The request body is not valid protobuf.
    #[snafu(display("The request body is not valid protobuf: {source}"))]
    Decode {
        /// The decode failure.
        source: prost::DecodeError,
    },

    /// The request body is not valid OTLP JSON.
    #[snafu(display("The request body is not valid OTLP JSON: {source}"))]
    DecodeJson {
        /// The decode failure.
        source: serde_json::Error,
    },

    /// An identifier of a span has a length that OTLP does not allow.
    ///
    /// The message starts with the text that the OpenTelemetry Collector gives for the same error. Clients and tests
    /// that look for that text find it in both.
    #[snafu(display(
        "invalid {} length: the {field} has {length} bytes. It must be empty or have {expected} bytes.",
        kind.as_str()
    ))]
    InvalidId {
        /// The kind of the identifier.
        kind: IdKind,
        /// The name of the identifier.
        field: &'static str,
        /// The length of the identifier in bytes.
        length: usize,
        /// The length of a valid identifier in bytes.
        expected: usize,
    },
}

/// The kind of an identifier of a span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdKind {
    /// A trace ID.
    TraceId,
    /// A span ID.
    SpanId,
}

impl IdKind {
    /// Returns the name that the OpenTelemetry Collector gives to this kind of identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TraceId => "TraceID",
            Self::SpanId => "SpanID",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_id_names_the_identifier_type_the_field_and_its_lengths() {
        let trace_id = BadRequestError::InvalidId {
            kind: IdKind::TraceId,
            field: "trace ID",
            length: 8,
            expected: 16,
        };
        let parent_span_id = BadRequestError::InvalidId {
            kind: IdKind::SpanId,
            field: "parent span ID",
            length: 4,
            expected: 8,
        };

        assert_eq!(
            trace_id.to_string(),
            "invalid TraceID length: the trace ID has 8 bytes. It must be empty or have 16 bytes."
        );
        assert_eq!(
            parent_span_id.to_string(),
            "invalid SpanID length: the parent span ID has 4 bytes. It must be empty or have 8 bytes."
        );
    }
}
