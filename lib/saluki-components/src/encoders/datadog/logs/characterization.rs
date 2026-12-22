//! Characterization of the requests that the Datadog logs encoder builds.
//!
//! These tests run the encoder the way the topology does, wrapped in `BufferedIncrementalConfiguration`, and record
//! what it does today: the request line and headers, including the `dd-message-timestamp` of each request's last log,
//! each compression, the limits on the log count and the content size of a request, splitting by compressed size, the
//! handling of a single oversized log, and that no log is lost or reordered across requests.
//!
//! Every test sends at most 1024 logs, so that they all go to the encoder in a single event buffer. The encoder handles
//! a whole buffer before its flush timeout can fire, so the requests depend only on the logs, not on timing.

use std::time::Duration;

use async_compression::tokio::bufread::GzipDecoder;
use http_body_util::BodyExt as _;
use saluki_common::time::Timestamp;
use saluki_core::components::test_util::TestComponentDriver;
use saluki_core::data_model::event::{log::Log, Event};
use saluki_error::GenericError;
use saluki_metrics::test::TestRecorder;
use serde_json::Value;
use stringtheory::MetaString;
use tokio::io::AsyncReadExt as _;

use super::{DatadogLogsConfiguration, LogsCompression, LogsEndpointEncoder, LogsTagFilters};
use crate::common::datadog::test_util::incompressible_string;
use crate::common::datadog::DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT;
use crate::encoders::BufferedIncrementalConfiguration;

/// The Agent's default number of logs in a payload (`logs_config.batch_max_size`).
const DEFAULT_MAX_LOGS_PER_PAYLOAD: usize = 1000;

/// The Agent's default content size of a payload (`logs_config.batch_max_content_size`).
const DEFAULT_MAX_CONTENT_SIZE: usize = 5_000_000;

const ZSTD: LogsCompression = LogsCompression::Zstd { level: 3 };
const GZIP: LogsCompression = LogsCompression::Gzip { level: 6 };
const NONE: LogsCompression = LogsCompression::None;

/// The flush timeout that the topology gives the encoder by default.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// A request built by the encoder.
struct EncodedRequest {
    method: http::Method,
    path: String,
    /// Header names and values, in `HeaderMap` iteration order, which is arbitrary.
    headers: Vec<(String, String)>,
    /// The number of events in the payload metadata.
    event_count: usize,
    compressed_len: usize,
    /// The body after decompression.
    body: Vec<u8>,
}

impl EncodedRequest {
    /// Returns the value of a header, if the request has it.
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header_name, _)| header_name == name)
            .map(|(_, value)| value.as_str())
    }

    /// Returns the messages of the logs in the request, parsed the way the fake intake parses them.
    fn messages(&self) -> Vec<String> {
        stele::Log::try_from_payload(&self.body)
            .expect("payload should parse")
            .iter()
            .map(|log| match log.display_message() {
                Some(Value::String(message)) => message.clone(),
                other => panic!("log should have a string message, got {:?}", other),
            })
            .collect()
    }
}

/// Returns the configuration that the tests encode with, with the given compression and the default limits.
fn config(compression: LogsCompression) -> DatadogLogsConfiguration {
    config_with_limits(compression, DEFAULT_MAX_LOGS_PER_PAYLOAD, DEFAULT_MAX_CONTENT_SIZE)
}

/// Returns the configuration that the tests encode with, with the given compression and limits.
fn config_with_limits(
    compression: LogsCompression, max_logs_per_payload: usize, max_content_size: usize,
) -> DatadogLogsConfiguration {
    DatadogLogsConfiguration::new(compression, max_logs_per_payload, max_content_size)
        .with_origin("agent-data-plane", "1.2.3")
        .with_clock(fixed_clock)
}

/// Encodes `logs` with the given compression, and returns the requests the encoder builds.
async fn encode(compression: LogsCompression, logs: Vec<Log>) -> Vec<EncodedRequest> {
    encode_with(config(compression), logs).await
}

