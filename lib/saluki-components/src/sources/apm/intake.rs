//! Native trace intake.
//!
//! Serves the trace endpoints the way the trace-agent's receiver does: it rejects cross-site requests, bounds the body
//! size, decodes at most `decoders` payloads at once, and answers with the trace-agent's status codes. Each request's
//! receiver metadata (client flags, the tracer's container and process tags, the connection) is resolved once and
//! shared by every trace of the payload.
//!
//! Status codes, in the order a request can meet them:
//!
//! | Condition                                                             | Status                    |
//! |-----------------------------------------------------------------------|---------------------------|
//! | A MessagePack body sent to `/v0.1/spans`, `/spans` or `/v0.2/traces`  | 415                       |
//! | `Sec-Fetch-Site: cross-site`                                          | 403                       |
//! | `receiver_timeout` elapses waiting for a decoder                      | 429, no body              |
//! | `decoder_timeout` elapses waiting for a decoder                       | 200, or 429 when opted in |
//! | `Content-Length` over `max_request_bytes`                             | 413                       |
//! | Body reaches `max_request_bytes`                                      | 413                       |
//! | `receiver_timeout` elapses reading the body                           | 408                       |
//! | The body ends early, or ends before its JSON value does               | 400 `unexpected-eof`      |
//! | The payload doesn't decode                                            | 400                       |
//! | The strings every trace carries, times the traces, exceed their limit | 400                       |
//! | Accepted                                                              | 200                       |
//!
//! The limit on the strings every trace carries is one the trace-agent doesn't have. It is
//! `resolved_bytes_per_payload_byte` times the body, and at least 1 MiB. The agent differences page,
//! `docs/development/agent-differences.md`, records why.
//!
//! A request opts in to 429 with the `429` APM feature or the `Datadog-Send-Real-Http-Status` header. Either way, the
//! body is read first, up to `max_request_bytes`.
//!
//! Before a 413, the intake reads and discards the rest of the body, up to [`DRAIN_BUDGET`] bytes, as the
//! trace-agent's HTTP server does. A client that sends its whole body before it reads the answer then gets the 413.
//!
//! Accepted payloads, and those refused for want of a decoder, are answered as the trace-agent answers them: `OK` on
//! `/v0.1/spans`, `/spans`, `/v0.2/traces` and `/v0.3/traces`, and the
//! [sampling rates by service](crate::common::traces::rates) the priority sampler publishes on the other endpoints.
//!
//! # Media types
//!
//! `/v1.0/traces` decodes any body as v1.0, `/v0.7/traces` any body as a MessagePack `TracerPayload`, `/v0.5/traces`
//! any body as a v0.5 dictionary payload, and `/v0.1/spans` and `/spans` any body but MessagePack as a JSON span list,
//! grouped into traces by trace ID. The other v0.x endpoints decode a body by its [format](super::media_type), as the
//! trace-agent does:
//!
//! | `Content-Type` | Decoded as |
//! |---|---|
//! | `application/msgpack`, with any parameters | MessagePack |
//! | `application/json`, `text/json`, or absent, with any parameters | JSON |
//! | Any other media type | JSON, or else MessagePack |
//!
//! Each outcome but the cross-site rejection is counted in the [receiver telemetry](super::receiver_telemetry), as
//! the trace-agent counts it.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request as AxumRequest};
use axum::response::{IntoResponse, Response};
use bytes::{Bytes, BytesMut};
use http::header::{CONTENT_LENGTH, CONTENT_TYPE, EXPECT, X_CONTENT_TYPE_OPTIONS};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use http_body::Body as _;
use http_body_util::BodyExt as _;
use saluki_core::data_model::event::trace::{PayloadFields, ReceiverMetadata, Trace};
use saluki_io::net::ConnectionAddress;
use stringtheory::MetaString;
use tokio::select;
use tokio::sync::{mpsc, Semaphore};
use tokio::time::{sleep, sleep_until, timeout_at, Instant};
use tracing::debug;

use super::container_tags::ContainerTagsHasher;
use super::media_type::{payload_format, PayloadFormat};
use super::receiver_telemetry::{DropReason, ReceiverTags, ReceiverTelemetry};
use crate::common::datadog::headers::{header_str, is_header_true, COMPUTED_STATS_HEADER};
use crate::common::traces::normalize::{truncate_utf8_str, MAX_SERVICE_LEN};
use crate::decoders::datadog::{
    attribute_string_bytes, decode_v01_json, decode_v04_any, decode_v04_json, decode_v04_payload, decode_v05_payload,
    decode_v07_payload, decode_v1_payload, first_span, resolve_process_tags, resolve_sdk_otlp_export, resolved_limit,
    shared, DecodeError,
};
use crate::transforms::{HistogramConfiguration, ServiceRates};

const SEC_FETCH_SITE_HEADER: HeaderName = HeaderName::from_static("sec-fetch-site");
const PROCESS_TAGS_HEADER: HeaderName = HeaderName::from_static("x-datadog-process-tags");
const LANG_HEADER: HeaderName = HeaderName::from_static("datadog-meta-lang");
const LANG_VERSION_HEADER: HeaderName = HeaderName::from_static("datadog-meta-lang-version");
const TRACER_VERSION_HEADER: HeaderName = HeaderName::from_static("datadog-meta-tracer-version");
const LANG_INTERPRETER_HEADER: HeaderName = HeaderName::from_static("datadog-meta-lang-interpreter");
const LANG_INTERPRETER_VENDOR_HEADER: HeaderName = HeaderName::from_static("datadog-meta-lang-interpreter-vendor");
const COMPUTED_TOP_LEVEL_HEADER: HeaderName = HeaderName::from_static("datadog-client-computed-top-level");
const DROPPED_P0_TRACES_HEADER: HeaderName = HeaderName::from_static("datadog-client-dropped-p0-traces");
const DROPPED_P0_SPANS_HEADER: HeaderName = HeaderName::from_static("datadog-client-dropped-p0-spans");
const TRACE_COUNT_HEADER: HeaderName = HeaderName::from_static("x-datadog-trace-count");
const SEND_REAL_HTTP_STATUS_HEADER: HeaderName = HeaderName::from_static("datadog-send-real-http-status");

/// Longest `Datadog-Meta-*` value kept, in bytes, as the trace-agent bounds them.
const MAX_META_VALUE_LEN: usize = 200;

const RATES_PAYLOAD_VERSION_HEADER: HeaderName = HeaderName::from_static("datadog-rates-payload-version");

/// Body sent to a client that already has the current rates.
const UNCHANGED_RATES_BODY: &[u8] = b"{}";

/// Bytes of an unread body that are read and discarded before a 413, as the trace-agent's HTTP server does
/// (`maxPostHandlerReadBytes` in Go's `net/http`).
///
/// A client that sends its whole request before it reads the answer then gets the answer, not a reset connection.
const DRAIN_BUDGET: u64 = 256 * 1024;

/// Settings of the native trace intake.
#[derive(Clone, Debug)]
pub struct TraceIntakeConfiguration {
    /// Largest request body accepted, in bytes (`apm_config.max_payload_size`).
    pub max_request_bytes: u64,

    /// Number of payloads decoded at once (`apm_config.decoders`, resolved).
    pub decoders: NonZeroUsize,

    /// Time a payload waits for a free decoder before it is rejected (`apm_config.decoder_timeout`).
    pub decoder_timeout: Duration,

    /// Time a request has to be read, from its arrival (`apm_config.receiver_timeout`, resolved).
    pub receiver_timeout: Duration,

    /// Bytes the string references of a v0.5 or v1.0 payload may resolve to, for each byte of the payload
    /// (`data_plane.experimental.apm.resolved_bytes_per_payload_byte`).
    ///
    /// A payload past the bound is refused with `400 Bad Request`. The trace-agent has no such bound.
    pub resolved_bytes_per_payload_byte: usize,

    /// Whether a payload rejected for want of a decoder gets `429 Too Many Requests` rather than `200 OK`
    /// (`apm_config.features` contains `429`).
    pub reject_with_too_many_requests: bool,

    /// How the receiver telemetry reports its `serve_traces_ms` histogram, as DogStatsD reports histograms
    /// (`histogram_aggregates`, `histogram_percentiles`, `histogram_copy_to_distribution`).
    pub histogram: HistogramConfiguration,

    /// Hostname attached to receiver telemetry metrics.
    pub default_hostname: MetaString,
    /// The sampling rates by service the trace sampler publishes, sent back to tracers.
    pub service_rates: ServiceRates,
}

/// An intake endpoint version, as the trace-agent's `Version`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EndpointVersion {
    /// `/v0.1/spans` and `/spans`.
    V01,
    /// `/v0.2/traces`.
    V02,
    /// `/v0.3/traces`.
    V03,
    /// `/v0.4/traces`.
    V04,
    /// `/v0.5/traces`.
    V05,
    /// `/v0.7/traces`.
    V07,
    /// `/v1.0/traces`.
    V10,
}

impl EndpointVersion {
    fn as_str(self) -> &'static str {
        match self {
            Self::V01 => "v0.1",
            Self::V02 => "v0.2",
            Self::V03 => "v0.3",
            Self::V04 => "v0.4",
            Self::V05 => "v0.5",
            Self::V07 => "v0.7",
            Self::V10 => "v1.0",
        }
    }

    /// Returns whether the endpoint rejects MessagePack bodies, as the trace-agent does below v0.3.
    fn rejects_msgpack(self) -> bool {
        matches!(self, Self::V01 | Self::V02)
    }

    /// Returns whether the endpoint answers `OK` rather than the rates, as the trace-agent does below v0.4.
    fn replies_ok(self) -> bool {
        matches!(self, Self::V01 | Self::V02 | Self::V03)
    }
}

/// Body of the `415 Unsupported Media Type` answer to a MessagePack body on an endpoint that doesn't take one, as the
/// trace-agent writes it.
const UNSUPPORTED_MSGPACK_MESSAGE: &str = "unsupported media type: \"application/msgpack\"";

/// Body of the `400 Bad Request` answer to a body that ends early, as the trace-agent writes it.
const UNEXPECTED_EOF_MESSAGE: &str = "unexpected-eof";

/// Body of the `400 Bad Request` answer to a MessagePack body that ends early, the trace-agent's message.
const MSGP_SHORT_BYTES_MESSAGE: &str = "msgp: too few bytes left to read object";

/// Handles trace intake requests, and hands their traces to the source.
#[derive(Clone)]
pub(super) struct TraceIntake {
    config: Arc<TraceIntakeConfiguration>,
    decoders: Arc<Semaphore>,
    traces: mpsc::Sender<Vec<Trace>>,
    telemetry: Arc<ReceiverTelemetry>,
}

impl TraceIntake {
    pub(super) fn new(config: TraceIntakeConfiguration, traces: mpsc::Sender<Vec<Trace>>) -> Self {
        Self {
            decoders: Arc::new(Semaphore::new(config.decoders.get())),
            telemetry: Arc::new(ReceiverTelemetry::new(
                config.histogram.clone(),
                config.default_hostname.clone(),
            )),
            config: Arc::new(config),
            traces,
        }
    }

    /// Returns the receiver telemetry the intake counts into.
    pub(super) fn telemetry(&self) -> Arc<ReceiverTelemetry> {
        Arc::clone(&self.telemetry)
    }

    /// Handles a trace payload sent to the endpoint of `version`.
    pub(super) async fn handle(
        &self, version: EndpointVersion, request: AxumRequest, container_tags: &ContainerTagsHasher,
    ) -> Response {
        // As in the trace-agent, the read timeout runs from the arrival of the request.
        let deadline = Instant::now() + self.config.receiver_timeout;
        let (parts, mut request_body) = request.into_parts();
        let headers = &parts.headers;

        let format = payload_format(headers);
        if version.rejects_msgpack() && format == PayloadFormat::MessagePack {
            debug!(
                version = version.as_str(),
                "Rejecting a MessagePack payload sent to an endpoint that does not accept MessagePack."
            );
            self.telemetry.record_format_error(version.as_str());
            return http_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, UNSUPPORTED_MSGPACK_MESSAGE);
        }
        if header_str(headers, &SEC_FETCH_SITE_HEADER) == Some("cross-site") {
            return http_error(StatusCode::FORBIDDEN, "cross-site request rejected");
        }
        let connection = parts.extensions.get::<ConnectInfo<ConnectionAddress>>();

