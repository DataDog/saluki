#![expect(
    clippy::disallowed_methods,
    reason = "serde_with's `DeserializeFromStr` calls `core::str::from_utf8`"
)]

use std::{
    collections::hash_map::Entry,
    fmt,
    hash::{Hash as _, Hasher as _},
    num::ParseIntError,
    str::FromStr,
};

use base64::Engine as _;
use datadog_protos::{
    sketches::DDSketch as ProtoDDSketch,
    traces::{self as proto, Trilean},
};
use ddsketch::canonical::{mapping::LogarithmicMapping, DDSketch};
use protobuf::Message as _;
use saluki_common::{collections::FastHashMap, hash::StableHasher};
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use serde::{Deserialize, Serialize};
use serde_with::{DeserializeFromStr, SerializeDisplay};
use stringtheory::MetaString;

/// An ergonomic wrapper around `DDSketch` for APM stats.
///
/// This wrapper holds an APM stats-specific `DDSketch`, which ensures the relevant DDSketch parameters (relative
/// accuracy, max bins, etc) are matched to that of the DDSketch configuration used in the Trace Agent. Further, this
/// wrapper provides ergonomic conversions to/from a string representation based on a base64-encoded wrapper around the
/// canonical Protobuf representation.
///
/// This makes it safe to transport over JSON for use in `datadog-intake` and `panoramic`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct EncodedApmStatsDDSketch {
    inner: DDSketch,
}

impl EncodedApmStatsDDSketch {
    /// Returns a reference to the inner `DDSketch`.
    pub fn inner(&self) -> &DDSketch {
        &self.inner
    }

    /// Returns a mutable reference to the inner `DDSketch`.
    pub fn inner_mut(&mut self) -> &mut DDSketch {
        &mut self.inner
    }
}

impl TryFrom<ProtoDDSketch> for EncodedApmStatsDDSketch {
    type Error = GenericError;

    fn try_from(value: ProtoDDSketch) -> Result<Self, Self::Error> {
        // TODO: It'd be good to avoid having to reconstitute the mapping manually, somehow.
        let mapping = LogarithmicMapping::new(0.01).expect("Relative accuracy should be valid (0 <= 0.01 <= 1)");
        let inner = DDSketch::from_proto(&value, mapping)
            .error_context("Failed to convert DDSketch from canonical Protocol Buffers representation.")?;

        Ok(Self { inner })
    }
}

impl TryFrom<String> for EncodedApmStatsDDSketch {
    type Error = GenericError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        // We expect the sketch to be encoded in its canonical Protocol Buffers form, additionally wrapped
        // in a base64 encoding to make it safe for JSON transport.
        let sketch_raw_proto = base64::engine::general_purpose::STANDARD
            .decode(value)
            .error_context("Failed to decode base64-encoded DDSketch.")?;

        let sketch_proto = ProtoDDSketch::parse_from_bytes(&sketch_raw_proto[..])
            .error_context("Failed to decode DDSketch from canonical Protocol Buffers representation.")?;

        Self::try_from(sketch_proto)
    }
}

impl From<EncodedApmStatsDDSketch> for ProtoDDSketch {
    fn from(value: EncodedApmStatsDDSketch) -> Self {
        value.inner.to_proto()
    }
}