/// Encodes `logs` with the given configuration, and returns the requests the encoder builds.
async fn encode_with(config: DatadogLogsConfiguration, logs: Vec<Log>) -> Vec<EncodedRequest> {
    assert!(logs.len() <= 1024, "logs must fit in a single event buffer");

    let config = BufferedIncrementalConfiguration::new(config, FLUSH_TIMEOUT);
    let (control, mut payloads) = TestComponentDriver::encoder(config)
        .await
        .expect("logs encoder should build");
    control.send_events(logs.into_iter().map(Event::Log)).await;
    control.shutdown().await.expect("logs encoder should stop cleanly");

    let mut requests = Vec::new();
    for payload in payloads.collect().await {
        let (metadata, request) = payload
            .try_into_http_payload()
            .expect("logs are sent over HTTP")
            .into_parts();
        let (parts, body) = request.into_parts();
        let compressed = body.collect().await.expect("body should collect").to_bytes();
        let headers = parts
            .headers
            .iter()
            .map(|(name, value)| {
                let value = value.to_str().expect("header value should be ASCII");
                (name.to_string(), value.to_string())
            })
            .collect::<Vec<_>>();
        let encoding = parts
            .headers
            .get(http::header::CONTENT_ENCODING)
            .map(|value| value.to_str().expect("content encoding should be ASCII"));
        let body = match encoding {
            Some("zstd") => zstd::stream::decode_all(compressed.as_ref()).expect("body should decompress"),
            Some("gzip") => {
                let mut body = Vec::new();
                GzipDecoder::new(compressed.as_ref())
                    .read_to_end(&mut body)
                    .await
                    .expect("body should decompress");
                body
            }
            None => compressed.to_vec(),
            other => panic!("unexpected content encoding {:?}", other),
        };

        requests.push(EncodedRequest {
            method: parts.method,
            path: parts.uri.to_string(),
            headers,
            event_count: metadata.event_count(),
            compressed_len: compressed.len(),
            body,
        });
    }
    requests
}

/// Returns the ingestion timestamp of the log at `index` of a test's logs, in nanoseconds.
///
/// Every log is a millisecond and a bit after the previous one, so the `dd-message-timestamp` of a request shows which
/// log was last in it, and that the timestamp is truncated to milliseconds.
fn ingestion_timestamp_ns(index: usize) -> u64 {
    1_767_323_045_000_000_000 + index as u64 * 1_000_000 + 999
}

/// Returns the `dd-message-timestamp` that a request whose last log is at `index` should carry.
fn message_timestamp_ms(index: usize) -> String {
    (ingestion_timestamp_ns(index) / 1_000_000).to_string()
}

/// Returns `count` logs with distinct messages of about `len` bytes that compress well.
fn compressible_logs(count: usize, len: usize) -> Vec<Log> {
    (0..count)
        .map(|index| {
            Log::new(format!("{:06}:{}", index, "a".repeat(len.saturating_sub(7))))
                .with_ingestion_timestamp(ingestion_timestamp_ns(index))
        })
        .collect()
}

/// Returns `count` logs with messages of `len` pseudo-random alphanumeric characters, which barely compress.
///
/// Each log's characters come from a generator seeded with its index, so every run produces the same logs.
fn incompressible_logs(count: usize, len: usize) -> Vec<Log> {
    (0..count)
        .map(|index| {
            Log::new(incompressible_string(len, index as u64)).with_ingestion_timestamp(ingestion_timestamp_ns(index))
        })
        .collect()
}

/// Sorts header pairs, so that comparisons don't depend on `HeaderMap` iteration order.
fn sorted(mut headers: Vec<(String, String)>) -> Vec<(String, String)> {
    headers.sort();
    headers
}

/// Returns the logs the encoder counted as dropped because it failed to encode or send them.
fn encoder_failure_drops(recorder: &TestRecorder) -> Option<u64> {
    recorder.counter((
        "component_events_dropped_total",
        &[
            ("component_id", "test"),
            ("component_type", "encoder"),
            ("intentional", "false"),
            ("drop_reason", "encoder_failure"),
        ][..],
    ))
}