        let permit = select! {
            biased;
            permit = self.decoders.clone().acquire_owned() => permit.expect("the decoder semaphore is never closed"),
            _ = sleep_until(deadline) => {
                debug!("Request timed out waiting for a decoder. Payload dropped.");
                self.telemetry.record(header_tags(version, headers, connection), |stats| stats.payload_timeout += 1);
                return StatusCode::TOO_MANY_REQUESTS.into_response();
            },
            _ = sleep(self.config.decoder_timeout) => {
                debug!("No decoder became free in time. Payload rejected.");
                let _ = read_body(headers, &mut request_body, self.config.max_request_bytes, deadline, false).await;
                let status = if is_header_true(header_str(headers, &SEND_REAL_HTTP_STATUS_HEADER))
                    || self.config.reject_with_too_many_requests
                {
                    StatusCode::TOO_MANY_REQUESTS
                } else {
                    StatusCode::OK
                };
                self.telemetry.record(header_tags(version, headers, connection), |stats| stats.payload_refused += 1);
                // The trace-agent writes the status before the rates, so the version header it sets after is dropped.
                return self.reply_ok(version, status, headers, false).0;
            },
        };

        // As `serve_traces_ms` in the trace-agent, the serve time runs from when a decoder is free.
        let start = Instant::now();
        let limit = self.config.max_request_bytes;
        let body = match read_body(headers, &mut request_body, limit, deadline, true).await {
            Ok(body) => body,
            Err(error) => {
                self.record_rejection(version, headers, connection, start, error.drop_reason());
                if error == BodyError::TooLarge {
                    // As in the trace-agent, the decoder is released before the body is drained.
                    drop(permit);
                    drain_body(headers, &mut request_body, limit, deadline).await;
                }
                return error.into_response();
            }
        };
        let body_len = body.len();

        let decoded = match (version, format) {
            (EndpointVersion::V10, _) => decode_v1_payload(&body, self.config.resolved_bytes_per_payload_byte),
            // As in the trace-agent, a v0.1 body is decoded as JSON whatever the media type.
            (EndpointVersion::V01, _) => decode_v01_json(&body),
            // As in the trace-agent, a v0.5 payload is decoded whatever the media type.
            (EndpointVersion::V05, _) => decode_v05_payload(&body, self.config.resolved_bytes_per_payload_byte),
            // As in the trace-agent, a v0.7 `TracerPayload` is decoded whatever the media type.
            (EndpointVersion::V07, _) => decode_v07_payload(&body),
            // `/v0.2/traces` never gets here with MessagePack: it is rejected above.
            (_, PayloadFormat::MessagePack) => decode_v04_payload(&body),
            (_, PayloadFormat::Json) => decode_v04_json(&body),
            (_, PayloadFormat::Unknown) => decode_v04_any(&body),
        };
        // The decoded traces own their data, so the body is released before they wait for the pipeline, as the
        // trace-agent releases its buffer before sending the payload on.
        drop(body);
        let decoded = match decoded {
            Ok(decoded) => decoded,
            Err(error) => {
                debug!(%error, ?version, "Cannot decode traces payload.");
                // Short MessagePack input and a JSON body that ends early are counted apart, and answered with their
                // own messages.
                let (reason, message) = match error {
                    DecodeError::ShortBytes { .. } => (DropReason::MsgpShortBytes, MSGP_SHORT_BYTES_MESSAGE.into()),
                    DecodeError::UnexpectedEof => (DropReason::UnexpectedEof, UNEXPECTED_EOF_MESSAGE.into()),
                    error => (DropReason::DecodingError, error.to_string()),
                };
                self.record_rejection(version, headers, connection, start, reason);
                return http_error(StatusCode::BAD_REQUEST, &message);
            }
        };
        let mut traces = decoded.traces;

        // A v0.x payload other than v0.7 has no tracer fields of its own: as in the trace-agent, they come from the
        // request headers, as sent. The receiver telemetry takes them from the headers for every version.
        if !matches!(version, EndpointVersion::V07 | EndpointVersion::V10) {
            let header = |name: &HeaderName| shared(header_str(headers, name).unwrap_or_default());
            let (lang, lang_version, tracer_version) = (
                header(&LANG_HEADER),
                header(&LANG_VERSION_HEADER),
                header(&TRACER_VERSION_HEADER),
            );
            for trace in &mut traces {
                trace.payload.language_name = lang.clone();
                trace.payload.language_version = lang_version.clone();
                trace.payload.tracer_version = tracer_version.clone();
            }
        }

        // A v1.0 payload's own container ID wins over the request's. A v0.x payload has none, so its container is
        // the request's, as in the trace-agent. A v0.7 payload's container is its own only: the trace-agent doesn't
        // look the request's up.
        let payload_container_id = traces.first().map(|trace| trace.payload.container_id.clone());
        let container = match payload_container_id {
            Some(container_id) if !container_id.is_empty() => {
                let tags = container_tags.container_tags(&container_id);
                Some((container_id, tags))
            }
            Some(_) if version == EndpointVersion::V07 => None,
            Some(_) => container_tags.container(headers, connection),
            None => None,
        };

        let mut receiver = receiver_metadata(version, headers, connection, traces.len());
        receiver.service = first_service(&traces);
        receiver.process_tags = resolve_process_tags(
            &decoded.payload_attributes,
            first_span(&traces),
            header_str(headers, &PROCESS_TAGS_HEADER),
        );
        receiver.sdk_otlp_export = resolve_sdk_otlp_export(&decoded.payload_attributes, first_span(&traces));
        receiver.payload_attributes = decoded.payload_attributes.into_iter().collect();

        let container_id = container.map(|(container_id, tags)| {
            receiver.container_tags = tags;
            container_id
        });

        // Every trace carries the payload's fields and receiver metadata, and the encoder writes them into each trace's
        // payload, so they are bounded once per trace, as the decoders bound the strings references resolve to.
        if let Some(first) = traces.first() {
            let per_trace = per_trace_string_bytes(&first.payload, container_id.as_ref(), &receiver);
            let limit = resolved_limit(body_len, self.config.resolved_bytes_per_payload_byte);
            if per_trace.saturating_mul(traces.len()) > limit {
                let error = DecodeError::TraceStringsTooLarge { limit };
                debug!(%error, "Cannot decode {version:?} traces payload.");
                self.record_rejection(version, headers, connection, start, DropReason::DecodingError);
                return http_error(StatusCode::BAD_REQUEST, &error.to_string());
            }
        }

        let receiver = Arc::new(receiver);
        let mut spans = 0;
        for trace in &mut traces {
            if let Some(container_id) = &container_id {
                trace.payload.container_id = container_id.clone();
            }
            trace.payload.receiver = Some(Arc::clone(&receiver));
            spans += trace.spans().len();
        }
        let trace_count = traces.len();

        if !traces.is_empty() && self.traces.send(traces).await.is_err() {
            debug!("APM source stopped. Payload dropped.");
        }

        // The trace-agent counts the dropped P0s the client reports separately from the per-chunk weight.
        let dropped_p0_traces = header_count(headers, &DROPPED_P0_TRACES_HEADER);
        let dropped_p0_spans = header_count(headers, &DROPPED_P0_SPANS_HEADER);
        let (response, response_bytes) = self.reply_ok(version, StatusCode::OK, headers, true);
        self.telemetry.record(ReceiverTags::from_receiver(&receiver), |stats| {
            stats.traces_received += trace_count as i64;
            stats.traces_bytes += body_len as i64;
            stats.spans_received += spans as i64;
            stats.payload_accepted += 1;
            // The client sets these counts, so they saturate rather than overflow.
            stats.client_dropped_p0_traces = stats
                .client_dropped_p0_traces
                .saturating_add(dropped_p0_traces.unwrap_or(0));
            stats.client_dropped_p0_spans = stats
                .client_dropped_p0_spans
                .saturating_add(dropped_p0_spans.unwrap_or(0));
            stats.rate_response_bytes(response_bytes);
            // Recorded once the traces are handed over, as the trace-agent's deferred timer is.
            stats.serve_time(start.elapsed(), true);
        });

        response
    }

    /// Answers a payload as the trace-agent does, with `OK` or the rates by version, and returns the body's length.
    fn reply_ok(
        &self, version: EndpointVersion, status: StatusCode, headers: &HeaderMap, send_version: bool,
    ) -> (Response, usize) {
        if version.replies_ok() {
            // As in the trace-agent, with the `Content-Type` its server sniffs from the body.
            const OK_BODY: &str = "OK\n";
            return ((status, OK_BODY).into_response(), OK_BODY.len());
        }
        self.rate_by_service(status, headers, send_version)
    }

    /// Answers with the sampling rates by service, as the trace-agent does, and returns the body's length.
    ///
    /// A client that sends the version of the rates it has gets the current version back, if `send_version`, and `{}`
    /// rather than the rates when it already has them.
    fn rate_by_service(&self, status: StatusCode, headers: &HeaderMap, send_version: bool) -> (Response, usize) {
        let rates = self.config.service_rates.load();
        let client_version = headers
            .get(&RATES_PAYLOAD_VERSION_HEADER)
            .map(HeaderValue::as_bytes)
            .unwrap_or_default();
        let mut response_headers = HeaderMap::with_capacity(2);
        response_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let body = if client_version.is_empty() {
            rates.body.clone()
        } else {
            if send_version {
                response_headers.insert(RATES_PAYLOAD_VERSION_HEADER, rates.version.clone());
            }
            if client_version == rates.version.as_bytes() {
                Bytes::from_static(UNCHANGED_RATES_BODY)
            } else {
                rates.body.clone()
            }
        };
        let len = body.len();
        ((status, response_headers, body).into_response(), len)
    }

    /// Counts a payload that couldn't be read or decoded, as the trace-agent does.
    fn record_rejection(
        &self, version: EndpointVersion, headers: &HeaderMap, connection: Option<&ConnectInfo<ConnectionAddress>>,
        start: Instant, reason: DropReason,
    ) {
        self.telemetry.record_error(version.as_str(), reason);
        // As in the trace-agent, a missing or unparseable `X-Datadog-Trace-Count` counts no trace.
        let dropped = header_count(headers, &TRACE_COUNT_HEADER).unwrap_or(0);
        self.telemetry
            .record(header_tags(version, headers, connection), |stats| {
                stats.drop_traces(reason, dropped);
                stats.serve_time(start.elapsed(), false);
            });
    }
}

/// Returns the receiver telemetry tags that come from the request alone, as the trace-agent tags them, with no service.
fn header_tags(
    version: EndpointVersion, headers: &HeaderMap, connection: Option<&ConnectInfo<ConnectionAddress>>,
) -> ReceiverTags {
    let meta = |name: &HeaderName| shared(truncate_utf8(header_str(headers, name).unwrap_or_default()));
    ReceiverTags {
        lang: meta(&LANG_HEADER),
        lang_version: meta(&LANG_VERSION_HEADER),
        lang_vendor: meta(&LANG_INTERPRETER_VENDOR_HEADER),
        interpreter: meta(&LANG_INTERPRETER_HEADER),
        tracer_version: meta(&TRACER_VERSION_HEADER),
        endpoint_version: MetaString::from_static(version.as_str()),
        connection_type: connection_type(connection),
        service: MetaString::empty(),
    }
}

/// Returns the service of the payload's first span, truncated as the trace-agent truncates it.
fn first_service(traces: &[Trace]) -> MetaString {
    let service = first_span(traces).map(|span| span.service()).unwrap_or_default();
    shared(truncate_utf8_str(service, MAX_SERVICE_LEN))
}