impl From<EncodedApmStatsDDSketch> for String {
    fn from(value: EncodedApmStatsDDSketch) -> Self {
        let sketch_proto = ProtoDDSketch::from(value);
        let sketch_raw_proto = sketch_proto
            .write_to_bytes()
            .expect("Should not fail to encode DDSketch to serialized Protocol Buffers representation.");

        base64::engine::general_purpose::STANDARD.encode(sketch_raw_proto)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct AgentMetadata {
    hostname: MetaString,
    env: MetaString,
    agent_version: MetaString,
    client_computed: bool,
}

impl From<&proto::StatsPayload> for AgentMetadata {
    fn from(payload: &proto::StatsPayload) -> Self {
        Self {
            hostname: (*payload.agentHostname).into(),
            env: (*payload.agentEnv).into(),
            agent_version: (*payload.agentVersion).into(),
            client_computed: payload.clientComputed,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct TracerMetadata {
    hostname: MetaString,
    env: MetaString,
    version: MetaString,
    service: MetaString,
    language: MetaString,
    tracer_version: MetaString,
    runtime_id: MetaString,
    sequence: u64,
    agent_aggregation: MetaString,
    container_id: MetaString,
    tags: Vec<MetaString>,
    git_commit_sha: MetaString,
    image_tag: MetaString,
    process_tags_hash: u64,
    process_tags: MetaString,
}

impl From<&proto::ClientStatsPayload> for TracerMetadata {
    fn from(payload: &proto::ClientStatsPayload) -> Self {
        Self {
            hostname: (*payload.hostname).into(),
            env: (*payload.env).into(),
            version: (*payload.version).into(),
            service: (*payload.service).into(),
            language: (*payload.lang).into(),
            tracer_version: (*payload.tracerVersion).into(),
            runtime_id: (*payload.runtimeID).into(),
            sequence: payload.sequence,
            agent_aggregation: (*payload.agentAggregation).into(),
            container_id: (*payload.containerID).into(),
            tags: payload.tags.iter().map(|t| MetaString::from(&**t)).collect(),
            git_commit_sha: (*payload.git_commit_sha).into(),
            image_tag: (*payload.image_tag).into(),
            process_tags_hash: payload.process_tags_hash,
            process_tags: (*payload.process_tags).into(),
        }
    }
}

/// Time frame covered by a bucket.
#[derive(Clone, Copy, Debug, DeserializeFromStr, Hash, Eq, PartialEq, SerializeDisplay)]
pub struct BucketTimeframe {
    /// Start time of the bucket, in nanoseconds.
    pub start_time_ns: u64,

    /// Width of the bucket, in nanoseconds.
    pub duration_ns: u64,
}

impl fmt::Display for BucketTimeframe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{},{}]", self.start_time_ns, self.duration_ns)
    }
}

impl FromStr for BucketTimeframe {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = s.trim_matches(['[', ']']).split(',').collect();
        if parts.len() != 2 {
            return Err(format!("expected two elements, found {}", parts.len()));
        }
        let start_time_ns = parts[0].parse::<u64>().map_err(|e| e.to_string())?;
        let duration_ns = parts[1].parse::<u64>().map_err(|e| e.to_string())?;
        Ok(Self {
            start_time_ns,
            duration_ns,
        })
    }
}

impl From<&proto::ClientStatsBucket> for BucketTimeframe {
    fn from(bucket: &proto::ClientStatsBucket) -> Self {
        Self {
            start_time_ns: bucket.start,
            duration_ns: bucket.duration,
        }
    }
}

/// Client statistics grouped by time frame.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BucketedClientStatistics {
    agent_metadata: AgentMetadata,
    tracer_metadata: TracerMetadata,
    buckets: FastHashMap<BucketTimeframe, ClientStatistics>,
}

impl BucketedClientStatistics {
    /// Merge the given stats into the given bucket, creating the bucket if it doesn't already exist.
    ///
    /// # Errors
    ///
    /// If the stats don't match the existing stats for the bucket, an error is returned.
    pub fn merge(&mut self, bucket_timeframe: BucketTimeframe, stats: ClientStatistics) -> Result<(), GenericError> {
        match self.buckets.entry(bucket_timeframe) {
            Entry::Occupied(mut entry) => {
                let existing_stats = entry.get_mut();
                existing_stats.merge(stats)
            }
            Entry::Vacant(entry) => {
                entry.insert(stats);
                Ok(())
            }
        }
    }

    /// Returns a merged `ClientStatistics` representing all buckets.
    ///
    /// If no buckets are present, `Ok(None)` is returned. Otherwise, `Ok(Some)` is returned containing the merged
    /// client statistics.
    ///
    /// # Errors
    ///
    /// If the buckets can't be merged for any reason, an error is returned.
    pub fn merged(&self) -> Result<Option<ClientStatistics>, GenericError> {
        let mut bucket_stats = self.buckets.values().cloned();

        let mut merged_stats = match bucket_stats.next() {
            Some(bucket) => bucket,
            None => return Ok(None),
        };

        for other in bucket_stats {
            merged_stats.merge(other)?;
        }

        Ok(Some(merged_stats))
    }

    /// Returns an iterator over each bucket.
    pub fn buckets(&self) -> impl Iterator<Item = (&BucketTimeframe, &ClientStatistics)> {
        self.buckets.iter()
    }
}

/// Client statistics for a given span.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ClientStatistics {
    service: MetaString,
    name: MetaString,
    resource: MetaString,
    type_: MetaString,
    hits: u64,
    errors: u64,
    duration_ns: u64,
    ok_summary: EncodedApmStatsDDSketch,
    error_summary: EncodedApmStatsDDSketch,
    synthetics: bool,
    top_level_hits: u64,
    span_kind: MetaString,
    peer_tags: Vec<MetaString>,
    is_trace_root: Option<bool>,
    db_type: MetaString,
    grpc_status_code: MetaString,
    http_status_code: u32,
    http_method: MetaString,
    http_endpoint: MetaString,
}