/// Returns the logs the encoder dropped because they are larger than one payload on their own.
fn too_large_drops(recorder: &TestRecorder) -> Option<u64> {
    recorder.counter((
        "component_events_dropped_total",
        &[
            ("component_id", "test"),
            ("component_type", "encoder"),
            ("intentional", "true"),
            ("drop_reason", "too_large"),
        ][..],
    ))
}

/// The encoder's clock in these tests, so that every envelope holds the same `timestamp`.
fn fixed_clock() -> Result<Timestamp, GenericError> {
    Ok("2026-01-02T03:04:05.678Z".parse().expect("time should be RFC3339"))
}

/// Returns the length of the envelope of a log, which is what counts towards the content size limit.
fn envelope_len(log: &Log) -> usize {
    let mut encoder = LogsEndpointEncoder::new(MetaString::empty(), Vec::new(), fixed_clock, LogsTagFilters::default());
    let mut buffer = Vec::new();
    encoder
        .write_envelope(log, &mut buffer)
        .expect("envelope should serialize");
    buffer.len()
}

/// Returns logs whose envelopes add up to exactly `content_len` bytes, in `count` logs of about the same length.
///
/// `make` builds a log from its index and the length of its message.
fn logs_with_content_len(count: usize, content_len: usize, make: impl Fn(usize, usize) -> Log) -> Vec<Log> {
    // The envelope of a log is its message plus a fixed overhead, as long as the messages need no escaping.
    let overhead = envelope_len(&make(0, 16)) - 16;
    let total_overhead = overhead * count;
    assert!(
        content_len >= total_overhead + 16 * count,
        "content too small for {count} logs"
    );
    let message_len = (content_len - total_overhead) / count;
    let remainder = (content_len - total_overhead) % count;
    let logs = (0..count)
        .map(|index| make(index, message_len + usize::from(index < remainder)))
        .collect::<Vec<_>>();
    assert_eq!(logs.iter().map(envelope_len).sum::<usize>(), content_len);
    logs
}

/// Builds a log at `index` whose message is `len` bytes that compress well.
fn compressible_log(index: usize, len: usize) -> Log {
    Log::new(format!("{:06}:{}", index, "a".repeat(len - 7))).with_ingestion_timestamp(ingestion_timestamp_ns(index))
}

/// Builds a log at `index` whose message is `len` bytes that barely compress.
fn incompressible_log(index: usize, len: usize) -> Log {
    Log::new(incompressible_string(len, index as u64)).with_ingestion_timestamp(ingestion_timestamp_ns(index))
}

fn messages_of(logs: &[Log]) -> Vec<String> {
    logs.iter().map(|log| log.message().to_string()).collect()
}

/// Returns the messages of every request, in order, checking that each request's metadata counts its logs.
fn all_messages(requests: &[EncodedRequest]) -> Vec<String> {
    requests
        .iter()
        .flat_map(|request| {
            let messages = request.messages();
            assert_eq!(
                request.event_count,
                messages.len(),
                "metadata should count the request's logs"
            );
            messages
        })
        .collect()
}

#[tokio::test]
async fn request_line_and_headers() {
    for (compression, content_encoding) in [(ZSTD, Some("zstd")), (GZIP, Some("gzip")), (NONE, None)] {
        let requests = encode(compression, vec![Log::new("hello")]).await;
        assert_eq!(requests.len(), 1, "{:?}", compression);
        let request = &requests[0];

        assert_eq!(request.method, http::Method::POST);
        assert_eq!(request.path, "/api/v2/logs");
        // The content headers and the static `DD-*` headers. The log has no ingestion time, so there's no
        // `dd-message-timestamp`. An uncompressed request has no `content-encoding`.
        let mut expected = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("dd-protocol".to_string(), "agent-json".to_string()),
            ("dd-evp-origin".to_string(), "agent-data-plane".to_string()),
            ("dd-evp-origin-version".to_string(), "1.2.3".to_string()),
        ];
        if let Some(content_encoding) = content_encoding {
            expected.push(("content-encoding".to_string(), content_encoding.to_string()));
        }
        assert_eq!(sorted(request.headers.clone()), sorted(expected), "{:?}", compression);
        assert_eq!(request.event_count, 1);
        assert_eq!(request.messages(), vec!["hello".to_string()]);
    }
}

