//! Characterization tests for check logs, from the Checks IPC data model to the Datadog logs encoder's request.
//!
//! These tests record what the encoder sends for check logs today, byte for byte. A change to the wire format should
//! show up here as a change to an expected request or entry. The comparison is exact on purpose: key order and string
//! escaping are part of the format the Agent sends, so a parsed-JSON comparison would miss changes to them.
//!
//! The tests stop at the request the encoder builds. Headers that the forwarder adds when it sends a request, and the
//! transport itself, aren't covered here.
//!
//! Today, each entry is the full logs envelope: the check's message as it is, a lowercase status, an encode-time
//! `timestamp` in milliseconds from the encoder's clock, the encoder's default hostname, and an empty service, source,
//! and tag list, since check logs have none of them.

use std::time::Duration;

use datadog_protos::checks::{check_data::Data, log::Log as ProtoLog, log::LogLevel};
use http_body_util::BodyExt as _;
use saluki_common::time::Timestamp;
use saluki_core::components::test_util::TestComponentDriver;
use saluki_error::GenericError;
use stringtheory::MetaString;

use super::check_data_to_event;
use crate::encoders::{BufferedIncrementalConfiguration, DatadogLogsConfiguration, LogsCompression};

/// The encoder's clock in these tests.
const NOW: &str = "2026-01-02T03:04:05.678Z";

fn fixed_clock() -> Result<Timestamp, GenericError> {
    Ok(NOW.parse().expect("NOW should be RFC3339"))
}

/// The envelope `timestamp` of every entry, from the encoder's clock.
const NOW_MS: i64 = 1_767_323_045_678;

/// The default hostname, which the topology gives both the Checks IPC source and the logs encoder.
const DEFAULT_HOSTNAME: &str = "default-host";

/// Returns the entry for a check log, given its message as a JSON string literal.
fn entry(message: &str, status: &str) -> String {
    format!(
        r#"{{"message":{},"status":"{}","timestamp":{},"hostname":"{}","service":"","ddsource":"","ddtags":""}}"#,
        message, status, NOW_MS, DEFAULT_HOSTNAME
    )
}

/// Placeholder for the `dd-message-timestamp` header, which holds when the last log of a request was converted.
const INGESTION_TIME: &str = "<ingestion-time-ms>";

/// A request the logs encoder produced, with its body decompressed.
#[derive(Debug, PartialEq)]
struct WireRequest {
    method: String,
    uri: String,
    headers: Vec<(String, String)>,
    body: String,
}

fn log_data(level: i32, message: &str) -> Data {
    Data::Log(ProtoLog {
        message: message.to_string(),
        level,
    })
}

/// Converts `data` the way the Checks IPC source does, and runs the resulting logs through the logs encoder.
///
/// The encoder compresses with zstd, as it does by default. Its flush timeout is long enough that it flushes only when
/// it stops, so the logs from one call share a request unless they exceed a payload limit.
///
/// The source sets each log's ingestion time when it converts it, so the `dd-message-timestamp` header is checked to be
/// within that conversion, and replaced with [`INGESTION_TIME`].
async fn encode_check_data(data: impl IntoIterator<Item = Data>) -> Vec<WireRequest> {
    let converted_after_ms = Timestamp::now().expect("clock should be in range").as_unix_millis();
    let events = data
        .into_iter()
        .filter_map(|data| check_data_to_event(data, &MetaString::from_static(DEFAULT_HOSTNAME)))
        .collect::<Vec<_>>();
    let converted_before_ms = Timestamp::now().expect("clock should be in range").as_unix_millis();

    let encoder = BufferedIncrementalConfiguration::new(
        DatadogLogsConfiguration::new(LogsCompression::Zstd { level: 3 }, 1000, 5_000_000)
            .with_default_hostname(DEFAULT_HOSTNAME)
            .with_origin("agent-data-plane", "1.2.3")
            .with_clock(fixed_clock),
        Duration::from_secs(60),
    );
    let (control, mut payloads) = TestComponentDriver::encoder(encoder)
        .await
        .expect("logs encoder should build");
    control.send_events(events).await;
    control.shutdown().await.expect("logs encoder should stop cleanly");

    let mut requests = Vec::new();
    for payload in payloads.collect().await {
        let (_, request) = payload
            .try_into_http_payload()
            .expect("logs are sent over HTTP")
            .into_parts();
        let (parts, body) = request.into_parts();
        let body = body.collect().await.expect("body should collect").to_bytes();
        let body = zstd::stream::decode_all(body.as_ref()).expect("body should decompress");
        requests.push(WireRequest {
            method: parts.method.to_string(),
            uri: parts.uri.to_string(),
            headers: parts
                .headers
                .iter()
                .map(|(name, value)| {
                    let value = value.to_str().expect("header value should be text");
                    if name == "dd-message-timestamp" {
                        let ingestion_ms = value.parse::<i64>().expect("dd-message-timestamp should be a number");
                        assert!(
                            (converted_after_ms..=converted_before_ms).contains(&ingestion_ms),
                            "dd-message-timestamp {} should be when the logs were converted",
                            ingestion_ms
                        );
                        return (name.to_string(), INGESTION_TIME.to_string());
                    }
                    (name.to_string(), value.to_string())
                })
                .collect(),
            body: String::from_utf8(body).expect("body should be UTF-8"),
        });
    }
    requests
}

