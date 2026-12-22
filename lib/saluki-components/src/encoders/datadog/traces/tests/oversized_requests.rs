//! Tests of how the trace encoder sends a batch of traces that is too large for one request.
//!
//! Regression tests for #3488: the request builder halved an oversized batch once, and the encoder ignored the error
//! for a half that was still too large. That dropped every trace of the half, even the traces that fit in a request,
//! and the encoder didn't count the drops.
//!
//! The tests drive the request builder task with the real encoder and zstd compression, under a small compressed size
//! limit. One trace has a large value that zstd can't compress well, so it can't fit in a request by itself.

use std::time::Duration;

use datadog_protos::traces::AgentPayload;
use http_body_util::BodyExt as _;
use protobuf::Message as _;
use saluki_common::collections::FastHashMap;
use saluki_core::data_model::event::trace::{AttributeValue, Span, Trace, TraceIngestInfo};
use saluki_core::topology::PayloadsBuffer;
use saluki_io::compression::CompressionScheme;
use saluki_metrics::test::TestRecorder;
use saluki_metrics::MetricsBuilder;
use stringtheory::MetaString;
use tokio::sync::mpsc;

use super::{
    run_request_builder, trace_configuration, TraceEndpointEncoder, TracePayloadTelemetry, MAX_TRACES_PER_PAYLOAD,
};
use crate::common::datadog::{
    io::RB_BUFFER_CHUNK_SIZE, request_builder::RequestBuilder, telemetry::ComponentTelemetry,
    DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT,
};
use crate::config::AgentEnv;

/// The compressed size limit of the requests in these tests.
const COMPRESSED_LIMIT: usize = 4096;

/// The length of the large value. It is more than the compressed size limit, even after compression.
const LARGE_VALUE_LEN: usize = 3 * COMPRESSED_LIMIT;

/// The trace ID of the trace that can't fit in a request.
const OVERSIZED_TRACE_ID: u64 = 3;

/// Returns a string of `len` letters and digits, from a fixed pseudo-random sequence, that zstd can't compress well.
fn incompressible_value(len: usize) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            ALPHABET[(state % ALPHABET.len() as u64) as usize] as char
        })
        .collect()
}

/// Returns a trace with one span from a tracer of `language`, and a large span tag if `large` is set.
fn trace(trace_id: u64, language: &str, large: bool) -> Trace {
    let mut span = Span::new("svc", "op", "res", "web", 1, 0, 0, 1000, 0);
    if large {
        span = span.with_attributes(FastHashMap::from_iter([(
            MetaString::from("large"),
            AttributeValue::String(MetaString::from(incompressible_value(LARGE_VALUE_LEN))),
        )]));
    }
    let mut trace = Trace::new(vec![span], TraceIngestInfo::Datadog);
    trace.trace_id_low = trace_id;
    trace.priority = Some(1);
    trace.payload.language_name = MetaString::from(language);
    trace
}

/// The tracer languages of the tests. With one language, all the traces can share a tracer payload.
const DISTINCT_LANGUAGES: &[&str] = &["go", "python", "java", "ruby", "dotnet", "php"];
const SHARED_LANGUAGE: &[&str] = &["go"];

/// Returns the traces of the tests: four small traces around the large one, and then `extra` more small traces.
///
/// The traces take their languages from `languages` in turn.
fn traces(languages: &[&str], extra: usize) -> Vec<Trace> {
    (1..=5 + extra as u64)
        .map(|trace_id| {
            let language = languages[(trace_id as usize - 1) % languages.len()];
            trace(trace_id, language, trace_id == OVERSIZED_TRACE_ID)
        })
        .collect()
}

/// Returns a trace request builder with the compressed size limit of these tests.
async fn request_builder(max_traces_per_request: usize) -> RequestBuilder<TraceEndpointEncoder> {
    let config = trace_configuration(AgentEnv::resolve(None, None, &[], &[]));
    let mut request_builder = RequestBuilder::new(
        config.endpoint_encoder(),
        CompressionScheme::zstd_default(),
        RB_BUFFER_CHUNK_SIZE,
    )
    .await
    .expect("request builder should be created");
    request_builder
        .with_len_limits(DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT, COMPRESSED_LIMIT)
        .expect("limits should be valid");
    request_builder.with_max_inputs_per_payload(max_traces_per_request);
    request_builder
}

