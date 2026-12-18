//! Encodings of OTLP/HTTP bodies.
//!
//! The OTLP/HTTP specification answers a request in the encoding of the request. A success carries the export response
//! of the signal, and a failure carries a `google.rpc.Status`.

use axum::extract::FromRequestParts;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use otlp_protos::google::rpc::Status;
use otlp_protos::opentelemetry::proto::collector::logs::v1::ExportLogsServiceResponse;
use otlp_protos::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceResponse;
use otlp_protos::opentelemetry::proto::collector::trace::v1::ExportTraceServiceResponse;
use prost::Message;
use serde::Serialize;
use tonic::Code;

use super::Signal;

/// The body of the answer to a request whose content type is not an OTLP encoding, as the Collector writes it.
const UNSUPPORTED_MEDIA_TYPE: &str =
    "415 unsupported media type, supported: [application/json, application/x-protobuf]";

/// The body of the answer when the answer can't be encoded, as the Collector writes it.
const ENCODING_FAILURE: &str = r#"{"code": 13, "message": "failed to marshal error message"}"#;

/// The encoding of an OTLP/HTTP body.
///
/// A response has the encoding of its request. As an extractor, it reads the encoding from the `Content-Type` of the
/// request, and answers `415` if the content type is not an OTLP encoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Encoding {
    /// Binary protobuf.
    Protobuf,

    /// OTLP JSON, the protobuf JSON mapping with hex trace and span IDs.
    Json,
}

