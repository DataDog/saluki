//! Decoding of compressed OTLP/HTTP request bodies.
//!
//! The decoding follows the `Content-Encoding` handling of the OpenTelemetry Collector's `confighttp` server, with
//! its default set of compression algorithms:
//! <https://github.com/open-telemetry/opentelemetry-collector/blob/config/confighttp/v1.72.0/config/confighttp/compression.go>

use std::io;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::header::{CONTENT_ENCODING, CONTENT_LENGTH};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use http_body_util::{BodyExt as _, LengthLimitError, Limited};
use saluki_core::accounting::MemoryLimiter;
use saluki_io::compression::{decompress, DecompressError, DecompressionScheme};
use snafu::{ResultExt as _, Snafu};
use tonic::Code;
use tracing::debug;

use super::encoding::Encoding as BodyEncoding;
use super::Metrics;

/// The message of a request whose body is larger than the limit, compressed or decoded.
///
/// It is the message of Go's `http.MaxBytesReader`, which the Collector uses to limit the body.
pub(super) const BODY_TOO_LARGE: &str = "http: request body too large";

/// The stream identifier that starts a body in the snappy framing format.
const SNAPPY_FRAMING_HEADER: &[u8] = b"\xff\x06\x00\x00sNaPpY";

/// The smallest zstd window that the decoder accepts, whatever the body limit is.
const ZSTD_MIN_WINDOW_SIZE: usize = 8 * 1024 * 1024;

/// The base-2 logarithm of the largest zstd window that the decoder accepts, whatever the body limit is.
const ZSTD_MAX_WINDOW_LOG: u32 = 29;

/// An error that makes the server reject a request body.
///
/// The messages follow the Collector where they can, since clients and tests can match on them.
#[derive(Debug, Snafu)]
#[snafu(context(suffix(false)))]
pub(super) enum DecodeError {
    #[snafu(display("unsupported Content-Encoding: {encoding}"))]
    UnsupportedEncoding { encoding: String },

    #[snafu(display("{BODY_TOO_LARGE}"))]
    BodyTooLarge,

    #[snafu(display("{encoding}: decoded size exceeds max request body size"))]
    DeclaredTooLarge { encoding: &'static str },

    #[snafu(display("failed to read the request body: {source}"))]
    ReadBody { source: axum::Error },

    #[snafu(display("{encoding}: {source}"))]
    Decode { encoding: &'static str, source: io::Error },
}

/// A content encoding that the server decodes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Encoding {
    Gzip,
    Zlib,
    Zstd,
    Snappy,
    SnappyFramed,
    Lz4,
}

impl Encoding {
    /// Returns the encoding of a request with `headers`, or `None` if its body isn't encoded.
    ///
    /// Only the first `Content-Encoding` value counts, and it must match a name exactly. A missing header, an empty
    /// value, and `identity` all mean that the body isn't encoded. `deflate` means zlib, as it does for the Collector.
    ///
    /// # Errors
    ///
    /// If the encoding isn't one that the server decodes, an error is returned.
    fn from_headers(headers: &HeaderMap) -> Result<Option<Self>, DecodeError> {
        let Some(value) = headers.get(CONTENT_ENCODING) else {
            return Ok(None);
        };
        let encoding = match value.as_bytes() {
            b"" | b"identity" => return Ok(None),
            b"gzip" => Self::Gzip,
            b"zlib" | b"deflate" => Self::Zlib,
            b"zstd" => Self::Zstd,
            b"snappy" => Self::Snappy,
            b"x-snappy-framed" => Self::SnappyFramed,
            b"lz4" => Self::Lz4,
            other => {
                return UnsupportedEncoding {
                    encoding: String::from_utf8_lossy(other),
                }
                .fail()
            }
        };
        Ok(Some(encoding))
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Gzip => "gzip",
            Self::Zlib => "zlib",
            Self::Zstd => "zstd",
            Self::Snappy => "snappy",
            Self::SnappyFramed => "x-snappy-framed",
            Self::Lz4 => "lz4",
        }
    }

    /// Returns the scheme that decodes `body`, for a body limit of `limit`.
    fn scheme(self, body: &[u8], limit: usize) -> DecompressionScheme {
        match self {
            Self::Gzip => DecompressionScheme::Gzip,
            Self::Zlib => DecompressionScheme::Zlib,
            Self::Zstd => DecompressionScheme::Zstd {
                window_log_max: zstd_window_log_max(limit),
            },
            // The Collector accepts both snappy formats under the `snappy` name, and tells them apart by the stream
            // identifier of the framing format.
            Self::Snappy if body.starts_with(SNAPPY_FRAMING_HEADER) => DecompressionScheme::SnappyFramed,
            Self::Snappy => DecompressionScheme::SnappyBlock,
            Self::SnappyFramed => DecompressionScheme::SnappyFramed,
            Self::Lz4 => DecompressionScheme::Lz4,
        }
    }

