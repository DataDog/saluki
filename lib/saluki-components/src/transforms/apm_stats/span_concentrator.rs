//! Span concentrator for APM stats computation.

use std::sync::Arc;

use datadog_agent_apm::semantics::{Registry, SemanticRegistryProvider};
use saluki_common::collections::FastHashMap;
use saluki_core::data_model::event::trace::AttributeValueExt;
use saluki_core::data_model::{
    event::{
        trace::{AttributeValue, Span, TraceIngestInfo},
        trace_stats::{ClientStatsBucket, ClientStatsPayload},
    },
    tags::TagSet,
};
use stringtheory::MetaString;

use super::aggregation::AggregationRegistry;
use super::aggregation::{
    get_grpc_status_code, get_status_code, process_tags_hash, PayloadAggregationKey, TAG_BASE_SERVICE,
    TAG_SERVICE_SOURCE, TAG_SPAN_KIND,
};
use super::peer_ip_quantize::quantize_peer_ip_addresses;
use super::peer_tags::PeerTagKeys;
use super::statsraw::RawBucket;

const DEFAULT_BUFFER_LEN: u64 = 2;

/// The longest value of an additional metric tag, in bytes. A longer value becomes
/// [`ADDITIONAL_METRIC_TAG_BLOCKED_VALUE`], as in the trace-agent.
const ADDITIONAL_METRIC_TAG_VALUE_MAX_LENGTH: usize = 200;

/// The value that replaces an additional metric tag value that is too long. The trace-agent names its own masked values
/// this way.
const ADDITIONAL_METRIC_TAG_BLOCKED_VALUE: &str = "agent_blocked_value";
const METRIC_TOP_LEVEL: &str = "_top_level";
const METRIC_MEASURED: &str = "_dd.measured";
pub const METRIC_PARTIAL_VERSION: &str = "_dd.partial_version";

#[derive(Clone, Default)]
pub struct InfraTags {
    /// Container ID from the tracer payload.
    pub container_id: MetaString,
    /// Container tags resolved from the container runtime.
    pub container_tags: TagSet,
    /// Whether to leave container tags off the stats payload unless the buffer resolves them.
    pub buffered_container_tags_only: bool,
    /// Hash of the process tags string.
    pub process_tags_hash: u64,
    /// Process tags string from the tracer payload.
    pub process_tags: MetaString,
}

impl InfraTags {
    pub fn new(
        container_id: impl Into<MetaString>, container_tags: TagSet, process_tags: impl Into<MetaString>,
    ) -> Self {
        let process_tags: MetaString = process_tags.into();
        let process_tags_hash = process_tags_hash(process_tags.as_ref());
        Self {
            container_id: container_id.into(),
            container_tags,
            buffered_container_tags_only: false,
            process_tags_hash,
            process_tags,
        }
    }
}

pub(crate) struct StatSpan {
    pub(super) service: MetaString,
    pub(super) resource: MetaString,
    pub(super) name: MetaString,
    pub(super) typ: MetaString,
    pub(super) span_kind: MetaString,
    pub(super) status_code: u32,
    pub(super) error: i32,
    pub(super) parent_id: u64,
    pub(super) start: u64,
    pub(super) duration: u64,
    pub(super) is_top_level: bool,
    /// Peer tags as `key:value` strings, sorted. The aggregation hash and the exported group rely on that order.
    pub(super) matching_peer_tags: Vec<MetaString>,
    /// The `key:value` entries of the span's additional metric tags, in sorted order.
    pub(super) matching_additional_metric_tags: Vec<MetaString>,
    pub(super) grpc_status_code: MetaString,
    pub(super) http_method: MetaString,
    pub(super) http_endpoint: MetaString,
    pub(super) service_source: MetaString,
}

pub struct SpanConcentrator {
    /// Whether to compute stats based on span.kind
    compute_stats_by_span_kind: bool,

    /// Whether peer tags aggregation is enabled
    peer_tags_aggregation: bool,

    /// Peer tag key set for aggregation, derived from the semantic registry (base + custom)
    peer_tag_keys: PeerTagKeys,

    /// Operator-configured peer tags, kept so the key set can be rebuilt when the registry changes
    custom_peer_tags: Vec<MetaString>,

    /// Span tags whose values are extra stats dimensions, in sorted order without duplicates. Empty unless
    /// `apm_config.span_derived_primary_tags` applies.
    additional_metric_tag_keys: Vec<MetaString>,

    /// Supplies embedded or remotely updated mappings from peer concepts to attribute names.
    registry: SemanticRegistryProvider,

    /// The registry of the current input event buffer, which both the peer tag keys and the payload keys use.
    registry_snapshot: Arc<Registry>,

    /// Bucket duration in nanoseconds
    bsize: u64,

    /// Timestamp of oldest allowed bucket (prevents stats for already-flushed buckets)
    oldest_ts: u64,

    /// Number of buckets to buffer before flushing
    buffer_len: u64,

    /// Time-bucketed raw stats: `bucket_timestamp` -> RawBucket
    buckets: FastHashMap<u64, RawBucket>,

    /// Shared registry for aggregation keys.
    /// Keys are stored here and referenced by hash in individual buckets.
    key_registry: AggregationRegistry,

    /// Number of spans placed in the current bucket because they end in a future one, since the last drain.
    future_clamps: u64,
}

impl SpanConcentrator {
    /// Creates a concentrator with the default bucket duration of 10 seconds.
    #[cfg(test)]
    pub fn new(
        compute_stats_by_span_kind: bool, peer_tags_aggregation: bool, custom_peer_tags: &[MetaString],
        registry: SemanticRegistryProvider, now: u64,
    ) -> Self {
        Self::new_with_bucket_duration(
            compute_stats_by_span_kind,
            peer_tags_aggregation,
            custom_peer_tags,
            registry,
            super::aggregation::BUCKET_DURATION_NS,
            now,
        )
    }