impl Encoding {
    /// Returns the encoding that the `Content-Type` of a request with `headers` names, or `None` if it names none.
    ///
    /// Only the first `Content-Type` value counts. Its media type is compared without case, and its parameters are
    /// ignored, as the Collector does. A value that the Collector can't parse, such as a parameter without a value,
    /// still names its media type here.
    pub fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let value = headers.get(CONTENT_TYPE)?.to_str().ok()?;
        let media_type = value.split(';').next().unwrap_or_default().trim_matches([' ', '\t']);
        if media_type.eq_ignore_ascii_case(Self::Protobuf.content_type()) {
            Some(Self::Protobuf)
        } else if media_type.eq_ignore_ascii_case(Self::Json.content_type()) {
            Some(Self::Json)
        } else {
            None
        }
    }

    /// Returns the media type of a body in this encoding.
    pub const fn content_type(self) -> &'static str {
        match self {
            Self::Protobuf => "application/x-protobuf",
            Self::Json => "application/json",
        }
    }

    /// Returns the `200` answer to an export request of `signal`.
    ///
    /// The body has an empty `partial_success`, as the OpenTelemetry Collector writes it. An absent `partial_success`
    /// encodes to an empty body instead.
    pub fn export_response(self, signal: Signal) -> Response {
        let body = match signal {
            Signal::Metrics => self.encode(&ExportMetricsServiceResponse {
                partial_success: Some(Default::default()),
            }),
            Signal::Logs => self.encode(&ExportLogsServiceResponse {
                partial_success: Some(Default::default()),
            }),
            Signal::Traces => self.encode(&ExportTraceServiceResponse {
                partial_success: Some(Default::default()),
            }),
        };
        self.respond(StatusCode::OK, body)
    }

    /// Returns a failure answer with the HTTP status `http`, and a `google.rpc.Status` of `code` and `message`.
    pub fn status(self, http: StatusCode, code: Code, message: String) -> Response {
        let status = Status {
            code: i32::from(code),
            message,
            details: Vec::new(),
        };
        self.respond(http, self.encode(&status))
    }

    fn encode<M: Message + Serialize>(self, message: &M) -> Result<Vec<u8>, serde_json::Error> {
        match self {
            Self::Protobuf => Ok(message.encode_to_vec()),
            Self::Json => serde_json::to_vec(message),
        }
    }

    /// Returns an answer with the HTTP status `http` and `body`.
    ///
    /// If the body couldn't be encoded, the answer is `500` with a fixed JSON `Status` of `Internal`, as the Collector
    /// answers.
    fn respond(self, http: StatusCode, body: Result<Vec<u8>, serde_json::Error>) -> Response {
        let (http, content_type, body) = match body {
            Ok(body) => (http, self.content_type(), body),
            Err(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Self::Json.content_type(),
                ENCODING_FAILURE.as_bytes().to_vec(),
            ),
        };
        (http, [(CONTENT_TYPE, HeaderValue::from_static(content_type))], body).into_response()
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Encoding {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Response> {
        Self::from_headers(&parts.headers).ok_or_else(|| {
            (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                [(CONTENT_TYPE, HeaderValue::from_static("text/plain"))],
                UNSUPPORTED_MEDIA_TYPE,
            )
                .into_response()
        })
    }
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;

    use super::super::test_util::header_map;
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
            let (status, content_type, body) = parts(Encoding::Protobuf.export_response(signal)).await;

            assert_eq!(status, StatusCode::OK, "{signal:?}");
            assert_eq!(content_type, "application/x-protobuf", "{signal:?}");
            assert_eq!(body, [0x0a, 0x00], "{signal:?}");
        }
    }

    #[tokio::test]
    async fn protobuf_status_matches_the_collector_bytes() {
        let response = Encoding::Protobuf.status(StatusCode::BAD_REQUEST, Code::InvalidArgument, "bad".into());
        let (status, content_type, body) = parts(response).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(content_type, "application/x-protobuf");
        // Field 1 is the code, and field 2 is the message. An empty `details` is absent.
        assert_eq!(body, [0x08, 0x03, 0x12, 0x03, b'b', b'a', b'd']);
    }

    #[tokio::test]
    async fn json_export_response_matches_the_collector_text() {
        for signal in Signal::ALL {
            let (status, content_type, body) = parts(Encoding::Json.export_response(signal)).await;

            assert_eq!(status, StatusCode::OK, "{signal:?}");
            assert_eq!(content_type, "application/json", "{signal:?}");
            assert_eq!(body, br#"{"partialSuccess":{}}"#, "{signal:?}");
        }
    }

    #[tokio::test]
    async fn json_status_matches_the_collector_text() {
        let response = Encoding::Json.status(StatusCode::BAD_REQUEST, Code::InvalidArgument, "bad".into());
        let (status, content_type, body) = parts(response).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(content_type, "application/json");
        assert_eq!(body, br#"{"code":3,"message":"bad"}"#);
    }

    #[test]
    fn content_type_names_the_encoding_by_its_media_type() {
        let cases = [
            (Some("application/x-protobuf"), Some(Encoding::Protobuf)),
            (Some("application/json"), Some(Encoding::Json)),
            (Some("application/json; charset=utf-8"), Some(Encoding::Json)),
            (Some("Application/JSON"), Some(Encoding::Json)),
            (Some(" application/x-protobuf\t;"), Some(Encoding::Protobuf)),
            // The Collector refuses a parameter without a value. The parameters are not parsed here.
            (Some("application/json; charset"), Some(Encoding::Json)),
            (None, None),
            (Some(""), None),
            (Some("text/plain"), None),
            (Some("application/protobuf"), None),
            (Some("application/json+x"), None),
            (Some("application/x-protobuf, application/json"), None),
        ];
        for (content_type, expected) in cases {
            let headers = header_map(
                &content_type
                    .map(|content_type| vec![("content-type", content_type)])
                    .unwrap_or_default(),
            );
            assert_eq!(Encoding::from_headers(&headers), expected, "{content_type:?}");
        }
    }

    #[test]
    fn only_the_first_content_type_counts() {
        let mut headers = HeaderMap::new();
        headers.append(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        headers.append(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        assert_eq!(Encoding::from_headers(&headers), None);

        let non_ascii = HeaderValue::from_bytes(b"application/json\xff").unwrap();
        assert_eq!(
            Encoding::from_headers(&HeaderMap::from_iter([(CONTENT_TYPE, non_ascii)])),
            None
        );
    }

    #[tokio::test]
    async fn extractor_answers_an_unsupported_media_type_as_the_collector_does() {
        let (mut request, ()) = axum::http::Request::post("/v1/metrics")
            .header(CONTENT_TYPE, "text/plain")
            .body(())
            .unwrap()
            .into_parts();
        let rejection = Encoding::from_request_parts(&mut request, &()).await.unwrap_err();
        let (status, content_type, body) = parts(rejection).await;

        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(content_type, "text/plain");
        assert_eq!(
            body,
            b"415 unsupported media type, supported: [application/json, application/x-protobuf]"
        );
    }
}
