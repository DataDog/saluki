pub(crate) mod api_key;
pub mod config;
pub(crate) mod container_tags;
pub mod dogstatsd;
pub mod endpoints;
pub(crate) mod headers;
pub mod io;
pub(crate) mod logs;
pub mod middleware;
pub mod protocol;
pub(crate) mod proxy;
pub mod request_builder;
pub(crate) mod retry;
mod retry_capacity;
pub mod routing;
pub(crate) mod sketch_shadow;
pub mod telemetry;
#[cfg(test)]
pub(crate) mod test_util;
pub mod transaction;
pub mod validation;
pub(crate) mod version_data;

use saluki_common::collections::FastHashMap;
use saluki_core::data_model::event::trace::{AttributeValue, AttributeValueExt, Span, Trace, TraceIngestInfo};
use stringtheory::MetaString;
use tracing::debug;

/// Lowest valid HTTP status code.
pub(crate) const MIN_HTTP_STATUS_CODE: u64 = 100;

/// Exclusive upper bound of valid HTTP status codes.
pub(crate) const MAX_HTTP_STATUS_CODE: u64 = 600;

/// Metric key used to store Datadog sampling priority (`_sampling_priority_v1`).
pub const SAMPLING_PRIORITY_METRIC_KEY: &str = "_sampling_priority_v1";

/// Default compressed size limit for intake requests.
pub const DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT: usize = 3_200_000; // 3 MiB

/// Default uncompressed size limit for intake requests.
pub const DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT: usize = 62_914_560; // 60 MiB

/// Datadog Agent default compressed size limit for generic payloads.
pub const DEFAULT_SERIALIZER_COMPRESSED_SIZE_LIMIT: usize = 2_621_440; // 2.5 MiB

/// Datadog Agent default uncompressed size limit for generic payloads.
pub const DEFAULT_SERIALIZER_UNCOMPRESSED_SIZE_LIMIT: usize = 4_194_304; // 4 MiB

/// Returns payload limits capped to the provided upper bounds.
pub fn clamp_payload_limits(
    uncompressed_len_limit: usize, compressed_len_limit: usize, max_uncompressed_len_limit: usize,
    max_compressed_len_limit: usize,
) -> (usize, usize) {
    (
        uncompressed_len_limit.min(max_uncompressed_len_limit),
        compressed_len_limit.min(max_compressed_len_limit),
    )
}

/// V1 metric series intake path.
pub(crate) const METRICS_SERIES_V1_PATH: &str = "/api/v1/series";

/// V2 metric series intake path.
pub(crate) const METRICS_SERIES_V2_PATH: &str = "/api/v2/series";

/// Version 2 logs intake path.
pub(crate) const LOGS_V2_PATH: &str = "/api/v2/logs";

/// Version 1 logs intake path, the legacy logs intake path.
pub(crate) const LOGS_V1_PATH: &str = "/v1/input";

/// V3 metric series intake path.
pub(crate) const METRICS_SERIES_V3_PATH: &str = "/api/intake/metrics/v3/series";

/// V3 beta metric series intake path.
pub(crate) const METRICS_SERIES_V3_BETA_PATH: &str = "/api/intake/metrics/v3beta/series";

/// Metric sketches intake path.
pub(crate) const METRICS_SKETCHES_PATH: &str = "/api/beta/sketches";

/// V3 metric sketches intake path.
pub(crate) const METRICS_SKETCHES_V3_PATH: &str = "/api/intake/metrics/v3/sketches";

/// Metric intake paths emitted by the encoder and matched by OPW routing.
///
/// Keep these paths in one place so metric encoding and OPW routing don't drift.
pub(crate) const METRIC_INTAKE_PATHS: [&str; 6] = [
    METRICS_SERIES_V1_PATH,
    METRICS_SERIES_V2_PATH,
    METRICS_SERIES_V3_PATH,
    METRICS_SERIES_V3_BETA_PATH,
    METRICS_SKETCHES_PATH,
    METRICS_SKETCHES_V3_PATH,
];

/// Metadata tag used to store the sampling decision maker (`_dd.p.dm`).
pub const TAG_DECISION_MAKER: &str = "_dd.p.dm";

/// Metadata tag used to store the trace origin (`_dd.origin`).
pub const TAG_ORIGIN: &str = "_dd.origin";

/// Span attribute key that holds the base service (`_dd.base_service`).
pub const TAG_BASE_SERVICE: &str = "_dd.base_service";

/// Span attribute key used to mark top-level spans (`_top_level`).
pub const TOP_LEVEL_KEY: &str = "_top_level";