impl ClientStatistics {
    /// Returns the name of the service whose spans these statistics cover.
    pub fn service(&self) -> &str {
        &self.service
    }

    /// Merges `other` into `self`.
    ///
    /// If `other` doesn't have the same aggregation key as `self` (essentially: if any of the string fields differ),
    /// an error is returned.
    ///
    /// # Errors
    ///
    /// If any fixed field of `other` differs from the same field of `self`, an error is returned.
    pub fn merge(&mut self, other: Self) -> Result<(), GenericError> {
        // Check all "fixed" fields and ensure they're identical.
        if self.service != other.service {
            return Err(generic_error!("failed to merge client statistics: service mismatch"));
        }
        if self.name != other.name {
            return Err(generic_error!("failed to merge client statistics: name mismatch"));
        }
        if self.resource != other.resource {
            return Err(generic_error!("failed to merge client statistics: resource mismatch"));
        }
        if self.type_ != other.type_ {
            return Err(generic_error!("failed to merge client statistics: type mismatch"));
        }
        if self.span_kind != other.span_kind {
            return Err(generic_error!("failed to merge client statistics: span kind mismatch"));
        }
        if self.peer_tags != other.peer_tags {
            return Err(generic_error!("failed to merge client statistics: peer tags mismatch"));
        }
        if self.db_type != other.db_type {
            return Err(generic_error!("failed to merge client statistics: db type mismatch"));
        }
        if self.grpc_status_code != other.grpc_status_code {
            return Err(generic_error!(
                "failed to merge client statistics: grpc status code mismatch"
            ));
        }
        if self.http_status_code != other.http_status_code {
            return Err(generic_error!(
                "failed to merge client statistics: http status code mismatch"
            ));
        }
        if self.http_method != other.http_method {
            return Err(generic_error!(
                "failed to merge client statistics: http method mismatch"
            ));
        }
        if self.http_endpoint != other.http_endpoint {
            return Err(generic_error!(
                "failed to merge client statistics: http endpoint mismatch"
            ));
        }

        // Merge together the things we can actually merge.
        //
        // The counters wrap on overflow, as the `uint64` fields that the trace-agent sums them into do. Generated spans
        // can have durations close to `i64::MAX`, so summing a few of them overflows `u64`: wrapping keeps both sides
        // of a comparison equal where checked addition would panic.
        self.hits = self.hits.wrapping_add(other.hits);
        self.errors = self.errors.wrapping_add(other.errors);
        self.duration_ns = self.duration_ns.wrapping_add(other.duration_ns);
        self.synthetics |= other.synthetics;
        self.top_level_hits = self.top_level_hits.wrapping_add(other.top_level_hits);

        self.ok_summary.inner_mut().merge(other.ok_summary.inner());
        self.error_summary.inner_mut().merge(other.error_summary.inner());

        Ok(())
    }
}

impl From<&proto::ClientGroupedStats> for ClientStatistics {
    fn from(payload: &proto::ClientGroupedStats) -> Self {
        let is_trace_root = match payload.is_trace_root.enum_value() {
            Ok(Trilean::NOT_SET) => None,
            Ok(Trilean::TRUE) => Some(true),
            Ok(Trilean::FALSE) => Some(false),
            Err(_) => None,
        };

        // Decode the DDSketch entries from their canonial Protocol Buffers representation.
        let ok_summary_proto = ProtoDDSketch::parse_from_bytes(payload.okSummary())
            .expect("Should not fail to decode DDSketch from serialized Protocol Buffers representation.");
        let ok_summary = EncodedApmStatsDDSketch::try_from(ok_summary_proto)
            .expect("Should not fail to convert DDSketch from canonical Protocol Buffers representation.");
        let error_summary_proto = ProtoDDSketch::parse_from_bytes(payload.errorSummary())
            .expect("Should not fail to decode DDSketch from serialized Protocol Buffers representation.");
        let error_summary = EncodedApmStatsDDSketch::try_from(error_summary_proto)
            .expect("Should not fail to convert DDSketch from canonical Protocol Buffers representation.");

        Self {
            service: (*payload.service).into(),
            name: (*payload.name).into(),
            resource: (*payload.resource).into(),
            type_: (*payload.type_).into(),
            hits: payload.hits,
            errors: payload.errors,
            duration_ns: payload.duration,
            ok_summary,
            error_summary,
            synthetics: payload.synthetics,
            top_level_hits: payload.topLevelHits,
            span_kind: (*payload.span_kind).into(),
            peer_tags: payload.peer_tags.iter().map(|t| MetaString::from(&**t)).collect(),
            is_trace_root,
            db_type: (*payload.DB_type).into(),
            grpc_status_code: (*payload.GRPC_status_code).into(),
            http_status_code: payload.HTTP_status_code,
            http_method: (*payload.HTTP_method).into(),
            http_endpoint: (*payload.HTTP_endpoint).into(),
        }
    }
}

