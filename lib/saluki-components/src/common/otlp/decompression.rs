//! Decoding of compressed OTLP/HTTP request bodies.
//!
//! The decoding follows the `Content-Encoding` handling of the OpenTelemetry Collector's `confighttp` server, with
//! its default set of compression algorithms:
//! <https://github.com/open-telemetry/opentelemetry-collector/blob/config/confighttp/v1.72.0/config/confighttp/compression.go>

use std::io::{self, Read};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::header::{CONTENT_ENCODING, CONTENT_LENGTH};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use flate2::read::{MultiGzDecoder, ZlibDecoder};
use http_body_util::{BodyExt as _, LengthLimitError, Limited};
use saluki_core::accounting::MemoryLimiter;
use snafu::{ResultExt as _, Snafu};
use tracing::debug;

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

    #[snafu(display("snappy: decoded size exceeds max request body size"))]
    SnappyBodyTooLarge,

    #[snafu(display("failed to read the request body: {source}"))]
    ReadBody { source: axum::Error },

    #[snafu(display("{encoding}: {source}"))]
    Decode { encoding: &'static str, source: io::Error },

    #[snafu(display("snappy: {source}"))]
    SnappyBlock { source: snap::Error },

    #[snafu(display("{encoding}: the decoder failed"))]
    DecoderFailed { encoding: &'static str },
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

    /// Decodes `compressed`, and fails if the result is larger than `limit` bytes.
    fn decode(self, compressed: &[u8], limit: usize) -> Result<Vec<u8>, DecodeError> {
        match self {
            Self::Gzip => self.read_limited(MultiGzDecoder::new(compressed), limit),
            Self::Zlib => self.read_limited(ZlibDecoder::new(compressed), limit),
            Self::Zstd => {
                let mut decoder = zstd::stream::read::Decoder::with_buffer(compressed).context(Decode {
                    encoding: self.as_str(),
                })?;
                decoder.window_log_max(zstd_window_log_max(limit)).context(Decode {
                    encoding: self.as_str(),
                })?;
                self.read_limited(decoder, limit)
            }
            // The Collector accepts both snappy formats under the `snappy` name, and tells them apart by the stream
            // identifier of the framing format.
            Self::Snappy if compressed.starts_with(SNAPPY_FRAMING_HEADER) => {
                self.read_limited(snap::read::FrameDecoder::new(compressed), limit)
            }
            Self::Snappy => {
                // A block states its decoded length up front, so check it before the decoder allocates the output.
                let length = snap::raw::decompress_len(compressed).context(SnappyBlock)?;
                if length > limit {
                    return SnappyBodyTooLarge.fail();
                }
                snap::raw::Decoder::new()
                    .decompress_vec(compressed)
                    .context(SnappyBlock)
            }
            Self::SnappyFramed => self.read_limited(snap::read::FrameDecoder::new(compressed), limit),
            Self::Lz4 => {
                // The decoder treats the end of the body inside a frame as the end of the frame, so check that the
                // frame is complete. Like the Collector, the decoder stops at the end of the first frame.
                let mut body = EndTracker::new(compressed);
                let decoded = self.read_limited(lz4_flex::frame::FrameDecoder::new(&mut body), limit)?;
                if body.read_past_end && !compressed.is_empty() {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF")).context(Decode {
                        encoding: self.as_str(),
                    });
                }
                Ok(decoded)
            }
        }
    }

    /// Reads all of `decoder`, and fails as soon as it produces more than `limit` bytes.
    fn read_limited(self, decoder: impl Read, limit: usize) -> Result<Vec<u8>, DecodeError> {
        let mut decoded = Vec::new();
        decoder
            .take((limit as u64).saturating_add(1))
            .read_to_end(&mut decoded)
            .context(Decode {
                encoding: self.as_str(),
            })?;
        if decoded.len() > limit {
            return BodyTooLarge.fail();
        }
        Ok(decoded)
    }
}

/// A reader over a body that records whether a decoder tried to read past the end of the body.
struct EndTracker<'a> {
    remaining: &'a [u8],
    read_past_end: bool,
}

impl<'a> EndTracker<'a> {
    fn new(body: &'a [u8]) -> Self {
        Self {
            remaining: body,
            read_past_end: false,
        }
    }
}