#[tokio::test]
async fn rejects_an_invalid_origin_version() {
    let config =
        BufferedIncrementalConfiguration::new(config(ZSTD).with_origin("agent-data-plane", "1.2.3\n"), FLUSH_TIMEOUT);
    assert!(TestComponentDriver::encoder(config).await.is_err());
}

#[tokio::test]
async fn caps_requests_at_1000_logs() {
    assert_eq!(DEFAULT_MAX_LOGS_PER_PAYLOAD, 1000);
    let logs = compressible_logs(1001, 64);
    let requests = encode(ZSTD, logs.clone()).await;

    let counts = requests.iter().map(|request| request.event_count).collect::<Vec<_>>();
    assert_eq!(counts, vec![1000, 1]);
    assert_eq!(all_messages(&requests), messages_of(&logs));

    // Each request carries the ingestion time of its own last log.
    let message_timestamps = requests
        .iter()
        .map(|request| request.header("dd-message-timestamp"))
        .collect::<Vec<_>>();
    assert_eq!(
        message_timestamps,
        vec![
            Some(message_timestamp_ms(999).as_str()),
            Some(message_timestamp_ms(1000).as_str())
        ]
    );
}

#[tokio::test]
async fn splits_requests_by_compressed_size() {
    // About 4.9 MB of content, under the content limit, that compresses to roughly three quarters of its size, so it
    // doesn't fit under the compressed size limit in one request.
    let logs = incompressible_logs(400, 12 * 1024);
    let requests = encode(ZSTD, logs.clone()).await;

    let counts = requests.iter().map(|request| request.event_count).collect::<Vec<_>>();
    // The request builder starts a new request once its compressed size estimate, about the realized zstd ratio times
    // the logs written, would pass 99% of the compressed limit. The exact split point depends on that ratio, so only
    // check that the logs were split and that none went missing.
    assert!(
        counts.len() > 1,
        "expected the logs to be split across requests, got {:?}",
        counts
    );
    assert_eq!(counts.iter().sum::<usize>(), logs.len());
    // Each request carries the timestamp of its last log.
    let mut last_index = 0;
    for (request, count) in requests.iter().zip(&counts) {
        last_index += count;
        assert_eq!(
            request.header("dd-message-timestamp"),
            Some(message_timestamp_ms(last_index - 1).as_str())
        );
    }
    for request in &requests {
        assert!(
            request.compressed_len <= DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT,
            "compressed request of {} bytes is over the limit",
            request.compressed_len
        );
    }

    // No request is cut off mid-log. `all_messages` parses every request as a JSON array of logs, and checks that no log
    // is lost or reordered across the requests.
    for request in &requests {
        assert!(request.body.ends_with(b"}]"), "a request should end with its last log");
    }
    assert_eq!(all_messages(&requests), messages_of(&logs));
}

#[tokio::test]
async fn splits_compressible_requests_by_content_size() {
    // About 10 MB of content that compresses to almost nothing. The content limit splits it, not the compressed size
    // limit, which all of it stays under.
    let logs = compressible_logs(1000, 10_000);
    let requests = encode(ZSTD, logs.clone()).await;

    assert!(requests.len() > 1);
    for request in &requests {
        let content_len = request.body.len() - 1 - request.event_count;
        assert!(
            content_len <= DEFAULT_MAX_CONTENT_SIZE,
            "{content_len} bytes of content"
        );
    }
    assert_eq!(all_messages(&requests), messages_of(&logs));
}