/// Aggregation key for client statistics.
#[derive(Clone, Debug, DeserializeFromStr, Eq, Hash, PartialEq, SerializeDisplay)]
pub struct AggregationKey(u64);

impl fmt::Display for AggregationKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for AggregationKey {
    type Err = ParseIntError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.parse()?))
    }
}

impl AggregationKey {
    /// Returns the aggregation key of the grouped statistics `payload` from the tracer that `tracer` describes.
    ///
    /// The trace-agent keeps the statistics of each tracer apart, in one `ClientStatsPayload` per tracer, so the key
    /// covers the tracer's identity as well as the span fields. The tracer fields are those of the trace-agent's
    /// `PayloadAggregationKey`.
    fn new(tracer: &TracerMetadata, payload: &proto::ClientGroupedStats) -> Self {
        // We manually hash the various fields to come up with our aggregation key.
        //
        // TODO: This follows the logic in `libdd-trace-stats` and it would be nice to eventually converge on using
        // that code directly, but there's a number of changes that would need to be made upstream in order to make
        // doing so possible.
        let mut hasher = StableHasher::default();

        tracer.env.hash(&mut hasher);
        tracer.hostname.hash(&mut hasher);
        tracer.version.hash(&mut hasher);
        tracer.container_id.hash(&mut hasher);
        tracer.git_commit_sha.hash(&mut hasher);
        tracer.image_tag.hash(&mut hasher);
        tracer.language.hash(&mut hasher);
        tracer.process_tags_hash.hash(&mut hasher);

        payload.resource.hash(&mut hasher);
        payload.service.hash(&mut hasher);
        payload.name.hash(&mut hasher);
        payload.type_.hash(&mut hasher);
        payload.span_kind.hash(&mut hasher);
        payload.HTTP_status_code.hash(&mut hasher);
        payload.synthetics.hash(&mut hasher);

        // TODO: technically, peer tags should only be included if they match the _configured_ peer keys to aggregate on
        // so we're doing this wrong but we can iterate on it later
        payload.peer_tags.hash(&mut hasher);

        payload.is_trace_root.value().hash(&mut hasher);
        payload.HTTP_method.hash(&mut hasher);
        payload.HTTP_endpoint.hash(&mut hasher);
        payload.GRPC_status_code.hash(&mut hasher);
        payload.DB_type.hash(&mut hasher);

        Self(hasher.finish())
    }
}

/// Aggregator for client statistics.
///
/// Client statistics are represented by generating an "aggregation key" for a given span, and then grouping statistics
/// by that key. The aggregation key includes fields like service, span name, span operation, response code, and more.
/// This is meant to group like spans together,
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ClientStatisticsAggregator {
    groups: FastHashMap<AggregationKey, BucketedClientStatistics>,
}

impl ClientStatisticsAggregator {
    /// Merges the given payload into the aggregator.
    ///
    /// # Errors
    ///
    /// If the payload's agent or tracer metadata differs from the metadata of an existing group, or the statistics can't be merged,
    /// an error is returned.
    pub fn merge_payload(&mut self, payload: &proto::StatsPayload) -> Result<(), GenericError> {
        let agent_metadata = AgentMetadata::from(payload);
        for client_stats_payload in payload.stats() {
            let tracer_metadata = TracerMetadata::from(client_stats_payload);

            for stats_bucket in client_stats_payload.stats() {
                let bucket_timeframe = BucketTimeframe::from(stats_bucket);

                for grouped_stat in stats_bucket.stats() {
                    let aggregation_key = AggregationKey::new(&tracer_metadata, grouped_stat);
                    let stats_group = self
                        .groups
                        .entry(aggregation_key)
                        .or_insert_with(|| BucketedClientStatistics {
                            agent_metadata: agent_metadata.clone(),
                            tracer_metadata: tracer_metadata.clone(),
                            buckets: FastHashMap::default(),
                        });

                    if stats_group.agent_metadata != agent_metadata {
                        return Err(generic_error!("agent metadata mismatch"));
                    }
                    if stats_group.tracer_metadata != tracer_metadata {
                        return Err(generic_error!("tracer metadata mismatch"));
                    }

                    stats_group.merge(bucket_timeframe, ClientStatistics::from(grouped_stat))?;
                }
            }
        }

        Ok(())
    }