    /// Decodes `body`, and fails if the result is larger than `limit` bytes.
    async fn decode(self, body: &[u8], limit: usize) -> Result<Bytes, DecodeError> {
        decompress(self.scheme(body, limit), body, limit)
            .await
            .map_err(|error| match error {
                DecompressError::TooLarge { .. } => DecodeError::BodyTooLarge,
                DecompressError::DeclaredTooLarge { .. } => DecodeError::DeclaredTooLarge {
                    encoding: self.as_str(),
                },
                DecompressError::Invalid { source } => DecodeError::Decode {
                    encoding: self.as_str(),
                    source,
                },
            })
    }
}

/// Returns the base-2 logarithm of the largest zstd window that the decoder accepts, for a body limit of `limit`.
///
/// The Collector bounds the window to the body limit, but to no less than 8 MiB and no more than 512 MiB. The zstd
/// library takes the bound as a power of two, so this rounds the bound up: the decoder accepts every window that the
/// Collector accepts.
fn zstd_window_log_max(limit: usize) -> u32 {
    let bound = limit.max(ZSTD_MIN_WINDOW_SIZE);
    let log = usize::BITS - (bound - 1).leading_zeros();
    log.min(ZSTD_MAX_WINDOW_LOG)
}

/// Middleware that reads the body of a request, and decodes it if the request has a `Content-Encoding`.
///
/// The middleware waits for memory capacity before it reads the body, so that the backpressure applies before the
/// body and its decoded form take memory. The decoded request has no `Content-Encoding` or `Content-Length` header. A
/// request with an encoding that the server doesn't decode, a body that doesn't decode, or a body over the limit gets
/// `400` and a `google.rpc.Status` of `InvalidArgument`, as the Collector's OTLP receiver answers it.
///
/// A request whose content type is not an OTLP encoding goes to the handler unread, and the handler answers it with
/// `415`. The middleware counts that answer as a bad request. An unsupported `Content-Encoding` still gets `400`
/// first, whatever the content type. Like the Collector, the middleware writes the status as protobuf for a protobuf
/// request, and as JSON for any other request.
#[derive(Clone)]
pub(super) struct Decompression {
    limit: usize,
    memory_limiter: MemoryLimiter,
    metrics: Arc<Metrics>,
}

impl Decompression {
    /// Creates a middleware that limits the body to `limit` bytes, both as received and decoded.
    pub(super) fn new(limit: usize, memory_limiter: MemoryLimiter, metrics: Arc<Metrics>) -> Self {
        Self {
            limit,
            memory_limiter,
            metrics,
        }
    }

    /// Reads and decodes the body of `request`, and passes the request with the result to `next`.
    ///
    /// Only POST requests with an OTLP content type are read. Any other request goes straight to the router, without
    /// reading or decoding the body: the router answers another method with 405, and the handler answers another
    /// content type with 415, as the Collector does.
    pub(super) async fn run(State(decompression): State<Self>, request: Request, next: Next) -> Response {
        if request.method() != Method::POST {
            return next.run(request).await;
        }
        let body_encoding = BodyEncoding::from_headers(request.headers());
        let result = match Encoding::from_headers(request.headers()) {
            Ok(_) if body_encoding.is_none() => {
                let response = next.run(request).await;
                if response.status() == StatusCode::UNSUPPORTED_MEDIA_TYPE {
                    decompression.metrics.errors_bad_request().increment(1);
                }
                return response;
            }
            Ok(encoding) => decompression.decode_request(request, encoding).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(request) => next.run(request).await,
            Err(error) => {
                decompression.metrics.errors_bad_request().increment(1);
                debug!(%error, "Rejected an OTLP/HTTP request body.");
                body_encoding.unwrap_or(BodyEncoding::Json).status(
                    StatusCode::BAD_REQUEST,
                    Code::InvalidArgument,
                    error.to_string(),
                )
            }
        }
    }