impl Read for EndTracker<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining.is_empty() && !buf.is_empty() {
            self.read_past_end = true;
        }
        self.remaining.read(buf)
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
/// `400`.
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
    pub(super) async fn run(State(decompression): State<Self>, request: Request, next: Next) -> Response {
        match decompression.decode_request(request).await {
            Ok(request) => next.run(request).await,
            Err(error) => {
                decompression.metrics.errors_bad_request().increment(1);
                debug!(%error, "Rejected an OTLP/HTTP request body.");
                (StatusCode::BAD_REQUEST, error.to_string()).into_response()
            }
        }
    }

    async fn decode_request(&self, request: Request) -> Result<Request, DecodeError> {
        let encoding = Encoding::from_headers(request.headers())?;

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

        // The decoders are synchronous, and the decoding cost depends on the decoded size, which a small body can make
        // large. So the decoding always runs on a blocking thread. A panic in a decoder is a decode failure, as it is
        // for the Collector.
        let limit = self.limit;
        let decoded = tokio::task::spawn_blocking(move || encoding.decode(&body, limit))
            .await
            .unwrap_or_else(|_| {
                DecoderFailed {
                    encoding: encoding.as_str(),
                }
                .fail()
            })?;

        parts.headers.remove(CONTENT_ENCODING);
        parts.headers.remove(CONTENT_LENGTH);
        Ok(Request::from_parts(parts, Body::from(Bytes::from(decoded))))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use axum::middleware::from_fn_with_state;
    use axum::routing::post;
    use axum::Router;
    use flate2::write::{GzEncoder, ZlibEncoder};
    use flate2::Compression;
    use tower::ServiceExt as _;

    use super::*;

    /// Compresses a body.
    type Encode = fn(&[u8]) -> Vec<u8>;

    const PAYLOAD: &[u8] = b"an OTLP export request body, repeated: an OTLP export request body";

    /// What the handler behind the middleware saw.
    #[derive(Debug, Eq, PartialEq)]
    struct Seen {
        body: Vec<u8>,
        content_encoding: Option<String>,
    }

    /// Sends a request with `content_encoding` and `body` through the middleware, with a body limit of `limit`.
    ///
    /// Returns the status, the response body, and what the handler saw, if it ran.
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

        let mut request = Request::post("/v1/metrics");
        if let Some(content_encoding) = content_encoding {
            request = request.header(CONTENT_ENCODING, content_encoding);
        }
        let response = router.oneshot(request.body(Body::from(body)).unwrap()).await.unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let seen = seen.lock().unwrap().take();
        (status, String::from_utf8_lossy(&body).into_owned(), seen)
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

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn zlib(data: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn zstd(data: &[u8]) -> Vec<u8> {
        zstd::encode_all(data, 3).unwrap()
    }

    /// Returns `data` in a zstd frame that declares a window of 2^`window_log` bytes.
    fn zstd_with_window(data: &[u8], window_log: u32) -> Vec<u8> {
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
        encoder.include_contentsize(false).unwrap();
        encoder.window_log(window_log).unwrap();
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn snappy_block(data: &[u8]) -> Vec<u8> {
        snap::raw::Encoder::new().compress_vec(data).unwrap()
    }

    fn snappy_framed(data: &[u8]) -> Vec<u8> {
        let mut encoder = snap::write::FrameEncoder::new(Vec::new());
        encoder.write_all(data).unwrap();
        encoder.into_inner().unwrap()
    }

    fn lz4(data: &[u8]) -> Vec<u8> {
        let mut encoder = lz4_flex::frame::FrameEncoder::new(Vec::new());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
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
        let mut two_members = gzip(&PAYLOAD[..10]);
        two_members.extend(gzip(&PAYLOAD[10..]));

        let cases = [
            ("gzip", gzip(PAYLOAD)),
            ("gzip", two_members),
            ("deflate", zlib(PAYLOAD)),
            ("zlib", zlib(PAYLOAD)),
            ("zstd", zstd(PAYLOAD)),
            ("snappy", snappy_block(PAYLOAD)),
            ("snappy", snappy_framed(PAYLOAD)),
            ("x-snappy-framed", snappy_framed(PAYLOAD)),
            ("lz4", lz4(PAYLOAD)),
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
                gzip(PAYLOAD),
                &format!("unsupported Content-Encoding: {content_encoding}"),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn limits_the_decoded_body() {
        const LIMIT: usize = 4096;
        let encoders: [(&str, Encode); 4] = [("gzip", gzip), ("zstd", zstd), ("snappy", snappy_block), ("lz4", lz4)];

        for (content_encoding, encode) in encoders {
            assert_decodes(content_encoding, encode(&[7; LIMIT]), &[7; LIMIT]).await;

            let message = if content_encoding == "snappy" {
                "snappy: decoded size exceeds max request body size"
            } else {
                BODY_TOO_LARGE
            };
            assert_rejected(LIMIT, content_encoding, encode(&[7; LIMIT + 1]), message).await;
        }
    }

    #[tokio::test]
    async fn limits_the_compressed_body() {
        const LIMIT: usize = 4096;
        let body = gzip(&incompressible(2 * LIMIT));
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
        let body = zstd_with_window(PAYLOAD, 26);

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
        let mut corrupt_gzip = gzip(PAYLOAD);
        corrupt_gzip[12] ^= 0xff;
        let mut truncated_zstd = zstd(PAYLOAD);
        truncated_zstd.truncate(truncated_zstd.len() / 2);
        let bad_snappy_block = vec![0xff; 16];
        // A frame without its end mark, and a frame with only its magic number.
        let mut lz4_without_end_mark = lz4(PAYLOAD);
        lz4_without_end_mark.truncate(lz4_without_end_mark.len() - 4);
        let lz4_magic_number = lz4(PAYLOAD)[..4].to_vec();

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
}