    /// Returns a reference to the aggregated statistics groups.
    pub fn groups(&self) -> &FastHashMap<AggregationKey, BucketedClientStatistics> {
        &self.groups
    }
}

#[cfg(test)]
mod tests {
    use protobuf::Message as _;

    use super::{proto, ClientStatistics, ClientStatisticsAggregator, DDSketch};

    fn sketch_bytes() -> Vec<u8> {
        let mut sketch = DDSketch::with_relative_accuracy(0.01).expect("relative accuracy should be valid");
        sketch.add(1.0);
        sketch.to_proto().write_to_bytes().expect("sketch should serialize")
    }

    fn stats_payload(split_payload: bool) -> proto::StatsPayload {
        let mut grouped = proto::ClientGroupedStats::new();
        grouped.set_service("svc".to_string());
        grouped.set_name("op".to_string());
        grouped.set_resource("res".to_string());
        grouped.set_hits(1);
        grouped.set_okSummary(sketch_bytes());
        grouped.set_errorSummary(sketch_bytes());

        let mut bucket = proto::ClientStatsBucket::new();
        bucket.set_start(0);
        bucket.set_duration(10);
        bucket.set_stats(vec![grouped]);

        let mut client = proto::ClientStatsPayload::new();
        client.set_hostname("host".to_string());
        client.set_stats(vec![bucket]);

        let mut payload = proto::StatsPayload::new();
        payload.set_agentHostname("agent".to_string());
        payload.set_splitPayload(split_payload);
        payload.set_stats(vec![client]);
        payload
    }

    #[test]
    fn statistics_of_distinct_tracers_stay_apart() {
        let mut aggregator = ClientStatisticsAggregator::default();
        aggregator.merge_payload(&stats_payload(false)).unwrap();

        // The same span group, from a tracer on another host.
        let mut other_tracer = stats_payload(false);
        other_tracer.stats[0].set_hostname("other-host".to_string());
        aggregator.merge_payload(&other_tracer).unwrap();
        assert_eq!(aggregator.groups().len(), 2);

        // The same span group, from the first tracer again.
        aggregator.merge_payload(&stats_payload(false)).unwrap();
        assert_eq!(aggregator.groups().len(), 2);
        let hits: u64 = aggregator
            .groups()
            .values()
            .map(|group| group.merged().unwrap().unwrap().hits)
            .sum();
        assert_eq!(hits, 3);
    }

    #[test]
    fn split_payload_flag_does_not_have_to_match_across_payloads() {
        let mut aggregator = ClientStatisticsAggregator::default();

        aggregator.merge_payload(&stats_payload(false)).unwrap();
        aggregator.merge_payload(&stats_payload(true)).unwrap();
    }

    fn client_stats(hits: u64, errors: u64, duration_ns: u64, top_level_hits: u64) -> ClientStatistics {
        let empty_sketch: DDSketch =
            DDSketch::with_relative_accuracy(0.01).expect("Relative accuracy should be valid (0 <= 0.01 <= 1)");
        let empty_sketch = empty_sketch
            .to_proto()
            .write_to_bytes()
            .expect("Should not fail to encode an empty DDSketch.");

        let mut payload = proto::ClientGroupedStats::new();
        payload.service = "service".into();
        payload.name = "name".into();
        payload.hits = hits;
        payload.errors = errors;
        payload.duration = duration_ns;
        payload.topLevelHits = top_level_hits;
        payload.okSummary = empty_sketch.clone();
        payload.errorSummary = empty_sketch;

        ClientStatistics::from(&payload)
    }

    #[test]
    fn merge_wraps_counters_on_overflow() {
        // Generated spans can have durations close to `i64::MAX`, and three of them overflow `u64` when summed.
        let large = i64::MAX as u64;
        let mut merged = client_stats(1, 1, large, 1);
        merged.merge(client_stats(1, 1, large, 1)).unwrap();
        merged.merge(client_stats(1, 1, large, 1)).unwrap();
        assert_eq!(merged.duration_ns, large.wrapping_mul(3));
        assert_eq!(merged.hits, 3);
        assert_eq!(merged.errors, 3);
        assert_eq!(merged.top_level_hits, 3);

        let mut merged = client_stats(u64::MAX, u64::MAX, 0, u64::MAX);
        merged.merge(client_stats(1, 1, 0, 1)).unwrap();
        assert_eq!(merged.hits, 0);
        assert_eq!(merged.errors, 0);
        assert_eq!(merged.top_level_hits, 0);
    }
}