#[tokio::test]
async fn drops_a_single_log_over_the_compressed_size_limit() {
    let recorder = TestRecorder::default();
    let _local = metrics::set_default_local_recorder(&recorder);

    let oversized = incompressible_logs(2, DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT * 3 / 2).remove(1);
    let logs = vec![
        Log::new("before").with_ingestion_timestamp(ingestion_timestamp_ns(0)),
        oversized,
        Log::new("after").with_ingestion_timestamp(ingestion_timestamp_ns(2)),
    ];
    let requests = encode(ZSTD, logs).await;

    // Before the compressor has written a block, the request builder doesn't estimate the compressed size, so the
    // oversized log joins the first request. That request is then too large and gets split in half, and the half that
    // holds only the oversized log is dropped.
    let messages = requests.iter().map(EncodedRequest::messages).collect::<Vec<_>>();
    assert_eq!(messages, vec![vec!["before".to_string()], vec!["after".to_string()]]);

    // The half that a split produces carries the ingestion time of its own last log.
    assert_eq!(
        requests[0].header("dd-message-timestamp"),
        Some(message_timestamp_ms(0).as_str())
    );
    assert_eq!(
        requests[1].header("dd-message-timestamp"),
        Some(message_timestamp_ms(2).as_str())
    );

    // The dropped log counts toward `component_events_dropped_total`.
    assert_eq!(encoder_failure_drops(&recorder), Some(1));
}

#[tokio::test]
async fn drops_a_single_log_over_the_content_size_limit() {
    for compression in [ZSTD, GZIP, NONE] {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let mut logs = vec![Log::new("before").with_ingestion_timestamp(ingestion_timestamp_ns(0))];
        logs.extend(compressible_logs(1, DEFAULT_MAX_CONTENT_SIZE + 1_000_000));
        logs.push(Log::new("after").with_ingestion_timestamp(ingestion_timestamp_ns(2)));
        let requests = encode(compression, logs).await;

        // The logs on either side of it go out together.
        let messages = requests.iter().map(EncodedRequest::messages).collect::<Vec<_>>();
        assert_eq!(
            messages,
            vec![vec!["before".to_string(), "after".to_string()]],
            "{compression:?}"
        );
        assert_eq!(too_large_drops(&recorder), Some(1), "{compression:?}");
        assert_eq!(encoder_failure_drops(&recorder), Some(0), "{compression:?}");
    }
}

#[tokio::test]
async fn sends_the_intake_headers() {
    let requests = encode(
        ZSTD,
        vec![
            Log::new("first").with_ingestion_timestamp(ingestion_timestamp_ns(1)),
            Log::new("second").with_ingestion_timestamp(ingestion_timestamp_ns(0)),
        ],
    )
    .await;
    assert_eq!(requests.len(), 1);
    let request = &requests[0];

    assert_eq!(request.header("dd-protocol"), Some("agent-json"));
    assert_eq!(request.header("dd-evp-origin"), Some("agent-data-plane"));
    assert_eq!(request.header("dd-evp-origin-version"), Some("1.2.3"));
    // The ingestion time of the last log, not the latest one, in milliseconds.
    assert_eq!(
        request.header("dd-message-timestamp"),
        Some(message_timestamp_ms(0).as_str())
    );
}

#[tokio::test]
async fn omits_the_message_timestamp_without_an_ingestion_time() {
    let requests = encode(ZSTD, vec![Log::new("hello")]).await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("dd-message-timestamp"), None);
}

/// Returns the number of logs in each request.
fn counts(requests: &[EncodedRequest]) -> Vec<usize> {
    requests.iter().map(|request| request.event_count).collect()
}

/// Returns the content length of a request: its body without the brackets and commas between the logs.
fn content_len(request: &EncodedRequest) -> usize {
    request.body.len() - 1 - request.event_count
}

#[tokio::test]
async fn caps_requests_at_the_configured_log_count() {
    let logs = compressible_logs(7, 64);
    let requests = encode_with(config_with_limits(ZSTD, 3, DEFAULT_MAX_CONTENT_SIZE), logs.clone()).await;

    assert_eq!(counts(&requests), vec![3, 3, 1]);
    assert_eq!(all_messages(&requests), messages_of(&logs));

    // Exactly as many logs as the limit go out in one request.
    let logs = compressible_logs(DEFAULT_MAX_LOGS_PER_PAYLOAD, 64);
    assert_eq!(counts(&encode(ZSTD, logs).await), vec![DEFAULT_MAX_LOGS_PER_PAYLOAD]);
}