/// Returns the bytes of the strings every trace of a payload carries: its payload fields, with the container ID it
/// will be given, and its receiver metadata.
///
/// The fields are matched exhaustively so that a new one has to be accounted for here.
fn per_trace_string_bytes(
    payload: &PayloadFields, container_id: Option<&MetaString>, receiver: &ReceiverMetadata,
) -> usize {
    let PayloadFields {
        container_id: payload_container_id,
        language_name,
        language_version,
        tracer_version: payload_tracer_version,
        runtime_id,
        env,
        hostname,
        app_version,
        container_tags: payload_container_tags,
        receiver: _,
    } = payload;
    let ReceiverMetadata {
        client_dropped_p0s_weight: _,
        client_computed_stats: _,
        client_computed_top_level: _,
        uses_legacy_otlp_container_tags: _,
        container_tags,
        process_tags,
        sdk_otlp_export,
        lang,
        lang_version,
        tracer_version,
        service,
        interpreter,
        lang_vendor,
        endpoint_version,
        connection_type,
        payload_attributes,
    } = receiver;
    let strings = [
        container_id.unwrap_or(payload_container_id),
        language_name,
        language_version,
        payload_tracer_version,
        runtime_id,
        env,
        hostname,
        app_version,
        container_tags,
        process_tags,
        sdk_otlp_export,
        lang,
        lang_version,
        tracer_version,
        service,
        interpreter,
        lang_vendor,
        endpoint_version,
        connection_type,
    ];
    strings.iter().map(|s| s.len()).sum::<usize>()
        + payload_container_tags
            .as_deref()
            .map_or(0, |tags| tags.iter().map(|tag| tag.len()).sum::<usize>())
        + payload_attributes
            .iter()
            .map(|(key, value)| key.len() + attribute_string_bytes(value))
            .sum::<usize>()
}

/// Returns a header's value parsed as a signed 64-bit count, if it parses.
fn header_count(headers: &HeaderMap, name: &HeaderName) -> Option<i64> {
    // The trace-agent also accepts a negative count, which subtracts from the counts of the window. No client sends
    // one, so a negative count is ignored instead.
    header_str(headers, name)
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|count| *count >= 0)
}

/// Builds the receiver metadata that comes from the request alone.
fn receiver_metadata(
    version: EndpointVersion, headers: &HeaderMap, connection: Option<&ConnectInfo<ConnectionAddress>>,
    chunk_count: usize,
) -> ReceiverMetadata {
    let tags = header_tags(version, headers, connection);

    // Go divides by the payload's chunk count when it processes the payload, after dropping invalid chunks; dividing
    // by the decoded count spreads the weight over slightly more chunks when some are dropped.
    let dropped_p0s = header_count(headers, &DROPPED_P0_TRACES_HEADER).unwrap_or(0);
    let client_dropped_p0s_weight = if chunk_count == 0 {
        0.0
    } else {
        dropped_p0s as f64 / chunk_count as f64
    };

    ReceiverMetadata {
        client_dropped_p0s_weight,
        client_computed_stats: is_header_true(header_str(headers, &COMPUTED_STATS_HEADER)),
        client_computed_top_level: is_header_true(header_str(headers, &COMPUTED_TOP_LEVEL_HEADER)),
        lang: tags.lang,
        lang_version: tags.lang_version,
        tracer_version: tags.tracer_version,
        interpreter: tags.interpreter,
        lang_vendor: tags.lang_vendor,
        endpoint_version: tags.endpoint_version,
        connection_type: tags.connection_type,
        ..ReceiverMetadata::new()
    }
}

/// Returns the connection type the trace-agent reports for a connection.
fn connection_type(connection: Option<&ConnectInfo<ConnectionAddress>>) -> MetaString {
    MetaString::from_static(match connection {
        Some(ConnectInfo(ConnectionAddress::SocketLike(_))) => "tcp",
        Some(ConnectInfo(ConnectionAddress::ProcessLike(_))) => "uds",
        None => "unknown",
    })
}

/// Truncates a `Datadog-Meta-*` value to [`MAX_META_VALUE_LEN`] bytes, on a character boundary.
fn truncate_utf8(value: &str) -> &str {
    if value.len() <= MAX_META_VALUE_LEN {
        return value;
    }
    let mut end = MAX_META_VALUE_LEN;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

/// Why a request body couldn't be read.
#[derive(Debug, PartialEq, Eq)]
enum BodyError {
    /// The body is at least as large as the limit.
    TooLarge,
    /// The body ended before it was complete.
    UnexpectedEof,
    /// The receiver timeout elapsed.
    Timeout,
}

impl BodyError {
    fn drop_reason(&self) -> DropReason {
        match self {
            Self::TooLarge => DropReason::PayloadTooLarge,
            Self::UnexpectedEof => DropReason::UnexpectedEof,
            Self::Timeout => DropReason::Timeout,
        }
    }
}

impl IntoResponse for BodyError {
    fn into_response(self) -> Response {
        match self {
            Self::TooLarge => http_error(StatusCode::PAYLOAD_TOO_LARGE, "payload-too-large"),
            Self::UnexpectedEof => http_error(StatusCode::BAD_REQUEST, UNEXPECTED_EOF_MESSAGE),
            Self::Timeout => http_error(StatusCode::REQUEST_TIMEOUT, "timeout"),
        }
    }
}

/// Returns the `Content-Length` of a request.
///
/// As in the trace-agent, a `Content-Length` that doesn't parse is ignored, and the result is `None`.
fn content_length(headers: &HeaderMap) -> Option<u64> {
    header_str(headers, &CONTENT_LENGTH).and_then(|value| value.parse::<u64>().ok())
}

/// Reads a request body of fewer than `limit` bytes before `deadline`, keeping it only if `keep` is set.
///
/// As in the trace-agent, a body is too large once it reaches the limit, so a body of exactly `limit`
/// bytes is rejected too; a `Content-Length` over the limit is rejected before reading. A body that is too large is
/// left partly read.
async fn read_body(
    headers: &HeaderMap, body: &mut Body, limit: u64, deadline: Instant, keep: bool,
) -> Result<Bytes, BodyError> {
    let content_length = content_length(headers);
    if content_length.is_some_and(|length| length > limit) {
        return Err(BodyError::TooLarge);
    }

    let read = async {
        let mut buffer = BytesMut::with_capacity(if keep {
            content_length.unwrap_or(0).min(limit) as usize
        } else {
            0
        });
        let mut read = 0u64;
        loop {
            if read >= limit {
                return Err(BodyError::TooLarge);
            }
            match body.frame().await {
                None => return Ok(buffer.freeze()),
                Some(Err(_)) => return Err(BodyError::UnexpectedEof),
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        read += data.len() as u64;
                        if keep && read < limit {
                            buffer.extend_from_slice(&data);
                        }
                    }
                }
            }
        }
    };
    timeout_at(deadline, read).await.unwrap_or(Err(BodyError::Timeout))
}

/// Reads and discards the rest of a body that is over `limit`, so that the client can finish its upload and read the
/// 413.
///
/// The body isn't read at all in these cases:
///
/// - It is known to have at least [`DRAIN_BUDGET`] bytes left. As in Go, a chunked body is drained up to the budget,
///   but a body with a `Content-Length` only when it has fewer bytes left than the budget.
/// - The client waits for `100 Continue`, and the `Content-Length` is over `limit`. The client hasn't sent the body, and
///   reading it would make hyper send `100 Continue` for a body that is already rejected. Go doesn't read it either.
///
/// Stops at the budget, at the end of the body, at a read error, or at `deadline`. A body left unread makes the server
/// close the connection after the answer.
async fn drain_body(headers: &HeaderMap, body: &mut Body, limit: u64, deadline: Instant) {
    let awaits_continue = headers
        .get(EXPECT)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"100-continue"));
    if awaits_continue && content_length(headers).is_some_and(|length| length > limit) {
        return;
    }
    // Hyper reports the exact bytes left of a body with a `Content-Length`, and no upper bound for a chunked body.
    if body.size_hint().upper().is_some_and(|left| left >= DRAIN_BUDGET) {
        return;
    }
    let drain = async {
        let mut drained = 0u64;
        while let Some(Ok(frame)) = body.frame().await {
            if let Ok(data) = frame.into_data() {
                drained += data.len() as u64;
                if drained > DRAIN_BUDGET {
                    return;
                }
            }
        }
    };
    let _ = timeout_at(deadline, drain).await;
}