    async fn decode_request(&self, request: Request, encoding: Option<Encoding>) -> Result<Request, DecodeError> {
        self.memory_limiter.wait_for_capacity().await;

        let (mut parts, body) = request.into_parts();
        let body = match Limited::new(body, self.limit).collect().await {
            Ok(collected) => collected.to_bytes(),
            Err(error) if error.is::<LengthLimitError>() => return BodyTooLarge.fail(),
            Err(error) => return Err(axum::Error::new(error)).context(ReadBody),
        };
        let Some(encoding) = encoding else {
            return Ok(Request::from_parts(parts, Body::from(body)));
        };

        // The decoding runs on the current task, like the protobuf decoding in the handler. The body limit and the zstd
        // window bound limit its cost.
        let decoded = encoding.decode(&body, self.limit).await?;

        parts.headers.remove(CONTENT_ENCODING);
        parts.headers.remove(CONTENT_LENGTH);
        Ok(Request::from_parts(parts, Body::from(decoded)))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use async_compression::tokio::write::{GzipEncoder, Lz4Encoder, ZlibEncoder, ZstdEncoder};
    use async_compression::zstd::CParameter;
    use async_compression::Level;
    use axum::http::header::CONTENT_TYPE;
    use axum::middleware::from_fn_with_state;
    use axum::routing::post;
    use axum::Router;
    use otlp_protos::google::rpc::Status;
    use prost::Message as _;
    use tokio::io::{AsyncWrite, AsyncWriteExt as _};
    use tower::ServiceExt as _;

    use super::*;

    const PAYLOAD: &[u8] = b"an OTLP export request body, repeated: an OTLP export request body";

    /// What the handler behind the middleware saw.
    #[derive(Debug, Eq, PartialEq)]
    struct Seen {
        body: Vec<u8>,
        content_encoding: Option<String>,
    }

    /// Sends a request with `content_encoding` and `body` through the middleware, with a body limit of `limit`.
    ///
    /// Returns the status, the response text, and what the handler saw, if it ran. The response text of a failure is
    /// the message of its `google.rpc.Status`.
    async fn send(limit: usize, content_encoding: Option<&str>, body: Vec<u8>) -> (StatusCode, String, Option<Seen>) {
        let seen = Arc::new(std::sync::Mutex::new(None));
        let handler_seen = Arc::clone(&seen);
        let router = Router::new()
            .route(
                "/v1/metrics",
                post(move |headers: HeaderMap, body: Bytes| async move {
                    *handler_seen.lock().unwrap() = Some(Seen {
                        body: body.to_vec(),
                        content_encoding: headers
                            .get(CONTENT_ENCODING)
                            .map(|value| value.to_str().unwrap().to_string()),
                    });
                    "OK"
                }),
            )
            .layer(from_fn_with_state(
                Decompression::new(limit, MemoryLimiter::noop(), Arc::new(Metrics::for_tests())),
                Decompression::run,
            ));

        let mut request = Request::post("/v1/metrics").header(CONTENT_TYPE, BodyEncoding::Protobuf.content_type());
        if let Some(content_encoding) = content_encoding {
            request = request.header(CONTENT_ENCODING, content_encoding);
        }
        let response = router.oneshot(request.body(Body::from(body)).unwrap()).await.unwrap();
        let status = response.status();
        let content_type = response.headers().get(CONTENT_TYPE).cloned();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let seen = seen.lock().unwrap().take();
        if status.is_success() {
            return (status, String::from_utf8_lossy(&body).into_owned(), seen);
        }

        assert_eq!(content_type.unwrap(), BodyEncoding::Protobuf.content_type());
        let failure = Status::decode(body).expect("body should be a status");
        assert_eq!(failure.code, i32::from(Code::InvalidArgument));
        (status, failure.message, seen)
    }

    /// Asserts that a body with `content_encoding` decodes to `expected`, and that the handler sees no encoding.
    async fn assert_decodes(content_encoding: &str, body: Vec<u8>, expected: &[u8]) {
        let (status, response, seen) = send(1024 * 1024, Some(content_encoding), body).await;
        assert_eq!(status, StatusCode::OK, "{content_encoding}: {response}");
        assert_eq!(
            seen,
            Some(Seen {
                body: expected.to_vec(),
                content_encoding: None,
            }),
            "{content_encoding}"
        );
    }

    /// Asserts that a body with `content_encoding` gets `400` with `message`, and that the handler doesn't run.
    async fn assert_rejected(limit: usize, content_encoding: &str, body: Vec<u8>, message: &str) {
        let (status, response, seen) = send(limit, Some(content_encoding), body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{content_encoding}: {response}");
        assert_eq!(response, message, "{content_encoding}");
        assert_eq!(seen, None, "{content_encoding}");
    }

    async fn encode<W: AsyncWrite + Unpin>(mut encoder: W, data: &[u8]) -> W {
        encoder.write_all(data).await.unwrap();
        encoder.shutdown().await.unwrap();
        encoder
    }

    async fn gzip(data: &[u8]) -> Vec<u8> {
        encode(GzipEncoder::new(Vec::new()), data).await.into_inner()
    }

    async fn zlib(data: &[u8]) -> Vec<u8> {
        encode(ZlibEncoder::new(Vec::new()), data).await.into_inner()
    }

    async fn zstd(data: &[u8]) -> Vec<u8> {
        encode(ZstdEncoder::new(Vec::new()), data).await.into_inner()
    }

    /// Returns `data` in a zstd frame that declares a window of 2^`window_log` bytes.
    async fn zstd_with_window(data: &[u8], window_log: u32) -> Vec<u8> {
        let params = [CParameter::window_log(window_log), CParameter::content_size_flag(false)];
        encode(
            ZstdEncoder::with_quality_and_params(Vec::new(), Level::Default, &params),
            data,
        )
        .await
        .into_inner()
    }

    async fn lz4(data: &[u8]) -> Vec<u8> {
        encode(Lz4Encoder::new(Vec::new()), data).await.into_inner()
    }

    fn snappy_block(data: &[u8]) -> Vec<u8> {
        snap::raw::Encoder::new().compress_vec(data).unwrap()
    }

    fn snappy_framed(data: &[u8]) -> Vec<u8> {
        let mut encoder = snap::write::FrameEncoder::new(Vec::new());
        encoder.write_all(data).unwrap();
        encoder.into_inner().unwrap()
    }

    /// Returns `length` bytes that don't compress well, so that a compressed body is about as large as its payload.
    fn incompressible(length: usize) -> Vec<u8> {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        (0..length)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    #[tokio::test]
    async fn decodes_each_supported_encoding() {
        let mut two_members = gzip(&PAYLOAD[..10]).await;
        two_members.extend(gzip(&PAYLOAD[10..]).await);

        let cases = [
            ("gzip", gzip(PAYLOAD).await),
            ("gzip", two_members),
            ("deflate", zlib(PAYLOAD).await),
            ("zlib", zlib(PAYLOAD).await),
            ("zstd", zstd(PAYLOAD).await),
            ("snappy", snappy_block(PAYLOAD)),
            ("snappy", snappy_framed(PAYLOAD)),
            ("x-snappy-framed", snappy_framed(PAYLOAD)),
            ("lz4", lz4(PAYLOAD).await),
        ];
        for (content_encoding, body) in cases {
            assert_decodes(content_encoding, body, PAYLOAD).await;
        }
    }

    #[tokio::test]
    async fn passes_an_unencoded_request_through() {
        for content_encoding in [Some("identity"), Some(""), None] {
            let (status, response, seen) = send(1024, content_encoding, PAYLOAD.to_vec()).await;
            assert_eq!(status, StatusCode::OK, "{content_encoding:?}: {response}");
            assert_eq!(
                seen,
                Some(Seen {
                    body: PAYLOAD.to_vec(),
                    content_encoding: content_encoding.map(str::to_string),
                }),
                "{content_encoding:?}"
            );
        }
    }

    #[tokio::test]
    async fn rejects_an_unsupported_encoding() {
        for content_encoding in ["br", "GZIP", "gzip, zstd"] {
            assert_rejected(
                1024,
                content_encoding,
                gzip(PAYLOAD).await,
                &format!("unsupported Content-Encoding: {content_encoding}"),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn limits_the_decoded_body() {
        const LIMIT: usize = 4096;

        let cases = [
            (
                "gzip",
                gzip(&[7; LIMIT]).await,
                gzip(&[7; LIMIT + 1]).await,
                BODY_TOO_LARGE,
            ),
            (
                "zstd",
                zstd(&[7; LIMIT]).await,
                zstd(&[7; LIMIT + 1]).await,
                BODY_TOO_LARGE,
            ),
            (
                "snappy",
                snappy_block(&[7; LIMIT]),
                snappy_block(&[7; LIMIT + 1]),
                "snappy: decoded size exceeds max request body size",
            ),
            (
                "lz4",
                lz4(&[7; LIMIT]).await,
                lz4(&[7; LIMIT + 1]).await,
                BODY_TOO_LARGE,
            ),
        ];
        for (content_encoding, at_limit, over_limit, message) in cases {
            assert_decodes(content_encoding, at_limit, &[7; LIMIT]).await;
            assert_rejected(LIMIT, content_encoding, over_limit, message).await;
        }
    }

    #[tokio::test]
    async fn limits_the_compressed_body() {
        const LIMIT: usize = 4096;
        let body = gzip(&incompressible(2 * LIMIT)).await;
        assert!(body.len() > LIMIT);

        assert_rejected(LIMIT, "gzip", body, BODY_TOO_LARGE).await;
    }

    #[tokio::test]
    async fn limits_an_unencoded_body() {
        const LIMIT: usize = 4096;

        let (status, response, seen) = send(LIMIT, None, vec![7; LIMIT]).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(seen.map(|seen| seen.body.len()), Some(LIMIT));

        let (status, response, seen) = send(LIMIT, None, vec![7; LIMIT + 1]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(response, BODY_TOO_LARGE);
        assert_eq!(seen, None);
    }

    #[tokio::test]
    async fn bounds_the_zstd_window() {
        // With a small body limit, the bound is 8 MiB, so a frame that declares a 64 MiB window fails before the
        // decoder allocates it. A body limit of 64 MiB raises the bound to accept the same frame.
        let body = zstd_with_window(PAYLOAD, 26).await;

        let (status, response, seen) = send(1024, Some("zstd"), body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        assert!(response.starts_with("zstd: "), "{response}");
        assert_eq!(seen, None);

        let (status, response, _) = send(64 * 1024 * 1024, Some("zstd"), body).await;
        assert_eq!(status, StatusCode::OK, "{response}");
    }

    #[test]
    fn zstd_window_follows_the_body_limit() {
        assert_eq!(zstd_window_log_max(1), 23);
        assert_eq!(zstd_window_log_max(8 * 1024 * 1024), 23);
        assert_eq!(zstd_window_log_max(8 * 1024 * 1024 + 1), 24);
        assert_eq!(zstd_window_log_max(20 * 1024 * 1024), 25);
        assert_eq!(zstd_window_log_max(usize::MAX), ZSTD_MAX_WINDOW_LOG);
    }

    #[tokio::test]
    async fn rejects_a_body_that_does_not_decode() {
        let mut corrupt_gzip = gzip(PAYLOAD).await;
        corrupt_gzip[12] ^= 0xff;
        let mut truncated_zstd = zstd(PAYLOAD).await;
        truncated_zstd.truncate(truncated_zstd.len() / 2);
        let bad_snappy_block = vec![0xff; 16];
        // A frame without its end mark, and a frame with only its magic number.
        let mut lz4_without_end_mark = lz4(PAYLOAD).await;
        lz4_without_end_mark.truncate(lz4_without_end_mark.len() - 4);
        let lz4_magic_number = lz4(PAYLOAD).await[..4].to_vec();

        for (content_encoding, body) in [
            ("gzip", corrupt_gzip),
            ("gzip", Vec::new()),
            ("zstd", truncated_zstd),
            ("snappy", bad_snappy_block),
            ("lz4", lz4_without_end_mark),
            ("lz4", lz4_magic_number),
        ] {
            let (status, response, seen) = send(1024, Some(content_encoding), body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{content_encoding}: {response}");
            assert!(
                response.starts_with(&format!("{content_encoding}: ")),
                "{content_encoding}: {response}"
            );
            assert_eq!(seen, None, "{content_encoding}");
        }
    }

    #[tokio::test]
    async fn answers_a_request_that_is_not_protobuf_in_json() {
        let router = Router::new()
            .route("/v1/metrics", post(|| async { "OK" }))
            .layer(from_fn_with_state(
                Decompression::new(1024, MemoryLimiter::noop(), Arc::new(Metrics::for_tests())),
                Decompression::run,
            ));

        for content_type in [Some("application/json"), Some("text/plain"), None] {
            let mut request = Request::post("/v1/metrics").header(CONTENT_ENCODING, "br");
            if let Some(content_type) = content_type {
                request = request.header(CONTENT_TYPE, content_type);
            }
            let response = router
                .clone()
                .oneshot(request.body(Body::from(PAYLOAD)).unwrap())
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{content_type:?}");
            assert_eq!(response.headers()[CONTENT_TYPE], "application/json", "{content_type:?}");
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                body, r#"{"code":3,"message":"unsupported Content-Encoding: br"}"#,
                "{content_type:?}"
            );
        }
    }
}