    /// Creates a concentrator that groups spans into time-bucketed APM stats.
    ///
    /// Peer tag names come from the provider's current semantic registry, combined with `custom_peer_tags`. Their
    /// values distinguish stats for different remote services or resources when `peer_tags_aggregation` is enabled.
    /// Call [`Self::refresh_registry`] before each input event buffer to pick up mapping changes.
    ///
    /// `bucket_duration_ns` is the duration of a bucket in nanoseconds. It **MUST** be greater than zero.
    ///
    /// `now` is the current Unix timestamp in nanoseconds, used to establish the oldest accepted bucket.
    pub fn new_with_bucket_duration(
        compute_stats_by_span_kind: bool, peer_tags_aggregation: bool, custom_peer_tags: &[MetaString],
        registry: SemanticRegistryProvider, bucket_duration_ns: u64, now: u64,
    ) -> Self {
        let registry_snapshot = registry.snapshot();
        let peer_tag_keys = PeerTagKeys::build(&registry_snapshot, custom_peer_tags);

        Self {
            compute_stats_by_span_kind,
            peer_tags_aggregation,
            peer_tag_keys,
            custom_peer_tags: custom_peer_tags.to_vec(),
            additional_metric_tag_keys: Vec::new(),
            registry,
            registry_snapshot,
            bsize: bucket_duration_ns,
            oldest_ts: align_ts(now, bucket_duration_ns),
            buffer_len: DEFAULT_BUFFER_LEN,
            buckets: FastHashMap::default(),
            key_registry: AggregationRegistry::new(),
            future_clamps: 0,
        }
    }

    /// Sets the span tags whose values become extra stats dimensions, the `additional_metric_tags` of the stats.
    ///
    /// Like the trace-agent, the concentrator sorts the keys and drops duplicates. A span with a non-empty string value
    /// for a key gets a `key:value` entry, and spans with different entries get separate stats. A value longer than 200
    /// bytes becomes `agent_blocked_value`.
    pub fn with_additional_metric_tag_keys(mut self, keys: &[MetaString]) -> Self {
        let mut keys = keys.to_vec();
        keys.sort_unstable();
        keys.dedup();
        self.additional_metric_tag_keys = keys;
        self
    }

    /// Builds the stat span of `span`, of a trace ingested through `ingest_info`, if it is eligible for stats.
    pub fn new_stat_span_from_span(&self, span: &Span, ingest_info: TraceIngestInfo) -> Option<StatSpan> {
        self.new_stat_span(span, span_kind(span, ingest_info))
    }

    /// Adds a span to the bucket of its end time.
    ///
    /// `now` is the current Unix timestamp in nanoseconds. A span that ends after the bucket of `now` goes into that
    /// bucket instead, so that a span from a client with a skewed clock does not hold a future bucket until the clock
    /// reaches it. `ApmStats::process_trace` reads the clock once per trace.
    pub fn add_span(
        &mut self, stat_span: &StatSpan, weight: f64, payload_key: &PayloadAggregationKey, infra_tags: &InfraTags,
        origin: &str, now: u64,
    ) {
        self.add_span_internal(stat_span, weight, payload_key, infra_tags, origin, now);
    }

    /// Returns the number of spans that [`Self::add_span`] placed in the current bucket because they end in a future
    /// one, and resets it.
    pub fn drain_future_clamps(&mut self) -> u64 {
        std::mem::take(&mut self.future_clamps)
    }

    /// Takes the provider's current registry, and updates the peer tag names used to group subsequent spans when it
    /// changed.
    ///
    /// Compares registry fingerprints and rebuilds the key set only when they differ, preserving custom peer tags.
    /// Call before converting spans from each input event buffer, so all spans in the buffer use one key set and one
    /// registry (see [`Self::registry_snapshot`]). Already aggregated stats are unchanged.
    pub fn refresh_registry(&mut self) {
        self.registry_snapshot = self.registry.snapshot();
        self.peer_tag_keys
            .refresh(&self.registry_snapshot, &self.custom_peer_tags);
    }

    /// Returns the registry that [`Self::refresh_registry`] took for the current input event buffer.
    pub fn registry_snapshot(&self) -> &Registry {
        &self.registry_snapshot
    }

    #[cfg(test)]
    pub fn flush(&mut self, now: u64, force: bool) -> Vec<ClientStatsPayload> {
        self.flush_with_lookup_policy(now, force)
            .into_iter()
            .map(|(payload, _)| payload)
            .collect()
    }

    /// Flushes stats and indicates whether each payload can resolve its tags without the buffer.
    /// Mixed groups keep the ordinary lookup.
    pub fn flush_with_lookup_policy(&mut self, now: u64, force: bool) -> Vec<(ClientStatsPayload, bool)> {
        let mut m = FastHashMap::<PayloadAggregationKey, (Vec<ClientStatsBucket>, bool)>::default();
        let mut container_tags_by_id = FastHashMap::<MetaString, TagSet>::default();
        let mut process_tags_by_hash = FastHashMap::<u64, MetaString>::default();

        let timestamps: Vec<u64> = self.buckets.keys().copied().collect();

        for ts in timestamps {
            if !force && ts + self.buffer_len * self.bsize > now {
                continue;
            }

            if let Some(bucket) = self.buckets.remove(&ts) {
                // Export bucket data, which also decrements reference counts for keys inline
                let exported = bucket.export(&mut self.key_registry);

                for (k, (b, lookup)) in exported.data {
                    if let Some(ctags) = exported.container_tags_by_id.get(&k.container_id) {
                        container_tags_by_id.insert(k.container_id.clone(), ctags.clone());
                    }
                    if let Some(ptags) = exported.process_tags_by_hash.get(&k.process_tags_hash) {
                        process_tags_by_hash.insert(k.process_tags_hash, ptags.clone());
                    }
                    let (buckets, allows_unbuffered_tag_lookup) = m.entry(k).or_default();
                    buckets.push(b);
                    *allows_unbuffered_tag_lookup |= lookup;
                }
            }
        }

        let new_oldest_ts = align_ts(now, self.bsize).saturating_sub((self.buffer_len - 1) * self.bsize);
        if new_oldest_ts > self.oldest_ts {
            self.oldest_ts = new_oldest_ts;
        }

        let mut sb = Vec::with_capacity(m.len());
        for (k, (s, allows_unbuffered_tag_lookup)) in m {
            let p = ClientStatsPayload::new(k.hostname, k.env, k.version)
                .with_stats(s)
                .with_tags(
                    container_tags_by_id
                        .get(&k.container_id)
                        .filter(|_| allows_unbuffered_tag_lookup)
                        .cloned()
                        .unwrap_or_default(),
                )
                .with_container_id(k.container_id)
                .with_git_commit_sha(k.git_commit_sha)
                .with_image_tag(k.image_tag)
                .with_lang(k.lang)
                .with_process_tags(
                    process_tags_by_hash
                        .get(&k.process_tags_hash)
                        .cloned()
                        .unwrap_or_default(),
                )
                .with_process_tags_hash(k.process_tags_hash);
            sb.push((p, allows_unbuffered_tag_lookup));
        }
        sb
    }