#[tokio::test]
async fn fills_a_request_with_exactly_the_content_limit() {
    // 5 MB of envelopes, without the framing, fills one request whatever the compression. Without compression, that
    // request is larger than the compressed size limit that applies to compressed requests.
    for compression in [ZSTD, GZIP, NONE] {
        let mut logs = logs_with_content_len(500, DEFAULT_MAX_CONTENT_SIZE, compressible_log);
        logs.push(compressible_log(500, 16));
        let requests = encode(compression, logs.clone()).await;

        assert_eq!(counts(&requests), vec![500, 1], "{compression:?}");
        assert_eq!(content_len(&requests[0]), DEFAULT_MAX_CONTENT_SIZE, "{compression:?}");
        assert_eq!(all_messages(&requests), messages_of(&logs), "{compression:?}");
    }
}

#[tokio::test]
async fn one_byte_over_the_content_limit_starts_a_new_request() {
    for compression in [ZSTD, GZIP, NONE] {
        let logs = logs_with_content_len(500, DEFAULT_MAX_CONTENT_SIZE + 1, compressible_log);
        let requests = encode(compression, logs.clone()).await;

        assert_eq!(counts(&requests), vec![499, 1], "{compression:?}");
        assert_eq!(all_messages(&requests), messages_of(&logs), "{compression:?}");
    }
}

#[tokio::test]
async fn sends_incompressible_content_up_to_the_content_limit_without_compression() {
    // Without compression, the request is sent as it is, so even content that doesn't compress fills one request up to
    // the content limit, well over the compressed size limit.
    let logs = logs_with_content_len(400, DEFAULT_MAX_CONTENT_SIZE, incompressible_log);
    let requests = encode(NONE, logs.clone()).await;

    assert_eq!(counts(&requests), vec![400]);
    assert_eq!(requests[0].compressed_len, DEFAULT_MAX_CONTENT_SIZE + 1 + 400);
    assert!(requests[0].compressed_len > DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT);
    assert_eq!(all_messages(&requests), messages_of(&logs));
}

#[tokio::test]
async fn splits_incompressible_content_by_compressed_size() {
    // With compression, the same content doesn't fit under the compressed size limit in one request.
    for compression in [ZSTD, GZIP] {
        let logs = logs_with_content_len(400, DEFAULT_MAX_CONTENT_SIZE, incompressible_log);
        let requests = encode(compression, logs.clone()).await;

        assert!(requests.len() > 1, "{compression:?}");
        for request in &requests {
            assert!(
                request.compressed_len <= DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT,
                "{compression:?}: {} bytes",
                request.compressed_len
            );
        }
        assert_eq!(all_messages(&requests), messages_of(&logs), "{compression:?}");
    }
}

#[tokio::test]
async fn sends_a_single_log_of_exactly_the_content_limit() {
    for compression in [ZSTD, GZIP, NONE] {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let logs = logs_with_content_len(1, DEFAULT_MAX_CONTENT_SIZE, compressible_log);
        let requests = encode(compression, logs.clone()).await;

        assert_eq!(counts(&requests), vec![1], "{compression:?}");
        assert_eq!(all_messages(&requests), messages_of(&logs), "{compression:?}");
        assert_eq!(too_large_drops(&recorder), Some(0), "{compression:?}");
    }
}

#[tokio::test]
async fn drops_a_single_log_one_byte_over_the_configured_content_limit() {
    for compression in [ZSTD, GZIP, NONE] {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);

        let fits = logs_with_content_len(1, 1000, |_, len| compressible_log(0, len)).remove(0);
        let too_large = logs_with_content_len(1, 1001, |_, len| compressible_log(1, len)).remove(0);
        let requests = encode_with(
            config_with_limits(compression, DEFAULT_MAX_LOGS_PER_PAYLOAD, 1000),
            vec![fits.clone(), too_large],
        )
        .await;

        assert_eq!(all_messages(&requests), messages_of(&[fits]), "{compression:?}");
        assert_eq!(too_large_drops(&recorder), Some(1), "{compression:?}");
    }
}