/// Span attribute key used to mark spans that sampling kept as standalone events (`_dd.analyzed`).
pub const KEY_ANALYZED_SPANS: &str = "_dd.analyzed";

/// Span attribute key a tracer uses to mark the spans it considers top-level (`_dd.top_level`).
pub const TRACER_TOP_LEVEL_KEY: &str = "_dd.top_level";

/// Decision maker value for probabilistic sampling (matches Datadog Agent).
pub const DECISION_MAKER_PROBABILISTIC: &str = "-9";

/// Decision maker value for manual/user-set sampling (matches Datadog Agent).
pub const DECISION_MAKER_MANUAL: &str = "-4";

/// Metadata key used to store the OTel trace id.
pub const OTEL_TRACE_ID_META_KEY: &str = "otel.trace_id";

/// Maximum trace id used for deterministic sampling.
pub const MAX_TRACE_ID: u64 = u64::MAX;

/// Precomputed float form of `MAX_TRACE_ID`.
pub const MAX_TRACE_ID_FLOAT: f64 = MAX_TRACE_ID as f64;

/// Hasher used for deterministic sampling.
pub const SAMPLER_HASHER: u64 = 1111111111111111111;

/// Returns whether to keep a trace, based on its ID and a sampling rate.
///
/// This assumes trace IDs are nearly uniformly distributed.
pub fn sample_by_rate(trace_id: u64, rate: f64) -> bool {
    if rate < 1.0 {
        trace_id.wrapping_mul(SAMPLER_HASHER) < (rate * MAX_TRACE_ID_FLOAT) as u64
    } else {
        true
    }
}

/// Returns the env a trace is sampled under.
///
/// A Datadog trace is sampled under its tracer payload's env, as in the trace-agent: the env attributes a v0.x
/// payload's spans keep are ignored. An OTLP trace is sampled under its root span's env, else the first span env, else
/// the payload env, as the trace-agent does.
pub fn get_trace_env(trace: &Trace, root_span_idx: usize) -> Option<&MetaString> {
    if trace.ingest_info() == TraceIngestInfo::Datadog {
        return (!trace.payload.env.is_empty()).then_some(&trace.payload.env);
    }
    // logic taken from here: https://github.com/DataDog/datadog-agent/blob/main/pkg/trace/traceutil/trace.go#L19-L20
    let env = trace
        .spans()
        .get(root_span_idx)
        .and_then(|span| span.attributes.get("env").and_then(AttributeValue::as_string));
    if let Some(env) = env {
        return Some(env);
    }
    for span in trace.spans().iter() {
        if let Some(env) = span.attributes.get("env").and_then(AttributeValue::as_string) {
            return Some(env);
        }
    }
    // Fall back to the payload-level env (set from tracer payload headers or OTLP resource attributes).
    if !trace.payload.env.is_empty() {
        return Some(&trace.payload.env);
    }
    None
}

/// Returns the hostname a trace reports, if any.
///
/// The payload hostname wins. The root span's `_dd.hostname` applies only when the payload hostname is empty, which is
/// how older tracers report it. Every consumer of a trace's hostname uses this function, so they all select the same
/// root span.
pub fn get_tracer_hostname(trace: &Trace) -> Option<&MetaString> {
    if !trace.payload.hostname.is_empty() {
        return Some(&trace.payload.hostname);
    }
    get_root_span(trace.spans())
        .and_then(|span| span.attributes.get("_dd.hostname").and_then(AttributeValue::as_string))
        .filter(|hostname| !hostname.is_empty())
}

/// Finds the index of the root span within the given spans.
///
/// Scans backwards for the first span with a zero parent ID (clients often report the root last),
/// falling back to a span that claims a parent that is absent from the trace. Returns `None`
/// only when `spans` is empty. The spans are never modified; the parent-claim map is scratch
/// state local to this function.
///
/// The fallback takes the first span that claims each absent parent, as the trace-agent does. When several parents are
/// absent, the trace-agent picks one at random. This function picks the span with the highest index, so that every
/// consumer of a trace selects the same root.
pub fn get_root_span_index(spans: &[Span]) -> Option<usize> {
    if spans.is_empty() {
        return None;
    }

    let length = spans.len();
    let mut parent_id_to_child: FastHashMap<u64, usize> = FastHashMap::default();

    for i in 0..length {
        let j = length - 1 - i;
        if spans[j].parent_id() == 0 {
            return Some(j);
        }
        parent_id_to_child.insert(spans[j].parent_id(), j);
    }

    for span in spans.iter() {
        parent_id_to_child.remove(&span.span_id());
    }

    if parent_id_to_child.len() != 1 {
        debug!("Didn't reliably find the root span for a trace");
    }

    if let Some(child_idx) = parent_id_to_child.values().copied().max() {
        return Some(child_idx);
    }

    Some(length - 1)
}

