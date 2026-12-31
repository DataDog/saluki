//! Errors for OTLP requests that the server can't take at this time.
//!
//! A handler returns an [`UnavailableError`] inside its [`OtlpHandlerError`](super::handler_error::OtlpHandlerError)
//! when the request is valid but the pipeline can't take it. The HTTP routes of every signal answer such a request with
//! `503`, and the gRPC services with `Unavailable`, so the client can retry it later.

use snafu::Snafu;

/// An OTLP request that the client can retry unchanged.
#[derive(Debug, Snafu)]
#[snafu(context(suffix(false)))]
pub enum UnavailableError {
    /// The converter that takes decoded requests has stopped.
    ///
    /// This happens at shutdown. The handler may have sent part of the request already, so a retry can repeat that
    /// part, as with the OpenTelemetry Collector after a partial send.
    #[snafu(display("The converter is closed."))]
    ConverterClosed,

    /// The logs sending queue is full.
    ///
    /// The queue took nothing from the request, so the client can retry it without a repeat of any log. The Core
    /// Agent's OTLP logs exporter answers the same way when its sending queue is full.
    #[snafu(display("The logs sending queue is full."))]
    LogsSendingQueueFull,
}
