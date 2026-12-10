//! Span concentrator for APM stats computation.

use datadog_agent_apm::semantics::SemanticRegistryProvider;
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
    get_grpc_status_code, get_status_code, process_tags_hash, PayloadAggregationKey, TAG_BASE_SERVICE, TAG_SPAN_KIND,
};
use super::peer_ip_quantize::quantize_peer_ip_addresses;
use super::peer_tags::PeerTagKeys;
use super::statsraw::RawBucket;

const DEFAULT_BUFFER_LEN: u64 = 2;
const METRIC_TOP_LEVEL: &str = "_top_level";
const METRIC_MEASURED: &str = "_dd.measured";
pub const METRIC_PARTIAL_VERSION: &str = "_dd.partial_version";

#[derive(Clone, Default)]
pub struct InfraTags {
    /// Container ID from the tracer payload.
    pub container_id: MetaString,
    /// Container tags resolved from the container runtime.
    pub container_tags: TagSet,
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
    pub(super) matching_peer_tags: Vec<MetaString>,
    pub(super) grpc_status_code: MetaString,
    pub(super) http_method: MetaString,
    pub(super) http_endpoint: MetaString,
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

    /// Supplies embedded or remotely updated mappings from peer concepts to attribute names.
    registry: SemanticRegistryProvider,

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
    /// Creates a concentrator with the default bucket duration.
    ///
    /// See [`Self::new_with_bucket_duration`].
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
    /// `bucket_duration_ns` is the duration of a bucket in nanoseconds. It **MUST** be greater than zero: the
    /// concentrator aligns timestamps to it.
    ///
    /// `now` is the current Unix timestamp in nanoseconds, used to establish the oldest accepted bucket.
    pub fn new_with_bucket_duration(
        compute_stats_by_span_kind: bool, peer_tags_aggregation: bool, custom_peer_tags: &[MetaString],
        registry: SemanticRegistryProvider, bucket_duration_ns: u64, now: u64,
    ) -> Self {
        let peer_tag_keys = PeerTagKeys::build(&registry.snapshot(), custom_peer_tags);

        Self {
            compute_stats_by_span_kind,
            peer_tags_aggregation,
            peer_tag_keys,
            custom_peer_tags: custom_peer_tags.to_vec(),
            registry,
            bsize: bucket_duration_ns,
            oldest_ts: align_ts(now, bucket_duration_ns),
            buffer_len: DEFAULT_BUFFER_LEN,
            buckets: FastHashMap::default(),
            key_registry: AggregationRegistry::new(),
            future_clamps: 0,
        }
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

    /// Updates the peer tag names used to group subsequent spans when the provider's registry changes.
    ///
    /// Compares registry fingerprints and rebuilds the key set only when they differ, preserving custom peer tags.
    /// Call before converting spans from each input event buffer, so all spans in the buffer use one key set.
    /// Already aggregated stats are unchanged.
    pub fn refresh_registry(&mut self) {
        self.peer_tag_keys
            .refresh(&self.registry.snapshot(), &self.custom_peer_tags);
    }

    pub fn flush(&mut self, now: u64, force: bool) -> Vec<ClientStatsPayload> {
        let mut m = FastHashMap::<PayloadAggregationKey, Vec<ClientStatsBucket>>::default();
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

                for (k, b) in exported.data {
                    if let Some(ctags) = exported.container_tags_by_id.get(&k.container_id) {
                        container_tags_by_id.insert(k.container_id.clone(), ctags.clone());
                    }
                    if let Some(ptags) = exported.process_tags_by_hash.get(&k.process_tags_hash) {
                        process_tags_by_hash.insert(k.process_tags_hash, ptags.clone());
                    }
                    m.entry(k).or_default().push(b);
                }
            }
        }

        let new_oldest_ts = align_ts(now, self.bsize).saturating_sub((self.buffer_len - 1) * self.bsize);
        if new_oldest_ts > self.oldest_ts {
            self.oldest_ts = new_oldest_ts;
        }

