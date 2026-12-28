//! Tests of how the trace encoder puts traces with the same payload metadata in one tracer payload.
//!
//! A tracer payload holds its metadata and its string table once for all of its chunks. The tests compare the decoded
//! spans with those of traces that are encoded one at a time, so a trace that joins the wrong tracer payload fails them.

use std::sync::Arc;

use datadog_protos::traces::AgentPayload;
use protobuf::Message as _;
use saluki_common::collections::FastHashMap;
use saluki_core::data_model::event::trace::{AttributeValue, ReceiverMetadata, Span, Trace, TraceIngestInfo};
use stringtheory::MetaString;

use super::{trace_configuration, TraceEndpointEncoder, TRACER_PAYLOAD_SIZE_TARGET};
use crate::common::datadog::request_builder::EndpointEncoder as _;
use crate::config::AgentEnv;

const OTLP: TraceIngestInfo = TraceIngestInfo::Otlp {
    receiver_sampling_rate: 1.0,
};

fn encoder() -> TraceEndpointEncoder {
    trace_configuration(AgentEnv::resolve(None, None, &[], &[])).endpoint_encoder()
}

fn attributes(entries: &[(&'static str, &'static str)]) -> FastHashMap<MetaString, AttributeValue> {
    entries
        .iter()
        .map(|(key, value)| {
            (
                MetaString::from_static(key),
                AttributeValue::String(MetaString::from_static(value)),
            )
        })
        .collect()
}

/// Returns a trace with one span, and with the same payload metadata for every `trace_id`.
fn trace(trace_id: u64, ingest_info: TraceIngestInfo) -> Trace {
    let span = Span::new("svc", "op", "res", "web", trace_id, 0, 0, 1000, 0)
        .with_attributes(attributes(&[("http.method", "GET"), ("component", "net/http")]));
    let mut trace = Trace::new(vec![span], ingest_info);
    trace.trace_id_low = trace_id;
    trace.priority = Some(1);
    trace.payload.language_name = MetaString::from_static("go");
    trace.payload.runtime_id = MetaString::from_static("runtime-1");
    trace.payload.receiver = Some(Arc::new(ReceiverMetadata {
        process_tags: MetaString::from_static("entrypoint:main"),
        ..ReceiverMetadata::default()
    }));
    trace
}

/// Returns two traces that can share a tracer payload, with `change` applied to the second one.
fn pair(ingest_info: TraceIngestInfo, change: impl FnOnce(&mut Trace)) -> Vec<Trace> {
    let first = trace(1, ingest_info);
    let mut second = trace(2, ingest_info);
    // The traces of an OTLP resource share its attributes.
    second.attributes = Arc::clone(&first.attributes);
    change(&mut second);
    vec![first, second]
}

/// Encodes all of `traces` in groups, and returns the encoded bytes.
fn encode_in_groups(traces: &[Trace]) -> Vec<u8> {
    let mut encoder = encoder();
    let mut buf = Vec::new();
    let mut remaining = traces;
    while !remaining.is_empty() {
        let encoded = encoder
            .encode_group(remaining, &mut buf)
            .expect("encode should succeed");
        remaining = &remaining[encoded..];
    }
    buf
}

/// Returns the number of chunks in each tracer payload.
fn chunk_counts(payload: &AgentPayload) -> Vec<usize> {
    payload
        .idxTracerPayloads()
        .iter()
        .map(|tracer_payload| tracer_payload.chunks().len())
        .collect()
}

/// Checks the number of traces in each tracer payload, and that sharing a tracer payload doesn't change any span.
#[track_caller]
fn assert_groups(case: &str, traces: &[Trace], expected_chunk_counts: &[usize]) {
    let payload = AgentPayload::parse_from_bytes(&encode_in_groups(traces)).expect("AgentPayload should decode");
    assert_eq!(chunk_counts(&payload), expected_chunk_counts, "{case}");

    let mut separate = Vec::new();
    for trace in traces {
        encoder().encode(trace, &mut separate).expect("encode should succeed");
    }
    let separate = AgentPayload::parse_from_bytes(&separate).expect("AgentPayload should decode");
    assert_eq!(chunk_counts(&separate), vec![1; traces.len()], "{case}");
    assert_eq!(
        stele::Span::get_spans_from_agent_payload(&payload),
        stele::Span::get_spans_from_agent_payload(&separate),
        "{case}"
    );
}

#[test]
fn traces_that_differ_only_in_their_chunk_share_a_tracer_payload() {
    for ingest_info in [TraceIngestInfo::Datadog, OTLP] {
        let mut traces = pair(ingest_info, |second| {
            second.trace_id_high = 7;
            second.priority = Some(2);
            second.origin = MetaString::from_static("lambda");
            second.sampling_mechanism = 4;
            second.decision_maker = Some(MetaString::from_static("-4"));
            second.dropped_trace = true;
            second.set_spans(vec![Span::new("other", "op", "res-2", "db", 9, 8, 0, 5, 1)]);
        });
        let mut third = trace(3, ingest_info);
        third.attributes = Arc::clone(&traces[0].attributes);
        traces.push(third);
        assert_groups(&format!("{ingest_info:?}"), &traces, &[3]);
    }

    // The attributes of a Datadog trace belong to its chunk.
    let traces = pair(TraceIngestInfo::Datadog, |second| {
        second.attributes = Arc::new(attributes(&[("_dd.p.tid", "abc")]));
    });
    assert_groups("chunk attributes", &traces, &[2]);

    // The sampling rate of the receiver belongs to the chunk.
    let mut traces = pair(OTLP, |_| ());
    let mut other_rate = trace(
        3,
        TraceIngestInfo::Otlp {
            receiver_sampling_rate: 0.5,
        },
    );
    other_rate.attributes = Arc::clone(&traces[0].attributes);
    traces.push(other_rate);
    assert_groups("receiver sampling rate", &traces, &[3]);
}

