//! Errors for OTLP requests that the client sent wrong.
//!
//! A handler returns a [`BadRequestError`] inside its `GenericError` when the request itself is at fault. The traces
//! routes answer such a request with HTTP `400` and gRPC `InvalidArgument`, instead of the `500` and `Internal` that
//! every other error gets.

use saluki_error::GenericError;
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

/// Returns the [`BadRequestError`] of `error`, if the request is at fault.
pub fn find(error: &GenericError) -> Option<&BadRequestError> {
    error.downcast_ref::<BadRequestError>()
}

#[cfg(test)]
mod tests {
    use saluki_error::ErrorContext as _;

    use super::*;

    fn invalid_id() -> BadRequestError {
        BadRequestError::InvalidId {
            field: "trace ID",
            length: 8,
            expected: 16,
        }
    }

    #[test]
    fn find_returns_the_bad_request_of_an_error() {
        let error = GenericError::from(invalid_id());

        assert!(matches!(
            find(&error),
            Some(BadRequestError::InvalidId { length: 8, .. })
        ));
    }

    #[test]
    fn find_sees_through_added_context() {
        let result: Result<(), BadRequestError> = Err(invalid_id());
        let error = result.error_context("Failed to handle the request.").unwrap_err();

        assert!(find(&error).is_some());
    }

    #[test]
    fn find_ignores_other_errors() {
        assert!(find(&saluki_error::generic_error!("The channel is closed.")).is_none());
    }

    #[test]
    fn invalid_id_names_the_field_and_its_lengths() {
        assert_eq!(
            invalid_id().to_string(),
            "The trace ID has 8 bytes. It must be empty or have 16 bytes."
        );
    }
}