/// Encodes a single check log, and returns the one entry in the one request it produces.
async fn encode_check_log(level: i32, message: &str) -> String {
    let requests = encode_check_data([log_data(level, message)]).await;
    let [request] = requests.as_slice() else {
        panic!("one check log should produce one request, got {requests:?}");
    };
    request
        .body
        .strip_prefix('[')
        .and_then(|body| body.strip_suffix(']'))
        .unwrap_or_else(|| panic!("body should be a JSON array: {}", request.body))
        .to_string()
}

#[tokio::test]
async fn request() {
    let requests = encode_check_data([
        log_data(LogLevel::Info as i32, "first"),
        log_data(LogLevel::Error as i32, "second"),
    ])
    .await;

    let expected = WireRequest {
        method: "POST".to_string(),
        uri: "/api/v2/logs".to_string(),
        headers: vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("content-encoding".to_string(), "zstd".to_string()),
            ("dd-protocol".to_string(), "agent-json".to_string()),
            ("dd-evp-origin".to_string(), "agent-data-plane".to_string()),
            ("dd-evp-origin-version".to_string(), "1.2.3".to_string()),
            ("dd-message-timestamp".to_string(), INGESTION_TIME.to_string()),
        ],
        body: [
            "[",
            &entry(r#""first""#, "info"),
            ",",
            &entry(r#""second""#, "error"),
            "]",
        ]
        .concat(),
    };
    assert_eq!(vec![expected], requests);
}

#[tokio::test]
async fn levels() {
    let cases = [
        (LogLevel::Unspecified as i32, entry(r#""hello""#, "info")),
        (LogLevel::Trace as i32, entry(r#""hello""#, "trace")),
        (LogLevel::Debug as i32, entry(r#""hello""#, "debug")),
        (LogLevel::Info as i32, entry(r#""hello""#, "info")),
        (LogLevel::Warning as i32, entry(r#""hello""#, "warn")),
        (LogLevel::Error as i32, entry(r#""hello""#, "error")),
        (LogLevel::Critical as i32, entry(r#""hello""#, "emergency")),
    ];

    for (level, expected) in cases {
        assert_eq!(expected, encode_check_log(level, "hello").await, "level {level}");
    }
}

#[tokio::test]
async fn messages() {
    // The message is sent as it is, as a JSON string. Unlike Go, `serde_json` doesn't escape `<`, `>`, `&`, or U+2028
    // (`gap/json-encoding`).
    let cases = [
        ("", entry(r#""""#, "info")),
        (
            r#"{"key":"value","n":1}"#,
            entry(r#""{\"key\":\"value\",\"n\":1}""#, "info"),
        ),
        (r#"say "hi" \ bye"#, entry(r#""say \"hi\" \\ bye""#, "info")),
        (
            "line one\nline two\ttabbed",
            entry(r#""line one\nline two\ttabbed""#, "info"),
        ),
        ("<a href=\"x\">&amp;</a>", entry(r#""<a href=\"x\">&amp;</a>""#, "info")),
        ("café ☕ 日本語 \u{2028}", entry("\"café ☕ 日本語 \u{2028}\"", "info")),
    ];

    for (message, expected) in cases {
        assert_eq!(
            expected,
            encode_check_log(LogLevel::Info as i32, message).await,
            "message {message:?}"
        );
    }
}