#[test]
fn traces_with_different_payload_metadata_get_their_own_tracer_payload() {
    type Change = fn(&mut Trace);
    let changes: [(&str, Change); 12] = [
        ("container ID", |t| t.payload.container_id = "cid".into()),
        ("language name", |t| t.payload.language_name = "java".into()),
        ("language version", |t| t.payload.language_version = "21".into()),
        ("tracer version", |t| t.payload.tracer_version = "2.0".into()),
        ("runtime ID", |t| t.payload.runtime_id = "runtime-2".into()),
        ("env", |t| t.payload.env = "staging".into()),
        ("hostname", |t| t.payload.hostname = "host-2".into()),
        ("app version", |t| t.payload.app_version = "v2".into()),
        ("container tags", |t| {
            t.payload.container_tags = Some(Arc::new(vec!["team:a".into()]))
        }),
        ("process tags", |t| {
            t.payload.receiver = Some(Arc::new(ReceiverMetadata {
                process_tags: "entrypoint:other".into(),
                ..ReceiverMetadata::default()
            }))
        }),
        ("payload attributes", |t| {
            t.payload.receiver = Some(Arc::new(ReceiverMetadata {
                process_tags: "entrypoint:main".into(),
                payload_attributes: vec![("k".into(), AttributeValue::Int(1))],
                ..ReceiverMetadata::default()
            }))
        }),
        ("receiver", |t| t.payload.receiver = None),
    ];
    for (case, change) in changes {
        for ingest_info in [TraceIngestInfo::Datadog, OTLP] {
            assert_groups(&format!("{case}, {ingest_info:?}"), &pair(ingest_info, change), &[1, 1]);
        }
    }

    // A trace joins only the tracer payload of the traces directly before it, so that the traces keep their order.
    let mut traces = pair(TraceIngestInfo::Datadog, |second| {
        second.payload.runtime_id = "runtime-2".into();
    });
    traces.push(trace(3, TraceIngestInfo::Datadog));
    traces.push(trace(4, TraceIngestInfo::Datadog));
    assert_groups("runtime ID that changes back", &traces, &[1, 1, 2]);

    let traces = [trace(1, TraceIngestInfo::Datadog), trace(2, OTLP)];
    assert_groups("ingest protocol", &traces, &[1, 1]);
}

#[test]
fn metadata_that_comes_from_the_trace_separates_tracer_payloads() {
    // The application version can come from container tags among the attributes of the trace.
    let with_version = |trace: &mut Trace, version: &'static str| {
        trace.payload.container_id = "cid".into();
        trace.attributes = Arc::new(attributes(&[("datadog.container.tag.version", version)]));
    };
    for (second_version, expected_chunk_counts) in [("v1", vec![2]), ("v2", vec![1, 1])] {
        let mut traces = pair(TraceIngestInfo::Datadog, |second| with_version(second, second_version));
        with_version(&mut traces[0], "v1");
        assert_groups(second_version, &traces, &expected_chunk_counts);
    }

    // The container tags of an OTLP trace can come from its resource attributes.
    let mut traces = pair(OTLP, |second| {
        second.attributes = Arc::new(attributes(&[("datadog.container.tag.team", "b")]));
    });
    traces[0].attributes = Arc::new(attributes(&[("datadog.container.tag.team", "a")]));
    assert_groups("OTLP container tags", &traces, &[1, 1]);

    // The hostname of an OTLP trace can come from its root span. A Datadog trace doesn't report that hostname.
    for (ingest_info, expected_chunk_counts) in [(OTLP, vec![1, 1]), (TraceIngestInfo::Datadog, vec![2])] {
        let traces = pair(ingest_info, |second| {
            second.set_spans(vec![Span::new("svc", "op", "res", "web", 2, 0, 0, 1000, 0)
                .with_attributes(attributes(&[("_dd.hostname", "span-host")]))]);
        });
        assert_groups(
            &format!("span hostname, {ingest_info:?}"),
            &traces,
            &expected_chunk_counts,
        );
    }
}

#[test]
fn a_tracer_payload_holds_each_string_once() {
    let traces = (1..=50)
        .map(|trace_id| trace(trace_id, TraceIngestInfo::Datadog))
        .collect::<Vec<_>>();
    let payload = AgentPayload::parse_from_bytes(&encode_in_groups(&traces)).expect("AgentPayload should decode");
    assert_eq!(chunk_counts(&payload), [50]);

    let mut strings = payload.idxTracerPayloads()[0].strings().to_vec();
    strings.sort_unstable();
    let mut distinct = strings.clone();
    distinct.dedup();
    assert_eq!(strings, distinct);
    assert!(strings.iter().any(|string| string == "http.method"), "{strings:?}");
}

#[test]
fn a_tracer_payload_takes_no_more_traces_at_the_size_target() {
    // The size counts the strings, which are written last, and the bytes of the chunks.
    let value_len = TRACER_PAYLOAD_SIZE_TARGET / 4;
    let string = |trace_id: u64| AttributeValue::String(format!("{trace_id:0>value_len$}").into());
    let bytes = |_| AttributeValue::Bytes(vec![0; value_len]);
    let values: [(&str, &dyn Fn(u64) -> AttributeValue); 2] = [("strings", &string), ("bytes", &bytes)];
    for (case, value) in values {
        let traces = (1..=10)
            .map(|trace_id| {
                let mut trace = trace(trace_id, TraceIngestInfo::Datadog);
                trace.attributes = Arc::new(FastHashMap::from_iter([("large".into(), value(trace_id))]));
                trace
            })
            .collect::<Vec<_>>();
        assert_groups(case, &traces, &[4, 4, 2]);
    }
}