/// Returns the root span within the given spans.
///
/// [`get_root_span_index`] selects the span. Returns `None` only when `spans` is empty.
pub fn get_root_span(spans: &[Span]) -> Option<&Span> {
    get_root_span_index(spans).map(|idx| &spans[idx])
}

/// Marks the spans the tracer flagged as top-level (`_dd.top_level` = 1) with `_top_level`, in-place.
///
/// Used instead of [`compute_top_level`] when the client already computed top-level spans. Datadog traces read the
/// flag through [`as_double_value`]. OTLP traces read it as a number only, as the trace-agent reads span metrics on
/// its OTLP path.
pub fn update_tracer_top_level(spans: &mut [Span], ingest_info: TraceIngestInfo) {
    let read_flag = match ingest_info {
        TraceIngestInfo::Datadog => as_double_value,
        TraceIngestInfo::Otlp { .. } => AttributeValue::as_f64,
    };
    for span in spans {
        if span.attributes.get(TRACER_TOP_LEVEL_KEY).and_then(read_flag) == Some(1.0) {
            span.attributes
                .insert(MetaString::from_static(TOP_LEVEL_KEY), AttributeValue::Float(1.0));
        }
    }
}

/// Reads an attribute as a float the way the trace-agent does: numbers as-is, a string parsed as a float, and a bool
/// as 1 or 0. Other types read as `None`.
///
/// shortcut: Rust's float parsing rejects the hexadecimal (`0x1p0`) and underscore forms the trace-agent accepts,
/// upgrade if a tracer sends them.
pub fn as_double_value(value: &AttributeValue) -> Option<f64> {
    match value {
        AttributeValue::String(s) => s.parse().ok(),
        AttributeValue::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        AttributeValue::Float(f) => Some(*f),
        AttributeValue::Int(i) => Some(*i as f64),
        AttributeValue::Bytes(_) | AttributeValue::Array(_) | AttributeValue::KeyValueList(_) => None,
    }
}