#[tokio::test]
async fn codec_wire_matrix() {
    // Every compression carries the same JSON array, with the matching `content-encoding` and magic bytes.
    let logs = compressible_logs(10, 256);
    let mut bodies = Vec::new();
    for (compression, content_encoding, magic) in [
        (NONE, None, &b"["[..]),
        (GZIP, Some("gzip"), &[0x1f, 0x8b][..]),
        (LogsCompression::Gzip { level: 0 }, Some("gzip"), &[0x1f, 0x8b][..]),
        (LogsCompression::Gzip { level: 9 }, Some("gzip"), &[0x1f, 0x8b][..]),
        (ZSTD, Some("zstd"), &[0x28, 0xb5, 0x2f, 0xfd][..]),
        (
            LogsCompression::Zstd { level: 1 },
            Some("zstd"),
            &[0x28, 0xb5, 0x2f, 0xfd][..],
        ),
        (
            LogsCompression::Zstd { level: 19 },
            Some("zstd"),
            &[0x28, 0xb5, 0x2f, 0xfd][..],
        ),
    ] {
        let config = BufferedIncrementalConfiguration::new(config(compression), FLUSH_TIMEOUT);
        let (control, mut payloads) = TestComponentDriver::encoder(config)
            .await
            .expect("logs encoder should build");
        control.send_events(logs.clone().into_iter().map(Event::Log)).await;
        control.shutdown().await.expect("logs encoder should stop cleanly");
        let payloads = payloads.collect().await;
        assert_eq!(payloads.len(), 1, "{compression:?}");
        let (_, request) = payloads
            .into_iter()
            .next()
            .unwrap()
            .try_into_http_payload()
            .expect("logs are sent over HTTP")
            .into_parts();
        let encoding = request
            .headers()
            .get(http::header::CONTENT_ENCODING)
            .map(|value| value.to_str().expect("content encoding should be ASCII").to_string());
        assert_eq!(encoding.as_deref(), content_encoding, "{compression:?}");
        let wire = request
            .into_body()
            .collect()
            .await
            .expect("body should collect")
            .to_bytes();
        assert!(wire.starts_with(magic), "{compression:?}");

        let requests = encode(compression, logs.clone()).await;
        assert_eq!(all_messages(&requests), messages_of(&logs), "{compression:?}");
        bodies.push(requests.into_iter().next().unwrap().body);
    }
    // The envelopes don't depend on the compression.
    assert!(bodies.windows(2).all(|pair| pair[0] == pair[1]));

    // A higher level compresses the same content smaller.
    let wire_len = |compression| async move { encode(compression, logs_of_len(1000)).await[0].compressed_len };
    assert!(wire_len(LogsCompression::Gzip { level: 9 }).await < wire_len(LogsCompression::Gzip { level: 0 }).await);
}

/// Returns logs with repetitive, but not uniform, messages, whose compressed size depends on the level.
fn logs_of_len(count: usize) -> Vec<Log> {
    (0..count)
        .map(|index| {
            Log::new(format!(
                "request {} from host-{} took {} ms",
                index,
                index % 17,
                index % 101
            ))
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn sends_a_full_payload_at_once() {
    // A payload that reaches the log count or the content limit goes out without waiting for the flush timeout, as the
    // Agent's batch strategy sends it.
    let content_full = logs_with_content_len(2, 1000, compressible_log);
    for (config, logs) in [
        (
            config_with_limits(ZSTD, 3, DEFAULT_MAX_CONTENT_SIZE),
            compressible_logs(3, 64),
        ),
        (
            config_with_limits(ZSTD, DEFAULT_MAX_LOGS_PER_PAYLOAD, 1000),
            content_full,
        ),
    ] {
        let config = BufferedIncrementalConfiguration::new(config, FLUSH_TIMEOUT).with_periodic_flush();
        let (control, mut payloads) = TestComponentDriver::encoder(config)
            .await
            .expect("logs encoder should build");
        let start = tokio::time::Instant::now();
        control.send_events(logs.clone().into_iter().map(Event::Log)).await;

        let payload = payloads.next().await.expect("the encoder should send the full payload");
        assert_eq!(start.elapsed(), Duration::ZERO);
        let (metadata, _) = payload
            .try_into_http_payload()
            .expect("logs are sent over HTTP")
            .into_parts();
        assert_eq!(metadata.event_count(), logs.len());
        control.shutdown().await.expect("logs encoder should stop cleanly");
    }
}
