//! Responses of the OTLP/HTTP routes.
//!
//! The OTLP/HTTP specification answers a request in the encoding of the request. A success carries the export response
//! of the signal, and a failure carries a `google.rpc.Status`.

use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use otlp_protos::google::rpc::Status;
use otlp_protos::opentelemetry::proto::collector::logs::v1::ExportLogsServiceResponse;
use otlp_protos::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceResponse;
use otlp_protos::opentelemetry::proto::collector::trace::v1::ExportTraceServiceResponse;
use prost::Message;
use tonic::Code;

use super::Signal;

/// The encoding of an OTLP/HTTP response body.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResponseEncoding {
    /// Binary protobuf.
    Protobuf,
}

impl ResponseEncoding {
    /// Returns the media type of a body in this encoding.
    pub(crate) const fn content_type(self) -> &'static str {
        match self {
            Self::Protobuf => "application/x-protobuf",
        }
    }

    /// Returns the `200` answer to an export request of `signal`.
    ///
    /// The body has an empty `partial_success`, as the OpenTelemetry Collector writes it. An absent `partial_success`
    /// encodes to an empty body instead.
    pub(crate) fn export_response(self, signal: Signal) -> Response {
        let body = match self {
            Self::Protobuf => match signal {
                Signal::Metrics => ExportMetricsServiceResponse {
                    partial_success: Some(Default::default()),
                }
                .encode_to_vec(),
                Signal::Logs => ExportLogsServiceResponse {
                    partial_success: Some(Default::default()),
                }
                .encode_to_vec(),
                Signal::Traces => ExportTraceServiceResponse {
                    partial_success: Some(Default::default()),
                }
                .encode_to_vec(),
            },
        };
        self.respond(StatusCode::OK, body)
    }

    /// Returns a failure answer with the HTTP status `http`, and a `google.rpc.Status` of `code` and `message`.
    pub(crate) fn status(self, http: StatusCode, code: Code, message: String) -> Response {
        let status = Status {
            code: i32::from(code),
            message,
            details: Vec::new(),
        };
        let body = match self {
            Self::Protobuf => status.encode_to_vec(),
        };
        self.respond(http, body)
    }

    fn respond(self, http: StatusCode, body: Vec<u8>) -> Response {
        (
            http,
            [(CONTENT_TYPE, HeaderValue::from_static(self.content_type()))],
            body,
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;

    use super::*;

    async fn parts(response: Response) -> (StatusCode, String, Vec<u8>) {
        let status = response.status();
        let content_type = response.headers()[CONTENT_TYPE]
            .to_str()
            .expect("content type should be text")
            .to_string();
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body should be readable");
        (status, content_type, body.to_vec())
    }

    #[tokio::test]
    async fn protobuf_export_response_matches_the_collector_bytes() {
        // The Collector always writes the empty `partial_success` field: field 1, length 0.
        for signal in Signal::ALL {
            let (status, content_type, body) = parts(ResponseEncoding::Protobuf.export_response(signal)).await;

            assert_eq!(status, StatusCode::OK, "{signal:?}");
            assert_eq!(content_type, "application/x-protobuf", "{signal:?}");
            assert_eq!(body, [0x0a, 0x00], "{signal:?}");
        }
    }

    #[tokio::test]
    async fn protobuf_status_matches_the_collector_bytes() {
        let response = ResponseEncoding::Protobuf.status(StatusCode::BAD_REQUEST, Code::InvalidArgument, "bad".into());
        let (status, content_type, body) = parts(response).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(content_type, "application/x-protobuf");
        // Field 1 is the code, and field 2 is the message. An empty `details` is absent.
        assert_eq!(body, [0x08, 0x03, 0x12, 0x03, b'b', b'a', b'd']);
    }
}