/// Computes top-level marks from the span relationships themselves, marking spans in-place.
///
/// A span is top-level when it is a root span, its parent is missing from the trace (the entry
/// point of a distributed fragment), or its parent is in a different service (the entry point of
/// this service's subtree). Marks are only ever set, never cleared.
pub fn compute_top_level(spans: &mut [Span]) {
    let mut span_id_to_index: FastHashMap<u64, usize> = FastHashMap::default();
    for (i, span) in spans.iter().enumerate() {
        span_id_to_index.insert(span.span_id(), i);
    }

    // Classify while immutably borrowed, then mark in a second pass.
    let mut top_level_indices = Vec::with_capacity(spans.len());
    for (i, span) in spans.iter().enumerate() {
        let parent_id = span.parent_id();
        if parent_id == 0 {
            top_level_indices.push(i);
        } else if let Some(&parent_idx) = span_id_to_index.get(&parent_id) {
            if spans[parent_idx].service() != span.service() {
                top_level_indices.push(i);
            }
        } else {
            top_level_indices.push(i);
        }
    }

    for i in top_level_indices {
        spans[i]
            .attributes
            .insert(MetaString::from_static(TOP_LEVEL_KEY), AttributeValue::Float(1.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(span_id: u64, parent_id: u64, hostname: Option<&str>) -> Span {
        let mut attributes = FastHashMap::default();
        if let Some(hostname) = hostname {
            attributes.insert(
                MetaString::from("_dd.hostname"),
                AttributeValue::String(MetaString::from(hostname)),
            );
        }
        Span::new("svc", "op", "res", "web", span_id, parent_id, 0, 1, 0).with_attributes(attributes)
    }

    fn tracer_hostname(trace: &Trace) -> Option<&str> {
        get_tracer_hostname(trace).map(|hostname| hostname.as_ref())
    }

    #[test]
    fn tracer_hostname_prefers_the_payload_then_the_root_span() {
        let mut trace = Trace::new(vec![span(1, 0, Some("root-host"))], TraceIngestInfo::Datadog);
        assert_eq!(tracer_hostname(&trace), Some("root-host"));

        trace.payload.hostname = MetaString::from("payload-host");
        assert_eq!(tracer_hostname(&trace), Some("payload-host"));
    }

    #[test]
    fn tracer_hostname_is_absent_when_neither_the_payload_nor_the_root_span_has_one() {
        let trace = Trace::new(
            vec![span(1, 0, None), span(2, 1, Some("child-host"))],
            TraceIngestInfo::Datadog,
        );
        assert_eq!(tracer_hostname(&trace), None);

        let trace = Trace::new(vec![span(1, 0, Some(""))], TraceIngestInfo::Datadog);
        assert_eq!(tracer_hostname(&trace), None);
    }

    #[test]
    fn tracer_hostname_uses_the_local_root_of_a_fragment_without_a_zero_parent() {
        // The first span is a child of the second, whose own parent is missing from the fragment.
        let trace = Trace::new(
            vec![span(1, 2, None), span(2, 99, Some("local-root-host"))],
            TraceIngestInfo::Datadog,
        );
        assert_eq!(tracer_hostname(&trace), Some("local-root-host"));
    }

    #[test]
    fn root_span_index_follows_the_trace_agent_and_is_deterministic() {
        // (name, [(span_id, parent_id)], expected index)
        #[allow(clippy::type_complexity)]
        let cases: [(&str, &[(u64, u64)], Option<usize>); 7] = [
            ("empty", &[], None),
            ("the last span with no parent", &[(1, 0), (2, 0)], Some(1)),
            ("the span with a missing parent", &[(3, 2), (2, 9)], Some(1)),
            ("the first span of a missing parent", &[(1, 9), (2, 9)], Some(0)),
            ("the highest of two missing parents", &[(1, 9), (2, 8)], Some(1)),
            (
                "the first span of the highest missing parent",
                &[(1, 8), (2, 8), (3, 9), (4, 9)],
                Some(2),
            ),
            ("the last span when every parent is present", &[(1, 2), (2, 1)], Some(1)),
        ];

        for (name, ids, expected) in cases {
            let spans: Vec<Span> = ids
                .iter()
                .map(|(span_id, parent_id)| span(*span_id, *parent_id, None))
                .collect();
            // Each call builds its own hash map, so a choice that depends on iteration order shows up over many calls.
            for _ in 0..32 {
                assert_eq!(get_root_span_index(&spans), expected, "{name}");
            }
        }
    }

    /// A span that is its own parent finds its parent in the trace with the same service, so it is not top-level. This
    /// matches `ComputeTopLevel` (`pkg/trace/traceutil/trace.go`).
    #[test]
    fn compute_top_level_skips_a_span_that_is_its_own_parent() {
        let mut spans = vec![span(1, 1, None), span(2, 0, None)];
        compute_top_level(&mut spans);

        let is_top_level = |span: &Span| span.attributes.contains_key(TOP_LEVEL_KEY);
        assert!(
            !is_top_level(&spans[0]),
            "a span that is its own parent is not top-level"
        );
        assert!(is_top_level(&spans[1]), "a root span is top-level");
    }

    #[test]
    fn as_double_value_mirrors_go_any_value() {
        let string = |s: &str| AttributeValue::String(MetaString::from(s));
        assert_eq!(as_double_value(&AttributeValue::Float(1.0)), Some(1.0));
        assert_eq!(as_double_value(&AttributeValue::Int(1)), Some(1.0));
        assert_eq!(as_double_value(&string("1")), Some(1.0));
        assert_eq!(as_double_value(&string("1.5e0")), Some(1.5));
        assert_eq!(as_double_value(&string("abc")), None);
        assert_eq!(as_double_value(&AttributeValue::Bool(true)), Some(1.0));
        assert_eq!(as_double_value(&AttributeValue::Bool(false)), Some(0.0));
        assert_eq!(as_double_value(&AttributeValue::Bytes(vec![1])), None);
    }

    #[test]
    fn datadog_traces_are_sampled_under_their_payload_env_and_otlp_under_their_span_env() {
        let span = Span::default().with_attributes(FastHashMap::from_iter([(
            MetaString::from("env"),
            AttributeValue::String(MetaString::from("Span-Env")),
        )]));
        let trace = |ingest_info, payload_env: &str| {
            let mut trace = Trace::new(vec![span.clone()], ingest_info);
            trace.payload.env = MetaString::from(payload_env);
            trace
        };
        let otlp = TraceIngestInfo::Otlp {
            receiver_sampling_rate: 1.0,
        };

        // A v0.4 span keeps its `env` tag as an attribute; the normalized payload env wins, as in the trace-agent.
        let datadog = trace(TraceIngestInfo::Datadog, "payload-env");
        assert_eq!(get_trace_env(&datadog, 0).map(|env| env.as_ref()), Some("payload-env"));
        assert_eq!(get_trace_env(&trace(TraceIngestInfo::Datadog, ""), 0), None);
        assert_eq!(
            get_trace_env(&trace(otlp, "payload-env"), 0).map(|env| env.as_ref()),
            Some("Span-Env")
        );
    }
}