    fn is_span_eligible(&self, span: &Span, span_kind: Option<&str>) -> bool {
        if span
            .attributes
            .get(METRIC_TOP_LEVEL)
            .and_then(AttributeValue::as_f64)
            .is_some_and(|v| v == 1.0)
        {
            return true;
        }
        if span
            .attributes
            .get(METRIC_MEASURED)
            .and_then(AttributeValue::as_f64)
            .is_some_and(|v| v == 1.0)
        {
            return true;
        }
        if self.compute_stats_by_span_kind {
            if let Some(kind) = span_kind {
                return compute_stats_for_span_kind(kind);
            }
        }
        false
    }

    fn new_stat_span(&self, span: &Span, span_kind: Option<MetaString>) -> Option<StatSpan> {
        if !self.is_span_eligible(span, span_kind.as_deref()) {
            return None;
        }

        if is_partial_snapshot(span) {
            return None;
        }

        let span_kind = span_kind.unwrap_or_default();
        let status_code = get_status_code(&span.attributes);
        let grpc_status_code = get_grpc_status_code(&span.attributes).to_metastring();
        let is_top_level = span
            .attributes
            .get(METRIC_TOP_LEVEL)
            .and_then(AttributeValue::as_f64)
            .is_some_and(|v| v == 1.0);
        let matching_peer_tags = self.matching_peer_tags(span, &span_kind);
        // A span without `_dd.svc_src` has an empty service source.
        let service_source = span
            .attributes
            .get(TAG_SERVICE_SOURCE)
            .and_then(AttributeValue::as_string)
            .cloned()
            .unwrap_or_default();
        let matching_additional_metric_tags = self.matching_additional_metric_tags(span, &span_kind);

        Some(StatSpan {
            service: MetaString::from(span.service()),
            resource: MetaString::from(span.resource()),
            name: MetaString::from(span.name()),
            typ: MetaString::from(span.span_type()),
            span_kind,
            status_code,
            error: span.error(),
            parent_id: span.parent_id(),
            start: span.start(),
            duration: span.duration(),
            is_top_level,
            matching_peer_tags,
            matching_additional_metric_tags,
            grpc_status_code,
            http_method: MetaString::default(),
            http_endpoint: MetaString::default(),
            service_source,
        })
    }

    fn matching_peer_tags(&self, span: &Span, span_kind: &str) -> Vec<MetaString> {
        let mut peer_tags = Vec::new();

        let base_service = span
            .attributes
            .get(TAG_BASE_SERVICE)
            .and_then(AttributeValue::as_string);
        let keys_to_check = self.peer_tag_keys_to_aggregate_for_span(span_kind, base_service);
        for key in keys_to_check {
            if let Some(value) = span.attributes.get(key.as_ref()).and_then(AttributeValue::as_string) {
                if !value.is_empty() {
                    // Quantize IP addresses before the value is hashed into the aggregation key, so
                    // that per-host cardinality collapses to a single dimension.
                    let value = quantize_peer_ip_addresses(value.as_ref());
                    peer_tags.push(MetaString::from(format!("{}:{}", key, value)));
                }
            }
        }

        // The Agent sorts the `key:value` strings in place while hashing them, so it also exports them in that order.
        // The sorted attribute names differ from it when one name extends another, such as `db.system` and
        // `db.system.name`: `.` sorts before `:`.
        peer_tags.sort_unstable();
        peer_tags
    }

    /// Returns the `key:value` entries of the additional metric tags that `span` has.
    ///
    /// The trace-agent sorts these entries while it hashes them, so they reach the stats in sorted order. Sorting by
    /// the whole entry puts `a.b:1` before `a:1`, which sorting by key would not.
    fn matching_additional_metric_tags(&self, span: &Span, span_kind: &MetaString) -> Vec<MetaString> {
        let mut tags = Vec::new();
        for key in &self.additional_metric_tag_keys {
            // The v1 trace decoder stores `component`, `env`, `version` and the span kind in dedicated span fields,
            // which the trace-agent reads as attributes. Other payloads keep them in the attributes. `span_kind`
            // already follows the ingest path, and is `unknown` for a v1 span of unspecified kind, as in the
            // trace-agent.
            let promoted = match key.as_ref() {
                "component" => Some(&span.component),
                "env" => Some(&span.env),
                "version" => Some(&span.version),
                TAG_SPAN_KIND => Some(span_kind),
                _ => None,
            };
            let Some(value) = promoted
                .filter(|value| !value.is_empty())
                .or_else(|| span.attributes.get(key.as_ref()).and_then(AttributeValue::as_string))
            else {
                continue;
            };
            if value.is_empty() {
                continue;
            }

            let value = if value.len() > ADDITIONAL_METRIC_TAG_VALUE_MAX_LENGTH {
                ADDITIONAL_METRIC_TAG_BLOCKED_VALUE
            } else {
                value.as_ref()
            };
            tags.push(MetaString::from(format!("{key}:{value}")));
        }
        tags.sort_unstable_by(|a, b| a.as_ref().cmp(b.as_ref()));
        tags
    }

    fn peer_tag_keys_to_aggregate_for_span(&self, span_kind: &str, base_service: Option<&MetaString>) -> &[MetaString] {
        static EMPTY_PEER_TAGS: &[MetaString] = &[];
        static BASE_SERVICE_PEER_TAGS: &[MetaString] = &[MetaString::from_static(TAG_BASE_SERVICE)];

        if !self.peer_tags_aggregation || self.peer_tag_keys.is_empty() {
            return EMPTY_PEER_TAGS;
        }

        if (span_kind.is_empty() || span_kind.eq_ignore_ascii_case("internal"))
            && base_service.map(|s| !s.is_empty()).unwrap_or(false)
        {
            return BASE_SERVICE_PEER_TAGS;
        }

        if span_kind.eq_ignore_ascii_case("client")
            || span_kind.eq_ignore_ascii_case("producer")
            || span_kind.eq_ignore_ascii_case("consumer")
        {
            return self.peer_tag_keys.keys();
        }

        EMPTY_PEER_TAGS
    }