/// Returns the trace IDs of a request body, and its reported-languages header.
async fn read_request(payload: PayloadsBuffer) -> (Vec<u64>, String) {
    let (_, request) = payload
        .try_into_http_payload()
        .expect("traces are sent over HTTP")
        .into_parts();
    let languages = request.headers()["x-datadog-reported-languages"]
        .to_str()
        .expect("header should be a string")
        .to_string();
    let body = request.into_body().collect().await.unwrap().to_bytes();
    let body = zstd::stream::decode_all(body.as_ref()).expect("body should decompress");
    let payload = AgentPayload::parse_from_bytes(&body).expect("body should be an agent payload");
    let trace_ids = payload
        .idxTracerPayloads
        .iter()
        .flat_map(|tracer_payload| tracer_payload.chunks())
        .map(|chunk| u64::from_be_bytes(chunk.traceID()[8..].try_into().expect("trace ID should be 16 bytes")))
        .collect();
    (trace_ids, languages)
}

#[tokio::test]
async fn every_trace_that_fits_in_a_request_is_sent_when_a_batch_is_split() {
    // The flush timer sends the batch after the input closes. With a limit of five traces for each request, the sixth
    // trace makes the encoder flush the batch before it encodes that trace.
    let cases = [
        (
            DISTINCT_LANGUAGES,
            MAX_TRACES_PER_PAYLOAD,
            0,
            vec![(vec![1, 2], "go|python"), (vec![4, 5], "dotnet|ruby")],
        ),
        (
            DISTINCT_LANGUAGES,
            5,
            1,
            vec![(vec![1, 2], "go|python"), (vec![4, 5], "dotnet|ruby"), (vec![6], "php")],
        ),
        (
            SHARED_LANGUAGE,
            MAX_TRACES_PER_PAYLOAD,
            0,
            vec![(vec![1, 2], "go"), (vec![4, 5], "go")],
        ),
        (
            SHARED_LANGUAGE,
            5,
            1,
            vec![(vec![1, 2], "go"), (vec![4, 5], "go"), (vec![6], "go")],
        ),
    ];
    for (languages, max_traces_per_request, extra, expected_requests) in cases {
        let ctx = format!("{languages:?}, {max_traces_per_request} traces per request");
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let metrics_builder = MetricsBuilder::default();

        // The large trace must join the batch with the small traces, so that the batch needs a split. zstd writes no
        // output for a batch this small before the payload is finished, so the size estimate lets it join. Check that
        // with the same request builder settings.
        let mut probe = request_builder(max_traces_per_request).await;
        for trace in traces(languages, 0) {
            assert!(
                probe.encode(trace).await.expect("encode should succeed").is_none(),
                "the batch should hold the large trace and the small traces"
            );
        }

        let (events_tx, events_rx) = mpsc::channel(1);
        let (payloads_tx, mut payloads_rx) = mpsc::channel(1);
        events_tx
            .send(traces(languages, extra))
            .await
            .expect("traces should be sent");
        drop(events_tx);

        let worker = run_request_builder(
            request_builder(max_traces_per_request).await,
            ComponentTelemetry::from_builder(&metrics_builder),
            TracePayloadTelemetry::new("dd_traces_encode", "encoder"),
            events_rx,
            payloads_tx,
            Duration::from_secs(60),
        );
        let collector = async {
            let mut requests = Vec::new();
            while let Some(payload) = payloads_rx.recv().await {
                requests.push(read_request(payload).await);
            }
            requests
        };
        let (result, requests) = tokio::join!(worker, collector);
        result.expect("request builder should run to completion");

        let expected_requests = expected_requests
            .into_iter()
            .map(|(trace_ids, languages)| (trace_ids, languages.to_string()))
            .collect::<Vec<_>>();
        assert_eq!(requests, expected_requests, "{ctx}");
        assert_eq!(
            recorder.counter((
                "component_events_dropped_total",
                &[("intentional", "false"), ("drop_reason", "encoder_failure")][..],
            )),
            Some(1),
            "{ctx}"
        );
    }
}