        let mut sb: Vec<ClientStatsPayload> = Vec::with_capacity(m.len());
        for (k, s) in m {
            let p = ClientStatsPayload::new(k.hostname, k.env, k.version)
                .with_stats(s)
                .with_tags(container_tags_by_id.get(&k.container_id).cloned().unwrap_or_default())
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
            sb.push(p);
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
            grpc_status_code,
            http_method: MetaString::default(),
            http_endpoint: MetaString::default(),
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

        peer_tags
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
        // Wrap like the Agent's int64 sum: a span that overflows lands in the oldest open bucket.
        let end = s.start.wrapping_add(s.duration);
        let mut btime = (end - end % self.bsize).max(self.oldest_ts);
        if btime > now {
            // A future bucket does not flush until the clock reaches it, so use the current bucket, as the Agent does.
            self.future_clamps += 1;
            btime = align_ts(now, self.bsize).max(self.oldest_ts);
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

        b.handle_span(s, weight, origin, agg_key.clone(), &mut self.key_registry);
    }
}

/// Align timestamp to bucket boundary.
#[inline]
fn align_ts(ts: u64, bsize: u64) -> u64 {
    ts - ts % bsize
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

    /// A bucket duration other than the default, which is also not a divisor of it.
    const THREE_SECONDS_NS: u64 = 3_000_000_000;

    /// A concentrator with buckets of `bucket_duration_ns`.
    fn concentrator_with_bucket_duration(bucket_duration_ns: u64, now: u64) -> SpanConcentrator {
        SpanConcentrator::new_with_bucket_duration(true, true, &[], Default::default(), bucket_duration_ns, now)
    }

    /// Adds `spans` at `now`.
    fn add_spans(concentrator: &mut SpanConcentrator, spans: &[Span], now: u64) {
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
    }

    /// The `(start, duration, resources)` of every bucket in `payloads`, by start.
    fn bucket_bounds(payloads: &[ClientStatsPayload]) -> Vec<(u64, u64, Vec<String>)> {
        let mut buckets = payloads
            .iter()
            .flat_map(|payload| payload.stats())
            .map(|bucket| {
                let mut resources: Vec<String> = bucket
                    .stats()
                    .iter()
                    .map(|group| group.resource().to_string())
                    .collect();
                resources.sort();
                (bucket.start(), bucket.duration(), resources)
            })
            .collect::<Vec<_>>();
        buckets.sort();
        buckets
    }

    #[test]
    fn the_default_bucket_duration_is_ten_seconds() {
        let now = 1_000 * BUCKET_DURATION_NS + 3_000_000_000;
        let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);
        assert_eq!(BUCKET_DURATION_NS, 10_000_000_000);
        assert_eq!(concentrator.bsize, 10_000_000_000);
        assert_eq!(concentrator.oldest_ts, 1_000 * 10_000_000_000);

        add_spans(&mut concentrator, &[measured_span("res", now - 1_000_000_000)], now);
        let payloads = concentrator.flush(now, true);

        assert_eq!(
            bucket_bounds(&payloads),
            vec![(1_000 * 10_000_000_000, 10_000_000_000, vec!["res".to_string()])]
        );
    }

    #[test]
    fn spans_go_into_buckets_aligned_to_a_configured_bucket_duration() {
        // 1_001 buckets of 3 seconds after the epoch is not a multiple of 10 seconds.
        let aligned_now = 1_001 * THREE_SECONDS_NS;
        let now = aligned_now + 2_000_000_000;
        // Start earlier, so that the two previous buckets are still open.
        let mut concentrator = concentrator_with_bucket_duration(THREE_SECONDS_NS, aligned_now - 2 * THREE_SECONDS_NS);

        // `measured_span` lasts one second, so each span ends one second after its start.
        let spans = [
            measured_span("current", aligned_now),
            measured_span("previous", aligned_now - THREE_SECONDS_NS),
            measured_span("two-back", aligned_now - 2 * THREE_SECONDS_NS),
        ];
        add_spans(&mut concentrator, &spans, now);
        let payloads = concentrator.flush(now, true);

        assert_eq!(
            bucket_bounds(&payloads),
            vec![
                (
                    aligned_now - 2 * THREE_SECONDS_NS,
                    THREE_SECONDS_NS,
                    vec!["two-back".to_string()]
                ),
                (
                    aligned_now - THREE_SECONDS_NS,
                    THREE_SECONDS_NS,
                    vec!["previous".to_string()]
                ),
                (aligned_now, THREE_SECONDS_NS, vec!["current".to_string()]),
            ]
        );
        assert_eq!(concentrator.drain_future_clamps(), 0);
    }

