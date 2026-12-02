//! Errors for OTLP requests that the client sent wrong.
//!
//! A handler returns a [`BadRequestError`] inside its `GenericError` when the request itself is at fault. The traces
//! HTTP route answers such a request with `400`, instead of the `500` that every other error gets. The gRPC route
//! answers it with `Internal`, like every other error, and puts the reason in the status message.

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

    /// An identifier of a span has a length that OTLP does not allow.
    #[snafu(display("The {field} has {length} bytes. It must be empty or have {expected} bytes."))]
    InvalidId {
        /// The name of the identifier.
        field: &'static str,
        /// The length of the identifier in bytes.
        length: usize,
        /// The length of a valid identifier in bytes.
        expected: usize,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invalid_id() -> BadRequestError {
        BadRequestError::InvalidId {
            field: "trace ID",
            length: 8,
            expected: 16,
        }
    }

    #[test]
    fn invalid_id_names_the_field_and_its_lengths() {
        assert_eq!(
            invalid_id().to_string(),
            "The trace ID has 8 bytes. It must be empty or have 16 bytes."
        );
    }
}