    fn add_span_internal(
        &mut self, s: &StatSpan, weight: f64, agg_key: &PayloadAggregationKey, tags: &InfraTags, origin: &str, now: u64,
    ) {
        let (btime, clamped) = bucket_time(s.start, s.duration, self.bsize, self.oldest_ts, now);
        if clamped {
            // A future bucket does not flush until the clock reaches it, so the span counts in the current bucket.
            self.future_clamps += 1;
        }

        let b = self
            .buckets
            .entry(btime)
            .or_insert_with(|| RawBucket::new(btime, self.bsize));

        if tags.process_tags_hash != 0 && !tags.process_tags.is_empty() {
            b.set_process_tags(tags.process_tags_hash, tags.process_tags.clone());
        }
        if !tags.container_id.is_empty() && !tags.container_tags.is_empty() {
            b.set_container_tags(tags.container_id.clone(), tags.container_tags.clone());
        }

        b.handle_span(
            s,
            weight,
            origin,
            agg_key.clone(),
            &mut self.key_registry,
            !tags.buffered_container_tags_only,
        );
    }
}

/// Align timestamp to bucket boundary.
#[inline]
fn align_ts(ts: u64, bsize: u64) -> u64 {
    ts - ts % bsize
}

/// Returns the start of the bucket a span counts in, as the trace-agent computes it.
///
/// The trace-agent's stat spans hold `int64` times, so a start past `i64::MAX` is negative there, and the end wraps
/// rather than overflows; `%` truncates toward zero in both languages. An end before the oldest bucket counts in the
/// oldest bucket, and an end in the future in the current one: a bucket ahead of the clock would only be flushed once
/// the clock reaches it. The result is never below the oldest bucket, which is never negative. The second value is
/// whether the end was in the future.
fn bucket_time(start: u64, duration: u64, bsize: u64, oldest_ts: u64, now: u64) -> (u64, bool) {
    let (bsize, oldest_ts, now) = (bsize as i64, oldest_ts as i64, now as i64);
    let end = (start as i64).wrapping_add(duration as i64);
    let mut btime = (end - end % bsize).max(oldest_ts);
    let clamped = btime > now;
    if clamped {
        btime = (now - now % bsize).max(oldest_ts);
    }
    (btime as u64, clamped)
}

/// Returns the kind of a span, of a trace ingested through `ingest_info`.
///
/// Datadog traces use the span's kind field only, as the trace-agent does: an unspecified or unrecognized kind is
/// `unknown`, which no kind-based rule selects. OTLP spans carry their kind as the `span.kind` attribute.
fn span_kind(span: &Span, ingest_info: TraceIngestInfo) -> Option<MetaString> {
    if let TraceIngestInfo::Otlp { .. } = ingest_info {
        return span
            .attributes
            .get(TAG_SPAN_KIND)
            .and_then(AttributeValue::as_string)
            .cloned();
    }
    let name = match span.kind {
        1 => "internal",
        2 => "server",
        3 => "client",
        4 => "producer",
        5 => "consumer",
        _ => "unknown",
    };
    Some(MetaString::from_static(name))
}

pub const fn compute_stats_for_span_kind(kind: &str) -> bool {
    kind.eq_ignore_ascii_case("server")
        || kind.eq_ignore_ascii_case("client")
        || kind.eq_ignore_ascii_case("producer")
        || kind.eq_ignore_ascii_case("consumer")
}