    #[test]
    fn the_future_clamp_follows_a_configured_bucket_duration() {
        let aligned_now = 1_001 * THREE_SECONDS_NS;
        for now in [aligned_now, aligned_now + 1_500_000_000] {
            let mut concentrator = concentrator_with_bucket_duration(THREE_SECONDS_NS, now);

            // The last nanosecond of the current bucket stays in it. The next nanosecond is in the future.
            let last = aligned_now + THREE_SECONDS_NS - 1;
            add_spans(&mut concentrator, &[measured_span("last", last - 1_000_000_000)], now);
            assert_eq!(concentrator.drain_future_clamps(), 0, "now = {now}");

            add_spans(
                &mut concentrator,
                &[measured_span("next", last + 1 - 1_000_000_000)],
                now,
            );
            assert_eq!(concentrator.drain_future_clamps(), 1, "now = {now}");

            let payloads = concentrator.flush(now, true);
            assert_eq!(
                bucket_bounds(&payloads),
                vec![(
                    aligned_now,
                    THREE_SECONDS_NS,
                    vec!["last".to_string(), "next".to_string()]
                )],
                "now = {now}"
            );
        }
    }

    #[test]
    fn a_bucket_flushes_once_the_clock_is_two_configured_bucket_durations_past_its_start() {
        let aligned_now = 1_001 * THREE_SECONDS_NS;
        let now = aligned_now + 1_000_000_000;
        let mut concentrator = concentrator_with_bucket_duration(THREE_SECONDS_NS, now);
        add_spans(&mut concentrator, &[measured_span("res", aligned_now)], now);

        // The bucket stays open for the buffer of two buckets, which lasts 6 seconds here, not 20.
        assert!(concentrator
            .flush(aligned_now + DEFAULT_BUFFER_LEN * THREE_SECONDS_NS - 1, false)
            .is_empty());
        let payloads = concentrator.flush(aligned_now + DEFAULT_BUFFER_LEN * THREE_SECONDS_NS, false);

        assert_eq!(
            bucket_bounds(&payloads),
            vec![(aligned_now, THREE_SECONDS_NS, vec!["res".to_string()])]
        );
    }

    #[test]
    fn the_oldest_open_bucket_follows_the_configured_bucket_duration() {
        let start = 1_000 * THREE_SECONDS_NS + 1_000_000_000;
        let later = 1_010 * THREE_SECONDS_NS + 2_000_000_000;
        let mut concentrator = concentrator_with_bucket_duration(THREE_SECONDS_NS, start);
        assert_eq!(concentrator.oldest_ts, 1_000 * THREE_SECONDS_NS);

        // A flush leaves the current bucket and the one before it open.
        assert!(concentrator.flush(later, false).is_empty());
        let oldest = 1_010 * THREE_SECONDS_NS - THREE_SECONDS_NS;
        assert_eq!(concentrator.oldest_ts, oldest);

        // A span from before the oldest open bucket goes into it.
        add_spans(&mut concentrator, &[measured_span("late", start)], later);
        let payloads = concentrator.flush(later, true);
        assert_eq!(
            bucket_bounds(&payloads),
            vec![(oldest, THREE_SECONDS_NS, vec!["late".to_string()])]
        );
    }

    #[test]
    fn the_largest_accepted_bucket_duration_keeps_a_bucket_open_until_forced() {
        // The bucket duration of the largest value that the configuration accepts, 9223372036 seconds.
        let bucket_duration_ns = 9_223_372_036_000_000_000;
        let now = 1_700_000_000_000_000_000;
        let mut concentrator = concentrator_with_bucket_duration(bucket_duration_ns, now);
        add_spans(&mut concentrator, &[measured_span("res", now)], now);

        assert!(concentrator.flush(now, false).is_empty());
        assert_eq!(concentrator.flush(now, true).len(), 1);
    }
}
