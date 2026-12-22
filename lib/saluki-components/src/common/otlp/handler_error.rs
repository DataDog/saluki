//! The error of an OTLP handler.

use saluki_error::GenericError;
use snafu::Snafu;

use super::bad_request::BadRequestError;
use super::unavailable::UnavailableError;

/// The reason that an [`OtlpHandler`](super::OtlpHandler) failed a request.
///
/// The variant selects the status that the servers answer with. Each variant shows the text of its source unchanged.
#[derive(Debug, Snafu)]
pub enum OtlpHandlerError {
    /// The request itself is at fault.
    #[snafu(transparent)]
    BadRequest {
        /// What is wrong with the request.
        source: BadRequestError,
    },

    /// The request is valid, but the pipeline can't take it at this time.
    #[snafu(transparent)]
    Unavailable {
        /// Why the pipeline can't take the request.
        source: UnavailableError,
    },

    /// The handler failed for any other reason.
    ///
    /// A [`BadRequestError`] or an [`UnavailableError`] that a handler first converts to a [`GenericError`] ends up
    /// here, and loses its own status. Convert those errors directly instead.
    #[snafu(transparent)]
    Internal {
        /// The internal error. The servers log it, but don't show it to the client.
        source: GenericError,
    },
}