/// Answers with an error, as the trace-agent does.
fn http_error(status: StatusCode, message: &str) -> Response {
    (
        status,
        [
            (CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8")),
            (X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
        ],
        format!("{message}\n"),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::convert::Infallible;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};

    use futures::stream;
    use http::Request;
    use http_body::{Frame, SizeHint};
    use rmp::encode;
    use saluki_core::data_model::event::metric::MetricValues;
    use saluki_core::data_model::event::trace::{AttributeValue, AttributeValueExt as _};
    use saluki_core::data_model::origin::OriginTagCardinality;
    use saluki_core::data_model::origin::RawOrigin;
    use saluki_core::data_model::tags::{SharedTagSet, Tag, TagSet};
    use saluki_env::workload::origin::ResolvedOrigin;
    use saluki_env::workload::{EntityId, WorkloadProvider};
    use saluki_io::net::ProcessCredentials;
    use tokio::sync::Notify;

    use super::*;
    use crate::common::traces::rates::RateByService;

    const LIMIT: u64 = 4096;

    fn config() -> TraceIntakeConfiguration {
        TraceIntakeConfiguration {
            max_request_bytes: LIMIT,
            decoders: NonZeroUsize::MIN,
            decoder_timeout: Duration::from_millis(50),
            receiver_timeout: Duration::from_secs(5),
            reject_with_too_many_requests: false,
            resolved_bytes_per_payload_byte: 512,
            histogram: HistogramConfiguration::default(),
            default_hostname: MetaString::empty(),
            service_rates: ServiceRates::default(),
        }
    }

    fn intake(config: TraceIntakeConfiguration) -> (TraceIntake, mpsc::Receiver<Vec<Trace>>) {
        let (tx, rx) = mpsc::channel(8);
        (TraceIntake::new(config, tx), rx)
    }

    /// Builds a v1.0 tracer payload with `chunks` chunks of one span each, and the container ID, if any.
    ///
    /// The first span sends its strings as literals, and the other spans reference them, since a v1.0 payload sends
    /// each string once.
    fn v1_payload(container_id: Option<&str>, chunks: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        encode::write_map_len(&mut buf, if container_id.is_some() { 2 } else { 1 }).unwrap();
        if let Some(container_id) = container_id {
            encode::write_uint(&mut buf, 2).unwrap();
            encode::write_str(&mut buf, container_id).unwrap();
        }
        let first_index = if container_id.is_some() { 2 } else { 1 };
        let string = |buf: &mut Vec<u8>, chunk: u32, offset: u64, value: &str| {
            if chunk == 0 {
                encode::write_str(buf, value).unwrap();
            } else {
                encode::write_uint(buf, first_index + offset).unwrap();
            }
        };
        encode::write_uint(&mut buf, 11).unwrap();
        encode::write_array_len(&mut buf, chunks).unwrap();
        for chunk in 0..chunks {
            // Trace chunk: one span (field 4) with a service (field 1), attributes (field 9), a start (field 5) and a
            // span ID (field 4).
            encode::write_map_len(&mut buf, 1).unwrap();
            encode::write_uint(&mut buf, 4).unwrap();
            encode::write_array_len(&mut buf, 1).unwrap();
            encode::write_map_len(&mut buf, 4).unwrap();
            encode::write_uint(&mut buf, 1).unwrap();
            string(&mut buf, chunk, 0, "checkout-service");
            encode::write_uint(&mut buf, 9).unwrap();
            encode::write_array_len(&mut buf, 3).unwrap();
            string(&mut buf, chunk, 1, "_dd.tags.process");
            encode::write_uint(&mut buf, 1).unwrap(); // AnyValue string
            string(&mut buf, chunk, 2, "entrypoint.name:app");
            encode::write_uint(&mut buf, 5).unwrap();
            encode::write_u64(&mut buf, 1_700_000_000_000_000_000).unwrap();
            encode::write_uint(&mut buf, 4).unwrap();
            encode::write_u64(&mut buf, u64::from(chunk) + 1).unwrap();
        }
        buf
    }

    fn request(headers: &[(&str, &str)], body: Body) -> AxumRequest {
        let mut builder = Request::builder().method("PUT").uri("/v1.0/traces");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(body).unwrap()
    }

    fn sized_request(headers: &[(&str, &str)], body: Vec<u8>) -> AxumRequest {
        let length = body.len().to_string();
        let mut headers = headers.to_vec();
        headers.push(("Content-Length", &length));
        request(&headers, Body::from(body))
    }

    /// A body sent in chunks, with no `Content-Length`, as a chunked transfer encoding does.
    fn streamed(chunks: Vec<Result<Bytes, std::io::Error>>) -> Body {
        Body::from_stream(stream::iter(chunks))
    }

    /// A request body that counts the chunks read from it.
    ///
    /// A sized body reports the bytes it has left as hyper does for a body with a `Content-Length`. A body that
    /// stalls never ends: once its chunks are read, it signals `stalled` and waits for more.
    struct CountedBody {
        chunks: VecDeque<Bytes>,
        sized: bool,
        stalled: Option<Arc<Notify>>,
        read: Arc<AtomicUsize>,
    }

    impl CountedBody {
        /// Returns a body of `count` chunks of `len` bytes, and the count of chunks read from it.
        fn finite(count: usize, len: usize, sized: bool) -> (Body, Arc<AtomicUsize>) {
            let (body, read) = Self::build(count, len, sized, None);
            (Body::new(body), read)
        }

        /// Returns a chunked body of `count` chunks of `len` bytes that never ends, the count of chunks read from it,
        /// and the signal it sends once a read finds no chunk left.
        fn stalling(count: usize, len: usize) -> (Body, Arc<AtomicUsize>, Arc<Notify>) {
            let stalled = Arc::new(Notify::new());
            let (body, read) = Self::build(count, len, false, Some(Arc::clone(&stalled)));
            (Body::new(body), read, stalled)
        }

        fn build(count: usize, len: usize, sized: bool, stalled: Option<Arc<Notify>>) -> (Self, Arc<AtomicUsize>) {
            let read = Arc::new(AtomicUsize::new(0));
            let body = Self {
                chunks: (0..count).map(|_| Bytes::from(vec![0u8; len])).collect(),
                sized,
                stalled,
                read: Arc::clone(&read),
            };
            (body, read)
        }
    }

    impl http_body::Body for CountedBody {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            match self.chunks.pop_front() {
                Some(chunk) => {
                    self.read.fetch_add(1, Ordering::SeqCst);
                    Poll::Ready(Some(Ok(Frame::data(chunk))))
                }
                None => match &self.stalled {
                    Some(stalled) => {
                        stalled.notify_one();
                        Poll::Pending
                    }
                    None => Poll::Ready(None),
                },
            }
        }

        fn size_hint(&self) -> SizeHint {
            if self.sized {
                SizeHint::with_exact(self.chunks.iter().map(|chunk| chunk.len() as u64).sum())
            } else {
                SizeHint::default()
            }
        }
    }

    async fn send(intake: &TraceIntake, request: AxumRequest) -> (StatusCode, HeaderMap, String) {
        send_to(intake, EndpointVersion::V10, request).await
    }

    async fn send_to(
        intake: &TraceIntake, version: EndpointVersion, request: AxumRequest,
    ) -> (StatusCode, HeaderMap, String) {
        let response = intake.handle(version, request, &ContainerTagsHasher::default()).await;
        let (parts, body) = response.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        (parts.status, parts.headers, String::from_utf8(body.to_vec()).unwrap())
    }

    /// Builds a v0.4 payload of `chunks` chunks of one root span each, from service `web` in env `prod`.
    fn v04_payload(chunks: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        encode::write_array_len(&mut buf, chunks).unwrap();
        for chunk in 0..chunks {
            encode::write_array_len(&mut buf, 1).unwrap();
            encode::write_map_len(&mut buf, 5).unwrap();
            encode::write_str(&mut buf, "service").unwrap();
            encode::write_str(&mut buf, "web").unwrap();
            encode::write_str(&mut buf, "name").unwrap();
            encode::write_str(&mut buf, "http.request").unwrap();
            encode::write_str(&mut buf, "trace_id").unwrap();
            encode::write_uint(&mut buf, u64::from(chunk) + 1).unwrap();
            encode::write_str(&mut buf, "span_id").unwrap();
            encode::write_uint(&mut buf, 1).unwrap();
            encode::write_str(&mut buf, "meta").unwrap();
            encode::write_map_len(&mut buf, 1).unwrap();
            encode::write_str(&mut buf, "env").unwrap();
            encode::write_str(&mut buf, "prod").unwrap();
        }
        buf
    }

    /// Builds a v0.5 payload of `chunks` chunks of one root span each, from service `web` in env `prod`.
    fn v05_payload(chunks: u32) -> Vec<u8> {
        v05_payload_in_env("prod", chunks)
    }

    /// Builds a v0.5 payload of `chunks` chunks of one root span each, from service `web` in env `env`.
    fn v05_payload_in_env(env: &str, chunks: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        encode::write_array_len(&mut buf, 2).unwrap();
        encode::write_array_len(&mut buf, 5).unwrap();
        for string in ["", "web", "http.request", "env", env] {
            encode::write_str(&mut buf, string).unwrap();
        }
        encode::write_array_len(&mut buf, chunks).unwrap();
        for chunk in 0..chunks {
            encode::write_array_len(&mut buf, 1).unwrap();
            encode::write_array_len(&mut buf, 12).unwrap();
            // Service, name, resource, then the trace, span and parent IDs, start, duration and error.
            for value in [1, 2, 2, u64::from(chunk) + 1, 1, 0, 0, 0, 0] {
                encode::write_uint(&mut buf, value).unwrap();
            }
            encode::write_map_len(&mut buf, 1).unwrap();
            encode::write_uint(&mut buf, 3).unwrap();
            encode::write_uint(&mut buf, 4).unwrap();
            encode::write_map_len(&mut buf, 0).unwrap();
            encode::write_uint(&mut buf, 0).unwrap();
        }
        buf
    }

    const MSGPACK: (&str, &str) = ("Content-Type", "application/msgpack");

    // As in the trace-agent, a v0.5 body is decoded whatever its media type, and answered with the rates.
    #[tokio::test]
    async fn a_v05_payload_is_decoded_whatever_its_media_type() {
        for content_type in [
            Some("application/msgpack"),
            Some("application/json"),
            Some("text/plain"),
            None,
        ] {
            let (intake, mut traces) = intake(config());
            let mut headers = vec![
                ("Datadog-Meta-Lang", "python"),
                ("Datadog-Meta-Lang-Version", "3.12"),
                ("Datadog-Meta-Tracer-Version", "2.0.0"),
            ];
            headers.extend(content_type.map(|value| ("Content-Type", value)));
            let (status, _, body) =
                send_to(&intake, EndpointVersion::V05, sized_request(&headers, v05_payload(2))).await;
            assert_eq!(status, StatusCode::OK, "{content_type:?}");
            assert_eq!(body, "{\"rate_by_service\":{}}\n", "{content_type:?}");

            let traces = traces.try_recv().unwrap();
            assert_eq!(traces.len(), 2);
            for (index, trace) in traces.iter().enumerate() {
                assert_eq!(trace.trace_id_low, index as u64 + 1);
                assert_eq!(trace.spans()[0].service(), "web");
                assert_eq!(trace.payload.language_name, "python");
                assert_eq!(trace.payload.language_version, "3.12");
                assert_eq!(trace.payload.tracer_version, "2.0.0");
                assert_eq!(trace.payload.env, "prod");
            }
            let receiver = traces[0].payload.receiver();
            assert_eq!(receiver.endpoint_version, "v0.5");
            assert_eq!(receiver.service, "web");
        }

        // A JSON body isn't a v0.5 payload.
        let (intake, _traces) = intake(config());
        let headers = [("Content-Type", "application/json")];
        let (status, _, _) = send_to(&intake, EndpointVersion::V05, sized_request(&headers, b"[[]]".to_vec())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// A test trace, as Go's `json.Marshal` writes it.
    const GO_TEST_TRACES_JSON: &str = r#"[[{"service":"fennel_IS amazing!","name":"something &&<@# that should be a metric!","resource":"NOT touched because it is going to be hashed","trace_id":42,"span_id":52,"parent_id":42,"start":9223372036854775807,"duration":9223372036854775807,"error":0,"meta":{"http.host":"192.168.0.1"},"metrics":{"http.monitor":41.99},"type":"web","span_links":[{"trace_id":42,"trace_id_high":32,"span_id":52,"attributes":{"a1":"v1","a2":"v2"},"tracestate":"dd=s:2;o:rum,congo=baz123","flags":2147483649}]}]]"#;

    #[tokio::test]
    async fn json_payloads_are_decoded_on_every_v0_endpoint() {
        for version in [EndpointVersion::V02, EndpointVersion::V03, EndpointVersion::V04] {
            for content_type in [None, Some(""), Some("application/json"), Some("text/json")] {
                let (intake, mut traces) = intake(config());
                let headers: Vec<_> = content_type.map(|value| ("Content-Type", value)).into_iter().collect();
                let request = sized_request(&headers, GO_TEST_TRACES_JSON.as_bytes().to_vec());
                let (status, _, _) = send_to(&intake, version, request).await;
                assert_eq!(status, StatusCode::OK, "{version:?} {content_type:?}");

                let traces = traces.try_recv().unwrap();
                assert_eq!(traces.len(), 1);
                let trace = &traces[0];
                assert_eq!((trace.trace_id_high, trace.trace_id_low), (0, 42));
                let span = &trace.spans()[0];
                assert_eq!(span.span_id(), 52);
                assert_eq!(span.service(), "fennel_IS amazing!");
                assert_eq!(span.name(), "something &&<@# that should be a metric!");
                assert_eq!(span.resource(), "NOT touched because it is going to be hashed");
                assert_eq!(
                    span.attributes
                        .get("http.host")
                        .and_then(|value| value.as_string())
                        .map(|value| value.as_ref()),
                    Some("192.168.0.1")
                );
                assert_eq!(
                    span.attributes.get("http.monitor").and_then(|value| value.as_float()),
                    Some(41.99)
                );
            }
        }
    }

    #[tokio::test]
    async fn a_body_of_another_media_type_is_decoded_as_json_or_else_as_msgpack() {
        let (intake, mut traces) = intake(config());
        let headers = [("Content-Type", "text/plain"), ("X-Datadog-Trace-Count", "1")];

        let (status, _, _) = send_to(
            &intake,
            EndpointVersion::V04,
            sized_request(&headers, GO_TEST_TRACES_JSON.as_bytes().to_vec()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(traces.try_recv().unwrap().len(), 1);

        // The MessagePack decoder gets the whole body. The trace-agent gives it only what its JSON decoder left.
        let (status, _, _) = send_to(&intake, EndpointVersion::V04, sized_request(&headers, v04_payload(1))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(traces.try_recv().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_msgpack_content_type_with_parameters_is_msgpack() {
        let (intake, mut traces) = intake(config());
        let headers = [("Content-Type", "Application/MsgPack; charset=utf-8")];
        let (status, _, _) = send_to(&intake, EndpointVersion::V04, sized_request(&headers, v04_payload(1))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(traces.try_recv().unwrap().len(), 1);

        let (status, _, _) = send_to(&intake, EndpointVersion::V02, sized_request(&headers, v04_payload(1))).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    // A body the JSON decoder can't decode, and one that ends early (`io.ErrUnexpectedEOF`).
    #[tokio::test]
    async fn json_decoding_errors_are_classified_as_http_decoding_error_does() {
        let cases: [(&[u8], &str, &str, &str); 4] = [
            (b"} invalid json", "error:decoding-error", "reason:decoding_error", ""),
            (
                br#"[[{"span_id":"52"}]]"#,
                "error:decoding-error",
                "reason:decoding_error",
                "",
            ),
            (
                br#"[[{"service":"a""#,
                "error:unexpected-eof",
                "reason:unexpected_eof",
                "unexpected-eof\n",
            ),
            (b"", "error:unexpected-eof", "reason:unexpected_eof", "unexpected-eof\n"),
        ];
        for (body, error_tag, reason_tag, message) in cases {
            let (intake, _traces) = intake(config());
            let headers = [("Content-Type", "application/json"), ("X-Datadog-Trace-Count", "10")];
            let (status, _, response) =
                send_to(&intake, EndpointVersion::V04, sized_request(&headers, body.to_vec())).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
            if !message.is_empty() {
                assert_eq!(response, message);
            }
            let counters = counters(&intake);
            let (tags, errors) = counter(&counters, "datadog.trace_agent.receiver.error");
            assert_eq!(tags, ["handler:traces", "v:v0.4", error_tag], "{body:?}");
            assert_eq!(errors, 1.0);
            let (tags, dropped) = counter(&counters, "datadog.trace_agent.normalizer.traces_dropped");
            assert_eq!(tags.last().map(String::as_str), Some(reason_tag), "{body:?}");
            assert_eq!(dropped, 10.0);
        }
    }

    #[tokio::test]
    async fn a_msgpack_payload_on_v02_is_an_unsupported_media_type() {
        let (intake, mut traces) = intake(config());

        // As in the trace-agent, the media type is checked before the cross-site header.
        let headers = [MSGPACK, ("Sec-Fetch-Site", "cross-site")];
        let (status, response_headers, body) =
            send_to(&intake, EndpointVersion::V02, sized_request(&headers, v04_payload(1))).await;

        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(response_headers[CONTENT_TYPE], "text/plain; charset=utf-8");
        assert_eq!(response_headers[X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(body, "unsupported media type: \"application/msgpack\"\n");
        assert!(traces.try_recv().is_err());
        let counters = counters(&intake);
        let (tags, errors) = counter(&counters, "datadog.trace_agent.receiver.error");
        assert_eq!(tags, ["error:format-error", "version:v0.2"]);
        assert_eq!(errors, 1.0);
    }

    // `/v0.1/spans` and `/spans` are both `v01`.
    #[tokio::test]
    async fn a_msgpack_payload_on_v01_is_an_unsupported_media_type() {
        let (intake, mut traces) = intake(config());

        let (status, response_headers, body) =
            send_to(&intake, EndpointVersion::V01, sized_request(&[MSGPACK], v04_payload(1))).await;

        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(response_headers[CONTENT_TYPE], "text/plain; charset=utf-8");
        assert_eq!(body, "unsupported media type: \"application/msgpack\"\n");
        assert!(traces.try_recv().is_err());
        let counters = counters(&intake);
        let (tags, errors) = counter(&counters, "datadog.trace_agent.receiver.error");
        assert_eq!(tags, ["error:format-error", "version:v0.1"]);
        assert_eq!(errors, 1.0);
    }

    #[tokio::test]
    async fn v01_spans_are_grouped_into_traces_and_answered_ok() {
        let (intake, mut traces, _) = intake_with_rates(config());
        // Any media type but MessagePack is JSON, and the rates version a client sends gets nothing back.
        let headers = [
            ("Content-Type", "text/plain"),
            ("Datadog-Rates-Payload-Version", "stale"),
        ];
        let body = br#"[{"trace_id":1,"span_id":1},{"trace_id":2,"span_id":2},null,{"trace_id":1,"span_id":3}]"#;

        let (status, response_headers, response) =
            send_to(&intake, EndpointVersion::V01, sized_request(&headers, body.to_vec())).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(response_headers[CONTENT_TYPE], "text/plain; charset=utf-8");
        assert!(!response_headers.contains_key(&RATES_PAYLOAD_VERSION_HEADER));
        assert_eq!(response, "OK\n");
        let traces = traces.try_recv().unwrap();
        let span_ids: Vec<Vec<u64>> = traces
            .iter()
            .map(|trace| trace.spans().iter().map(|span| span.span_id()).collect())
            .collect();
        assert_eq!(span_ids, [vec![1, 3], vec![2]]);
        let accepted = counters(&intake);
        let (tags, received) = counter(&accepted, "datadog.trace_agent.receiver.traces_received");
        assert!(tags.iter().any(|tag| tag == "endpoint_version:v0.1"), "{tags:?}");
        assert_eq!(received, 2.0);

        // A MessagePack body under another media type isn't decoded as MessagePack, as it would be on v0.4.
        let (status, _, _) = send_to(&intake, EndpointVersion::V01, sized_request(&headers, v04_payload(1))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let rejected = counters(&intake);
        let (tags, _) = counter(&rejected, "datadog.trace_agent.receiver.error");
        assert_eq!(tags, ["handler:traces", "v:v0.1", "error:decoding-error"]);
    }

    #[tokio::test]
    async fn v03_answers_ok_and_v04_the_rates() {
        let (intake, mut traces, version) = intake_with_rates(config());
        let headers = [MSGPACK, ("Datadog-Rates-Payload-Version", "stale")];

        let (status, response_headers, body) =
            send_to(&intake, EndpointVersion::V03, sized_request(&headers, v04_payload(1))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response_headers[CONTENT_TYPE], "text/plain; charset=utf-8");
        assert!(!response_headers.contains_key(&RATES_PAYLOAD_VERSION_HEADER));
        assert_eq!(body, "OK\n");
        assert_eq!(traces.try_recv().unwrap().len(), 1);

        let (status, response_headers, body) =
            send_to(&intake, EndpointVersion::V04, sized_request(&headers, v04_payload(1))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response_headers[CONTENT_TYPE], "application/json");
        assert_eq!(response_headers[&RATES_PAYLOAD_VERSION_HEADER], version.as_str());
        assert_eq!(body, PUBLISHED_RATES_BODY);
        assert_eq!(traces.try_recv().unwrap().len(), 1);

        // The `OK` reply is sized too.
        let events = intake.telemetry.take_window_events();
        let endpoints: Vec<_> = events
            .iter()
            .filter_map(|event| event.try_as_metric())
            .filter(|metric| metric.context().name() == "datadog.trace_agent.receiver.rate_response_bytes.max")
            .map(|metric| {
                let endpoint = metric
                    .context()
                    .tags()
                    .into_iter()
                    .find_map(|tag| tag.strip_prefix("endpoint:").map(String::from));
                assert!(metric.values().all_timestamped(), "missing timestamp on {metric:?}");
                let MetricValues::Gauge(points) = metric.values() else {
                    panic!("max is not a gauge: {metric:?}");
                };
                let value: f64 = points.into_iter().map(|(_, value)| value).sum();
                (endpoint.unwrap(), value)
            })
            .collect();
        assert_eq!(endpoints.len(), 2);
        assert!(endpoints.contains(&("traces_v0.3".to_string(), 3.0)));
        assert!(endpoints.contains(&("traces_v0.4".to_string(), PUBLISHED_RATES_BODY.len() as f64)));
    }

    #[tokio::test]
    async fn a_refused_v03_payload_gets_ok() {
        let (intake, _traces) = intake(config());
        let _busy = intake.decoders.clone().acquire_owned().await.unwrap();

        let (status, response_headers, body) =
            send_to(&intake, EndpointVersion::V03, sized_request(&[MSGPACK], v04_payload(1))).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(response_headers[CONTENT_TYPE], "text/plain; charset=utf-8");
        assert_eq!(body, "OK\n");
    }

    #[tokio::test]
    async fn a_v04_payload_takes_its_tracer_fields_and_container_from_the_headers() {
        let container_tags = ContainerTagsHasher::new(Some(Arc::new(TaggingProvider)));
        let (intake, mut traces) = intake(config());
        let long_lang = "l".repeat(MAX_META_VALUE_LEN + 1);
        let headers = [
            MSGPACK,
            ("Datadog-Meta-Lang", long_lang.as_str()),
            ("Datadog-Meta-Lang-Version", "3.12"),
            ("Datadog-Meta-Tracer-Version", "2.0.0"),
            ("Datadog-Container-ID", "from-header"),
        ];

        let request = sized_request(&headers, v04_payload(2));
        let response = intake.handle(EndpointVersion::V04, request, &container_tags).await;
        assert_eq!(response.status(), StatusCode::OK);

        let traces = traces.try_recv().unwrap();
        assert_eq!(traces.len(), 2);
        for trace in &traces {
            // Set as sent, where the telemetry tags are truncated.
            assert_eq!(trace.payload.language_name, long_lang.as_str());
            assert_eq!(trace.payload.language_version, "3.12");
            assert_eq!(trace.payload.tracer_version, "2.0.0");
            assert_eq!(trace.payload.container_id, "from-header");
            // Promoted from the spans by the decoder.
            assert_eq!(trace.payload.env, "prod");
        }
        let receiver = traces[0].payload.receiver();
        assert_eq!(receiver.endpoint_version, "v0.4");
        assert_eq!(receiver.lang.len(), MAX_META_VALUE_LEN);
        assert_eq!(receiver.service, "web");
        assert!(receiver.container_tags.contains("container_id:from-header"));
    }

    /// Builds a v0.7 payload of `chunks` chunks of one root span each, from service `web`, written by a `go` tracer in
    /// env `prod`, with the container ID, if any, and process tags.
    fn v07_payload(container_id: Option<&str>, chunks: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        encode::write_map_len(&mut buf, if container_id.is_some() { 6 } else { 5 }).unwrap();
        if let Some(container_id) = container_id {
            encode::write_str(&mut buf, "container_id").unwrap();
            encode::write_str(&mut buf, container_id).unwrap();
        }
        for (key, value) in [
            ("language_name", "go"),
            ("language_version", "1.22"),
            ("tracer_version", "1.60.0"),
        ] {
            encode::write_str(&mut buf, key).unwrap();
            encode::write_str(&mut buf, value).unwrap();
        }
        encode::write_str(&mut buf, "tags").unwrap();
        encode::write_map_len(&mut buf, 1).unwrap();
        encode::write_str(&mut buf, "_dd.tags.process").unwrap();
        encode::write_str(&mut buf, "entrypoint.name:app").unwrap();
        encode::write_str(&mut buf, "chunks").unwrap();
        encode::write_array_len(&mut buf, chunks).unwrap();
        for chunk in 0..chunks {
            encode::write_map_len(&mut buf, 1).unwrap();
            encode::write_str(&mut buf, "spans").unwrap();
            encode::write_array_len(&mut buf, 1).unwrap();
            encode::write_map_len(&mut buf, 4).unwrap();
            encode::write_str(&mut buf, "service").unwrap();
            encode::write_str(&mut buf, "web").unwrap();
            encode::write_str(&mut buf, "trace_id").unwrap();
            encode::write_uint(&mut buf, u64::from(chunk) + 1).unwrap();
            encode::write_str(&mut buf, "span_id").unwrap();
            encode::write_uint(&mut buf, 1).unwrap();
            encode::write_str(&mut buf, "meta").unwrap();
            encode::write_map_len(&mut buf, 1).unwrap();
            encode::write_str(&mut buf, "env").unwrap();
            encode::write_str(&mut buf, "prod").unwrap();
        }
        buf
    }

    // As in the trace-agent, a v0.7 payload is decoded whatever its media type, keeps its own tracer fields and
    // container ID, doesn't look up the request's container, and is answered with the rates.
    #[tokio::test]
    async fn a_v07_payload_is_decoded_whatever_its_media_type_and_keeps_its_own_fields() {
        let container_tags = ContainerTagsHasher::new(Some(Arc::new(TaggingProvider)));
        for (content_type, container_id) in [
            (Some("application/msgpack"), Some("from-body")),
            (Some("application/json"), None),
            (Some("text/plain"), Some("from-body")),
            (None, None),
        ] {
            let (intake, mut traces) = intake(config());
            let mut headers = vec![
                ("Datadog-Meta-Lang", "python"),
                ("Datadog-Meta-Lang-Version", "3.12"),
                ("Datadog-Meta-Tracer-Version", "2.0.0"),
                ("Datadog-Container-ID", "from-header"),
            ];
            headers.extend(content_type.map(|value| ("Content-Type", value)));
            let request = sized_request(&headers, v07_payload(container_id, 2));
            let response = intake.handle(EndpointVersion::V07, request, &container_tags).await;
            let (parts, body) = response.into_parts();
            let body = body.collect().await.unwrap().to_bytes();
            assert_eq!(parts.status, StatusCode::OK, "{content_type:?}");
            assert_eq!(body, "{\"rate_by_service\":{}}\n", "{content_type:?}");

            let traces = traces.try_recv().unwrap();
            assert_eq!(traces.len(), 2);
            for (index, trace) in traces.iter().enumerate() {
                assert_eq!(trace.trace_id_low, index as u64 + 1);
                assert_eq!(trace.payload.language_name, "go");
                assert_eq!(trace.payload.language_version, "1.22");
                assert_eq!(trace.payload.tracer_version, "1.60.0");
                assert_eq!(trace.payload.container_id, container_id.unwrap_or_default());
                assert_eq!(trace.payload.env, "prod");
                assert_eq!(
                    trace.spans()[0].attributes.get("_dd.convertedv1"),
                    Some(&AttributeValue::String(MetaString::from_static("v07-pb")))
                );
            }
            // The receiver telemetry still takes the tracer fields from the headers.
            let receiver = traces[0].payload.receiver();
            assert_eq!(receiver.endpoint_version, "v0.7");
            assert_eq!(
                (receiver.lang.as_ref(), receiver.lang_version.as_ref()),
                ("python", "3.12")
            );
            assert_eq!(receiver.tracer_version, "2.0.0");
            assert_eq!(receiver.service, "web");
            assert_eq!(receiver.process_tags, "entrypoint.name:app");
            match container_id {
                Some(container_id) => {
                    assert!(receiver
                        .container_tags
                        .contains(&format!("container_id:{container_id}")))
                }
                None => assert_eq!(receiver.container_tags, ""),
            }
        }

        // A JSON body isn't a v0.7 payload.
        let (intake, _traces) = intake(config());
        let headers = [("Content-Type", "application/json")];
        let (status, _, _) = send_to(&intake, EndpointVersion::V07, sized_request(&headers, b"{}".to_vec())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_payload_that_ends_early_is_counted_as_msgp_short_bytes() {
        for (version, payload) in [
            (EndpointVersion::V04, v04_payload(2)),
            (EndpointVersion::V05, v05_payload(2)),
            (EndpointVersion::V07, v07_payload(None, 2)),
            (EndpointVersion::V10, v1_payload(None, 2)),
        ] {
            let (intake, _traces) = intake(config());
            let truncated = payload[..payload.len() - 3].to_vec();
            let headers = [MSGPACK, ("X-Datadog-Trace-Count", "2")];

            let (status, _, body) = send_to(&intake, version, sized_request(&headers, truncated)).await;

            assert_eq!(status, StatusCode::BAD_REQUEST, "{version:?}");
            assert_eq!(body, "msgp: too few bytes left to read object\n", "{version:?}");
            let counters = counters(&intake);
            let (tags, errors) = counter(&counters, "datadog.trace_agent.receiver.error");
            let version_tag = format!("v:{}", version.as_str());
            assert_eq!(tags, ["handler:traces", version_tag.as_str(), "error:decoding-error"]);
            assert_eq!(errors, 1.0);
            let (tags, dropped) = counter(&counters, "datadog.trace_agent.normalizer.traces_dropped");
            assert_eq!(tags.last().unwrap(), "reason:msgp_short_bytes", "{version:?}");
            assert_eq!(dropped, 2.0);
        }
    }

    #[tokio::test]
    async fn a_payload_whose_strings_resolve_to_too_many_bytes_is_a_decoding_error() {
        // One 64 KiB string sent once and carried by 2,000 traces resolves to more than 512 times the payload's size.
        let large = "x".repeat(64 << 10);
        // The v0.5 and v1.0 decoders refuse their string references themselves. v0.7 has no string references, but its
        // payload's own fields are carried by every trace, so the intake refuses it.
        const REFERENCES: &str = "string references resolve to more than";
        const CARRIED: &str = "the strings every trace carries exceed";
        for (version, payload, expected) in [
            (EndpointVersion::V05, v05_payload_in_env(&large, 2000), REFERENCES),
            (EndpointVersion::V07, v07_payload(Some(&large), 2000), CARRIED),
            (EndpointVersion::V10, v1_payload(Some(&large), 2000), REFERENCES),
        ] {
            let (intake, mut traces) = intake(TraceIntakeConfiguration {
                max_request_bytes: 1 << 20,
                ..config()
            });
            let headers = [MSGPACK, ("X-Datadog-Trace-Count", "2000")];

            let (status, _, body) = send_to(&intake, version, sized_request(&headers, payload)).await;

            assert_eq!(status, StatusCode::BAD_REQUEST, "{version:?}");
            assert!(body.starts_with(expected), "{version:?} {body}");
            assert!(traces.try_recv().is_err(), "{version:?}");
            let counters = counters(&intake);
            let (tags, errors) = counter(&counters, "datadog.trace_agent.receiver.error");
            let version_tag = format!("v:{}", version.as_str());
            assert_eq!(tags, ["handler:traces", version_tag.as_str(), "error:decoding-error"]);
            assert_eq!(errors, 1.0);
            let (tags, dropped) = counter(&counters, "datadog.trace_agent.normalizer.traces_dropped");
            assert_eq!(tags.last().unwrap(), "reason:decoding_error", "{version:?}");
            assert_eq!(dropped, 2000.0);
        }
    }

    /// Builds a payload of `chunks` chunks of one span each, from service `web`, whose first span also carries
    /// `first_meta`.
    fn payload_with_first_meta(version: EndpointVersion, first_meta: (&str, &str), chunks: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        if version == EndpointVersion::V05 {
            encode::write_array_len(&mut buf, 2).unwrap();
            encode::write_array_len(&mut buf, 5).unwrap();
            for string in ["", "web", "http.request", first_meta.0, first_meta.1] {
                encode::write_str(&mut buf, string).unwrap();
            }
        }
        encode::write_array_len(&mut buf, chunks).unwrap();
        for chunk in 0..chunks {
            encode::write_array_len(&mut buf, 1).unwrap();
            let meta = if chunk == 0 { 1 } else { 0 };
            if version == EndpointVersion::V05 {
                encode::write_array_len(&mut buf, 12).unwrap();
                // Service, name, resource, then the trace, span and parent IDs, start, duration and error.
                for value in [1, 2, 2, u64::from(chunk) + 1, 1, 0, 0, 0, 0] {
                    encode::write_uint(&mut buf, value).unwrap();
                }
                encode::write_map_len(&mut buf, meta).unwrap();
                if meta == 1 {
                    encode::write_uint(&mut buf, 3).unwrap();
                    encode::write_uint(&mut buf, 4).unwrap();
                }
                encode::write_map_len(&mut buf, 0).unwrap();
                encode::write_uint(&mut buf, 0).unwrap();
            } else {
                encode::write_map_len(&mut buf, 4).unwrap();
                encode::write_str(&mut buf, "service").unwrap();
                encode::write_str(&mut buf, "web").unwrap();
                encode::write_str(&mut buf, "trace_id").unwrap();
                encode::write_uint(&mut buf, u64::from(chunk) + 1).unwrap();
                encode::write_str(&mut buf, "span_id").unwrap();
                encode::write_uint(&mut buf, 1).unwrap();
                encode::write_str(&mut buf, "meta").unwrap();
                encode::write_map_len(&mut buf, meta).unwrap();
                if meta == 1 {
                    encode::write_str(&mut buf, first_meta.0).unwrap();
                    encode::write_str(&mut buf, first_meta.1).unwrap();
                }
            }
        }
        buf
    }

    #[tokio::test]
    async fn strings_every_trace_carries_are_bounded_once_per_trace() {
        // One 64 KiB string, sent once and carried by each of 2,000 traces, is more than 512 times the payload's size.
        const CHUNKS: u32 = 2000;
        let large = "x".repeat(64 << 10);
        let config = || TraceIntakeConfiguration {
            max_request_bytes: 1 << 20,
            ..config()
        };
        let normal_meta = ("_dd.tags.process", "entrypoint.name:app");
        let cases = [
            ("span process tags", ("_dd.tags.process", large.as_str()), None),
            ("span SDK export", ("_dd.sdk.otlp_export", large.as_str()), None),
            (
                "header lang version",
                normal_meta,
                Some(("Datadog-Meta-Lang-Version", large.as_str())),
            ),
            (
                "header process tags",
                ("other", "tag"),
                Some(("X-Datadog-Process-Tags", large.as_str())),
            ),
            (
                "header container ID",
                normal_meta,
                Some(("Datadog-Container-ID", large.as_str())),
            ),
        ];
        for version in [EndpointVersion::V04, EndpointVersion::V05] {
            for (name, first_meta, header) in cases {
                let (intake, mut traces) = intake(config());
                let mut headers = vec![MSGPACK, ("X-Datadog-Trace-Count", "2000")];
                headers.extend(header);
                let payload = payload_with_first_meta(version, first_meta, CHUNKS);

                let (status, _, body) = send_to(&intake, version, sized_request(&headers, payload)).await;

                assert_eq!(status, StatusCode::BAD_REQUEST, "{version:?} {name}");
                assert!(body.starts_with("the strings every trace carries exceed"), "{body}");
                assert!(traces.try_recv().is_err(), "{version:?} {name}");
                let counters = counters(&intake);
                let (tags, errors) = counter(&counters, "datadog.trace_agent.receiver.error");
                assert_eq!(tags.last().unwrap(), "error:decoding-error", "{version:?} {name}");
                assert_eq!(errors, 1.0);
                let (tags, dropped) = counter(&counters, "datadog.trace_agent.normalizer.traces_dropped");
                assert_eq!(tags.last().unwrap(), "reason:decoding_error", "{version:?} {name}");
                assert_eq!(dropped, f64::from(CHUNKS));
            }

            // The same payload, with strings of the usual sizes, is accepted.
            let (intake, mut traces) = intake(config());
            let headers = [
                MSGPACK,
                ("Datadog-Meta-Lang", "python"),
                ("Datadog-Meta-Lang-Version", "3.12.1"),
                ("Datadog-Meta-Tracer-Version", "2.14.0"),
                (
                    "Datadog-Container-ID",
                    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                ),
                ("X-Datadog-Process-Tags", "entrypoint.name:app,entrypoint.workdir:/srv"),
            ];
            let payload = payload_with_first_meta(version, ("_dd.sdk.otlp_export", "true"), CHUNKS);
            let (status, _, _) = send_to(&intake, version, sized_request(&headers, payload)).await;
            assert_eq!(status, StatusCode::OK, "{version:?}");
            assert_eq!(traces.try_recv().unwrap().len(), CHUNKS as usize, "{version:?}");
        }
    }

    #[tokio::test]
    async fn accepts_a_payload_and_hands_its_traces_to_the_source() {
        let (intake, mut traces) = intake(config());

        let (status, headers, body) = send(&intake, sized_request(&[], v1_payload(None, 2))).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[CONTENT_TYPE], "application/json");
        assert_eq!(body, "{\"rate_by_service\":{}}\n");
        let traces = traces.try_recv().expect("the traces should be handed over");
        assert_eq!(traces.len(), 2);
        assert!(Arc::ptr_eq(
            traces[0].payload.receiver.as_ref().unwrap(),
            traces[1].payload.receiver.as_ref().unwrap()
        ));
        let receiver = traces[0].payload.receiver();
        assert_eq!(receiver.endpoint_version, "v1.0");
        // Resolved from the first span, as in the trace-agent.
        assert_eq!(receiver.process_tags, "entrypoint.name:app");
    }

    /// Returns an intake whose sampler has published one rate, and that rate's version.
    fn intake_with_rates(config: TraceIntakeConfiguration) -> (TraceIntake, mpsc::Receiver<Vec<Trace>>, String) {
        let service_rates = ServiceRates::default();
        RateByService::new(service_rates.clone()).set_all([("service:web,env:prod".to_string(), 0.5)]);
        let version = service_rates.load().version.to_str().unwrap().to_string();
        let (intake, traces) = intake(TraceIntakeConfiguration {
            service_rates,
            ..config
        });
        (intake, traces, version)
    }

    const PUBLISHED_RATES_BODY: &str = "{\"rate_by_service\":{\"service:web,env:prod\":0.5}}\n";

    #[tokio::test]
    async fn an_accepted_payload_gets_the_rates_unless_the_client_has_their_version() {
        let (intake, _traces, version) = intake_with_rates(config());
        let cases = [
            (None, None, PUBLISHED_RATES_BODY),
            (Some(""), None, PUBLISHED_RATES_BODY),
            (Some("stale"), Some(version.as_str()), PUBLISHED_RATES_BODY),
            (Some(version.as_str()), Some(version.as_str()), "{}"),
        ];
        for (sent, echoed, expected_body) in cases {
            let headers: Vec<_> = sent.map(|v| ("Datadog-Rates-Payload-Version", v)).into_iter().collect();

            let (status, response_headers, body) = send(&intake, sized_request(&headers, v1_payload(None, 1))).await;

            assert_eq!(status, StatusCode::OK, "sent {sent:?}");
            assert_eq!(response_headers[CONTENT_TYPE], "application/json");
            assert_eq!(
                response_headers
                    .get(&RATES_PAYLOAD_VERSION_HEADER)
                    .map(|v| v.to_str().unwrap()),
                echoed,
                "sent {sent:?}"
            );
            assert_eq!(body, expected_body, "sent {sent:?}");
        }
    }

    #[tokio::test]
    async fn a_client_version_gets_the_empty_version_before_the_first_rates() {
        let (intake, _traces) = intake(config());
        let headers = [("Datadog-Rates-Payload-Version", "abc")];

        let (_, response_headers, body) = send(&intake, sized_request(&headers, v1_payload(None, 1))).await;

        assert_eq!(response_headers[&RATES_PAYLOAD_VERSION_HEADER], "");
        assert_eq!(body, "{\"rate_by_service\":{}}\n");
    }

    #[tokio::test]
    async fn a_refused_payload_gets_the_rates_without_their_version() {
        let (intake, _traces, version) = intake_with_rates(config());
        let _busy = intake.decoders.clone().acquire_owned().await.unwrap();

        for (sent, expected_body) in [("stale", PUBLISHED_RATES_BODY), (version.as_str(), "{}")] {
            let headers = [("Datadog-Rates-Payload-Version", sent)];
            let (status, response_headers, body) = send(&intake, sized_request(&headers, v1_payload(None, 1))).await;

            assert_eq!(status, StatusCode::OK);
            assert_eq!(response_headers[CONTENT_TYPE], "application/json");
            assert!(!response_headers.contains_key(&RATES_PAYLOAD_VERSION_HEADER));
            assert_eq!(body, expected_body, "sent {sent:?}");
        }
    }

    #[tokio::test]
    async fn the_size_of_the_rates_sent_is_reported_by_endpoint() {
        let (intake, _traces, version) = intake_with_rates(config());
        send(&intake, sized_request(&[], v1_payload(None, 1))).await;
        let headers = [("Datadog-Rates-Payload-Version", version.as_str())];
        send(&intake, sized_request(&headers, v1_payload(None, 1))).await;

        let events = intake.telemetry.take_window_events();
        let find = |name: &str| {
            events
                .iter()
                .filter_map(|event| event.try_as_metric())
                .find(|metric| metric.context().name() == name)
                .unwrap_or_else(|| panic!("{name} is missing"))
        };
        let max = find("datadog.trace_agent.receiver.rate_response_bytes.max");
        let tags: Vec<_> = max.context().tags().into_iter().map(|tag| tag.to_string()).collect();
        assert_eq!(
            tags,
            [
                "endpoint_version:v1.0",
                "connection_type:unknown",
                "service:checkout-service",
                "endpoint:traces_v1.0"
            ]
        );
        assert!(max.values().all_timestamped(), "missing timestamp on {max:?}");
        let MetricValues::Gauge(points) = max.values() else {
            panic!("max is not a gauge: {max:?}");
        };
        let max_value: f64 = points.into_iter().map(|(_, value)| value).sum();
        assert_eq!(max_value, PUBLISHED_RATES_BODY.len() as f64);
        let count = find("datadog.trace_agent.receiver.rate_response_bytes.count");
        assert!(count.values().all_timestamped(), "missing timestamp on {count:?}");
        let MetricValues::Rate(points, interval) = count.values() else {
            panic!("count is not a rate: {count:?}");
        };
        let count_value: f64 = points.into_iter().map(|(_, value)| value).sum();
        assert_eq!(
            (count_value, *interval),
            (2.0, super::super::receiver_telemetry::WINDOW)
        );
    }

    /// Returns the value of each counter the intake reported, by name, with its tags in order.
    fn counters(intake: &TraceIntake) -> Vec<(String, Vec<String>, f64)> {
        intake
            .telemetry
            .take_window_events()
            .iter()
            .filter_map(|event| {
                let metric = event.try_as_metric()?;
                let MetricValues::Rate(points, _) = metric.values() else {
                    return None;
                };
                let tags = metric.context().tags().into_iter().map(|tag| tag.to_string());
                let value = points.into_iter().map(|(_, value)| value).sum();
                Some((metric.context().name().to_string(), tags.collect(), value))
            })
            .collect()
    }

    fn counter(counters: &[(String, Vec<String>, f64)], name: &str) -> (Vec<String>, f64) {
        counters
            .iter()
            .find(|(n, _, _)| n == name)
            .map(|(_, tags, value)| (tags.clone(), *value))
            .unwrap_or_else(|| panic!("{name} is missing: {counters:?}"))
    }

    #[tokio::test]
    async fn an_accepted_payload_is_counted_under_its_header_and_service_tags() {
        let (intake, mut traces) = intake(config());
        let headers = [
            ("Datadog-Meta-Lang", "python"),
            ("Datadog-Meta-Lang-Version", "3.12"),
            ("Datadog-Meta-Tracer-Version", "2.0.0"),
            ("Datadog-Client-Dropped-P0-Traces", "5"),
            ("Datadog-Client-Dropped-P0-Spans", "7"),
        ];
        let payload = v1_payload(None, 2);
        let payload_len = payload.len();

        let (status, _, _) = send(&intake, sized_request(&headers, payload)).await;

        assert_eq!(status, StatusCode::OK);
        let receiver = traces.try_recv().unwrap()[0].payload.receiver.clone().unwrap();
        assert_eq!(receiver.lang, "python");
        assert_eq!(receiver.service, "checkout-service");

        let counters = counters(&intake);
        let expected_tags = [
            "lang:python",
            "lang_version:3.12",
            "tracer_version:2.0.0",
            "endpoint_version:v1.0",
            "connection_type:unknown",
            "service:checkout-service",
        ];
        for (name, expected) in [
            ("datadog.trace_agent.receiver.traces_received", 2.0),
            ("datadog.trace_agent.receiver.traces_bytes", payload_len as f64),
            ("datadog.trace_agent.receiver.spans_received", 2.0),
            ("datadog.trace_agent.receiver.payload_accepted", 1.0),
            ("datadog.trace_agent.receiver.client_dropped_p0_traces", 5.0),
            ("datadog.trace_agent.receiver.client_dropped_p0_spans", 7.0),
        ] {
            assert_eq!(
                counter(&counters, name),
                (expected_tags.map(String::from).to_vec(), expected),
                "{name}"
            );
        }
    }

    #[test]
    fn the_service_tag_is_truncated_as_the_normalizer_truncates_services() {
        let long = "s".repeat(MAX_SERVICE_LEN + 10);
        let trace = Trace::new(
            vec![saluki_core::data_model::event::trace::Span::default().with_service(long.as_str())],
            saluki_core::data_model::event::trace::TraceIngestInfo::Datadog,
        );
        assert_eq!(first_service(&[trace]).len(), MAX_SERVICE_LEN);
        assert!(first_service(&[]).is_empty());
    }

    #[tokio::test]
    async fn a_payload_that_does_not_decode_counts_an_error_and_its_dropped_traces() {
        let (intake, _traces) = intake(config());
        let headers = [("Datadog-Meta-Lang", "go"), ("X-Datadog-Trace-Count", "3")];

        let (status, _, _) = send(&intake, sized_request(&headers, vec![0xc1])).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        let counters = counters(&intake);
        let (tags, errors) = counter(&counters, "datadog.trace_agent.receiver.error");
        assert_eq!(tags, ["handler:traces", "v:v1.0", "error:decoding-error"]);
        assert_eq!(errors, 1.0);
        let (tags, dropped) = counter(&counters, "datadog.trace_agent.normalizer.traces_dropped");
        assert_eq!(
            tags,
            [
                "lang:go",
                "endpoint_version:v1.0",
                "connection_type:unknown",
                "reason:decoding_error"
            ]
        );
        assert_eq!(dropped, 3.0);
        assert_eq!(
            counter(&counters, "datadog.trace_agent.receiver.payload_accepted").1,
            0.0
        );
    }

    #[tokio::test]
    async fn rejected_bodies_count_their_error() {
        let too_long = (LIMIT + 1).to_string();
        let cases = [
            (
                request(&[("Content-Length", &too_long)], Body::empty()),
                "error:payload-too-large",
            ),
            (
                request(&[], streamed(vec![Err(std::io::Error::other("closed"))])),
                "error:unexpected-eof",
            ),
        ];
        for (request, expected) in cases {
            let (intake, _traces) = intake(config());
            send(&intake, request).await;
            let (tags, errors) = counter(&counters(&intake), "datadog.trace_agent.receiver.error");
            assert_eq!(tags[2], expected);
            assert_eq!(errors, 1.0);
        }
    }

    #[tokio::test]
    async fn rejects_cross_site_requests() {
        let (intake, _traces) = intake(config());
        let (status, headers, body) = send(
            &intake,
            sized_request(&[("Sec-Fetch-Site", "cross-site")], v1_payload(None, 1)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(headers[CONTENT_TYPE], "text/plain; charset=utf-8");
        assert_eq!(body, "cross-site request rejected\n");

        let (status, _, _) = send(
            &intake,
            sized_request(&[("Sec-Fetch-Site", "same-origin")], v1_payload(None, 1)),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn rejects_a_declared_length_over_the_limit_before_reading() {
        let (intake, _traces) = intake(config());
        // As in Go, a body with exactly the drain budget left is too large to drain, so it is never read.
        let (body, read) = CountedBody::finite(1, DRAIN_BUDGET as usize, true);
        let too_long = DRAIN_BUDGET.to_string();
        let (status, _, body) = send(&intake, request(&[("Content-Length", &too_long)], body)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(body, "payload-too-large\n");
        assert_eq!(read.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_declared_length_over_the_limit_is_not_drained_for_a_client_that_waits_for_continue() {
        let (intake, _traces) = intake(config());
        let (body, read) = CountedBody::finite(2, LIMIT as usize, true);
        let too_long = (2 * LIMIT).to_string();
        let headers = [("Content-Length", too_long.as_str()), ("Expect", "100-Continue")];
        let (status, _, _) = send(&intake, request(&headers, body)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(read.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn rejects_a_body_that_reaches_the_limit_while_read() {
        let (intake, _traces) = intake(config());
        // The first two chunks reach the limit, and the third is drained.
        let (body, read) = CountedBody::finite(3, LIMIT as usize / 2 + 1, false);
        let (status, _, _) = send(&intake, request(&[], body)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(read.load(Ordering::SeqCst), 3);

        // As in the trace-agent, a body of exactly the limit is too large.
        let (status, _, _) = send(&intake, request(&[], Body::from(vec![0u8; LIMIT as usize]))).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn a_body_over_the_limit_and_within_the_drain_budget_is_read_to_the_end() {
        // A body of 9 KiB in 1 KiB chunks, as `apm-trace-intake-responses` sends it: chunked, and with a
        // `Content-Length` that is rejected before the body is read.
        let total = (9 * 1024).to_string();
        let cases = [(false, vec![]), (true, vec![("Content-Length", total.as_str())])];
        for (sized, headers) in cases {
            let (intake, _traces) = intake(config());
            let (body, read) = CountedBody::finite(9, 1024, sized);
            let (status, _, body) = send(&intake, request(&headers, body)).await;
            assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "sized: {sized}");
            assert_eq!(body, "payload-too-large\n", "sized: {sized}");
            assert_eq!(read.load(Ordering::SeqCst), 9, "sized: {sized}");
        }
    }

    #[tokio::test]
    async fn a_chunked_body_with_more_than_the_drain_budget_left_is_read_up_to_the_budget() {
        const CHUNK: usize = 64 * 1024;
        let (intake, _traces) = intake(config());
        let (body, read) = CountedBody::finite(10, CHUNK, false);
        let (status, _, _) = send(&intake, request(&[], body)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        // One chunk reaches the limit. The drain stops at the first chunk that takes it past the budget.
        assert_eq!(read.load(Ordering::SeqCst), 1 + DRAIN_BUDGET as usize / CHUNK + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_drain_frees_its_decoder_and_stops_at_the_receiver_deadline() {
        let receiver_timeout = Duration::from_millis(50);
        let (intake, _traces) = intake(TraceIntakeConfiguration {
            receiver_timeout,
            ..config()
        });
        // Four chunks reach the limit. The drain reads the fifth, then waits for a chunk that never comes.
        let (body, read, stalled) = CountedBody::stalling(5, 1024);
        let start = Instant::now();
        let draining = async {
            stalled.notified().await;
            assert_eq!(read.load(Ordering::SeqCst), 5);
            assert_eq!(intake.decoders.available_permits(), 1, "a drain holds no decoder");
        };
        let ((status, _, _), ()) = tokio::time::timeout(2 * receiver_timeout, async {
            tokio::join!(send(&intake, request(&[], body)), draining)
        })
        .await
        .expect("the drain should stop at the receiver deadline");
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(start.elapsed(), receiver_timeout);
    }

    #[tokio::test]
    async fn a_body_that_ends_early_is_an_unexpected_eof() {
        let (intake, _traces) = intake(config());
        let body = streamed(vec![
            Ok(Bytes::from_static(b"\x81")),
            Err(std::io::Error::other("closed")),
        ]);
        let (status, _, body) = send(&intake, request(&[], body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, "unexpected-eof\n");
    }

    #[tokio::test]
    async fn a_payload_that_does_not_decode_is_a_bad_request() {
        let (intake, mut traces) = intake(config());
        let (status, _, _) = send(&intake, sized_request(&[], vec![0xc1])).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(traces.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_body_not_read_within_the_receiver_timeout_times_out() {
        let (intake, _traces) = intake(TraceIntakeConfiguration {
            receiver_timeout: Duration::from_millis(50),
            ..config()
        });
        let body = Body::from_stream(stream::pending::<Result<Bytes, Infallible>>());
        let (status, _, body) = send(&intake, request(&[], body)).await;
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        assert_eq!(body, "timeout\n");
    }

    #[tokio::test]
    async fn a_payload_with_no_free_decoder_in_time_is_refused() {
        type Case<'a> = (bool, &'a [(&'a str, &'a str)], StatusCode);
        let cases: &[Case<'_>] = &[
            (false, &[], StatusCode::OK),
            (false, &[("Datadog-Send-Real-Http-Status", "false")], StatusCode::OK),
            (
                false,
                &[("Datadog-Send-Real-Http-Status", "true")],
                StatusCode::TOO_MANY_REQUESTS,
            ),
            (true, &[], StatusCode::TOO_MANY_REQUESTS),
        ];
        for (feature_429, headers, expected) in cases {
            let (intake, mut traces) = intake(TraceIntakeConfiguration {
                reject_with_too_many_requests: *feature_429,
                ..config()
            });
            let _busy = intake.decoders.clone().acquire_owned().await.unwrap();

            let (status, response_headers, body) = send(&intake, sized_request(headers, v1_payload(None, 1))).await;

            assert_eq!(status, *expected, "feature 429: {feature_429}, headers: {headers:?}");
            assert_eq!(response_headers[CONTENT_TYPE], "application/json");
            assert_eq!(body, "{\"rate_by_service\":{}}\n");
            assert!(traces.try_recv().is_err(), "a refused payload is dropped");
            let counters = counters(&intake);
            // The trace-agent writes the rates of a refused payload without reporting their size.
            assert!(
                !counters.iter().any(|(name, _, _)| name.contains("rate_response_bytes")),
                "{counters:?}"
            );
            assert_eq!(
                counter(&counters, "datadog.trace_agent.receiver.payload_refused").1,
                1.0
            );
            assert_eq!(
                counter(&counters, "datadog.trace_agent.receiver.payload_accepted").1,
                0.0
            );
        }
    }

    #[tokio::test]
    async fn a_request_that_times_out_waiting_for_a_decoder_gets_too_many_requests() {
        let (intake, _traces) = intake(TraceIntakeConfiguration {
            receiver_timeout: Duration::from_millis(20),
            decoder_timeout: Duration::from_secs(5),
            ..config()
        });
        let _busy = intake.decoders.clone().acquire_owned().await.unwrap();

        let (status, _, body) = send(&intake, sized_request(&[], v1_payload(None, 1))).await;

        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(body.is_empty());
        assert_eq!(
            counter(&counters(&intake), "datadog.trace_agent.receiver.payload_timeout").1,
            1.0
        );
    }

    #[test]
    fn header_truth_follows_go_parse_bool() {
        let cases = [
            (None, false),
            (Some(""), false),
            (Some("0"), false),
            (Some("f"), false),
            (Some("F"), false),
            (Some("false"), false),
            (Some("FALSE"), false),
            (Some("False"), false),
            (Some("1"), true),
            (Some("t"), true),
            (Some("true"), true),
            (Some("TRUE"), true),
            // Not a boolean to Go, so true.
            (Some("yes"), true),
            (Some("fAlSe"), true),
            (Some(" false"), true),
        ];
        for (value, expected) in cases {
            assert_eq!(is_header_true(value), expected, "{value:?}");
        }
    }

    #[test]
    fn header_count_ignores_negative_and_invalid_counts() {
        let name = HeaderName::from_static("x-datadog-trace-count");
        let count = |value: &'static str| {
            let headers = HeaderMap::from_iter([(name.clone(), HeaderValue::from_static(value))]);
            header_count(&headers, &name)
        };
        assert_eq!(count("3"), Some(3));
        assert_eq!(count("0"), Some(0));
        assert_eq!(count("-3"), None);
        assert_eq!(count("three"), None);
        assert_eq!(header_count(&HeaderMap::new(), &name), None);
    }

    #[test]
    fn receiver_metadata_comes_from_the_request_headers_and_connection() {
        let headers = HeaderMap::from_iter(
            [
                ("datadog-client-computed-stats", "yes"),
                ("datadog-client-computed-top-level", "false"),
                ("datadog-client-dropped-p0-traces", "6"),
                ("datadog-meta-lang", "python"),
                ("datadog-meta-lang-version", "3.12"),
                ("datadog-meta-tracer-version", "2.0.0"),
                ("datadog-meta-lang-interpreter", "CPython"),
                ("datadog-meta-lang-interpreter-vendor", "python-foundation"),
            ]
            .map(|(name, value)| (HeaderName::from_static(name), HeaderValue::from_static(value))),
        );
        let uds = ConnectInfo(ConnectionAddress::from(ProcessCredentials { pid: 1, uid: 0, gid: 0 }));

        let receiver = receiver_metadata(EndpointVersion::V10, &headers, Some(&uds), 4);

        assert!(receiver.client_computed_stats);
        assert!(!receiver.client_computed_top_level);
        assert_eq!(receiver.client_dropped_p0s_weight, 1.5);
        assert_eq!(receiver.lang, "python");
        assert_eq!(receiver.lang_version, "3.12");
        assert_eq!(receiver.tracer_version, "2.0.0");
        assert_eq!(receiver.interpreter, "CPython");
        assert_eq!(receiver.lang_vendor, "python-foundation");
        assert_eq!(receiver.endpoint_version, "v1.0");
        assert_eq!(receiver.connection_type, "uds");

        let tcp = ConnectInfo(ConnectionAddress::from(std::net::SocketAddr::from(([127, 0, 0, 1], 1))));
        let receiver = receiver_metadata(EndpointVersion::V10, &HeaderMap::new(), Some(&tcp), 0);
        assert_eq!(receiver.client_dropped_p0s_weight, 0.0);
        assert_eq!(receiver.connection_type, "tcp");
        assert_eq!(
            receiver_metadata(EndpointVersion::V10, &HeaderMap::new(), None, 0).connection_type,
            "unknown"
        );
    }

    #[test]
    fn long_meta_values_are_truncated_on_a_character_boundary() {
        assert_eq!(truncate_utf8("CPython"), "CPython");
        let long = "é".repeat(MAX_META_VALUE_LEN);
        assert_eq!(truncate_utf8(&long).len(), MAX_META_VALUE_LEN);
        let odd = format!("a{long}");
        assert_eq!(truncate_utf8(&odd).len(), MAX_META_VALUE_LEN - 1);
    }

    /// Tags every container with its own ID, resolves cgroup inode 42 to the container `from-inode`, and resolves any
    /// External Data to the container `from-external-data`.
    struct TaggingProvider;

    impl WorkloadProvider for TaggingProvider {
        fn get_tags_for_entity(&self, entity_id: &EntityId, _: OriginTagCardinality) -> Option<SharedTagSet> {
            let EntityId::Container(container_id) = entity_id else {
                return None;
            };
            let mut tags = TagSet::default();
            tags.insert_tag(Tag::from(format!("container_id:{container_id}")));
            tags.insert_tag(Tag::from("kube_namespace:prod"));
            Some(tags.into_shared())
        }

        fn get_resolved_origin(&self, _: RawOrigin<'_>) -> Option<ResolvedOrigin> {
            None
        }

        fn get_container_id_for_origin(&self, origin: &RawOrigin<'_>) -> Option<MetaString> {
            if origin.local_data().inode() == Some(42) {
                Some(MetaString::from_static("from-inode"))
            } else if origin.external_data().is_some() {
                Some(MetaString::from_static("from-external-data"))
            } else {
                None
            }
        }
    }

    #[tokio::test]
    async fn the_request_container_is_found_from_its_inode_or_external_data() {
        let container_tags = ContainerTagsHasher::new(Some(Arc::new(TaggingProvider)));
        let (intake, mut traces) = intake(config());

        let cases = [
            (("Datadog-Entity-ID", "in-42"), "from-inode"),
            (("Datadog-External-Env", "it-false,cn-app,pu-pod"), "from-external-data"),
        ];
        for (header, expected) in cases {
            let request = sized_request(&[header], v1_payload(None, 1));
            let response = intake.handle(EndpointVersion::V10, request, &container_tags).await;
            assert_eq!(response.status(), StatusCode::OK);

            let traces = traces.try_recv().unwrap();
            assert_eq!(traces[0].payload.container_id, expected, "{header:?}");
            let mut tags: Vec<_> = traces[0].payload.receiver().container_tags.split(',').collect();
            tags.sort_unstable();
            assert_eq!(
                tags,
                [format!("container_id:{expected}").as_str(), "kube_namespace:prod"]
            );
        }
    }

    #[tokio::test]
    async fn the_payload_container_id_wins_over_the_request_container_id() {
        let container_tags = ContainerTagsHasher::new(Some(Arc::new(TaggingProvider)));
        let (intake, mut traces) = intake(config());
        let header = [("Datadog-Container-ID", "from-header")];

        for (payload_container_id, expected) in [(Some("from-payload"), "from-payload"), (None, "from-header")] {
            let request = sized_request(&header, v1_payload(payload_container_id, 1));
            let response = intake.handle(EndpointVersion::V10, request, &container_tags).await;
            assert_eq!(response.status(), StatusCode::OK);

            let traces = traces.try_recv().unwrap();
            assert_eq!(traces[0].payload.container_id, expected);
            let tags = &traces[0].payload.receiver().container_tags;
            let mut tags: Vec<_> = tags.split(',').collect();
            tags.sort_unstable();
            assert_eq!(
                tags,
                [format!("container_id:{expected}").as_str(), "kube_namespace:prod"]
            );
        }
    }
}