fn is_partial_snapshot(span: &Span) -> bool {
    match span
        .attributes
        .get(METRIC_PARTIAL_VERSION)
        .and_then(AttributeValue::as_f64)
    {
        Some(v) => v >= 0.0,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    const OTLP: TraceIngestInfo = TraceIngestInfo::Otlp {
        receiver_sampling_rate: 1.0,
    };

    use datadog_agent_apm::semantics::test_util::TestRegistryPublisher;
    use datadog_agent_apm::semantics::{test_util::registry_json, Registry};
    use saluki_core::data_model::event::trace_stats::ClientGroupedStats;

    use super::super::aggregation::BUCKET_DURATION_NS;
    use super::*;

    #[test]
    fn datadog_spans_use_the_kind_field_and_otlp_spans_the_attribute() {
        let mut attrs = FastHashMap::default();
        attrs.insert(
            MetaString::from(TAG_SPAN_KIND),
            AttributeValue::String(MetaString::from("client")),
        );
        let span = Span::default().with_attributes(attrs);
        let datadog = TraceIngestInfo::Datadog;

        // The attribute is ignored on a Datadog span: an unspecified kind is `unknown`.
        assert_eq!(span_kind(&span, datadog).as_deref(), Some("unknown"));
        assert_eq!(
            span_kind(&span.clone().with_kind(2), datadog).as_deref(),
            Some("server")
        );
        assert_eq!(
            span_kind(&Span::default().with_kind(9), datadog).as_deref(),
            Some("unknown")
        );

        // OTLP spans are unchanged: the attribute, whatever the field.
        assert_eq!(span_kind(&span.clone().with_kind(2), OTLP).as_deref(), Some("client"));
        assert_eq!(span_kind(&Span::default(), OTLP), None);
    }

    #[test]
    fn a_datadog_span_of_unspecified_kind_is_not_selected_by_kind() {
        let concentrator = SpanConcentrator::new(true, true, &[], Default::default(), 0);
        let mut attrs = FastHashMap::default();
        attrs.insert(
            MetaString::from(TAG_SPAN_KIND),
            AttributeValue::String(MetaString::from("client")),
        );
        let span = Span::default().with_attributes(attrs);

        assert!(concentrator
            .new_stat_span_from_span(&span, TraceIngestInfo::Datadog)
            .is_none());
        let otlp = concentrator
            .new_stat_span_from_span(&span, OTLP)
            .expect("eligible by kind");
        assert_eq!(otlp.span_kind, "client");

        let top_level = {
            let mut span = span.clone();
            span.attributes
                .insert(MetaString::from(METRIC_TOP_LEVEL), AttributeValue::Float(1.0));
            span
        };
        let datadog = concentrator
            .new_stat_span_from_span(&top_level, TraceIngestInfo::Datadog)
            .expect("eligible as top-level");
        assert_eq!(datadog.span_kind, "unknown");
        assert_eq!(
            super::super::aggregation::SpanKind::from_str(&datadog.span_kind).to_metastring(),
            "unknown"
        );
    }

    #[test]
    fn refresh_registry_rebuilds_peer_tag_keys_after_registry_change() {
        let (publisher, provider) = TestRegistryPublisher::new();
        let mut concentrator = SpanConcentrator::new(true, true, &[], provider, 0);
        assert!(!concentrator
            .peer_tag_keys
            .keys()
            .iter()
            .any(|k| k.as_ref() == "custom.remote.service"));

        let modified = registry_json(
            r#"{
                "peer.service": {
                    "fallbacks": [{"name": "peer.service", "provider": "otel", "type": "string"},
                                  {"name": "custom.remote.service", "provider": "otel", "type": "string"}]
                }
            }"#,
        );
        publisher.accept_registry(
            Registry::from_json(&modified).expect("modified registry should parse"),
            "modified",
        );
        concentrator.refresh_registry();

        let names: Vec<&str> = concentrator.peer_tag_keys.keys().iter().map(|k| k.as_ref()).collect();
        assert_eq!(names, ["custom.remote.service", "peer.service"]);
    }

    #[test]
    fn spans_whose_end_overflows_count_as_the_trace_agent_counts_them() {
        const B: u64 = BUCKET_DURATION_NS;
        let now = 1_000 * B + 3;
        let oldest = 998 * B;
        // `-1` to the trace-agent: the end is `9`, before the oldest bucket.
        assert_eq!(bucket_time(u64::MAX, 10, B, oldest, now).0, oldest);
        // The end wraps past `i64::MAX` to a negative time.
        assert_eq!(bucket_time(i64::MAX as u64 - 5, 10, B, oldest, now).0, oldest);
        // An end past `i64::MAX` without wrapping is negative too.
        assert_eq!(bucket_time(i64::MAX as u64 + 1, 0, B, oldest, now).0, oldest);
        // Near `i64::MAX` without wrapping, the end is in the future.
        assert_eq!(bucket_time(i64::MAX as u64 - 20, 10, B, oldest, now).0, 1_000 * B);
        assert_eq!(bucket_time(999 * B + 1, 10, B, oldest, now).0, 999 * B);

        // A `/v0.4` span with `start: -1` decodes to `u64::MAX`, and is aggregated rather than panicking.
        let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);
        let measured = FastHashMap::from_iter([(MetaString::from("_dd.measured"), AttributeValue::Float(1.0))]);
        let span = Span::new("svc", "op", "res", "web", 1, 0, u64::MAX, 10, 0).with_attributes(measured);
        let stat_span = concentrator.new_stat_span_from_span(&span, OTLP).unwrap();
        concentrator.add_span(
            &stat_span,
            1.0,
            &PayloadAggregationKey::default(),
            &InfraTags::default(),
            "",
            now,
        );
        let buckets: Vec<_> = concentrator.buckets.keys().copied().collect();
        assert_eq!(buckets, [align_ts(now, B)]);
    }

    #[test]
    fn a_span_that_ends_in_the_future_counts_in_the_current_bucket() {
        let now = 1_000 * BUCKET_DURATION_NS + 3;
        let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);
        let measured = FastHashMap::from_iter([(MetaString::from("_dd.measured"), AttributeValue::Float(1.0))]);
        let span = Span::new("svc", "op", "res", "web", 1, 0, now + 1_000 * BUCKET_DURATION_NS, 75, 0)
            .with_attributes(measured);
        let stat_span = concentrator.new_stat_span_from_span(&span, OTLP).unwrap();

        concentrator.add_span(
            &stat_span,
            1.0,
            &PayloadAggregationKey::default(),
            &InfraTags::default(),
            "",
            now,
        );

        let buckets: Vec<_> = concentrator.buckets.keys().copied().collect();
        assert_eq!(buckets, [1_000 * BUCKET_DURATION_NS]);
    }

    #[test]
    fn peer_tags_are_sorted_as_key_value_strings() {
        let concentrator = SpanConcentrator::new(true, true, &[], Default::default(), 0);

        // `.` sorts before `:`, so `db.system.name:` precedes `db.system:` even though `db.system` is the shorter name.
        let cases: &[(&[&str], &[&str])] = &[
            (&["db.system", "db.system.name"], &["db.system.name:v", "db.system:v"]),
            (
                &["messaging.destination", "messaging.destination.name"],
                &["messaging.destination.name:v", "messaging.destination:v"],
            ),
            (
                &["peer.service", "db.name", "out.host"],
                &["db.name:v", "out.host:v", "peer.service:v"],
            ),
        ];

        for (names, expected) in cases {
            let mut attrs = FastHashMap::default();
            attrs.insert(
                MetaString::from("span.kind"),
                AttributeValue::String(MetaString::from("client")),
            );
            for name in *names {
                attrs.insert(MetaString::from(*name), AttributeValue::String(MetaString::from("v")));
            }
            attrs.insert(MetaString::from("_dd.measured"), AttributeValue::Float(1.0));
            let span = Span::new("svc", "op", "res", "db", 1, 0, 0, 75, 0).with_attributes(attrs);

            let stat_span = concentrator
                .new_stat_span_from_span(&span, OTLP)
                .expect("client span should produce stats");
            let peer_tags: Vec<&str> = stat_span.matching_peer_tags.iter().map(|t| t.as_ref()).collect();

            assert_eq!(&peer_tags, expected, "attributes: {names:?}");
        }
    }

    #[test]
    fn peer_tag_ips_quantize_into_one_aggregation_group() {
        let now = 1_000_000_000u64;
        let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);

        let payload_key = PayloadAggregationKey {
            env: MetaString::from("test"),
            ..Default::default()
        };
        let infra_tags = InfraTags::default();

        // Two otherwise-identical client spans, differing only in the peer tag's IP address.
        // With quantization, both collapse to `blocked-ip-address` and aggregate into a single
        // group; if the quantize call in `matching_peer_tags` were removed, the raw IPs would
        // hash differently and split the stats into two groups of one hit each.
        for peer_ip in ["10.0.0.1:5432", "10.0.0.2:5432"] {
            let mut attrs = FastHashMap::default();
            attrs.insert(
                MetaString::from("span.kind"),
                AttributeValue::String(MetaString::from("client")),
            );
            attrs.insert(
                MetaString::from("db.instance"),
                AttributeValue::String(MetaString::from(peer_ip)),
            );
            attrs.insert(MetaString::from("_dd.measured"), AttributeValue::Float(1.0));
            let span =
                Span::new("myservice", "postgres.query", "SELECT ...", "db", 1, 0, now, 75, 0).with_attributes(attrs);

            let stat_span = concentrator
                .new_stat_span_from_span(&span, OTLP)
                .expect("client span with peer tags should produce stats");
            concentrator.add_span(&stat_span, 1.0, &payload_key, &infra_tags, "", now);
        }

        let payloads = concentrator.flush(now + BUCKET_DURATION_NS * 3, true);

        let mut matching_groups = Vec::new();
        for payload in &payloads {
            for bucket in payload.stats() {
                for grouped in bucket.stats() {
                    if grouped.resource() == "SELECT ..." {
                        matching_groups.push(grouped);
                    }
                }
            }
        }

        assert_eq!(
            matching_groups.len(),
            1,
            "spans with different peer IPs must group after quantization"
        );
        assert_eq!(
            matching_groups[0].hits(),
            2,
            "both spans' hits must combine into the single group"
        );

        let peer_tags: Vec<&str> = matching_groups[0].peer_tags().iter().map(|t| t.as_ref()).collect();
        assert!(
            peer_tags.contains(&"db.instance:blocked-ip-address:5432"),
            "peer tags must carry the quantized value, got: {:?}",
            peer_tags
        );
        assert!(
            peer_tags.iter().all(|t| !t.contains("10.0.0.")),
            "no peer tag may retain the raw IP, got: {:?}",
            peer_tags
        );
    }

    /// A measured span of `resource` that starts at `start` and lasts one second.
    fn measured_span(resource: &str, start: u64) -> Span {
        let mut attrs = FastHashMap::default();
        attrs.insert(MetaString::from("_dd.measured"), AttributeValue::Float(1.0));
        Span::new("svc", "op", resource, "web", 1, 0, start, 1_000_000_000, 0).with_attributes(attrs)
    }

    /// A measured span of the service `svc` that has the given string attributes.
    fn span_with_attributes(attributes: &[(&str, &str)]) -> Span {
        let mut attrs = FastHashMap::default();
        attrs.insert(MetaString::from("_dd.measured"), AttributeValue::Float(1.0));
        for (key, value) in attributes {
            attrs.insert(MetaString::from(*key), AttributeValue::String(MetaString::from(*value)));
        }
        Span::new("svc", "op", "res", "web", 1, 0, 0, 1_000_000_000, 0).with_attributes(attrs)
    }

    /// Adds `spans` to a concentrator that keys stats on `keys`, and returns the stats groups of its one payload.
    fn flushed_groups(keys: &[&str], spans: &[Span]) -> Vec<ClientGroupedStats> {
        let now = 1_000 * BUCKET_DURATION_NS;
        let keys: Vec<MetaString> = keys.iter().map(|key| MetaString::from(*key)).collect();
        let mut concentrator =
            SpanConcentrator::new(true, true, &[], Default::default(), now).with_additional_metric_tag_keys(&keys);
        let payload_key = PayloadAggregationKey {
            env: MetaString::from("test"),
            ..Default::default()
        };
        for span in spans {
            let stat_span = concentrator
                .new_stat_span_from_span(span, TraceIngestInfo::Datadog)
                .expect("a measured span should produce stats");
            concentrator.add_span(&stat_span, 1.0, &payload_key, &InfraTags::default(), "", now);
        }

        let payloads = concentrator.flush(now + 3 * BUCKET_DURATION_NS, true);
        assert_eq!(payloads.len(), 1, "the stats dimensions never split the payload");
        payloads[0]
            .stats()
            .iter()
            .flat_map(|bucket| bucket.stats())
            .cloned()
            .collect()
    }

    /// Returns the stats groups of `flushed_groups` as pairs of the `additional_metric_tags` and the hits.
    fn additional_metric_tag_groups(keys: &[&str], spans: &[Span]) -> Vec<(Vec<String>, u64)> {
        let mut groups: Vec<(Vec<String>, u64)> = flushed_groups(keys, spans)
            .iter()
            .map(|group| {
                let tags = group.additional_metric_tags().iter().map(ToString::to_string).collect();
                (tags, group.hits())
            })
            .collect();
        groups.sort();
        groups
    }

    #[test]
    fn spans_that_differ_only_in_service_source_land_in_separate_groups() {
        // An absent source is the empty string. The site name shows that both dimensions key the groups.
        let spans = [
            span_with_attributes(&[(TAG_SERVICE_SOURCE, "m")]),
            span_with_attributes(&[(TAG_SERVICE_SOURCE, "m")]),
            span_with_attributes(&[(TAG_SERVICE_SOURCE, "opt.mcp")]),
            span_with_attributes(&[(TAG_SERVICE_SOURCE, "m"), ("aas.site.name", "site-a")]),
            span_with_attributes(&[]),
            span_with_attributes(&[(TAG_SERVICE_SOURCE, "")]),
        ];

        let mut groups: Vec<(String, Vec<String>, u64)> = flushed_groups(&["aas.site.name"], &spans)
            .iter()
            .map(|group| {
                let tags = group.additional_metric_tags().iter().map(ToString::to_string).collect();
                (group.service_source().to_string(), tags, group.hits())
            })
            .collect();
        groups.sort();
        assert_eq!(
            groups,
            vec![
                (String::new(), vec![], 2),
                ("m".to_string(), vec![], 2),
                ("m".to_string(), vec!["aas.site.name:site-a".to_string()], 1),
                ("opt.mcp".to_string(), vec![], 1),
            ]
        );
    }

    #[test]
    fn spans_that_differ_only_in_a_span_derived_primary_tag_land_in_separate_groups() {
        let spans = [
            span_with_attributes(&[("aas.site.name", "site-a")]),
            span_with_attributes(&[("aas.site.name", "site-a")]),
            span_with_attributes(&[("aas.site.name", "site-b")]),
            span_with_attributes(&[]),
            // Another attribute does not matter, because only the configured keys are dimensions.
            span_with_attributes(&[("other", "x")]),
        ];

        assert_eq!(
            additional_metric_tag_groups(&["aas.site.name"], &spans),
            vec![
                (vec![], 2),
                (vec!["aas.site.name:site-a".to_string()], 2),
                (vec!["aas.site.name:site-b".to_string()], 1),
            ]
        );
    }

    #[test]
    fn promoted_span_fields_are_dimensions_and_fall_back_to_the_attributes() {
        // The v1 decoder stores `component`, `env` and `version` in span fields. A span with an empty field reads the
        // attribute of that name, as other payloads store it. The field wins when both are set.
        let promoted = |key: &str, field: &str, attribute: &str| {
            let attributes = if attribute.is_empty() {
                Vec::new()
            } else {
                vec![(key, attribute)]
            };
            let mut span = span_with_attributes(&attributes);
            match key {
                "component" => span.component = MetaString::from(field),
                "env" => span.env = MetaString::from(field),
                _ => span.version = MetaString::from(field),
            }
            span
        };

        for key in ["component", "env", "version"] {
            let spans = [
                promoted(key, "a", ""),
                promoted(key, "a", "other"),
                promoted(key, "b", ""),
                promoted(key, "", "c"),
                promoted(key, "", ""),
            ];

            assert_eq!(
                additional_metric_tag_groups(&[key], &spans),
                vec![
                    (vec![], 1),
                    (vec![format!("{key}:a")], 2),
                    (vec![format!("{key}:b")], 1),
                    (vec![format!("{key}:c")], 1),
                ],
                "{key}"
            );
        }

        // The span kind is a dimension too. A v1 span reads its kind field, and `unknown` when unspecified, whatever
        // the attribute says. An OTLP span reads the attribute.
        let cases = [
            (TraceIngestInfo::Datadog, 2, "", Some("span.kind:server")),
            (TraceIngestInfo::Datadog, 2, "client", Some("span.kind:server")),
            (TraceIngestInfo::Datadog, 0, "client", Some("span.kind:unknown")),
            (TraceIngestInfo::Datadog, 0, "", Some("span.kind:unknown")),
            (OTLP, 0, "client", Some("span.kind:client")),
            (OTLP, 0, "", None),
        ];
        let concentrator = SpanConcentrator::new(true, true, &[], Default::default(), 0)
            .with_additional_metric_tag_keys(&[MetaString::from(TAG_SPAN_KIND)]);
        for (ingest_info, kind, attribute, expected) in cases {
            let attributes = if attribute.is_empty() {
                Vec::new()
            } else {
                vec![(TAG_SPAN_KIND, attribute)]
            };
            let span = span_with_attributes(&attributes).with_kind(kind);
            let stat_span = concentrator.new_stat_span_from_span(&span, ingest_info).unwrap();

            assert_eq!(
                stat_span
                    .matching_additional_metric_tags
                    .iter()
                    .map(|tag| tag.as_ref())
                    .collect::<Vec<_>>(),
                expected.into_iter().collect::<Vec<_>>(),
                "{ingest_info:?} kind {kind} attribute {attribute:?}"
            );
        }
    }

    #[test]
    fn without_span_derived_primary_tags_the_attribute_values_change_nothing() {
        let spans = [
            span_with_attributes(&[("aas.site.name", "site-a")]),
            span_with_attributes(&[("aas.site.name", "site-b")]),
            span_with_attributes(&[]),
        ];

        assert_eq!(additional_metric_tag_groups(&[], &spans), vec![(vec![], 3)]);
    }

    #[test]
    fn additional_metric_tags_sort_by_the_whole_entry_and_skip_empty_and_missing_values() {
        // Duplicate and unsorted keys give the same result as sorted ones. The `a.b:2` entry sorts before `a:1`, which
        // sorting by key would not do. Empty values and missing keys leave no entry, and numeric values are not read.
        let span = {
            let mut span = span_with_attributes(&[("a", "1"), ("a.b", "2"), ("c", ""), ("d", "4")]);
            span.attributes
                .insert(MetaString::from("numeric"), AttributeValue::Float(5.0));
            span
        };

        assert_eq!(
            additional_metric_tag_groups(&["d", "c", "a", "a.b", "a", "missing", "numeric"], &[span]),
            vec![(vec!["a.b:2".to_string(), "a:1".to_string(), "d:4".to_string()], 1)]
        );
    }

    #[test]
    fn an_additional_metric_tag_value_over_200_bytes_becomes_the_blocked_value() {
        let at_limit = "x".repeat(200);
        let long = "y".repeat(201);
        let longer = "z".repeat(5_000);
        let spans = [
            span_with_attributes(&[("k", &at_limit)]),
            span_with_attributes(&[("k", &long)]),
            span_with_attributes(&[("k", &longer)]),
        ];

        // The two long values share the masked entry, and so one group.
        assert_eq!(
            additional_metric_tag_groups(&["k"], &spans),
            vec![
                (vec!["k:agent_blocked_value".to_string()], 2),
                (vec![format!("k:{at_limit}")], 1),
            ]
        );
    }

    /// The values of `now` to test the clamp at: on a bucket boundary, and inside a bucket.
    const BOUNDARY_NOWS: [u64; 2] = [1_000 * BUCKET_DURATION_NS, 1_000 * BUCKET_DURATION_NS + 3_000_000_000];

    /// Adds `spans` at `now`, flushes, and returns the start of each flushed bucket with the resources it holds.
    fn add_and_flush(concentrator: &mut SpanConcentrator, spans: &[Span], now: u64) -> Vec<(u64, Vec<String>)> {
        let payload_key = PayloadAggregationKey {
            env: MetaString::from("test"),
            ..Default::default()
        };
        for span in spans {
            let stat_span = concentrator
                .new_stat_span_from_span(span, TraceIngestInfo::Datadog)
                .expect("a measured span should produce stats");
            concentrator.add_span(&stat_span, 1.0, &payload_key, &InfraTags::default(), "", now);
        }
        // A bucket flushes once the clock is `buffer_len` buckets past its start.
        let mut buckets = concentrator
            .flush(now + DEFAULT_BUFFER_LEN * BUCKET_DURATION_NS, false)
            .iter()
            .flat_map(|payload| payload.stats())
            .map(|bucket| {
                let resources = bucket
                    .stats()
                    .iter()
                    .map(|group| group.resource().to_string())
                    .collect();
                (bucket.start(), resources)
            })
            .collect::<Vec<_>>();
        buckets.sort();
        buckets
    }

    #[test]
    fn a_span_that_ends_in_a_future_bucket_goes_into_the_current_bucket() {
        let now = 1_000 * BUCKET_DURATION_NS + 3_000_000_000;
        let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);

        let hour_ahead = now + 3_600 * 1_000_000_000;
        let flushed = add_and_flush(&mut concentrator, &[measured_span("future", hour_ahead)], now);

        assert_eq!(
            flushed,
            vec![(align_ts(now, BUCKET_DURATION_NS), vec!["future".to_string()])]
        );
        assert!(concentrator.buckets.is_empty(), "no future bucket may be left behind");
        assert_eq!(concentrator.drain_future_clamps(), 1);
        assert_eq!(concentrator.drain_future_clamps(), 0);
    }

    #[test]
    fn a_span_that_ends_in_the_current_or_a_past_bucket_keeps_its_bucket() {
        let now = 1_000 * BUCKET_DURATION_NS + 3_000_000_000;
        let aligned_now = align_ts(now, BUCKET_DURATION_NS);
        // Start the concentrator earlier, so that past buckets are still open.
        let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now - 5 * BUCKET_DURATION_NS);

        let spans = [
            measured_span("current", aligned_now),
            measured_span("past", aligned_now - 2 * BUCKET_DURATION_NS),
            measured_span("too-old", aligned_now - 10 * BUCKET_DURATION_NS),
        ];
        let flushed = add_and_flush(&mut concentrator, &spans, now);

        // A span older than the oldest open bucket goes into that bucket.
        assert_eq!(
            flushed,
            vec![
                (aligned_now - 5 * BUCKET_DURATION_NS, vec!["too-old".to_string()]),
                (aligned_now - 2 * BUCKET_DURATION_NS, vec!["past".to_string()]),
                (aligned_now, vec!["current".to_string()]),
            ]
        );
        assert_eq!(concentrator.drain_future_clamps(), 0);
    }

    #[test]
    fn a_span_that_ends_in_the_last_nanosecond_of_the_current_bucket_is_not_clamped() {
        for now in BOUNDARY_NOWS {
            let aligned_now = align_ts(now, BUCKET_DURATION_NS);
            let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);

            let end = aligned_now + BUCKET_DURATION_NS - 1;
            let flushed = add_and_flush(&mut concentrator, &[measured_span("current", end - 1_000_000_000)], now);

            assert_eq!(flushed, vec![(aligned_now, vec!["current".to_string()])], "now = {now}");
            assert_eq!(concentrator.drain_future_clamps(), 0, "now = {now}");
        }
    }

    #[test]
    fn a_span_that_ends_in_the_first_nanosecond_of_the_next_bucket_is_clamped() {
        for now in BOUNDARY_NOWS {
            let aligned_now = align_ts(now, BUCKET_DURATION_NS);
            let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);

            let end = aligned_now + BUCKET_DURATION_NS;
            let flushed = add_and_flush(&mut concentrator, &[measured_span("next", end - 1_000_000_000)], now);

            assert_eq!(flushed, vec![(aligned_now, vec!["next".to_string()])], "now = {now}");
            assert_eq!(concentrator.drain_future_clamps(), 1, "now = {now}");
        }
    }

    #[test]
    fn a_span_whose_end_overflows_goes_into_the_oldest_open_bucket() {
        let now = 1_000 * BUCKET_DURATION_NS + 3_000_000_000;
        let oldest = align_ts(now, BUCKET_DURATION_NS) - 5 * BUCKET_DURATION_NS;
        let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), oldest);

        // `validate_and_fix_duration` keeps a duration of 100 for a start of `u64::MAX`, so the end wraps to 99.
        let overflowing = measured_span("overflow", u64::MAX).with_duration(100);
        let flushed = add_and_flush(&mut concentrator, &[overflowing], now);

        assert_eq!(flushed, vec![(oldest, vec!["overflow".to_string()])]);
        assert_eq!(concentrator.drain_future_clamps(), 0);
    }

    #[test]
    fn a_configured_bucket_duration_sets_alignment_clamp_flush_and_oldest_bucket() {
        // 3 seconds does not divide the 10 second default. The second duration is the largest the
        // configuration accepts, 9223372036 seconds, which must not overflow.
        for bucket in [3_000_000_000, 9_223_372_036_000_000_000] {
            let now = 1_700_000_000_000_000_000;
            let aligned = align_ts(now, bucket);
            let mut concentrator =
                SpanConcentrator::new_with_bucket_duration(true, true, &[], Default::default(), bucket, now);
            let payload_key = PayloadAggregationKey {
                env: MetaString::from("test"),
                ..Default::default()
            };

            // One span ends in the current bucket. The other ends at the start of the next bucket, so it goes into the
            // current one. Its end stays below `i64::MAX`: the trace-agent's `int64` end of a later span wraps, and
            // puts the span in the oldest bucket.
            for span in [
                measured_span("current", now - 1_000_000_000),
                measured_span("next", aligned + bucket - 1_000_000_000),
            ] {
                let stat_span = concentrator
                    .new_stat_span_from_span(&span, TraceIngestInfo::Datadog)
                    .expect("a measured span should produce stats");
                concentrator.add_span(&stat_span, 1.0, &payload_key, &InfraTags::default(), "", now);
            }
            assert_eq!(concentrator.drain_future_clamps(), 1, "bucket = {bucket}");

            // The bucket flushes once the clock is two buckets past its start.
            let flush_at = aligned + DEFAULT_BUFFER_LEN * bucket;
            assert!(concentrator.flush(flush_at - 1, false).is_empty(), "bucket = {bucket}");
            let payloads = concentrator.flush(flush_at, false);
            let buckets: Vec<_> = payloads
                .iter()
                .flat_map(|payload| payload.stats())
                .map(|b| (b.start(), b.duration(), b.stats().len()))
                .collect();
            assert_eq!(buckets, vec![(aligned, bucket, 2)], "bucket = {bucket}");
            assert_eq!(concentrator.oldest_ts, aligned + bucket, "bucket = {bucket}");
        }
    }
}
