//! APM Stats transform.
//!
//! Aggregates traces into time-bucketed statistics, producing `TraceStats` events.

use std::{
    mem::size_of,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use datadog_agent_apm::semantics::{lookup_string, Concept, SemanticRegistryProvider};
use metrics::Counter;
use saluki_core::{
    accounting::{MemoryBounds, MemoryBoundsBuilder},
    components::{transforms::*, BuildContext},
    data_model::{
        event::{
            trace::{AttributeValue, AttributeValueExt, Span, Trace, TraceIngestInfo},
            trace_stats::{ClientStatsBucket, ClientStatsPayload, TraceStats},
            Event, EventType,
        },
        origin::OriginTagCardinality,
        tags::TagSet,
    },
    observability::ComponentMetricsExt as _,
    topology::OutputDefinition,
};
use saluki_env::{
    host::providers::BoxedHostProvider, workload::EntityId, EnvironmentProvider, HostProvider, WorkloadProvider,
};
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use saluki_metrics::MetricsBuilder;
use stringtheory::MetaString;
use tokio::{
    select,
    time::{interval, Instant, MissedTickBehavior},
};
use tracing::{debug, error};

use crate::common::datadog::container_tags::{self, ContainerTagsResolver, Released, RETRY_INTERVAL};
use crate::common::datadog::version_data::ContainerVersionData;
use crate::common::datadog::{get_root_span, get_tracer_hostname};
use crate::common::otlp::semantics::DdSpanAccessor;
use crate::common::traces::normalize::normalized_tag_value;
use crate::common::traces::TAG_PROCESS_TAGS;
use crate::config::{AgentEnv, ContainerTagsBuffer};

mod aggregation;
pub(crate) use self::aggregation::{process_tags_hash, PayloadAggregationKey};

mod peer_ip_quantize;

pub(crate) mod peer_tags;

mod span_concentrator;
pub(crate) use self::span_concentrator::{InfraTags, SpanConcentrator};

mod statsraw;

mod weight;
use self::weight::weight;

/// Default bucket duration for tests, 10 seconds.
#[cfg(test)]
const DEFAULT_FLUSH_INTERVAL: Duration = Duration::from_nanos(self::aggregation::BUCKET_DURATION_NS);

/// Attribute key for the Git commit SHA, set on the tracer payload or in span meta.
const TAG_GIT_COMMIT_SHA: &str = "_dd.git.commit.sha";

/// Maximum number of `ClientGroupedStats` entries per `TraceStats` event.
const MAX_STATS_GROUPS_PER_EVENT: usize = 4000;

/// Approximate size of one grouped stats entry in a payload, as the trace-agent estimates it.
const BYTES_PER_STATS_ENTRY: usize = 375;

/// APM Stats transform configuration.
///
/// Aggregates incoming `Trace` events into time-bucketed statistics, emitting
/// `TraceStats` events.
pub struct ApmStatsTransformConfiguration {
    /// Whether stats are computed separately per span kind.
    pub compute_stats_by_span_kind: bool,

    /// Duration of a stats bucket, which is also the period between flushes.
    ///
    /// Building the transform fails unless this is between 1 and `u64::MAX` nanoseconds.
    pub bucket_duration: Duration,

    /// Whether stats are aggregated by peer tags.
    pub peer_tags_aggregation: bool,

    /// Custom span tags promoted to peer tags, in addition to those from the semantic registry.
    pub peer_tags: Vec<MetaString>,

    /// Span tags whose values become extra stats dimensions, from `apm_config.span_derived_primary_tags`.
    ///
    /// The list is empty unless the setting applies: the trace-agent honors it only in the Azure App Services
    /// extension or with `serverless.enabled`. The stats carry the values of these tags as `additional_metric_tags`.
    pub span_derived_primary_tags: Vec<MetaString>,

    /// Environment used for traces whose spans and payload carry none.
    pub agent_env: AgentEnv,

    /// Hostname of emitted stats.
    ///
    /// If unset, stats carry an empty hostname. See [`with_environment_provider`](Self::with_environment_provider).
    pub default_hostname: Option<String>,

    /// Workload provider used to resolve container tags, if any.
    ///
    /// Each stats payload that has a container ID gets the tags of its container when the transform flushes it. A
    /// container that the provider doesn't know has no tags, so its payload keeps its ID and has no tags. Without a
    /// provider, a payload keeps the container ID and tags that its traces carried.
    pub workload_provider: Option<Arc<dyn WorkloadProvider + Send + Sync>>,

    /// Buffer that holds stats payloads until their container has tags, if any.
    ///
    /// Without a buffer, the transform looks a container up once and never waits for its tags. With a buffer, the
    /// transform holds a flushed payload whose container has no `kube_` tag yet. It sends the payload when the
    /// container has one, or after 12 seconds. The buffer has no effect without a workload provider.
    ///
    /// The trace encoder shares this buffer and its cap, so the encoder declares the cap in its memory bounds.
    pub container_tags_buffer: Option<ContainerTagsBuffer>,

    /// Provider of semantic mappings used to choose peer tag names for stats grouping.
    ///
    /// Peer tags describe the remote service or resource a span calls. The transform combines their names from the
    /// registry with configured custom peer tags. With a subscribed provider, it checks for changed mappings before
    /// each input event buffer; all spans in that buffer use the same key set.
    pub semantic_registry: SemanticRegistryProvider,

    /// Whether stats leave out the container ID, as the `disable_cid_stats` feature of `apm_config.features` asks.
    ///
    /// Traces from different containers then share a payload, and the stats carry no container tags.
    pub disable_cid_stats: bool,

    /// Whether stats leave out the process tags and their hash, as the `disable_process_stats` feature of
    /// `apm_config.features` asks.
    ///
    /// Traces from different processes then share a payload, and the stats carry no process tags.
    pub disable_process_stats: bool,
}

impl ApmStatsTransformConfiguration {
    /// Sets the default hostname using the environment provider.
    pub async fn with_environment_provider<E>(mut self, env_provider: E) -> Result<Self, GenericError>
    where
        E: EnvironmentProvider<Host = BoxedHostProvider>,
    {
        let hostname = env_provider.host().get_hostname().await?;
        self.default_hostname = Some(hostname);
        Ok(self)
    }
}

#[async_trait]
impl TransformBuilder for ApmStatsTransformConfiguration {
    async fn build(&self, context: BuildContext) -> Result<Box<dyn Transform + Send>, GenericError> {
        let metrics_builder = MetricsBuilder::from_component_context(context.component_context());
        let agent_hostname = MetaString::from(self.default_hostname.clone().unwrap_or_default());
        let bucket_duration_ns = u64::try_from(self.bucket_duration.as_nanos())
            .ok()
            .filter(|&nanos| nanos > 0)
            .ok_or_else(|| {
                generic_error!(
                    "The APM stats bucket duration {:?} is not between 1 and 2^64 - 1 nanoseconds.",
                    self.bucket_duration
                )
            })?;
        let concentrator = SpanConcentrator::new_with_bucket_duration(
            self.compute_stats_by_span_kind,
            self.peer_tags_aggregation,
            &self.peer_tags,
            self.semantic_registry.clone(),
            bucket_duration_ns,
            now_nanos(),
        )
        .with_additional_metric_tag_keys(&self.span_derived_primary_tags);

        let tag_resolver = container_tags::resolver(
            self.workload_provider.clone(),
            self.container_tags_buffer.as_ref(),
            &metrics_builder,
        );

        Ok(Box::new(ApmStats {
            concentrator,
            flush_interval: self.bucket_duration,
            agent_env: self.agent_env.clone().into(),
            agent_hostname,
            workload_provider: self.workload_provider.clone(),
            tag_resolver,
            released: Vec::new(),
            waits_for_container_tags: self.workload_provider.is_some() && self.container_tags_buffer.is_some(),
            splits: metrics_builder.register_counter("component_stats_splits_total"),
            future_clamps: metrics_builder.register_counter("component_stats_future_bucket_clamps_total"),
            disable_cid_stats: self.disable_cid_stats,
            disable_process_stats: self.disable_process_stats,
        }))
    }

    fn input_event_type(&self) -> EventType {
        EventType::Trace
    }

    fn outputs(&self) -> &[OutputDefinition<EventType>] {
        static OUTPUTS: &[OutputDefinition<EventType>] = &[OutputDefinition::default_output(EventType::TraceStats)];
        OUTPUTS
    }
}

impl MemoryBounds for ApmStatsTransformConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder.minimum().with_single_value::<ApmStats>("component struct");
        // TODO: Think about everything we need to account for here.
        //
        // The pending payloads of the container tags buffer aren't declared here: the trace encoder shares the buffer,
        // and declares its cap once, which bounds the pending bytes of both components.
    }
}

struct ApmStats {
    concentrator: SpanConcentrator,
    flush_interval: Duration,
    agent_env: MetaString,
    agent_hostname: MetaString,
    workload_provider: Option<Arc<dyn WorkloadProvider + Send + Sync>>,
    tag_resolver: Box<dyn ContainerTagsResolver<ClientStatsPayload>>,
    /// Payloads that the resolver has finished with, which wait to be sent. The resolver fills it, and each call that
    /// resolves payloads empties it.
    released: Vec<Released<ClientStatsPayload>>,
    waits_for_container_tags: bool,
    splits: Counter,
    future_clamps: Counter,
    /// Whether stats leave out the container ID of a trace. See [`ApmStatsTransformConfiguration`].
    disable_cid_stats: bool,
    /// Whether stats leave out the process tags of a trace. See [`ApmStatsTransformConfiguration`].
    disable_process_stats: bool,
}

impl ApmStats {
    /// Splits flushed stats into events, counting a split whenever a flush needs more than one event.
    ///
    /// The payloads must already have their container tags resolved, as those returned by [`Self::flush_stats`] and
    /// [`Self::retry_held_stats`] do. Each piece of a divided payload then carries the tags that the payload has after
    /// that resolution, which can differ from the tags it had when the concentrator flushed it.
    fn split_flushed_stats(&self, client_payloads: Vec<ClientStatsPayload>) -> Vec<TraceStats> {
        let events = split_into_trace_stats(client_payloads, MAX_STATS_GROUPS_PER_EVENT);
        if events.len() > 1 {
            self.splits.increment(1);
        }
        events
    }

    /// Returns `true` if the payload needs the tags of its container resolved before it leaves.
    ///
    /// A payload that has no container ID has nothing to resolve. A payload that already has tags skips the lookup,
    /// unless the transform waits for container tags: then the tags that the container has now replace the older ones.
    fn needs_container_tags(&self, payload: &ClientStatsPayload, allows_unbuffered_tag_lookup: bool) -> bool {
        let needs_updated_tags =
            self.waits_for_container_tags || (allows_unbuffered_tag_lookup && payload.tags().is_empty());
        !payload.container_id().is_empty() && needs_updated_tags
    }

    /// Flushes the concentrator and returns the payloads ready to send.
    ///
    /// A payload whose container tags still need resolving goes to the resolver instead. On the final flush, the
    /// resolver releases every payload that it holds.
    fn flush_stats(&mut self, final_flush: bool) -> Vec<ClientStatsPayload> {
        let payloads = self.concentrator.flush_with_lookup_policy(now_nanos(), final_flush);
        self.future_clamps.increment(self.concentrator.drain_future_clamps());

        let now = Instant::now().into_std();
        let mut ready = Vec::new();
        for (payload, allows_unbuffered_tag_lookup) in payloads {
            if self.needs_container_tags(&payload, allows_unbuffered_tag_lookup) {
                let container_id = MetaString::from(payload.container_id());
                self.tag_resolver
                    .submit(&container_id, payload, &estimated_size, now, &mut self.released);
            } else {
                ready.push(payload);
            }
        }
        if final_flush {
            // No payload waits any longer. Send the held payloads with the tags known now.
            self.tag_resolver.flush_all(&mut self.released);
        }
        ready.extend(self.drain_released());
        ready
    }

    /// Returns the held payloads whose container tags resolved since the last retry.
    fn retry_held_stats(&mut self) -> Vec<ClientStatsPayload> {
        self.tag_resolver.tick(Instant::now().into_std(), &mut self.released);
        self.drain_released().collect()
    }

    /// Drains the released payloads, with the tags of their containers applied.
    ///
    /// A payload takes the container's tags in place of its own, and keeps its container ID. A container that the
    /// provider doesn't know has no tags, so its payload loses the tags it carried. This follows
    /// [`enrichStatsWithCtags`](https://github.com/DataDog/datadog-agent/blob/92824ec3d3f4a4c5b0926452999a39df5b4eb850/pkg/trace/writer/stats.go#L186-L194).
    fn drain_released(&mut self) -> impl Iterator<Item = ClientStatsPayload> + '_ {
        self.released.drain(..).map(|released| {
            // A refreshed lookup replaces the snapshot captured during aggregation.
            let mut tags = TagSet::default();
            tags.merge_shared(&released.tags);
            released.item.with_tags(tags)
        })
    }

    fn process_trace(&mut self, trace: &Trace, now: u64) {
        // The client already sent stats for this payload.
        if trace.payload.receiver().client_computed_stats {
            return;
        }

        // The trace-agent weights the stats by the root span it finds with `GetRoot`.
        let root_span = get_root_span(trace.spans());

        let trace_weight = root_span.map(weight).unwrap_or(1.0);

        let process_tags = extract_process_tags(trace, root_span);

        let mut infra_tags = self.build_infra_tags(trace, &process_tags);
        // Trace wire tags are separate from the lookup that supplies stats version fields.
        let legacy_version_tags = if infra_tags.buffered_container_tags_only {
            self.workload_provider
                .as_ref()
                .and_then(|provider| {
                    let id = &infra_tags.container_id;
                    if id.is_empty() {
                        return None;
                    }
                    provider.get_tags_for_entity(&EntityId::Container(id.clone()), OriginTagCardinality::High)
                })
                .map(TagSet::from)
        } else {
            None
        };
        let container_version =
            ContainerVersionData::from_tags(legacy_version_tags.as_ref().unwrap_or(&infra_tags.container_tags));
        let mut payload_key = self.build_payload_key(trace, root_span, &process_tags, container_version);
        self.apply_disabled_stats_dimensions(&mut infra_tags, &mut payload_key);

        // The trace-agent reads the chunk origin, which it sets from the root span before sampling. The trace sampler
        // backfills the chunk origin from the root, before it drops spans, for every trace that reaches the stats.
        let origin = trace.origin.as_ref();

        for span in trace.spans() {
            if let Some(stat_span) = self.concentrator.new_stat_span_from_span(span, trace.ingest_info()) {
                self.concentrator
                    .add_span(&stat_span, trace_weight, &payload_key, &infra_tags, origin, now);
            }
        }
    }

    /// Clears the container ID and the process tags that the `disable_cid_stats` and `disable_process_stats` features
    /// turn off.
    ///
    /// This runs on the payload key as well, so traces that differ only in a cleared dimension share a payload. The
    /// container tags stay: stats keep the tags of a container by its ID, so without an ID they go nowhere.
    fn apply_disabled_stats_dimensions(&self, infra_tags: &mut InfraTags, payload_key: &mut PayloadAggregationKey) {
        if self.disable_cid_stats {
            infra_tags.container_id = MetaString::empty();
            payload_key.container_id = MetaString::empty();
        }
        if self.disable_process_stats {
            infra_tags.process_tags_hash = 0;
            infra_tags.process_tags = MetaString::empty();
            payload_key.process_tags_hash = 0;
        }
    }

    fn build_infra_tags(&self, trace: &Trace, process_tags: &str) -> InfraTags {
        let container_id = trace.payload.container_id.clone();
        if trace.payload.receiver().uses_legacy_otlp_container_tags {
            return InfraTags {
                buffered_container_tags_only: true,
                ..InfraTags::new(container_id, TagSet::default(), process_tags)
            };
        }
        let mut container_tags = if container_id.is_empty() {
            TagSet::default()
        } else {
            // Two resolved tags can be equal, because a tag key can contain a colon. `insert_tag` keeps one of them.
            let mut tags = TagSet::default();
            for tag in trace.payload.resolved_container_tags() {
                tags.insert_tag(tag.clone());
            }
            tags
        };

        if !container_id.is_empty() {
            if let Some(workload_provider) = &self.workload_provider {
                let entity_id = EntityId::Container(container_id.clone());
                if let Some(tags) = workload_provider.get_tags_for_entity(&entity_id, OriginTagCardinality::Low) {
                    container_tags.merge_shared(&tags);
                }
            }
        }

        InfraTags::new(container_id, container_tags, process_tags)
    }

    /// Builds the payload aggregation key of a trace.
    ///
    /// `root_span` is the root span of the trace. `container_version` supplies the version data that the trace itself
    /// leaves empty.
    fn build_payload_key(
        &self, trace: &Trace, root_span: Option<&Span>, process_tags: &str, container_version: ContainerVersionData<'_>,
    ) -> PayloadAggregationKey {
        let payload_env = || {
            // The trace encoder normalizes the payload's env, so stats do the same to keep both on one env.
            let payload_env = normalized_tag_value(&trace.payload.env);
            if !payload_env.is_empty() {
                payload_env
            } else {
                self.agent_env.clone()
            }
        };
        let env = match trace.ingest_info() {
            // OTLP: env fallback order mirrors get_trace_env (Go agent pkg/trace/traceutil/trace.go:GetEnv):
            // root span attrs → all span attrs → trace.payload.env (ADP extension) → agent_env.
            TraceIngestInfo::Otlp { .. } => root_span
                .and_then(|s| {
                    s.attributes
                        .get("env")
                        .and_then(AttributeValue::as_string)
                        .filter(|s| !s.is_empty())
                })
                .cloned()
                .or_else(|| {
                    trace.spans().iter().find_map(|s| {
                        s.attributes
                            .get("env")
                            .and_then(AttributeValue::as_string)
                            .filter(|s| !s.is_empty())
                            .cloned()
                    })
                })
                .unwrap_or_else(payload_env),
            // Datadog traces use the (normalized) tracer payload env, else the agent env, as the trace-agent does.
            TraceIngestInfo::Datadog => payload_env(),
        };

        // OTLP traces use the payload hostname, then the root span's `_dd.hostname`. Datadog traces use only the tracer
        // payload hostname, as the trace-agent does; the decoders promote a v0.x root `_dd.hostname` onto the payload.
        // Both fall back to the agent hostname.
        let tracer_hostname = match trace.ingest_info() {
            TraceIngestInfo::Otlp { .. } => get_tracer_hostname(trace),
            TraceIngestInfo::Datadog => Some(&trace.payload.hostname).filter(|hostname| !hostname.is_empty()),
        };
        let hostname = tracer_hostname.cloned().unwrap_or_else(|| self.agent_hostname.clone());

        // Datadog traces read the version, git commit SHA and language from the tracer payload alone, as the
        // trace-agent does: the `version` and `_dd.git.commit.sha` attributes a v0.x payload's spans
        // keep are ignored. The container's tags fill in what the payload leaves empty.
        let is_datadog = trace.ingest_info() == TraceIngestInfo::Datadog;

        // For OTLP traces, the root span's `version` attribute takes priority: it already prefers the span's version
        // over the resource's. The payload's version comes next, then the container's `version` tag.
        let version = root_span
            .filter(|_| !is_datadog)
            .and_then(|s| {
                s.attributes
                    .get("version")
                    .and_then(AttributeValue::as_string)
                    .filter(|s| !s.is_empty())
            })
            .cloned()
            .unwrap_or_else(|| {
                if !trace.payload.app_version.is_empty() {
                    trace.payload.app_version.clone()
                } else {
                    MetaString::from(container_version.app_version)
                }
            });

        let container_id = if !trace.payload.container_id.is_empty() {
            trace.payload.container_id.clone()
        } else {
            root_span
                .and_then(|s| s.attributes.get("_dd.container_id").and_then(AttributeValue::as_string))
                .cloned()
                .unwrap_or_default()
        };

        // For OTLP traces, the commit SHA set on the tracer payload wins. Then the root span's applies, and then the first
        // other span's, as in `GetGitCommitShaFromTrace` (version.go). Datadog traces carry their tracer payload
        // attributes on the receiver metadata, and a payload SHA that's present wins even when empty, as in the
        // trace-agent. The container's tag comes last.
        let git_commit_sha = if is_datadog {
            trace
                .payload
                .receiver()
                .payload_attributes
                .iter()
                .find(|(key, _)| key == TAG_GIT_COMMIT_SHA)
                .and_then(|(_, value)| value.as_string())
        } else {
            trace
                .attributes
                .get(TAG_GIT_COMMIT_SHA)
                .and_then(AttributeValue::as_string)
                .filter(|s| !s.is_empty())
                .or_else(|| root_span.and_then(span_git_commit_sha))
                .or_else(|| trace.spans().iter().find_map(span_git_commit_sha))
        }
        .cloned()
        .unwrap_or_else(|| MetaString::from(container_version.git_commit_sha));

        let image_tag = root_span
            .and_then(|s| {
                s.attributes
                    .get("_dd.image_tag")
                    .and_then(AttributeValue::as_string)
                    .filter(|s| !s.is_empty())
            })
            .cloned()
            .unwrap_or_else(|| MetaString::from(container_version.image_tag));

        let lang = if is_datadog || !trace.payload.language_name.is_empty() {
            trace.payload.language_name.clone()
        } else {
            root_span
                .and_then(|s| s.attributes.get("language").and_then(AttributeValue::as_string))
                .cloned()
                .unwrap_or_default()
        };

        // The base service comes from the local root span alone, which is the root from before the sampler pruned
        // the trace when there is one, through the registry that peer tags use, so a remapped attribute counts. A trace
        // without one has an empty base service.
        let base_service = trace
            .original_root
            .as_deref()
            .or(root_span)
            .and_then(|root| {
                lookup_string(
                    self.concentrator.registry_snapshot(),
                    &DdSpanAccessor::new(root),
                    Concept::DdBaseService,
                )
            })
            .map(MetaString::from)
            .unwrap_or_default();

        PayloadAggregationKey {
            env,
            hostname,
            version,
            container_id,
            git_commit_sha,
            image_tag,
            lang,
            process_tags_hash: process_tags_hash(process_tags),
            base_service,
        }
    }
}

/// Splits stats payloads into multiple `TraceStats` events, each holding at most `max_entries_per_event` grouped
/// entries. Each event becomes one outer stats payload when it is encoded.
///
/// This happens in two steps:
///
/// 1. A client payload with more than `max_entries_per_event` entries is divided into
///    `ceil(entry_count / max_entries_per_event)` smaller client payloads, which is the fewest that can each stay
///    within the limit. Its entries are dealt out to them round-robin, so they end up evenly sized, and each one
///    keeps its entries in one bucket per time window.
/// 2. The client payloads are then packed into events in order, without being divided again. A new event is started
///    whenever the next client payload would push the current one past the limit.
///
/// A client payload with exactly `max_entries_per_event` entries is not divided. The Datadog Agent's writer rebuilds
/// it into one piece, whether or not other client payloads are in the flush. The piece has the same entries, but it
/// loses the metadata listed on [`split_client_payload`].
///
/// If the stats need more than one event, every event is marked as part of a split flush.
fn split_into_trace_stats(client_payloads: Vec<ClientStatsPayload>, max_entries_per_event: usize) -> Vec<TraceStats> {
    if client_payloads.is_empty() {
        return Vec::new();
    }

    // If the total number of grouped stats entries is below the specified threshold, then we don't do any splitting or
    // collapsing or anything.
    let total_grouped_entries = client_payloads.iter().map(count_grouped_entries).sum::<usize>();
    if total_grouped_entries <= max_entries_per_event {
        return vec![TraceStats::new(client_payloads)];
    }

    // The fewest events these entries can need. Whole client payloads are never divided while packing, so it can take
    // more.
    let mut finished_events = Vec::with_capacity(total_grouped_entries.div_ceil(max_entries_per_event));
    let mut current_client_payloads = Vec::new();
    let mut current_event_entries = 0;

    // Adds a client payload to the event being built, closing that event first if the payload would not fit.
    let mut add_to_event = |client_payload: ClientStatsPayload, entries: usize| {
        if !current_client_payloads.is_empty() && current_event_entries + entries > max_entries_per_event {
            finished_events.push(std::mem::take(&mut current_client_payloads));
            current_event_entries = 0;
        }
        current_client_payloads.push(client_payload);
        current_event_entries += entries;
    };

    for client_payload in client_payloads {
        let client_payload_entries = count_grouped_entries(&client_payload);
        if client_payload_entries <= max_entries_per_event {
            add_to_event(client_payload, client_payload_entries);
        } else {
            for split_payload in split_client_payload(client_payload, max_entries_per_event) {
                let split_payload_entries = count_grouped_entries(&split_payload);
                add_to_event(split_payload, split_payload_entries);
            }
        }
    }

    if !current_client_payloads.is_empty() {
        finished_events.push(current_client_payloads);
    }

    let is_split = finished_events.len() > 1;
    finished_events
        .into_iter()
        .map(|payloads| TraceStats::new(payloads).with_split_payload(is_split))
        .collect()
}

fn count_grouped_entries(client_payload: &ClientStatsPayload) -> usize {
    client_payload.stats().iter().map(|b| b.stats().len()).sum()
}

/// Divides a client payload into `ceil(entry_count / max_entries)` client payloads, so that each holds at most
/// `max_entries` grouped entries.
///
/// Entries are dealt out round-robin, so the resulting payloads differ in size by at most one entry, and each one has
/// a single bucket per time window.
///
/// Each resulting payload keeps the metadata of the client payload, and each bucket keeps the metadata of its source
/// bucket. Only the entries change. The group limit must not change which client or time window the stats belong to.
///
/// The Agent's
/// [`splitPayload`](https://github.com/DataDog/datadog-agent/blob/34beb40867e11e77cb77f7b9c5bcb5c3f51a2386/pkg/trace/writer/stats.go#L377-L435)
/// rebuilds the client payload from a fixed list of fields. That list leaves out the git commit SHA, the image tag, the
/// process tags, the process tags hash, and the bucket time shift. This function keeps them.
///
/// Each piece also keeps the tags that the client payload has when it is divided, and does not resolve them again. The
/// Agent resolves container tags again for a piece that has a container ID but no tags, so it can attach different
/// tags, or drop the container ID if the lookup fails. Both differences are intentional.
fn split_client_payload(mut client_payload: ClientStatsPayload, max_entries: usize) -> Vec<ClientStatsPayload> {
    let total_entries = count_grouped_entries(&client_payload);
    if total_entries <= max_entries {
        return vec![client_payload];
    }

    let payload_count = total_entries.div_ceil(max_entries);
    let mut payload_buckets: Vec<Vec<ClientStatsBucket>> = vec![Vec::new(); payload_count];

    let mut next_entry = 0;
    for mut source_bucket in client_payload.take_stats() {
        let entries = source_bucket.take_stats();

        // Each split payload gets `entries.len() / payload_count` of this bucket's entries, and the first
        // `entries.len() % payload_count` payloads in dealing order get one more, so a new bucket can be sized exactly.
        let base = entries.len() / payload_count;
        let extra = entries.len() % payload_count;
        let first_payload = next_entry % payload_count;

        for entry in entries {
            let payload_index = next_entry % payload_count;
            let buckets = &mut payload_buckets[payload_index];
            next_entry += 1;

            // The source bucket is now empty, so cloning it gives us a new bucket for the same time window.
            let bucket_index = match buckets
                .iter()
                .position(|b| b.start() == source_bucket.start() && b.duration() == source_bucket.duration())
            {
                Some(index) => index,
                None => {
                    let dealing_order = (payload_index + payload_count - first_payload) % payload_count;
                    let capacity = base + usize::from(dealing_order < extra);
                    buckets.push(source_bucket.clone().with_stats(Vec::with_capacity(capacity)));
                    buckets.len() - 1
                }
            };
            buckets[bucket_index].stats_mut().push(entry);
        }
    }

    payload_buckets
        .into_iter()
        .map(|buckets| client_payload.clone().with_stats(buckets))
        .collect()
}

#[async_trait]
impl Transform for ApmStats {
    async fn run(mut self: Box<Self>, mut context: TransformContext) -> Result<(), GenericError> {
        let mut health = context.take_health_handle();

        let mut flush_ticker = interval(self.flush_interval);
        flush_ticker.tick().await;

        // Flushed payloads wait in the resolver for the tags of their container. It retries them on this ticker.
        let mut retry_ticker = interval(RETRY_INTERVAL);
        retry_ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let mut final_flush = false;

        health.mark_ready();
        debug!("APM Stats transform started.");

        loop {
            select! {
                _ = health.live() => continue,

                _ = retry_ticker.tick() => {
                    let ready = self.retry_held_stats();
                    dispatch_stats(&context, self.split_flushed_stats(ready)).await?;
                },

                _ = flush_ticker.tick() => {
                    let was_holding = self.tag_resolver.has_pending();
                    let ready = self.flush_stats(final_flush);
                    if !final_flush && !was_holding && self.tag_resolver.has_pending() {
                        // The first retry comes one interval after a payload started to wait.
                        retry_ticker.reset();
                    }
                    dispatch_stats(&context, self.split_flushed_stats(ready)).await?;

                    if final_flush {
                        debug!("Final APM stats flush complete.");
                        break;
                    }
                },

                maybe_events = context.events().next(), if !final_flush => {
                    match maybe_events {
                        Some(events) => {
                            // Use one peer tag key set and one clock reading for the whole buffer.
                            self.concentrator.refresh_registry();
                            let now = now_nanos();
                            for trace in events.into_events::<Trace>() {
                                self.process_trace(&trace, now);
                            }
                        },
                        None => {
                            // We've reached the end of our input stream, so mark ourselves for a final flush and reset the
                            // interval so it ticks immediately on the next loop iteration.
                            final_flush = true;
                            flush_ticker.reset_immediately();
                            debug!("APM Stats transform stopping, triggering final flush...");
                        }
                    }
                },
            }
        }

        debug!("APM Stats transform stopped.");
        Ok(())
    }
}

/// Sends stats events to the default output.
async fn dispatch_stats(context: &TransformContext, events: Vec<TraceStats>) -> Result<(), GenericError> {
    if events.is_empty() {
        return Ok(());
    }
    debug!(stats_events = events.len(), "Flushing APM stats.");

    let dispatcher = context
        .dispatcher()
        .buffered()
        .error_context("Default output should be available.")?;
    if let Err(e) = dispatcher.send_all(events.into_iter().map(Event::TraceStats)).await {
        error!(error = %e, "Failed to dispatch events.");
    }
    Ok(())
}

/// Estimates the bytes that a stats payload holds while it waits for the tags of its container.
///
/// Each grouped entry counts for the trace-agent's flat estimate, and the additional metric tags of the entry count on
/// top of it, since a tag value is up to 200 bytes.
fn estimated_size(payload: &ClientStatsPayload) -> usize {
    let additional_metric_tags_size: usize = payload
        .stats()
        .iter()
        .flat_map(|bucket| bucket.stats())
        .flat_map(|group| group.additional_metric_tags())
        .map(|tag| size_of::<MetaString>().saturating_add(tag.len()))
        .sum();
    count_grouped_entries(payload)
        .saturating_mul(BYTES_PER_STATS_ENTRY)
        .saturating_add(additional_metric_tags_size)
        .max(BYTES_PER_STATS_ENTRY)
}

/// Returns the current time as nanoseconds since Unix epoch.
fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

/// Returns the non-empty commit SHA of a span.
fn span_git_commit_sha(span: &Span) -> Option<&MetaString> {
    span.attributes
        .get(TAG_GIT_COMMIT_SHA)
        .and_then(AttributeValue::as_string)
        .filter(|sha| !sha.is_empty())
}

/// Extracts the process tags of a trace.
///
/// Datadog traces use the process tags the receiver resolved for their payload, as the trace-agent's V1 stats do. OTLP
/// traces check the attributes of `root_span`, the root span of the trace, then the trace attributes.
fn extract_process_tags(trace: &Trace, root_span: Option<&Span>) -> MetaString {
    if trace.ingest_info() == TraceIngestInfo::Datadog {
        return trace.payload.receiver().process_tags.clone();
    }
    if let Some(span) = root_span {
        if let Some(tags) = span
            .attributes
            .get(TAG_PROCESS_TAGS)
            .and_then(AttributeValue::as_string)
            .filter(|s| !s.is_empty())
        {
            return tags.clone();
        }
    }
    if let Some(AttributeValue::String(tags)) = trace.attributes.get(TAG_PROCESS_TAGS) {
        if !tags.is_empty() {
            return tags.clone();
        }
    }
    MetaString::empty()
}

#[cfg(test)]
mod tests {
    use datadog_agent_apm::semantics::test_util::TestRegistryPublisher;
    use datadog_agent_apm::semantics::{test_util::registry_json, Registry};
    use proptest::prelude::*;
    use saluki_common::collections::FastHashMap;
    use saluki_core::components::test_util::TestComponentDriver;
    use saluki_core::data_model::event::trace::{AttributeValue, ReceiverMetadata, Span, TraceIngestInfo};
    use saluki_core::data_model::event::trace_stats::ClientGroupedStats;
    use saluki_core::data_model::event::trace_stats::ClientStatsBucket;
    use saluki_core::data_model::tags::{SharedTagSet, Tag};
    use saluki_env::workload::providers::TestWorkloadProvider;
    use saluki_metrics::test::TestRecorder;
    use tokio::time::Instant;

    use super::aggregation::BUCKET_DURATION_NS;
    use super::span_concentrator::METRIC_PARTIAL_VERSION;
    use super::*;

    /// Helper to align timestamp to bucket boundary
    fn align_ts(ts: u64, bsize: u64) -> u64 {
        ts - ts % bsize
    }

    /// Returns stats settings carrying the configuration defaults.
    fn stats_configuration(agent_env: AgentEnv) -> ApmStatsTransformConfiguration {
        ApmStatsTransformConfiguration {
            compute_stats_by_span_kind: false,
            bucket_duration: DEFAULT_FLUSH_INTERVAL,
            peer_tags_aggregation: false,
            peer_tags: Vec::new(),
            span_derived_primary_tags: Vec::new(),
            agent_env,
            default_hostname: None,
            workload_provider: None,
            container_tags_buffer: None,
            semantic_registry: SemanticRegistryProvider::default(),
            disable_cid_stats: false,
            disable_process_stats: false,
        }
    }

    #[test]
    fn the_estimated_size_of_pending_stats_grows_with_the_additional_metric_tag_bytes() {
        let group = |tags: &[&str]| {
            ClientGroupedStats::new("svc", "op", "res")
                .with_additional_metric_tags(tags.iter().map(|tag| MetaString::from(*tag)).collect())
        };
        let payload = |groups: Vec<ClientGroupedStats>| {
            ClientStatsPayload::new("host", "env", "1.0").with_stats(vec![ClientStatsBucket::new(0, 1, groups)])
        };
        let long_tag = "k".repeat(205);
        let tag_size = |len: usize| size_of::<MetaString>() + len;

        for (name, payload, expected) in [
            ("no stats", payload(vec![]), BYTES_PER_STATS_ENTRY),
            (
                "no tags",
                payload(vec![group(&[]), group(&[])]),
                2 * BYTES_PER_STATS_ENTRY,
            ),
            (
                "tags of one group",
                payload(vec![group(&["a:1", "b:22"])]),
                BYTES_PER_STATS_ENTRY + tag_size(3) + tag_size(4),
            ),
            (
                "four long tags",
                payload(vec![group(&[&long_tag, &long_tag, &long_tag, &long_tag]), group(&[])]),
                2 * BYTES_PER_STATS_ENTRY + 4 * tag_size(205),
            ),
        ] {
            assert_eq!(estimated_size(&payload), expected, "{name}");
        }
    }

    fn noop_tag_resolver() -> Box<dyn ContainerTagsResolver<ClientStatsPayload>> {
        container_tags::resolver(None, None, &MetricsBuilder::default())
    }

    /// Creates a test span with the given parameters.
    #[allow(clippy::too_many_arguments)]
    fn test_span(
        aligned_now: u64, span_id: u64, parent_id: u64, duration: u64, bucket_offset: u64, service: &str,
        resource: &str, error: i32, meta: Option<FastHashMap<MetaString, MetaString>>,
        metrics: Option<FastHashMap<MetaString, f64>>,
    ) -> Span {
        let bucket_start = aligned_now - bucket_offset * BUCKET_DURATION_NS;
        let start = bucket_start - duration;

        let mut attrs: FastHashMap<MetaString, AttributeValue> = FastHashMap::default();
        if let Some(m) = meta {
            attrs.extend(m.into_iter().map(|(k, v)| (k, AttributeValue::String(v))));
        }
        if let Some(m) = metrics {
            attrs.extend(m.into_iter().map(|(k, v)| (k, AttributeValue::Float(v))));
        }
        Span::new(
            service, "query", resource, "db", span_id, parent_id, start, duration, error,
        )
        .with_attributes(attrs)
    }

    /// Creates a simple measured span for basic tests
    fn make_test_span(service: &str, name: &str, resource: &str) -> Span {
        let mut attrs = FastHashMap::default();
        attrs.insert(MetaString::from("_dd.measured"), AttributeValue::Float(1.0));
        Span::new(service, name, resource, "web", 1, 0, 1000000000, 100000000, 0).with_attributes(attrs)
    }

    /// Creates a top-level span (`parent_id` = 0, has `_top_level` metric)
    fn make_top_level_span(
        aligned_now: u64, span_id: u64, duration: u64, bucket_offset: u64, service: &str, resource: &str, error: i32,
        meta: Option<FastHashMap<MetaString, MetaString>>,
    ) -> Span {
        let mut metrics = FastHashMap::default();
        metrics.insert(MetaString::from("_top_level"), 1.0);
        test_span(
            aligned_now,
            span_id,
            0,
            duration,
            bucket_offset,
            service,
            resource,
            error,
            meta,
            Some(metrics),
        )
    }

    #[tokio::test]
    async fn run_refreshes_peer_tag_keys_before_each_buffer() {
        use saluki_core::components::test_util::TestComponentDriver;

        let now = now_nanos();
        let (publisher, provider) = TestRegistryPublisher::new();
        let config = ApmStatsTransformConfiguration {
            compute_stats_by_span_kind: true,
            peer_tags_aggregation: true,
            semantic_registry: provider,
            ..stats_configuration(AgentEnv::resolve(None, None, &[], &[]))
        };
        let (control, mut outputs) = TestComponentDriver::transform(config)
            .await
            .expect("transform should build");

        // The buffer refresh must see a registry published after construction.
        let remapped = registry_json(
            r#"{"peer.service": {"fallbacks": [
                {"name": "custom.remote.service", "provider": "otel", "type": "string"}]}}"#,
        );
        publisher.accept_registry(
            Registry::from_json(&remapped).expect("remapped registry should parse"),
            "remapped",
        );

        let mut meta = FastHashMap::default();
        meta.insert(MetaString::from("span.kind"), MetaString::from("client"));
        meta.insert(MetaString::from("custom.remote.service"), MetaString::from("billing"));
        let span = make_top_level_span(
            align_ts(now, BUCKET_DURATION_NS),
            1,
            100,
            0,
            "svc",
            "resource",
            0,
            Some(meta),
        );
        control
            .send_event(Event::Trace(Trace::new(
                vec![span],
                TraceIngestInfo::Otlp {
                    receiver_sampling_rate: 1.0,
                },
            )))
            .await;

        // Closing the input makes the run loop flush and stop.
        control.shutdown().await.expect("run should succeed");

        let mut peer_tags = Vec::new();
        for event in outputs.default_output().collect_events().await {
            let Event::TraceStats(stats) = event else { continue };
            for payload in stats.stats() {
                for bucket in payload.stats() {
                    for grouped in bucket.stats() {
                        peer_tags.extend(grouped.peer_tags().iter().map(|tag| tag.to_string()));
                    }
                }
            }
        }
        assert_eq!(peer_tags, ["custom.remote.service:billing"]);
    }

    /// Runs one trace per value through a transform built from `config`, and returns the additional metric tags of
    /// the stats groups that come out, in sorted order.
    async fn additional_metric_tags_of_stats(
        config: ApmStatsTransformConfiguration, values: &[Option<&str>],
    ) -> Vec<Vec<String>> {
        use saluki_core::components::test_util::TestComponentDriver;

        let (control, mut outputs) = TestComponentDriver::transform(config)
            .await
            .expect("the transform should start");
        for (index, value) in values.iter().enumerate() {
            let mut meta = FastHashMap::default();
            if let Some(value) = value {
                meta.insert(MetaString::from("aas.site.name"), MetaString::from(*value));
            }
            let span = make_top_level_span(
                align_ts(now_nanos(), BUCKET_DURATION_NS),
                index as u64 + 1,
                100,
                0,
                "svc",
                "resource",
                0,
                Some(meta),
            );
            control
                .send_event(Event::Trace(Trace::new(vec![span], TraceIngestInfo::Datadog)))
                .await;
        }
        control.shutdown().await.expect("run should succeed");

        let mut tags = Vec::new();
        for event in outputs.default_output().collect_events().await {
            let Event::TraceStats(stats) = event else { continue };
            for grouped in stats
                .stats()
                .iter()
                .flat_map(|payload| payload.stats())
                .flat_map(|bucket| bucket.stats())
            {
                tags.push(
                    grouped
                        .additional_metric_tags()
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                );
            }
        }
        tags.sort();
        tags
    }

    #[tokio::test]
    async fn span_derived_primary_tags_become_stats_dimensions_through_the_configuration() {
        let config = ApmStatsTransformConfiguration {
            span_derived_primary_tags: vec![MetaString::from("aas.site.name")],
            ..stats_configuration(AgentEnv::resolve(None, Some("prod"), &[], &[]))
        };

        let tags = additional_metric_tags_of_stats(config, &[Some("site-a"), Some("site-b"), None]).await;

        assert_eq!(
            tags,
            vec![
                Vec::<String>::new(),
                vec!["aas.site.name:site-a".to_string()],
                vec!["aas.site.name:site-b".to_string()],
            ]
        );
    }

    #[tokio::test]
    async fn without_span_derived_primary_tags_the_stats_have_no_extra_dimensions() {
        let config = stats_configuration(AgentEnv::resolve(None, Some("prod"), &[], &[]));

        let tags = additional_metric_tags_of_stats(config, &[Some("site-a"), Some("site-b"), None]).await;

        assert_eq!(tags, vec![Vec::<String>::new()], "the three spans share one group");
    }

    #[tokio::test]
    async fn traces_without_an_env_aggregate_under_the_agent_env() {
        let agent_env = AgentEnv::resolve(None, Some("Prod"), &[], &[]);
        let config = stats_configuration(agent_env);
        let (control, mut outputs) = TestComponentDriver::transform(config)
            .await
            .expect("the transform should start");

        let span = make_top_level_span(
            align_ts(now_nanos(), BUCKET_DURATION_NS),
            1,
            100,
            0,
            "svc",
            "resource",
            0,
            None,
        );
        control
            .send_event(Event::Trace(Trace::new(vec![span], TraceIngestInfo::Datadog)))
            .await;
        // Shutting down flushes every bucket.
        control.shutdown().await.expect("the transform should stop cleanly");

        let mut envs = Vec::new();
        for event in outputs.default_output().collect_events().await {
            let Event::TraceStats(stats) = event else {
                panic!("unexpected event: {event:?}");
            };
            envs.extend(stats.stats().iter().map(|payload| payload.env().to_string()));
        }
        assert_eq!(envs, ["prod"]);
    }

    #[test]
    fn test_process_trace_creates_stats() {
        let now = now_nanos();

        let concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);
        let mut transform = ApmStats {
            concentrator,
            flush_interval: DEFAULT_FLUSH_INTERVAL,
            agent_env: MetaString::from("none"),
            agent_hostname: MetaString::default(),
            workload_provider: None,
            tag_resolver: noop_tag_resolver(),
            released: Vec::new(),
            waits_for_container_tags: false,
            splits: Counter::noop(),
            future_clamps: Counter::noop(),
            disable_cid_stats: false,
            disable_process_stats: false,
        };

        let span = make_test_span("test-service", "test-operation", "test-resource");
        let trace = Trace::new(vec![span], TraceIngestInfo::Datadog);

        transform.process_trace(&trace, now_nanos());

        // Flush and verify we got stats
        let stats = transform.concentrator.flush(now + BUCKET_DURATION_NS * 2, true);
        assert!(!stats.is_empty(), "Expected stats to be produced");
    }

    fn test_transform(agent_hostname: &str) -> ApmStats {
        ApmStats {
            concentrator: SpanConcentrator::new(true, true, &[], Default::default(), now_nanos()),
            flush_interval: DEFAULT_FLUSH_INTERVAL,
            agent_env: MetaString::from("none"),
            agent_hostname: MetaString::from(agent_hostname),
            workload_provider: None,
            tag_resolver: noop_tag_resolver(),
            released: Vec::new(),
            waits_for_container_tags: false,
            splits: Counter::noop(),
            future_clamps: Counter::noop(),
            disable_cid_stats: false,
            disable_process_stats: false,
        }
    }

    #[test]
    fn process_trace_skips_client_computed_stats() {
        let now = now_nanos();
        let mut transform = test_transform("");

        let span = make_test_span("test-service", "test-operation", "test-resource");
        let mut trace = Trace::new(vec![span], TraceIngestInfo::Datadog);
        trace.payload.receiver = Some(Arc::new(ReceiverMetadata {
            client_computed_stats: true,
            ..ReceiverMetadata::default()
        }));

        transform.process_trace(&trace, now_nanos());

        let stats = transform.concentrator.flush(now + BUCKET_DURATION_NS * 2, true);
        assert!(stats.is_empty(), "client-computed stats must not be recomputed");
    }

    /// Builds a measured span named `svc-{span_id}`, so that each span gets its own stats group.
    fn measured_span(span_id: u64, parent_id: u64, attrs: &[(&str, AttributeValue)]) -> Span {
        let mut attributes = FastHashMap::default();
        attributes.insert(MetaString::from("_dd.measured"), AttributeValue::Float(1.0));
        for (key, value) in attrs {
            attributes.insert(MetaString::from(*key), value.clone());
        }
        let service = format!("svc-{span_id}");
        Span::new(
            service.as_str(),
            "op",
            "res",
            "web",
            span_id,
            parent_id,
            now_nanos(),
            100_000_000,
            0,
        )
        .with_attributes(attributes)
    }

    /// Processes the trace and returns the `(service, hits, synthetics)` of every flushed group, ordered by service.
    fn flushed_groups(trace: &Trace) -> Vec<(String, u64, bool)> {
        let mut transform = test_transform("");
        transform.process_trace(trace, now_nanos());

        let payloads = transform.concentrator.flush(now_nanos() + BUCKET_DURATION_NS * 3, true);
        let mut groups: Vec<_> = payloads
            .iter()
            .flat_map(|payload| payload.stats())
            .flat_map(|bucket| bucket.stats())
            .map(|grouped| (grouped.service().to_string(), grouped.hits(), grouped.synthetics()))
            .collect();
        groups.sort();
        groups
    }

    #[test]
    fn stats_origin_is_the_chunk_origin() {
        // The trace sampler copies the root span origin to the chunk before single-span sampling drops the root, so
        // stats read the chunk origin only. A span `_dd.origin` never counts.
        // (name, chunk origin, [(span_id, parent_id, span has a synthetics `_dd.origin`)], expected synthetics)
        #[allow(clippy::type_complexity)]
        let cases: [(&str, &str, &[(u64, u64, bool)], bool); 6] = [
            ("no origin", "", &[(1, 0, false)], false),
            ("chunk origin", "synthetics-browser", &[(1, 0, false)], true),
            ("span origin is ignored", "", &[(1, 0, true)], false),
            ("ECS sidecar origin", "ecs_managed_instances", &[(1, 0, true)], false),
            // Single-span sampling dropped the root and kept a child.
            (
                "chunk origin of a dropped root",
                "synthetics-browser",
                &[(2, 1, false)],
                true,
            ),
            ("span origin of a kept child is ignored", "", &[(2, 1, true)], false),
        ];

        let otlp = TraceIngestInfo::Otlp {
            receiver_sampling_rate: 1.0,
        };
        for (name, chunk_origin, spans, expected) in cases {
            for ingest_info in [TraceIngestInfo::Datadog, otlp] {
                let spans = spans
                    .iter()
                    .map(|(span_id, parent_id, synthetics)| {
                        let origin = AttributeValue::String(MetaString::from("synthetics-browser"));
                        let attrs = if *synthetics {
                            vec![("_dd.origin", origin)]
                        } else {
                            vec![]
                        };
                        measured_span(*span_id, *parent_id, &attrs)
                    })
                    .collect();
                let mut trace = Trace::new(spans, ingest_info);
                trace.origin = MetaString::from(chunk_origin);

                let groups = flushed_groups(&trace);
                assert!(!groups.is_empty(), "{name} ({ingest_info:?}): no stats");
                for (service, _, synthetics) in groups {
                    assert_eq!(synthetics, expected, "{name} ({ingest_info:?}): {service}");
                }
            }
        }
    }

    #[test]
    fn payload_key_hostname_depends_on_ingest_protocol() {
        let transform = test_transform("agent-host");
        let root_with_hostname = || {
            let mut attrs = FastHashMap::default();
            attrs.insert(
                MetaString::from("_dd.hostname"),
                AttributeValue::String(MetaString::from("root-host")),
            );
            make_test_span("svc", "op", "res").with_attributes(attrs)
        };
        let hostname = |ingest_info, payload_hostname: &str| {
            let mut trace = Trace::new(vec![root_with_hostname()], ingest_info);
            trace.payload.hostname = MetaString::from(payload_hostname);
            transform
                .build_payload_key(
                    &trace,
                    get_root_span(trace.spans()),
                    "",
                    ContainerVersionData::default(),
                )
                .hostname
        };
        let otlp = TraceIngestInfo::Otlp {
            receiver_sampling_rate: 1.0,
        };

        // Datadog traces ignore the root span's `_dd.hostname`, as the trace-agent does.
        assert_eq!(hostname(TraceIngestInfo::Datadog, "payload-host"), "payload-host");
        assert_eq!(hostname(TraceIngestInfo::Datadog, ""), "agent-host");
        // OTLP traces fall back to it when the payload has no hostname.
        assert_eq!(hostname(otlp, "payload-host"), "payload-host");
        assert_eq!(hostname(otlp, ""), "root-host");
    }

    #[test]
    fn test_weight_applied_to_stats() {
        let now = now_nanos();

        let concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);
        let mut transform = ApmStats {
            concentrator,
            flush_interval: DEFAULT_FLUSH_INTERVAL,
            agent_env: MetaString::from("none"),
            agent_hostname: MetaString::default(),
            workload_provider: None,
            tag_resolver: noop_tag_resolver(),
            released: Vec::new(),
            waits_for_container_tags: false,
            splits: Counter::noop(),
            future_clamps: Counter::noop(),
            disable_cid_stats: false,
            disable_process_stats: false,
        };

        // Create a span with 0.5 sample rate (weight = 2.0)
        let mut attrs = FastHashMap::default();
        attrs.insert(MetaString::from("_dd.measured"), AttributeValue::Float(1.0));
        attrs.insert(MetaString::from("_sample_rate"), AttributeValue::Float(0.5));

        let span = Span::new(
            "test-service",
            "test-op",
            "test-resource",
            "web",
            1,
            0,
            now,
            100000000,
            0,
        )
        .with_attributes(attrs);

        let trace = Trace::new(vec![span], TraceIngestInfo::Datadog);
        transform.process_trace(&trace, now_nanos());

        let stats = transform.concentrator.flush(now + BUCKET_DURATION_NS * 2, true);
        assert!(!stats.is_empty());

        // The hits should be weighted (approximately 2 due to 0.5 sample rate)
        let bucket = &stats[0].stats()[0];
        let grouped = &bucket.stats()[0];
        // With stochastic rounding, hits could be 1 or 2, but with weight 2.0 it should round to 2
        assert!(grouped.hits() >= 1, "Expected weighted hits");
    }

    #[test]
    fn stats_weight_comes_from_the_root_span_like_the_trace_agent() {
        // (name, [(span_id, parent_id, sample rate)], expected hits of every span). A rate of 0.5 weighs 2, and 0.25
        // weighs 4.
        #[allow(clippy::type_complexity)]
        let cases: [(&str, &[(u64, u64, f64)], u64); 7] = [
            ("single root", &[(1, 0, 0.5)], 2),
            ("non-root first span", &[(2, 1, 0.25), (1, 0, 0.5)], 2),
            ("two roots use the last", &[(1, 0, 0.5), (2, 0, 0.25)], 4),
            // The root is the span whose parent is not in the trace, not the first span.
            ("no root uses the orphan span", &[(3, 2, 0.25), (2, 9, 0.5)], 2),
            // The root is the same on every run, and the same as the trace sampler picks.
            ("two orphans use the last", &[(1, 8, 0.5), (2, 9, 0.25)], 4),
            // Every parent is in the trace, so the trace-agent falls back to the last span.
            (
                "no root and no orphan uses the last span",
                &[(1, 2, 0.5), (2, 1, 0.25)],
                4,
            ),
            ("a rate of 1 weighs 1", &[(1, 0, 1.0)], 1),
        ];

        for (name, spans, expected_hits) in cases {
            let spans = spans
                .iter()
                .map(|(span_id, parent_id, rate)| {
                    measured_span(*span_id, *parent_id, &[("_sample_rate", AttributeValue::Float(*rate))])
                })
                .collect();
            let trace = Trace::new(spans, TraceIngestInfo::Datadog);

            let groups = flushed_groups(&trace);
            assert!(!groups.is_empty(), "{name}: no stats");
            for (service, hits, _) in groups {
                assert_eq!(hits, expected_hits, "{name}: {service}");
            }
        }
    }

    #[test]
    fn test_force_flush() {
        let now = now_nanos();
        let aligned_now = align_ts(now, BUCKET_DURATION_NS);

        let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);

        // Add a span
        let span = make_top_level_span(aligned_now, 1, 50, 5, "A1", "resource1", 0, None);
        let trace = Trace::new(vec![span], TraceIngestInfo::Datadog);

        let payload_key = PayloadAggregationKey {
            env: MetaString::from("test"),
            hostname: MetaString::from("host"),
            ..Default::default()
        };
        let infra_tags = InfraTags::default();

        for span in trace.spans() {
            if let Some(stat_span) = concentrator.new_stat_span_from_span(span, TraceIngestInfo::Datadog) {
                concentrator.add_span(&stat_span, 1.0, &payload_key, &infra_tags, "", now);
            }
        }

        // ts=0 so that flush always considers buckets not old enough
        let ts: u64 = 0;

        // Without force flush, should skip the bucket
        let stats = concentrator.flush(ts, false);
        assert!(stats.is_empty(), "Non-force flush should return empty");

        // With force flush, should flush buckets regardless of age
        let stats = concentrator.flush(ts, true);
        assert!(!stats.is_empty(), "Force flush should return stats");
        assert_eq!(stats[0].stats().len(), 1, "Should have 1 bucket");
    }

    #[test]
    fn test_ignores_partial_spans() {
        let now = now_nanos();
        let aligned_now = align_ts(now, BUCKET_DURATION_NS);

        let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);

        // Create a partial span (has _dd.partial_version metric)
        let mut metrics = FastHashMap::default();
        metrics.insert(MetaString::from("_top_level"), 1.0);
        metrics.insert(MetaString::from(METRIC_PARTIAL_VERSION), 830604.0);

        let span = test_span(aligned_now, 1, 0, 50, 5, "A1", "resource1", 0, None, Some(metrics));
        let trace = Trace::new(vec![span], TraceIngestInfo::Datadog);

        let payload_key = PayloadAggregationKey {
            env: MetaString::from("test"),
            hostname: MetaString::from("tracer-hostname"),
            ..Default::default()
        };
        let infra_tags = InfraTags::default();

        for span in trace.spans() {
            if let Some(stat_span) = concentrator.new_stat_span_from_span(span, TraceIngestInfo::Datadog) {
                concentrator.add_span(&stat_span, 1.0, &payload_key, &infra_tags, "", now);
            }
        }

        // Partial spans should be ignored
        let stats = concentrator.flush(now + BUCKET_DURATION_NS * 3, true);
        assert!(stats.is_empty(), "Partial spans should be ignored");
    }

    #[test]
    fn test_concentrator_stats_totals() {
        let now = now_nanos();
        let aligned_now = align_ts(now, BUCKET_DURATION_NS);

        // Set oldestTs to allow old buckets
        let oldest_ts = aligned_now - 2 * BUCKET_DURATION_NS;
        let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), oldest_ts);

        // Build spans spread over time windows
        let spans = vec![
            make_top_level_span(aligned_now, 1, 50, 5, "A1", "resource1", 0, None),
            make_top_level_span(aligned_now, 2, 40, 4, "A1", "resource1", 0, None),
            make_top_level_span(aligned_now, 3, 30, 3, "A1", "resource1", 0, None),
            make_top_level_span(aligned_now, 4, 20, 2, "A1", "resource1", 0, None),
            make_top_level_span(aligned_now, 5, 10, 1, "A1", "resource1", 0, None),
            make_top_level_span(aligned_now, 6, 1, 0, "A1", "resource1", 0, None),
        ];

        let payload_key = PayloadAggregationKey {
            env: MetaString::from("none"),
            ..Default::default()
        };
        let infra_tags = InfraTags::default();

        for span in &spans {
            if let Some(stat_span) = concentrator.new_stat_span_from_span(span, TraceIngestInfo::Datadog) {
                concentrator.add_span(&stat_span, 1.0, &payload_key, &infra_tags, "", now);
            }
        }

        // Flush all and collect totals
        let all_stats = concentrator.flush(now + BUCKET_DURATION_NS * 10, true);

        let mut total_duration: u64 = 0;
        let mut total_hits: u64 = 0;
        let mut total_errors: u64 = 0;
        let mut total_top_level_hits: u64 = 0;

        for payload in &all_stats {
            for bucket in payload.stats() {
                for grouped in bucket.stats() {
                    total_duration += grouped.duration();
                    total_hits += grouped.hits();
                    total_errors += grouped.errors();
                    total_top_level_hits += grouped.top_level_hits();
                }
            }
        }

        assert_eq!(total_duration, 50 + 40 + 30 + 20 + 10 + 1, "Wrong total duration");
        assert_eq!(total_hits, 6, "Wrong total hits");
        assert_eq!(total_top_level_hits, 6, "Wrong total top level hits");
        assert_eq!(total_errors, 0, "Wrong total errors");
    }

    #[test]
    fn test_root_tag() {
        let now = now_nanos();
        let aligned_now = align_ts(now, BUCKET_DURATION_NS);

        let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);

        // Root span (parent_id = 0, top_level)
        let mut root_metrics = FastHashMap::default();
        root_metrics.insert(MetaString::from("_top_level"), 1.0);
        let root_span = test_span(
            aligned_now,
            1,
            0,
            40,
            10,
            "A1",
            "resource1",
            0,
            None,
            Some(root_metrics),
        );

        // Non-root but top level span (has _top_level but parent_id != 0)
        let mut top_level_metrics = FastHashMap::default();
        top_level_metrics.insert(MetaString::from("_top_level"), 1.0);
        let top_level_span = test_span(
            aligned_now,
            4,
            1000,
            10,
            10,
            "A1",
            "resource1",
            0,
            None,
            Some(top_level_metrics),
        );

        // Client span (non-root, non-top level, but has span.kind = client)
        let mut client_meta = FastHashMap::default();
        client_meta.insert(MetaString::from("span.kind"), MetaString::from("client"));
        let client_span = test_span(aligned_now, 3, 2, 20, 10, "A1", "resource1", 0, Some(client_meta), None);

        let spans = vec![root_span, top_level_span, client_span];

        let payload_key = PayloadAggregationKey {
            env: MetaString::from("none"),
            ..Default::default()
        };
        let infra_tags = InfraTags::default();

        for span in &spans {
            if let Some(stat_span) = concentrator.new_stat_span_from_span(
                span,
                TraceIngestInfo::Otlp {
                    receiver_sampling_rate: 1.0,
                },
            ) {
                concentrator.add_span(&stat_span, 1.0, &payload_key, &infra_tags, "", now);
            }
        }

        let stats = concentrator.flush(now + BUCKET_DURATION_NS * 20, true);
        assert!(!stats.is_empty(), "Should have stats");

        // Count grouped stats - should be split by IsTraceRoot
        let mut total_grouped = 0;
        let mut root_count = 0;
        let mut non_root_count = 0;

        for payload in &stats {
            for bucket in payload.stats() {
                for grouped in bucket.stats() {
                    total_grouped += 1;
                    match grouped.is_trace_root() {
                        Some(true) => root_count += 1,
                        Some(false) => non_root_count += 1,
                        None => {}
                    }
                }
            }
        }

        // We expect 3 grouped stats:
        // 1. Root span (is_trace_root = true)
        // 2. Non-root top-level span (is_trace_root = false)
        // 3. Client span (is_trace_root = false, span.kind = client)
        assert_eq!(total_grouped, 3, "Expected 3 grouped stats");
        assert_eq!(root_count, 1, "Expected 1 root span");
        assert_eq!(non_root_count, 2, "Expected 2 non-root spans");
    }

    #[test]
    fn test_compute_stats_through_span_kind_check() {
        let now = now_nanos();

        // Test with compute_stats_by_span_kind DISABLED
        {
            let mut concentrator = SpanConcentrator::new(false, true, &[], Default::default(), now);

            let mut attrs = FastHashMap::default();
            attrs.insert(MetaString::from("_top_level"), AttributeValue::Float(1.0));
            let span = Span::new("myservice", "query", "GET /users", "web", 1, 0, now, 500, 0).with_attributes(attrs);

            let payload_key = PayloadAggregationKey {
                env: MetaString::from("test"),
                ..Default::default()
            };
            let infra_tags = InfraTags::default();

            if let Some(stat_span) = concentrator.new_stat_span_from_span(
                &span,
                TraceIngestInfo::Otlp {
                    receiver_sampling_rate: 1.0,
                },
            ) {
                concentrator.add_span(&stat_span, 1.0, &payload_key, &infra_tags, "", now);
            }

            // Client span with span.kind=client but no _top_level or _dd.measured
            // Should NOT produce stats when compute_stats_by_span_kind is disabled
            let mut client_attrs = FastHashMap::default();
            client_attrs.insert(
                MetaString::from("span.kind"),
                AttributeValue::String(MetaString::from("client")),
            );
            let client_span = Span::new("myservice", "postgres.query", "SELECT ...", "db", 2, 1, now, 75, 0)
                .with_attributes(client_attrs);

            if let Some(stat_span) = concentrator.new_stat_span_from_span(
                &client_span,
                TraceIngestInfo::Otlp {
                    receiver_sampling_rate: 1.0,
                },
            ) {
                concentrator.add_span(&stat_span, 1.0, &payload_key, &infra_tags, "", now);
            }

            let stats = concentrator.flush(now + BUCKET_DURATION_NS * 3, true);

            let mut count = 0;
            for payload in &stats {
                for bucket in payload.stats() {
                    count += bucket.stats().len();
                }
            }

            // When disabled, only top_level span gets stats (client span has no top_level/measured)
            assert_eq!(count, 1, "Expected 1 stat when span kind check disabled");
        }

        // Test with compute_stats_by_span_kind ENABLED
        {
            let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);

            let mut attrs = FastHashMap::default();
            attrs.insert(MetaString::from("_top_level"), AttributeValue::Float(1.0));
            let span = Span::new("myservice", "query", "GET /users", "web", 1, 0, now, 500, 0).with_attributes(attrs);

            let payload_key = PayloadAggregationKey {
                env: MetaString::from("test"),
                ..Default::default()
            };
            let infra_tags = InfraTags::default();

            if let Some(stat_span) = concentrator.new_stat_span_from_span(
                &span,
                TraceIngestInfo::Otlp {
                    receiver_sampling_rate: 1.0,
                },
            ) {
                concentrator.add_span(&stat_span, 1.0, &payload_key, &infra_tags, "", now);
            }

            // Client span with span.kind=client
            // SHOULD produce stats when compute_stats_by_span_kind is enabled
            let mut client_attrs = FastHashMap::default();
            client_attrs.insert(
                MetaString::from("span.kind"),
                AttributeValue::String(MetaString::from("client")),
            );
            let client_span = Span::new("myservice", "postgres.query", "SELECT ...", "db", 2, 1, now, 75, 0)
                .with_attributes(client_attrs);

            if let Some(stat_span) = concentrator.new_stat_span_from_span(
                &client_span,
                TraceIngestInfo::Otlp {
                    receiver_sampling_rate: 1.0,
                },
            ) {
                concentrator.add_span(&stat_span, 1.0, &payload_key, &infra_tags, "", now);
            }

            let stats = concentrator.flush(now + BUCKET_DURATION_NS * 3, true);

            let mut count = 0;
            for payload in &stats {
                for bucket in payload.stats() {
                    count += bucket.stats().len();
                }
            }

            // When enabled, both spans get stats
            assert_eq!(count, 2, "Expected 2 stats when span kind check enabled");
        }
    }

    #[test]
    fn test_peer_tags() {
        let now = now_nanos();

        // Test without peer tags aggregation enabled
        {
            let mut concentrator = SpanConcentrator::new(true, false, &[], Default::default(), now);

            let mut attrs = FastHashMap::default();
            attrs.insert(
                MetaString::from("span.kind"),
                AttributeValue::String(MetaString::from("client")),
            );
            attrs.insert(
                MetaString::from("db.instance"),
                AttributeValue::String(MetaString::from("i-1234")),
            );
            attrs.insert(
                MetaString::from("db.system"),
                AttributeValue::String(MetaString::from("postgres")),
            );
            attrs.insert(MetaString::from("_dd.measured"), AttributeValue::Float(1.0));
            let client_span =
                Span::new("myservice", "postgres.query", "SELECT ...", "db", 2, 1, now, 75, 0).with_attributes(attrs);

            let payload_key = PayloadAggregationKey {
                env: MetaString::from("test"),
                ..Default::default()
            };
            let infra_tags = InfraTags::default();

            if let Some(stat_span) = concentrator.new_stat_span_from_span(
                &client_span,
                TraceIngestInfo::Otlp {
                    receiver_sampling_rate: 1.0,
                },
            ) {
                concentrator.add_span(&stat_span, 1.0, &payload_key, &infra_tags, "", now);
            }

            let stats = concentrator.flush(now + BUCKET_DURATION_NS * 3, true);

            // Without peer tags aggregation, peer_tags should be empty
            for payload in &stats {
                for bucket in payload.stats() {
                    for grouped in bucket.stats() {
                        assert!(
                            grouped.peer_tags().is_empty(),
                            "Peer tags should be empty when peer_tags_aggregation is false"
                        );
                    }
                }
            }
        }

        // Test with peer tags aggregation enabled
        {
            // Note: BASE_PEER_TAGS already includes db.instance and db.system
            let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);

            let mut attrs = FastHashMap::default();
            attrs.insert(
                MetaString::from("span.kind"),
                AttributeValue::String(MetaString::from("client")),
            );
            attrs.insert(
                MetaString::from("db.instance"),
                AttributeValue::String(MetaString::from("i-1234")),
            );
            attrs.insert(
                MetaString::from("db.system"),
                AttributeValue::String(MetaString::from("postgres")),
            );
            attrs.insert(
                MetaString::from("db.system.name"),
                AttributeValue::String(MetaString::from("postgres")),
            );
            attrs.insert(MetaString::from("_dd.measured"), AttributeValue::Float(1.0));
            let client_span =
                Span::new("myservice", "postgres.query", "SELECT ...", "db", 2, 1, now, 75, 0).with_attributes(attrs);

            let payload_key = PayloadAggregationKey {
                env: MetaString::from("test"),
                ..Default::default()
            };
            let infra_tags = InfraTags::default();

            if let Some(stat_span) = concentrator.new_stat_span_from_span(
                &client_span,
                TraceIngestInfo::Otlp {
                    receiver_sampling_rate: 1.0,
                },
            ) {
                concentrator.add_span(&stat_span, 1.0, &payload_key, &infra_tags, "", now);
            }

            let stats = concentrator.flush(now + BUCKET_DURATION_NS * 3, true);

            // With peer tags aggregation, client span should have peer_tags
            let mut found_client_with_peer_tags = false;
            for payload in &stats {
                for bucket in payload.stats() {
                    for grouped in bucket.stats() {
                        if grouped.resource() == "SELECT ..." {
                            assert!(!grouped.peer_tags().is_empty(), "Client span should have peer tags");
                            // The exported order is the Agent's: sorted as `key:value` strings, so `.` precedes `:`.
                            let peer_tags: Vec<&str> = grouped.peer_tags().iter().map(|s| s.as_ref()).collect();
                            assert_eq!(
                                peer_tags,
                                ["db.instance:i-1234", "db.system.name:postgres", "db.system:postgres"]
                            );
                            found_client_with_peer_tags = true;
                        }
                    }
                }
            }
            assert!(
                found_client_with_peer_tags,
                "Should have found client span with peer tags"
            );
        }
    }

    #[test]
    fn test_concentrator_oldest_ts() {
        let now = now_nanos();
        let aligned_now = align_ts(now, BUCKET_DURATION_NS);

        // Test "cold" scenario - all spans in the past should end up in current bucket
        {
            // Start concentrator at current time (cold start)
            let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);

            // Build spans spread over many time windows (all in the past)
            let spans = vec![
                make_top_level_span(aligned_now, 1, 50, 5, "A1", "resource1", 0, None),
                make_top_level_span(aligned_now, 2, 40, 4, "A1", "resource1", 0, None),
                make_top_level_span(aligned_now, 3, 30, 3, "A1", "resource1", 0, None),
                make_top_level_span(aligned_now, 4, 20, 2, "A1", "resource1", 0, None),
                make_top_level_span(aligned_now, 5, 10, 1, "A1", "resource1", 0, None),
                make_top_level_span(aligned_now, 6, 1, 0, "A1", "resource1", 0, None),
            ];

            let payload_key = PayloadAggregationKey {
                env: MetaString::from("none"),
                ..Default::default()
            };
            let infra_tags = InfraTags::default();

            for span in &spans {
                if let Some(stat_span) = concentrator.new_stat_span_from_span(span, TraceIngestInfo::Datadog) {
                    concentrator.add_span(&stat_span, 1.0, &payload_key, &infra_tags, "", now);
                }
            }

            // Flush multiple times without force
            let mut flush_time = now;
            let buffer_len = 2; // DEFAULT_BUFFER_LEN

            for _ in 0..buffer_len {
                let stats = concentrator.flush(flush_time, false);
                assert!(stats.is_empty(), "Should not flush before buffer fills");
                flush_time += BUCKET_DURATION_NS;
            }

            // After buffer_len flushes, should get aggregated stats
            let stats = concentrator.flush(flush_time, false);
            assert!(!stats.is_empty(), "Should flush after buffer fills");

            // All spans should be aggregated into one bucket (oldest bucket aggregates old data)
            let mut total_hits: u64 = 0;
            let mut total_duration: u64 = 0;
            for payload in &stats {
                for bucket in payload.stats() {
                    for grouped in bucket.stats() {
                        total_hits += grouped.hits();
                        total_duration += grouped.duration();
                    }
                }
            }

            assert_eq!(total_hits, 6, "All 6 spans should be counted");
            assert_eq!(
                total_duration,
                50 + 40 + 30 + 20 + 10 + 1,
                "Total duration should match"
            );
        }
    }

    #[test]
    fn test_compute_stats_for_span_kind() {
        use super::span_concentrator::compute_stats_for_span_kind;

        // Valid span kinds (case insensitive)
        assert!(compute_stats_for_span_kind("server"));
        assert!(compute_stats_for_span_kind("consumer"));
        assert!(compute_stats_for_span_kind("client"));
        assert!(compute_stats_for_span_kind("producer"));

        // Uppercase
        assert!(compute_stats_for_span_kind("SERVER"));
        assert!(compute_stats_for_span_kind("CONSUMER"));
        assert!(compute_stats_for_span_kind("CLIENT"));
        assert!(compute_stats_for_span_kind("PRODUCER"));

        // Mixed case
        assert!(compute_stats_for_span_kind("SErVER"));
        assert!(compute_stats_for_span_kind("COnSUMER"));
        assert!(compute_stats_for_span_kind("CLiENT"));
        assert!(compute_stats_for_span_kind("PRoDUCER"));

        // Invalid span kinds
        assert!(!compute_stats_for_span_kind("internal"));
        assert!(!compute_stats_for_span_kind("INTERNAL"));
        assert!(!compute_stats_for_span_kind("INtERNAL"));
        assert!(!compute_stats_for_span_kind(""));
    }

    #[test]
    fn test_extract_process_tags() {
        let otlp = TraceIngestInfo::Otlp {
            receiver_sampling_rate: 1.0,
        };
        let span_with_process_tags = |tags: &str| {
            let mut attrs = FastHashMap::default();
            attrs.insert(
                MetaString::from(TAG_PROCESS_TAGS),
                AttributeValue::String(MetaString::from(tags)),
            );
            Span::default().with_attributes(attrs)
        };

        let extract = |trace: &Trace| extract_process_tags(trace, get_root_span(trace.spans()));

        // OTLP: no process tags, then the root span's, then an empty value, then no spans.
        assert!(extract(&Trace::new(vec![Span::default()], otlp)).is_empty());
        assert_eq!(
            extract(&Trace::new(vec![span_with_process_tags("a:1,b:2,c:3")], otlp)),
            "a:1,b:2,c:3"
        );
        assert!(extract(&Trace::new(vec![span_with_process_tags("")], otlp)).is_empty());
        assert!(extract(&Trace::new(vec![], otlp)).is_empty());

        // Datadog traces use the receiver's process tags, not the root span's, as the trace-agent's V1 stats do.
        let mut trace = Trace::new(vec![span_with_process_tags("from:span")], TraceIngestInfo::Datadog);
        assert!(extract(&trace).is_empty());
        trace.payload.receiver = Some(Arc::new(ReceiverMetadata {
            process_tags: MetaString::from("from:receiver"),
            ..ReceiverMetadata::new()
        }));
        assert_eq!(extract(&trace), "from:receiver");
    }

    #[test]
    fn datadog_traces_aggregate_under_the_payload_env_not_the_span_env() {
        let now = now_nanos();
        let transform = ApmStats {
            concentrator: SpanConcentrator::new(true, true, &[], Default::default(), now),
            flush_interval: DEFAULT_FLUSH_INTERVAL,
            agent_env: MetaString::from("agent-env"),
            agent_hostname: MetaString::default(),
            workload_provider: None,
            tag_resolver: noop_tag_resolver(),
            released: Vec::new(),
            waits_for_container_tags: false,
            splits: Counter::noop(),
            future_clamps: Counter::noop(),
            disable_cid_stats: false,
            disable_process_stats: false,
        };
        let mut attrs = FastHashMap::default();
        attrs.insert(
            MetaString::from("env"),
            AttributeValue::String(MetaString::from("span-env")),
        );
        let env_of = |ingest_info, payload_env: &str| {
            let mut trace = Trace::new(vec![Span::default().with_attributes(attrs.clone())], ingest_info);
            trace.payload.env = MetaString::from(payload_env);
            transform
                .build_payload_key(
                    &trace,
                    get_root_span(trace.spans()),
                    "",
                    ContainerVersionData::default(),
                )
                .env
        };
        let otlp = TraceIngestInfo::Otlp {
            receiver_sampling_rate: 1.0,
        };

        assert_eq!(env_of(TraceIngestInfo::Datadog, "payload-env"), "payload-env");
        assert_eq!(env_of(TraceIngestInfo::Datadog, ""), "agent-env");
        assert_eq!(env_of(otlp, "payload-env"), "span-env");
    }

    #[test]
    fn test_process_tags_hash_computation() {
        use super::aggregation::process_tags_hash;

        // Empty string should return 0
        assert_eq!(process_tags_hash(""), 0);

        // Same tags should produce same hash
        let hash1 = process_tags_hash("a:1,b:2,c:3");
        let hash2 = process_tags_hash("a:1,b:2,c:3");
        assert_eq!(hash1, hash2);

        // Different tags should produce different hash
        let hash3 = process_tags_hash("a:1,b:2");
        assert_ne!(hash1, hash3);
    }

    // Helper to create a ClientGroupedStats for testing
    fn make_grouped_stats(service: &str, resource: &str) -> ClientGroupedStats {
        ClientGroupedStats::new(service, "operation", resource)
            .with_hits(1)
            .with_duration(100)
    }

    // Helper to create a ClientStatsBucket with N stats
    fn make_bucket_with_stats(n: usize) -> ClientStatsBucket {
        let stats: Vec<ClientGroupedStats> = (0..n)
            .map(|i| make_grouped_stats("service", &format!("resource-{}", i)))
            .collect();
        ClientStatsBucket::new(1000, 10_000_000_000, stats)
    }

    // Helper to create a ClientStatsPayload with specified buckets
    fn make_payload_with_buckets(hostname: &str, buckets: Vec<ClientStatsBucket>) -> ClientStatsPayload {
        ClientStatsPayload::new(hostname, "test-env", "1.0.0")
            .with_stats(buckets)
            .with_container_id("container-123")
            .with_lang("rust")
    }

    // Helper to count total ClientGroupedStats across all payloads in a TraceStats
    fn count_grouped_stats(trace_stats: &TraceStats) -> usize {
        trace_stats
            .stats()
            .iter()
            .flat_map(|p| p.stats())
            .map(|b| b.stats().len())
            .sum()
    }

    #[test]
    fn test_split_into_trace_stats_empty_input() {
        let result = split_into_trace_stats(vec![], 100);
        assert!(result.is_empty());
    }

    #[test]
    fn test_split_into_trace_stats_no_split_needed() {
        // 50 stats with max 100 - no split needed
        let bucket = make_bucket_with_stats(50);
        let payload = make_payload_with_buckets("host1", vec![bucket]);

        let result = split_into_trace_stats(vec![payload], 100);

        assert_eq!(result.len(), 1);
        assert_eq!(count_grouped_stats(&result[0]), 50);
    }

    #[test]
    fn test_split_into_trace_stats_exact_threshold() {
        // Exactly 100 stats with max 100 - no split needed
        let bucket = make_bucket_with_stats(100);
        let payload = make_payload_with_buckets("host1", vec![bucket]);

        let result = split_into_trace_stats(vec![payload], 100);

        assert_eq!(result.len(), 1);
        assert_eq!(count_grouped_stats(&result[0]), 100);
    }

    #[test]
    fn test_split_into_trace_stats_splits_single_bucket() {
        // 250 stats in one bucket with max 100 - should split into 3 evenly sized TraceStats
        let bucket = make_bucket_with_stats(250);
        let payload = make_payload_with_buckets("host1", vec![bucket]);

        let result = split_into_trace_stats(vec![payload], 100);

        assert_eq!(result.len(), 3);
        assert_eq!(count_grouped_stats(&result[0]), 84);
        assert_eq!(count_grouped_stats(&result[1]), 83);
        assert_eq!(count_grouped_stats(&result[2]), 83);

        // Total should be preserved
        let total: usize = result.iter().map(count_grouped_stats).sum();
        assert_eq!(total, 250);
    }

    #[test]
    fn test_split_into_trace_stats_splits_across_payloads() {
        // Two payloads with 60 stats each, max 100 - each payload stays whole, so we get 2 TraceStats
        let payload1 = make_payload_with_buckets("host1", vec![make_bucket_with_stats(60)]);
        let payload2 = make_payload_with_buckets("host2", vec![make_bucket_with_stats(60)]);

        let result = split_into_trace_stats(vec![payload1, payload2], 100);

        assert_eq!(result.len(), 2);
        assert_eq!(count_grouped_stats(&result[0]), 60);
        assert_eq!(count_grouped_stats(&result[1]), 60);
    }

    #[test]
    fn test_split_into_trace_stats_splits_single_payload_multiple_buckets() {
        // One payload with two buckets (70 + 80 = 150 stats), max 100
        let bucket1 = make_bucket_with_stats(70);
        let bucket2 = make_bucket_with_stats(80);
        let payload = make_payload_with_buckets("host1", vec![bucket1, bucket2]);

        let result = split_into_trace_stats(vec![payload], 100);

        assert_eq!(result.len(), 2);
        let total: usize = result.iter().map(count_grouped_stats).sum();
        assert_eq!(total, 150);
    }

    /// Returns a client payload that sets every client field to a non-default value, with one bucket that has
    /// non-default metadata. The client's string fields depend on `name`, so two clients
    /// never share one. The sequence, the process tags hash, and the bucket's start, duration, and time shift are the
    /// same for every client.
    fn make_client_with_metadata(name: &str, groups: usize) -> ClientStatsPayload {
        let stats = (0..groups)
            .map(|i| make_grouped_stats(name, &format!("resource-{}", i)))
            .collect();
        let bucket = ClientStatsBucket::new(7_000_000_000, 10_000_000_000, stats).with_agent_time_shift(-42);
        ClientStatsPayload::new(format!("{name}-host"), format!("{name}-env"), format!("{name}-version"))
            .with_stats(vec![bucket])
            .with_lang(format!("{name}-lang"))
            .with_tracer_version(format!("{name}-tracer"))
            .with_runtime_id(format!("{name}-runtime"))
            .with_sequence(17)
            .with_agent_aggregation(format!("{name}-aggregation"))
            .with_service(format!("{name}-service"))
            .with_container_id(format!("{name}-container"))
            .with_tags(TagSet::from_iter([format!("{name}:tag").as_str().into()]))
            .with_git_commit_sha(format!("{name}-sha"))
            .with_image_tag(format!("{name}-image"))
            .with_process_tags_hash(12345)
            .with_process_tags(format!("{name}:process"))
    }

    /// Returns the payload with the entries of all its buckets removed, which leaves its metadata and that of its
    /// buckets.
    fn without_entries(mut payload: ClientStatsPayload) -> ClientStatsPayload {
        let buckets = payload
            .take_stats()
            .into_iter()
            .map(|bucket| bucket.with_stats(Vec::new()))
            .collect();
        payload.with_stats(buckets)
    }

    #[test]
    fn test_split_into_trace_stats_preserves_metadata() {
        let max = MAX_STATS_GROUPS_PER_EVENT;

        // A client payload over the limit is divided, and every piece keeps the client and bucket metadata.
        let divided = make_client_with_metadata("divided", max + 1);
        let result = split_into_trace_stats(vec![divided.clone()], max);

        assert_eq!(result.len(), 2);
        assert!(result.iter().all(|event| event.is_split_payload()));
        let pieces: Vec<_> = result.iter().flat_map(|event| event.stats()).collect();
        assert_eq!(pieces.len(), 2);
        for piece in &pieces {
            assert_eq!(without_entries((*piece).clone()), without_entries(divided.clone()));
        }
        assert_eq!(
            pieces.iter().map(|piece| count_grouped_entries(piece)).sum::<usize>(),
            max + 1
        );

        // A client payload at the limit stays whole. Another client payload still needs a second event.
        let whole = make_client_with_metadata("whole", max);
        let other = make_client_with_metadata("other", 1);
        let result = split_into_trace_stats(vec![whole.clone(), other.clone()], max);

        assert_eq!(result.len(), 2);
        assert!(result.iter().all(|event| event.is_split_payload()));
        assert_eq!(result[0].stats(), [whole]);
        assert_eq!(result[1].stats(), [other]);
    }

    #[test]
    fn test_split_into_trace_stats_preserves_bucket_metadata() {
        // Create a bucket with specific start/duration/time_shift
        let stats: Vec<ClientGroupedStats> = (0..150)
            .map(|i| make_grouped_stats("svc", &format!("res-{}", i)))
            .collect();
        let bucket = ClientStatsBucket::new(999_000_000, 10_000_000_000, stats).with_agent_time_shift(42);
        let payload = make_payload_with_buckets("host1", vec![bucket]);

        let result = split_into_trace_stats(vec![payload], 100);

        // All split buckets should have the same start/duration/time_shift
        for trace_stats in &result {
            for p in trace_stats.stats() {
                for b in p.stats() {
                    assert_eq!(b.start(), 999_000_000);
                    assert_eq!(b.duration(), 10_000_000_000);
                    assert_eq!(b.agent_time_shift(), 42);
                }
            }
        }
    }

    #[test]
    fn test_split_into_trace_stats_handles_empty_bucket() {
        let empty_bucket = ClientStatsBucket::new(1000, 10_000_000_000, vec![]);
        let payload = make_payload_with_buckets("host1", vec![empty_bucket]);

        let result = split_into_trace_stats(vec![payload], 100);

        assert_eq!(result.len(), 1);
        assert_eq!(count_grouped_stats(&result[0]), 0);
    }

    #[test]
    fn test_split_into_trace_stats_large_split() {
        // 10,000 stats with max 4000 - should produce 3 evenly sized TraceStats
        let bucket = make_bucket_with_stats(10_000);
        let payload = make_payload_with_buckets("host1", vec![bucket]);

        let result = split_into_trace_stats(vec![payload], 4000);

        assert_eq!(result.len(), 3);
        assert_eq!(count_grouped_stats(&result[0]), 3334);
        assert_eq!(count_grouped_stats(&result[1]), 3333);
        assert_eq!(count_grouped_stats(&result[2]), 3333);
    }

    #[test]
    fn split_flushed_stats_counts_one_split_per_split_flush() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let now = now_nanos();
        let transform = ApmStats {
            concentrator: SpanConcentrator::new(true, true, &[], Default::default(), now),
            flush_interval: DEFAULT_FLUSH_INTERVAL,
            agent_env: MetaString::default(),
            agent_hostname: MetaString::default(),
            workload_provider: None,
            tag_resolver: noop_tag_resolver(),
            released: Vec::new(),
            waits_for_container_tags: false,
            splits: MetricsBuilder::default().register_counter("component_stats_splits_total"),
            future_clamps: Counter::noop(),
            disable_cid_stats: false,
            disable_process_stats: false,
        };
        let flush = |groups: usize| vec![make_payload_with_buckets("host1", vec![make_bucket_with_stats(groups)])];

        // A flush that fits in one event is not a split.
        assert_eq!(
            transform.split_flushed_stats(flush(MAX_STATS_GROUPS_PER_EVENT)).len(),
            1
        );
        assert_eq!(recorder.counter("component_stats_splits_total"), Some(0));

        // A flush is counted once however many events it splits into.
        assert_eq!(transform.split_flushed_stats(flush(9000)).len(), 3);
        assert_eq!(transform.split_flushed_stats(flush(4001)).len(), 2);
        assert_eq!(recorder.counter("component_stats_splits_total"), Some(2));
    }

    #[test]
    fn split_into_trace_stats_marks_and_balances_by_group_count() {
        // The sizes the backend sees for a single client payload, using the production limit.
        let cases: [(usize, &[usize]); 4] = [
            (1, &[1]),
            (4000, &[4000]),
            (4001, &[2001, 2000]),
            (9000, &[3000, 3000, 3000]),
        ];
        for (groups, expected) in cases {
            let payload = make_payload_with_buckets("host1", vec![make_bucket_with_stats(groups)]);

            let result = split_into_trace_stats(vec![payload], MAX_STATS_GROUPS_PER_EVENT);

            let sizes: Vec<usize> = result.iter().map(count_grouped_stats).collect();
            assert_eq!(sizes, expected, "unexpected event sizes for {groups} groups");
            for event in &result {
                assert_eq!(
                    event.is_split_payload(),
                    expected.len() > 1,
                    "split flag for {groups} groups"
                );
            }
        }
    }

    #[test]
    fn split_into_trace_stats_balances_entries_with_one_bucket_per_window() {
        // 15 entries over three buckets of the same time window, max 12: two events of 8 and 7 entries, each with a
        // single client payload holding a single bucket.
        let buckets = vec![
            make_bucket_with_stats(5),
            make_bucket_with_stats(5),
            make_bucket_with_stats(5),
        ];
        let payload = make_payload_with_buckets("host1", buckets);

        let result = split_into_trace_stats(vec![payload.clone()], 12);

        assert_eq!(result.len(), 2);
        for (event, expected_entries) in result.iter().zip([8, 7]) {
            assert!(event.is_split_payload());
            assert_eq!(event.stats().len(), 1);
            assert_eq!(event.stats()[0].stats().len(), 1);
            assert_eq!(count_grouped_stats(event), expected_entries);

            let metadata_only = event.stats()[0].clone().with_stats(Vec::new());
            assert_eq!(metadata_only, payload.clone().with_stats(Vec::new()));
        }
    }

    #[test]
    fn split_into_trace_stats_keeps_one_bucket_per_window_for_each_split_payload() {
        // Two windows of 300 entries each, max 400: two split payloads, each holding one bucket for each window.
        let window_a = ClientStatsBucket::new(
            1000,
            10,
            (0..300).map(|i| make_grouped_stats("a", &i.to_string())).collect(),
        );
        let window_b = ClientStatsBucket::new(
            2000,
            10,
            (0..300).map(|i| make_grouped_stats("b", &i.to_string())).collect(),
        );
        let payload = make_payload_with_buckets("host1", vec![window_a, window_b]);

        let result = split_into_trace_stats(vec![payload], 400);

        assert_eq!(result.len(), 2);
        for event in &result {
            assert_eq!(event.stats().len(), 1);
            let windows: Vec<(u64, u64)> = event.stats()[0]
                .stats()
                .iter()
                .map(|b| (b.start(), b.duration()))
                .collect();
            assert_eq!(windows, [(1000, 10), (2000, 10)]);
            assert_eq!(count_grouped_stats(event), 300);
        }
    }

    #[test]
    fn split_into_trace_stats_no_split_leaves_buckets_and_flag_unset() {
        let buckets = vec![
            make_bucket_with_stats(5),
            make_bucket_with_stats(5),
            make_bucket_with_stats(5),
        ];
        let payload = make_payload_with_buckets("host1", buckets);

        let result = split_into_trace_stats(vec![payload], 1337);

        assert_eq!(result.len(), 1);
        assert!(!result[0].is_split_payload());
        let bucket_sizes: Vec<usize> = result[0].stats()[0].stats().iter().map(|b| b.stats().len()).collect();
        assert_eq!(bucket_sizes, [5, 5, 5]);
    }

    // Property test strategies

    /// Strategy to generate arbitrary ClientGroupedStats.
    fn arb_grouped_stats() -> impl Strategy<Value = ClientGroupedStats> {
        (0..100u64, 0..1000u64).prop_map(|(hits, duration)| {
            ClientGroupedStats::new("service", "operation", "resource")
                .with_hits(hits)
                .with_duration(duration)
        })
    }

    /// Strategy to generate a bucket with 0..=max_stats_per_bucket grouped stats.
    fn arb_bucket(max_stats_per_bucket: usize) -> impl Strategy<Value = ClientStatsBucket> {
        proptest::collection::vec(arb_grouped_stats(), 0..=max_stats_per_bucket)
            .prop_map(|stats| ClientStatsBucket::new(1000, 10_000_000_000, stats))
    }

    /// Strategy to generate a payload with 1..=max_buckets buckets.
    fn arb_payload(max_buckets: usize, max_stats_per_bucket: usize) -> impl Strategy<Value = ClientStatsPayload> {
        proptest::collection::vec(arb_bucket(max_stats_per_bucket), 1..=max_buckets)
            .prop_map(|buckets| ClientStatsPayload::new("host", "env", "1.0.0").with_stats(buckets))
    }

    /// Strategy to generate test inputs for the split function.
    ///
    /// Parameters:
    /// - `num_payloads`: 1..=10
    /// - `num_buckets_per_payload`: 1..=5
    /// - `num_stats_per_bucket`: 0..=500
    /// - `max_entries_per_event`: 1..=1000 (never zero)
    fn arb_split_inputs() -> impl Strategy<Value = (Vec<ClientStatsPayload>, usize)> {
        let payloads_strategy = proptest::collection::vec(arb_payload(5, 500), 1..=10);
        let max_entries_strategy = 1..=1000usize;

        (payloads_strategy, max_entries_strategy)
    }

    // Mirrors Go agent behavior: for OTLP traces the version on the root span's meta["version"]
    // (set with span-over-resource precedence by otel_span_to_dd_span) should win over the
    // resource-level version carried in payload.app_version.
    // See: pkg/trace/version/version.go:GetAppVersionFromTrace and pkg/trace/api/otlp.go.
    #[test]
    fn test_version_span_beats_resource_for_otlp() {
        let now = now_nanos();
        let concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);
        let transform = ApmStats {
            concentrator,
            flush_interval: DEFAULT_FLUSH_INTERVAL,
            agent_env: MetaString::default(),
            agent_hostname: MetaString::default(),
            workload_provider: None,
            tag_resolver: noop_tag_resolver(),
            released: Vec::new(),
            waits_for_container_tags: false,
            splits: Counter::noop(),
            future_clamps: Counter::noop(),
            disable_cid_stats: false,
            disable_process_stats: false,
        };

        // Root span carries a span-level version attribute (set by otel_span_to_dd_span with
        // span-over-resource precedence).
        let mut attrs = FastHashMap::default();
        attrs.insert(
            MetaString::from("version"),
            AttributeValue::String(MetaString::from("span-v2")),
        );
        let root_span = Span::new("svc", "op", "res", "web", 1, 0, now, 1_000_000, 0).with_attributes(attrs);

        let otlp = TraceIngestInfo::Otlp {
            receiver_sampling_rate: 1.0,
        };
        let mut trace = Trace::new(vec![root_span], otlp);
        // Simulate OTLP resource extraction: payload.app_version comes from resource attrs only.
        trace.payload.app_version = MetaString::from("resource-v1");

        let key = transform.build_payload_key(
            &trace,
            get_root_span(trace.spans()),
            "",
            ContainerVersionData::default(),
        );

        // The Go agent resolves version from root_span.meta["version"] first, which carries
        // span-over-resource precedence. The span attribute ("span-v2") must win.
        assert_eq!(
            key.version.as_ref(),
            "span-v2",
            "span-level version must take precedence over resource-level payload.app_version for OTLP traces"
        );
    }

    // Span conversion extracts no peer tag keys of its own, so a peer tag set only on the OTLP resource reaches span
    // meta through the generic resource-attribute loop, and the concentrator reads it from there.
    #[test]
    fn peer_tag_set_only_on_otlp_resource_reaches_stats() {
        use otlp_protos::opentelemetry::proto::common::v1::{any_value::Value, AnyValue, KeyValue};
        use otlp_protos::opentelemetry::proto::resource::v1::Resource;
        use otlp_protos::opentelemetry::proto::trace::v1::span::SpanKind;
        use otlp_protos::opentelemetry::proto::trace::v1::{ResourceSpans, ScopeSpans, Span as OtlpSpan};
        use saluki_core::data_model::event::Event;

        use crate::common::otlp::origin::OtlpOriginTagResolver;
        use crate::common::otlp::traces::translator::{traces_settings, OtlpTracesTranslator};
        use crate::common::otlp::Metrics;

        let now = now_nanos();
        let client_span = OtlpSpan {
            trace_id: vec![1; 16],
            span_id: vec![2; 8],
            name: "SELECT ...".to_string(),
            kind: SpanKind::Client as i32,
            start_time_unix_nano: now - 1_000_000,
            end_time_unix_nano: now,
            ..Default::default()
        };
        let resource_spans = ResourceSpans {
            resource: Some(Resource {
                attributes: vec![KeyValue {
                    key: "db.instance".to_string(),
                    value: Some(AnyValue {
                        value: Some(Value::StringValue("i-1234".to_string())),
                    }),
                }],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                spans: vec![client_span],
                ..Default::default()
            }],
            ..Default::default()
        };

        let mut translator = OtlpTracesTranslator::new(
            traces_settings(),
            5000,
            SemanticRegistryProvider::default(),
            OtlpOriginTagResolver::new(Arc::new(TestWorkloadProvider::new())),
        );
        let trace = translator
            .translate_spans(resource_spans, &Metrics::for_tests(), false)
            .find_map(Event::try_into_trace)
            .expect("the client span should translate into a trace");
        let span = &trace.spans()[0];
        assert_eq!(
            span.attributes.get("db.instance").and_then(AttributeValue::as_string),
            Some(&MetaString::from("i-1234")),
            "a resource-only peer tag must reach span meta"
        );

        let mut concentrator = SpanConcentrator::new(true, true, &[], Default::default(), now);
        let payload_key = PayloadAggregationKey {
            env: MetaString::from("test"),
            ..Default::default()
        };
        let stat_span = concentrator
            .new_stat_span_from_span(span, trace.ingest_info())
            .expect("a client span with a peer tag should produce stats");
        concentrator.add_span(&stat_span, 1.0, &payload_key, &InfraTags::default(), "", now);

        let payloads = concentrator.flush(now + BUCKET_DURATION_NS * 3, true);
        let peer_tags: Vec<String> = payloads
            .iter()
            .flat_map(|payload| payload.stats())
            .flat_map(|bucket| bucket.stats())
            .flat_map(|grouped| grouped.peer_tags().iter().map(|tag| tag.to_string()))
            .collect();
        assert_eq!(peer_tags, ["db.instance:i-1234"]);
    }

    fn transform_with_workload_provider(workload_provider: Option<TestWorkloadProvider>) -> ApmStats {
        let now = now_nanos();
        ApmStats {
            concentrator: SpanConcentrator::new(true, true, &[], Default::default(), now),
            flush_interval: DEFAULT_FLUSH_INTERVAL,
            agent_env: MetaString::from("none"),
            agent_hostname: MetaString::default(),
            workload_provider: workload_provider
                .map(|provider| Arc::new(provider) as Arc<dyn WorkloadProvider + Send + Sync>),
            tag_resolver: noop_tag_resolver(),
            released: Vec::new(),
            waits_for_container_tags: false,
            splits: Counter::noop(),
            future_clamps: Counter::noop(),
            disable_cid_stats: false,
            disable_process_stats: false,
        }
    }

    #[test]
    fn a_detected_container_reaches_the_stats() {
        use opentelemetry_semantic_conventions::resource::PROCESS_PID;
        use otlp_protos::opentelemetry::proto::common::v1::{any_value::Value, AnyValue, KeyValue};

        use crate::common::otlp::traces::translator::{tests::translate_trace_with_resource, traces_settings};

        let mut provider = TestWorkloadProvider::new();
        provider.add_process_container(42, "cid");
        let trace = translate_trace_with_resource(
            traces_settings(),
            provider,
            vec![KeyValue {
                key: PROCESS_PID.to_owned(),
                value: Some(AnyValue {
                    value: Some(Value::IntValue(42)),
                }),
            }],
        );
        let transform = transform_with_workload_provider(None);
        let infra_tags = transform.build_infra_tags(&trace, "");
        let key = transform.build_payload_key(
            &trace,
            get_root_span(trace.spans()),
            "",
            ContainerVersionData::default(),
        );
        assert_eq!(infra_tags.container_id, "cid");
        assert!(infra_tags.container_tags.has_tag("container_id:cid"));
        assert_eq!(key.container_id, "cid");
    }

    #[test]
    fn otlp_arrays_are_not_stats_container_tags() {
        use crate::common::otlp::traces::translator::tests::{
            string_array_kv, string_kv, translate_trace_with_resource, v1_settings,
        };
        use crate::common::otlp::traces::translator::traces_settings;

        let transform = transform_with_workload_provider(None);
        let infra_tags = |settings, attributes| {
            let trace = translate_trace_with_resource(settings, TestWorkloadProvider::new(), attributes);
            let infra_tags = transform.build_infra_tags(&trace, "");
            let tags: Vec<String> = infra_tags
                .container_tags
                .into_iter()
                .map(|tag| tag.as_str().to_owned())
                .collect();
            (infra_tags.container_id.as_ref().to_owned(), tags)
        };
        let pod_name = || string_array_kv("k8s.pod.name", &["a"]);

        // On the V1 path, a trace can have a container ID and no `container_id` tag.
        assert_eq!(
            [
                infra_tags(v1_settings(), vec![string_array_kv("container.id", &["a"])]),
                infra_tags(v1_settings(), vec![string_kv("k8s.pod.uid", "uid"), pod_name()]),
            ],
            [(r#"["a"]"#.to_owned(), vec![]), ("uid".to_owned(), vec![])]
        );
        assert_eq!(
            infra_tags(traces_settings(), vec![string_kv("container.id", "cid"), pod_name()]),
            ("cid".to_owned(), vec!["container_id:cid".to_owned()])
        );
    }

    #[test]
    fn otlp_attributes_that_give_the_same_container_tag_add_it_to_the_stats_once() {
        use crate::common::otlp::traces::translator::tests::{string_kv, translate_trace_with_resource};
        use crate::common::otlp::traces::translator::traces_settings;

        // The two custom attributes have different tag keys, and both give the tag `team:api:blue`.
        let trace = translate_trace_with_resource(
            traces_settings(),
            TestWorkloadProvider::new(),
            vec![
                string_kv("container.id", "cid"),
                string_kv("datadog.container.tag.team", "api:blue"),
                string_kv("datadog.container.tag.team:api", "blue"),
            ],
        );

        let infra_tags = transform_with_workload_provider(None).build_infra_tags(&trace, "");
        let mut tags: Vec<String> = infra_tags
            .container_tags
            .into_iter()
            .map(|tag| tag.as_str().to_owned())
            .collect();
        tags.sort_unstable();
        assert_eq!(tags, ["container_id:cid", "team:api:blue"]);
    }

    #[test]
    fn chunk_attributes_of_a_native_trace_are_not_container_tags() {
        let mut trace = Trace::new(vec![make_test_span("svc", "op", "res")], TraceIngestInfo::Datadog);
        trace.payload.container_id = MetaString::from("cid");
        trace.attributes = Arc::new(string_attributes(&[("kube_namespace", "ns")]));

        let infra_tags = transform_with_workload_provider(None).build_infra_tags(&trace, "");
        assert_eq!(infra_tags.container_id, "cid");
        assert!(infra_tags.container_tags.is_empty(), "{:?}", infra_tags.container_tags);
    }

    fn string_attributes(pairs: &[(&str, &str)]) -> FastHashMap<MetaString, AttributeValue> {
        pairs
            .iter()
            .map(|(k, v)| (MetaString::from(*k), AttributeValue::String(MetaString::from(*v))))
            .collect()
    }

    const CONTAINER_VERSION: ContainerVersionData<'static> = ContainerVersionData {
        git_commit_sha: "container-sha",
        image_tag: "container-image",
        app_version: "container-v",
    };

    #[test]
    fn version_data_falls_back_to_container_tags() {
        let transform = transform_with_workload_provider(None);
        let trace = Trace::new(vec![make_test_span("svc", "op", "res")], TraceIngestInfo::Datadog);

        let key = transform.build_payload_key(&trace, get_root_span(trace.spans()), "", CONTAINER_VERSION);
        assert_eq!(key.version, "container-v");
        assert_eq!(key.git_commit_sha, "container-sha");
        assert_eq!(key.image_tag, "container-image");
    }

    #[test]
    fn datadog_payload_git_commit_sha_wins_over_container_tags_even_when_empty() {
        let transform = transform_with_workload_provider(None);
        // As in the trace-agent, a payload attribute that's present overrides the container's SHA, even an empty one;
        // only an absent attribute falls back to the container's tag.
        let git_commit_sha = |payload_sha: Option<&str>| {
            let mut trace = Trace::new(vec![make_test_span("svc", "op", "res")], TraceIngestInfo::Datadog);
            let mut receiver = ReceiverMetadata::new();
            receiver.payload_attributes = payload_sha
                .map(|sha| {
                    vec![(
                        MetaString::from(TAG_GIT_COMMIT_SHA),
                        AttributeValue::String(MetaString::from(sha)),
                    )]
                })
                .unwrap_or_default();
            trace.payload.receiver = Some(Arc::new(receiver));
            transform
                .build_payload_key(&trace, get_root_span(trace.spans()), "", CONTAINER_VERSION)
                .git_commit_sha
        };

        assert_eq!(git_commit_sha(Some("")), "");
        assert_eq!(git_commit_sha(None), "container-sha");
        assert_eq!(git_commit_sha(Some("payload-sha")), "payload-sha");
    }

    #[test]
    fn trace_version_data_wins_over_container_tags() {
        let transform = transform_with_workload_provider(None);
        // The span and tracer payload attributes apply to OTLP traces; Datadog traces read the payload alone.
        let otlp = TraceIngestInfo::Otlp {
            receiver_sampling_rate: 1.0,
        };

        // The payload version and the root span's image tag and commit SHA win over the container's tags.
        let span = make_test_span("svc", "op", "res").with_attributes(string_attributes(&[
            (TAG_GIT_COMMIT_SHA, "span-sha"),
            ("_dd.image_tag", "span-image"),
        ]));
        let mut trace = Trace::new(vec![span], otlp);
        trace.payload.app_version = MetaString::from("payload-v");
        let key = transform.build_payload_key(&trace, get_root_span(trace.spans()), "", CONTAINER_VERSION);
        assert_eq!(key.version, "payload-v");
        assert_eq!(key.git_commit_sha, "span-sha");
        assert_eq!(key.image_tag, "span-image");

        // The commit SHA set on the tracer payload wins over the root span's.
        trace.attributes = Arc::new(string_attributes(&[(TAG_GIT_COMMIT_SHA, "payload-sha")]));
        let key = transform.build_payload_key(&trace, get_root_span(trace.spans()), "", CONTAINER_VERSION);
        assert_eq!(key.git_commit_sha, "payload-sha");

        // Without a payload or root span SHA, the first other span that has one supplies it.
        let root = make_test_span("svc", "op", "res");
        let child = |span_id: u64, sha: &str| {
            make_test_span("svc", "op", "res")
                .with_span_id(span_id)
                .with_parent_id(1)
                .with_attributes(string_attributes(&[(TAG_GIT_COMMIT_SHA, sha)]))
        };
        let trace = Trace::new(vec![child(2, ""), child(3, "child-sha"), root], otlp);
        let key = transform.build_payload_key(&trace, get_root_span(trace.spans()), "", CONTAINER_VERSION);
        assert_eq!(key.git_commit_sha, "child-sha");

        // Empty trace values don't hide the container's tags.
        let span = make_test_span("svc", "op", "res").with_attributes(string_attributes(&[
            ("version", ""),
            (TAG_GIT_COMMIT_SHA, ""),
            ("_dd.image_tag", ""),
        ]));
        let mut trace = Trace::new(vec![span], otlp);
        trace.attributes = Arc::new(string_attributes(&[(TAG_GIT_COMMIT_SHA, "")]));
        let key = transform.build_payload_key(&trace, get_root_span(trace.spans()), "", CONTAINER_VERSION);
        assert_eq!(key.version, "container-v");
        assert_eq!(key.git_commit_sha, "container-sha");
        assert_eq!(key.image_tag, "container-image");
    }

    /// A measured span that starts at `start` and lasts 100 milliseconds, with the given string attributes.
    fn measured_span_at(start: u64, span_id: u64, parent_id: u64, attributes: &[(&str, &str)]) -> Span {
        let mut attrs = string_attributes(attributes);
        attrs.insert(MetaString::from("_dd.measured"), AttributeValue::Float(1.0));
        Span::new("svc", "op", "res", "web", span_id, parent_id, start, 100_000_000, 0).with_attributes(attrs)
    }

    /// Processes `traces`, and returns the stats payloads that a forced flush produces.
    fn flush_traces(transform: &mut ApmStats, traces: &[Trace]) -> Vec<ClientStatsPayload> {
        for trace in traces {
            transform.process_trace(trace, now_nanos());
        }
        transform.concentrator.flush(now_nanos() + BUCKET_DURATION_NS * 2, true)
    }

    #[test]
    fn the_payload_key_carries_the_base_service_of_the_local_root_span() {
        let now = now_nanos();
        let span =
            |span_id, parent_id, attributes: &[(&str, &str)]| measured_span_at(now, span_id, parent_id, attributes);
        let default_transform = transform_with_workload_provider(None);

        // A registry update moves the base service to `custom.base`, and the next input buffer picks it up.
        let (publisher, provider) = TestRegistryPublisher::new();
        let mut remapped_transform = transform_with_workload_provider(None);
        remapped_transform.concentrator = SpanConcentrator::new(true, true, &[], provider, now);
        let remapped = registry_json(
            r#"{"_dd.base_service": {"fallbacks": [
                {"name": "custom.base", "provider": "datadog", "type": "string"}]}}"#,
        );
        publisher.accept_registry(
            Registry::from_json(&remapped).expect("remapped registry should parse"),
            "remapped",
        );
        remapped_transform.concentrator.refresh_registry();

        // The `bool` says whether the registry maps the base service to `custom.base`. The option holds the attributes
        // of the root that the sampler removed, which the trace keeps as its dropped root.
        let cases = [
            (
                "literal tag on the root",
                false,
                None::<&[(&str, &str)]>,
                vec![span(1, 0, &[("_dd.base_service", "base")])],
                "base",
            ),
            (
                "root listed after a child that has its own",
                false,
                None,
                vec![
                    span(2, 1, &[("_dd.base_service", "child")]),
                    span(1, 0, &[("_dd.base_service", "base")]),
                ],
                "base",
            ),
            (
                "root whose parent is outside the chunk, after a child",
                false,
                None,
                vec![
                    span(2, 1, &[("_dd.base_service", "child")]),
                    span(1, 99, &[("_dd.base_service", "base")]),
                ],
                "base",
            ),
            ("no tag", false, None, vec![span(1, 0, &[])], ""),
            (
                "tag on a child only",
                false,
                None,
                vec![span(1, 0, &[]), span(2, 1, &[("_dd.base_service", "child")])],
                "",
            ),
            (
                "remapped attribute on the root",
                true,
                None,
                vec![span(1, 0, &[("custom.base", "custom")])],
                "custom",
            ),
            (
                "literal tag once it is remapped away",
                true,
                None,
                vec![span(1, 0, &[("_dd.base_service", "base")])],
                "",
            ),
            (
                "remapped attribute on a child only",
                true,
                None,
                vec![span(1, 0, &[]), span(2, 1, &[("custom.base", "custom")])],
                "",
            ),
            (
                "child that survives a dropped root",
                false,
                Some(&[("_dd.base_service", "base")]),
                vec![span(2, 1, &[("_dd.base_service", "child")])],
                "base",
            ),
            (
                "child without one that survives a dropped root",
                false,
                Some(&[("_dd.base_service", "base")]),
                vec![span(2, 1, &[])],
                "base",
            ),
            (
                "dropped root with a literal tag once it is remapped away",
                true,
                Some(&[("_dd.base_service", "base")]),
                vec![span(2, 1, &[("custom.base", "child")])],
                "",
            ),
            (
                "dropped root with a remapped attribute over a child with another",
                true,
                Some(&[("custom.base", "custom")]),
                vec![span(2, 1, &[("custom.base", "child")])],
                "custom",
            ),
            (
                "dropped root with a remapped attribute that the registry doesn't map",
                false,
                Some(&[("custom.base", "custom")]),
                vec![span(2, 1, &[("_dd.base_service", "child")])],
                "",
            ),
            (
                "dropped root without one over a child that has one",
                false,
                Some(&[]),
                vec![span(2, 1, &[("_dd.base_service", "child")])],
                "",
            ),
        ];

        for (name, remapped, original_root, spans, expected) in cases {
            let transform = if remapped {
                &remapped_transform
            } else {
                &default_transform
            };
            for ingest_info in [
                TraceIngestInfo::Datadog,
                TraceIngestInfo::Otlp {
                    receiver_sampling_rate: 1.0,
                },
            ] {
                let mut trace = Trace::new(spans.clone(), ingest_info);
                trace.original_root = original_root.map(|attributes| Box::new(span(1, 0, attributes)));
                let key = transform.build_payload_key(
                    &trace,
                    get_root_span(trace.spans()),
                    "",
                    ContainerVersionData::default(),
                );
                assert_eq!(key.base_service, expected, "{name}");
            }
        }
    }

    #[test]
    fn traces_that_differ_only_in_the_root_base_service_get_separate_payloads() {
        let mut transform = transform_with_workload_provider(None);
        let now = now_nanos();
        let trace = |root_base: Option<&'static str>, child_base: Option<&'static str>| {
            let attributes = |base: Option<&'static str>| -> Vec<(&'static str, &'static str)> {
                base.map(|base| vec![("_dd.base_service", base)]).unwrap_or_default()
            };
            Trace::new(
                vec![
                    measured_span_at(now, 1, 0, &attributes(root_base)),
                    measured_span_at(now, 2, 1, &attributes(child_base)),
                ],
                TraceIngestInfo::Datadog,
            )
        };

        let payloads = flush_traces(
            &mut transform,
            &[
                trace(Some("base-a"), None),
                trace(Some("base-a"), Some("other")),
                trace(Some("base-b"), None),
                trace(None, Some("base-a")),
            ],
        );

        // Three payloads: base-a, base-b, and no base service. The child's base service changes nothing.
        assert_eq!(payloads.len(), 3);
        let hits: u64 = payloads
            .iter()
            .flat_map(|payload| payload.stats())
            .flat_map(|bucket| bucket.stats())
            .map(|group| group.hits())
            .sum();
        assert_eq!(hits, 8);
    }

    /// Two traces, each from its own container and with its own process tags, with container tags known for both.
    fn container_and_process_traces(now: u64) -> Vec<Trace> {
        let otlp = TraceIngestInfo::Otlp {
            receiver_sampling_rate: 1.0,
        };
        [
            ("cid-1", "pid:1,entrypoint.name:a"),
            ("cid-2", "pid:2,entrypoint.name:b"),
        ]
        .into_iter()
        .map(|(container_id, process_tags)| {
            let mut trace = Trace::new(
                vec![measured_span_at(now, 1, 0, &[(TAG_PROCESS_TAGS, process_tags)])],
                otlp,
            );
            trace.payload.container_id = MetaString::from(container_id);
            trace
        })
        .collect()
    }

    fn container_transform(disable_cid_stats: bool, disable_process_stats: bool) -> ApmStats {
        let mut provider = TestWorkloadProvider::new();
        provider
            .add_entity(EntityId::Container(MetaString::from("cid-1")), &["image_name:one"])
            .add_entity(EntityId::Container(MetaString::from("cid-2")), &["image_name:two"]);
        let mut transform = transform_with_workload_provider(Some(provider));
        transform.disable_cid_stats = disable_cid_stats;
        transform.disable_process_stats = disable_process_stats;
        transform
    }

    #[test]
    fn container_and_process_dimensions_stay_by_default() {
        let mut transform = container_transform(false, false);
        let mut payloads = flush_traces(&mut transform, &container_and_process_traces(now_nanos()));
        payloads.sort_by(|a, b| a.container_id().cmp(b.container_id()));

        assert_eq!(payloads.len(), 2, "each container and process gets its own payload");
        assert_eq!(payloads[0].container_id(), "cid-1");
        assert_eq!(payloads[1].container_id(), "cid-2");
        for payload in &payloads {
            assert!(!payload.tags().is_empty(), "the container tags are kept");
            assert!(!payload.process_tags().is_empty(), "the process tags are kept");
            assert_ne!(payload.process_tags_hash(), 0, "the process tags hash is kept");
        }
    }

    #[test]
    fn disable_cid_stats_clears_the_container_id_and_tags() {
        let mut transform = container_transform(true, false);
        let payloads = flush_traces(&mut transform, &container_and_process_traces(now_nanos()));

        // The two traces differ in their process tags only, so there are still two payloads.
        assert_eq!(payloads.len(), 2);
        for payload in &payloads {
            assert_eq!(payload.container_id(), "");
            assert!(payload.tags().is_empty(), "the stats carry no container tags");
            assert!(!payload.process_tags().is_empty(), "the process tags are kept");
            assert_ne!(payload.process_tags_hash(), 0);
        }
    }

    #[test]
    fn disable_process_stats_clears_the_process_tags_and_their_hash() {
        let mut transform = container_transform(false, true);
        let payloads = flush_traces(&mut transform, &container_and_process_traces(now_nanos()));

        // The two traces differ in their container only, so there are still two payloads.
        assert_eq!(payloads.len(), 2);
        for payload in &payloads {
            assert_eq!(payload.process_tags(), "");
            assert_eq!(payload.process_tags_hash(), 0);
            assert!(!payload.container_id().is_empty(), "the container ID is kept");
            assert!(!payload.tags().is_empty(), "the container tags are kept");
        }
    }

    #[test]
    fn disabling_both_stats_dimensions_merges_traces_that_differ_only_in_them() {
        let mut transform = container_transform(true, true);
        let payloads = flush_traces(&mut transform, &container_and_process_traces(now_nanos()));

        assert_eq!(payloads.len(), 1, "the traces share one payload");
        let payload = &payloads[0];
        assert_eq!(payload.container_id(), "");
        assert!(payload.tags().is_empty());
        assert_eq!(payload.process_tags(), "");
        assert_eq!(payload.process_tags_hash(), 0);
    }

    #[test]
    fn stats_carry_version_data_from_the_workload_provider() {
        let provider = TestWorkloadProvider::with_entity(
            EntityId::Container(MetaString::from("cid-1")),
            &["git.commit.sha:abc123", "image_tag:1.2.3", "version:v4"],
        );
        let mut transform = transform_with_workload_provider(Some(provider));

        let now = now_nanos();
        let mut attrs = FastHashMap::default();
        attrs.insert(MetaString::from("_dd.measured"), AttributeValue::Float(1.0));
        let span = Span::new("svc", "op", "res", "web", 1, 0, now, 100_000_000, 0).with_attributes(attrs);
        let mut trace = Trace::new(vec![span], TraceIngestInfo::Datadog);
        trace.payload.container_id = MetaString::from("cid-1");
        transform.process_trace(&trace, now_nanos());

        let stats = transform.concentrator.flush(now + BUCKET_DURATION_NS * 2, true);
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].version(), "v4");
        assert_eq!(stats[0].git_commit_sha(), "abc123");
        assert_eq!(stats[0].image_tag(), "1.2.3");
    }

    #[test]
    fn stats_normalize_the_payload_env_like_the_trace_encoder() {
        let transform = transform_with_workload_provider(None);
        let key_for = |payload_env: &str| {
            let mut trace = Trace::new(vec![make_test_span("svc", "op", "res")], TraceIngestInfo::Datadog);
            trace.payload.env = MetaString::from(payload_env);
            transform
                .build_payload_key(
                    &trace,
                    get_root_span(trace.spans()),
                    "",
                    ContainerVersionData::default(),
                )
                .env
                .to_string()
        };

        assert_eq!(key_for("Prod Env"), "prod_env");
        assert_eq!(key_for("prod"), "prod");
        // A payload env that normalizes to nothing falls back to the agent's.
        assert_eq!(key_for("!!!"), "none");
        assert_eq!(key_for(""), "none");
    }

    #[test]
    fn otlp_hostname_prefers_payload_then_root_span_then_agent() {
        let now = now_nanos();
        let transform = ApmStats {
            concentrator: SpanConcentrator::new(true, true, &[], Default::default(), now),
            flush_interval: DEFAULT_FLUSH_INTERVAL,
            agent_env: MetaString::default(),
            agent_hostname: MetaString::from("agent-host"),
            workload_provider: None,
            tag_resolver: noop_tag_resolver(),
            released: Vec::new(),
            waits_for_container_tags: false,
            splits: Counter::noop(),
            future_clamps: Counter::noop(),
            disable_cid_stats: false,
            disable_process_stats: false,
        };
        let trace_with = |payload_hostname: &str, root_hostname: Option<&str>| {
            let mut attrs = FastHashMap::default();
            if let Some(root_hostname) = root_hostname {
                attrs.insert(
                    MetaString::from("_dd.hostname"),
                    AttributeValue::String(MetaString::from(root_hostname)),
                );
            }
            let root_span = Span::new("svc", "op", "res", "web", 1, 0, now, 1_000_000, 0).with_attributes(attrs);
            // The root span fallback applies to OTLP traces only; Datadog traces use the payload hostname alone.
            let mut trace = Trace::new(
                vec![root_span],
                TraceIngestInfo::Otlp {
                    receiver_sampling_rate: 1.0,
                },
            );
            trace.payload.hostname = MetaString::from(payload_hostname);
            trace
        };
        let hostname = |trace: &Trace| {
            transform
                .build_payload_key(trace, get_root_span(trace.spans()), "", ContainerVersionData::default())
                .hostname
                .to_string()
        };

        // The payload hostname beats the root span's `_dd.hostname`.
        assert_eq!(hostname(&trace_with("payload-host", Some("root-host"))), "payload-host");
        assert_eq!(hostname(&trace_with("", Some("root-host"))), "root-host");
        assert_eq!(hostname(&trace_with("", None)), "agent-host");
    }

    #[test]
    fn otlp_trace_without_a_hostname_is_attributed_to_the_configured_hostname() {
        let now = now_nanos();
        let transform = ApmStats {
            concentrator: SpanConcentrator::new(true, true, &[], Default::default(), now),
            flush_interval: DEFAULT_FLUSH_INTERVAL,
            agent_env: MetaString::default(),
            agent_hostname: MetaString::from("agent-host"),
            workload_provider: None,
            tag_resolver: noop_tag_resolver(),
            released: Vec::new(),
            waits_for_container_tags: false,
            splits: Counter::noop(),
            future_clamps: Counter::noop(),
            disable_cid_stats: false,
            disable_process_stats: false,
        };

        // A serverless OTLP resource reports no hostname, so its stats use the configured one. The trace payload
        // itself stays empty.
        let span = Span::new("svc", "op", "res", "web", 1, 0, now, 1_000_000, 0);
        let trace = Trace::new(
            vec![span],
            TraceIngestInfo::Otlp {
                receiver_sampling_rate: 1.0,
            },
        );
        let key = transform.build_payload_key(
            &trace,
            get_root_span(trace.spans()),
            "",
            ContainerVersionData::default(),
        );
        assert_eq!(key.hostname.as_ref(), "agent-host");
    }

    #[test]
    fn datadog_traces_aggregate_under_the_payload_fields_not_the_span_attributes() {
        let now = now_nanos();
        let transform = ApmStats {
            concentrator: SpanConcentrator::new(true, true, &[], Default::default(), now),
            flush_interval: DEFAULT_FLUSH_INTERVAL,
            agent_env: MetaString::default(),
            agent_hostname: MetaString::default(),
            workload_provider: None,
            tag_resolver: noop_tag_resolver(),
            released: Vec::new(),
            waits_for_container_tags: false,
            splits: Counter::noop(),
            future_clamps: Counter::noop(),
            disable_cid_stats: false,
            disable_process_stats: false,
        };
        // A v0.4 root span keeps the tags the decoder promoted from it, here from an earlier span than the one the
        // payload's fields come from.
        let attrs = FastHashMap::from_iter(
            [
                ("version", "root-version"),
                ("_dd.git.commit.sha", "root-sha"),
                ("language", "root-language"),
            ]
            .map(|(key, value)| (MetaString::from(key), AttributeValue::String(MetaString::from(value)))),
        );
        let root_span = Span::new("svc", "op", "res", "web", 1, 0, now, 1_000_000, 0).with_attributes(attrs);
        let mut trace = Trace::new(vec![root_span], TraceIngestInfo::Datadog);
        trace.payload.app_version = MetaString::from("payload-version");
        let mut receiver = ReceiverMetadata::new();
        receiver.payload_attributes = vec![(
            MetaString::from("_dd.git.commit.sha"),
            AttributeValue::String(MetaString::from("payload-sha")),
        )];
        trace.payload.receiver = Some(Arc::new(receiver));

        let key = transform.build_payload_key(
            &trace,
            get_root_span(trace.spans()),
            "",
            ContainerVersionData::default(),
        );

        assert_eq!(key.version, "payload-version");
        assert_eq!(key.git_commit_sha, "payload-sha");
        // No `Datadog-Meta-Lang` header: the language stays empty, as in the trace-agent.
        assert_eq!(key.lang, "");
    }

    proptest! {
        #[test]
        #[cfg_attr(miri, ignore)]
        fn property_test_split_respects_max_entries((payloads, max_entries_per_event) in arb_split_inputs()) {
            let input_total: usize = payloads.iter().flat_map(|p| p.stats()).map(|b| b.stats().len()).sum();

            let result = split_into_trace_stats(payloads, max_entries_per_event);

            // Property 1: No TraceStats should exceed max_entries_per_event
            for trace_stats in &result {
                let count = count_grouped_stats(trace_stats);
                prop_assert!(
                    count <= max_entries_per_event,
                    "TraceStats has {} grouped stats, exceeds max of {}",
                    count,
                    max_entries_per_event
                );
            }

            // Property 2: Total stats should be preserved
            let output_total: usize = result.iter().map(count_grouped_stats).sum();
            prop_assert_eq!(input_total, output_total, "Total stats count should be preserved");

            // Property 3: Events are marked as split exactly when there is more than one of them
            for trace_stats in &result {
                prop_assert_eq!(trace_stats.is_split_payload(), result.len() > 1);
            }
        }
    }

    /// Runs the transform over one trace of the given container, and returns the container ID and tags of each stats
    /// payload that it sends. Closing the input triggers the final flush.
    async fn stats_for_container(
        provider: &Arc<crate::common::datadog::container_tags::test_util::ScriptedProvider>, buffered: bool,
        container_id: &str,
    ) -> Vec<(String, Vec<String>)> {
        let config = ApmStatsTransformConfiguration {
            workload_provider: Some(provider.clone()),
            container_tags_buffer: buffered.then(|| ContainerTagsBuffer::new(1_000_000)),
            ..stats_configuration(AgentEnv::resolve(None, None, &[], &[]))
        };
        let (control, mut outputs) = TestComponentDriver::transform(config)
            .await
            .expect("the transform should start");

        let span = make_top_level_span(
            align_ts(now_nanos(), BUCKET_DURATION_NS),
            1,
            100,
            0,
            "svc",
            "resource",
            0,
            None,
        );
        let mut trace = Trace::new(vec![span], TraceIngestInfo::Datadog);
        trace.payload.container_id = MetaString::from(container_id);
        control.send_event(Event::Trace(trace)).await;
        control.shutdown().await.expect("the transform should stop cleanly");

        let mut payloads = Vec::new();
        for event in outputs.default_output().collect_events().await {
            let Event::TraceStats(stats) = event else {
                panic!("unexpected event: {event:?}");
            };
            for payload in stats.stats() {
                let mut tags: Vec<_> = payload.tags().into_iter().map(|tag| tag.as_str().to_string()).collect();
                tags.sort();
                payloads.push((payload.container_id().to_string(), tags));
            }
        }
        payloads
    }

    #[tokio::test(start_paused = true)]
    async fn stats_of_a_container_the_provider_does_not_know_keep_the_container_id_and_have_no_tags() {
        use crate::common::datadog::container_tags::test_util::ScriptedProvider;

        for buffered in [false, true] {
            let provider = Arc::new(ScriptedProvider::default());
            let start = Instant::now();

            let payloads = stats_for_container(&provider, buffered, "cid-unknown").await;

            assert_eq!(
                vec![("cid-unknown".to_string(), Vec::<String>::new())],
                payloads,
                "buffered: {buffered}"
            );
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "buffered: {buffered}: the transform waited"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stats_of_a_known_container_carry_its_tags_once_the_buffer_flushes_on_shutdown() {
        use crate::common::datadog::container_tags::test_util::ScriptedProvider;

        // The container has no `kube_` tag, so the buffer would hold its stats. The final flush sends them at once.
        let provider = Arc::new(ScriptedProvider::default());
        provider.set_tags("cid-1", &["image_tag:1"]);
        let start = Instant::now();

        let payloads = stats_for_container(&provider, true, "cid-1").await;

        assert_eq!(vec![("cid-1".to_string(), vec!["image_tag:1".to_string()])], payloads);
        assert!(start.elapsed() < Duration::from_secs(5), "the transform waited");
    }

    fn sorted_tags(payload: &ClientStatsPayload) -> Vec<String> {
        let mut tags: Vec<_> = payload.tags().into_iter().map(|tag| tag.as_str().to_string()).collect();
        tags.sort();
        tags
    }

    #[test]
    fn refreshed_container_tags_replace_the_payload_snapshot() {
        let mut transform = test_transform("");
        transform.released.push(Released {
            item: ClientStatsPayload::default()
                .with_container_id("cid-1")
                .with_tags(TagSet::from_iter(["team:core".into(), "image_tag:old".into()])),
            tags: ["image_tag:new", "kube_namespace:prod"]
                .into_iter()
                .map(Tag::from)
                .collect(),
        });

        let applied: Vec<_> = transform.drain_released().collect();

        assert!(transform.released.is_empty());
        assert_eq!(vec!["image_tag:new", "kube_namespace:prod"], sorted_tags(&applied[0]));
        assert_eq!("cid-1", applied[0].container_id());
    }

    #[test]
    fn a_container_without_tags_clears_the_tags_of_the_payload_and_keeps_its_container_id() {
        let mut transform = test_transform("");
        transform.released.push(Released {
            item: ClientStatsPayload::default()
                .with_container_id("cid-1")
                .with_tags(TagSet::from_iter(["team:core".into()])),
            tags: SharedTagSet::default(),
        });

        let applied: Vec<_> = transform.drain_released().collect();

        assert_eq!("cid-1", applied[0].container_id());
        assert_eq!(0, applied[0].tags().len());
    }

    /// Returns a transform that waits for container tags, with a concentrator old enough that a flush that isn't the
    /// final one sends a trace added at the returned time.
    fn transform_waiting_for_container_tags(
        provider: &Arc<crate::common::datadog::container_tags::test_util::ScriptedProvider>,
    ) -> (ApmStats, u64) {
        let past = align_ts(now_nanos() - 100 * BUCKET_DURATION_NS, BUCKET_DURATION_NS);
        let buffer = ContainerTagsBuffer::new(1_000_000);
        let transform = ApmStats {
            concentrator: SpanConcentrator::new(true, true, &[], Default::default(), past),
            workload_provider: Some(provider.clone()),
            tag_resolver: container_tags::resolver(Some(provider.clone()), Some(&buffer), &MetricsBuilder::default()),
            waits_for_container_tags: true,
            ..test_transform("")
        };
        (transform, past)
    }

    fn process_container_trace(transform: &mut ApmStats, container_id: &str, at: u64) {
        let span = make_top_level_span(at, 1, 100, 0, "svc", "resource", 0, None);
        let mut trace = Trace::new(vec![span], TraceIngestInfo::Datadog);
        trace.payload.container_id = MetaString::from(container_id);
        transform.process_trace(&trace, now_nanos());
    }

    #[test]
    fn legacy_otlp_container_tags_keep_stats_versions_separate_from_wire_tags() {
        use crate::common::datadog::container_tags::test_util::ScriptedProvider;

        for (legacy, buffered, expect_wire_tags, expected_version) in [
            (false, false, true, "tagger"),
            (true, false, false, "tagger"),
            (true, true, true, "tagger"),
        ] {
            let provider = Arc::new(ScriptedProvider::default());
            provider.set_tags("pod-fallback", &["version:tagger", "image_tag:1"]);
            let (mut transform, at) = transform_waiting_for_container_tags(&provider);
            if !buffered {
                transform.waits_for_container_tags = false;
                transform.tag_resolver =
                    container_tags::resolver(Some(provider.clone()), None, &MetricsBuilder::default());
            }
            let span = make_top_level_span(at, 1, 100, 0, "svc", "resource", 0, None);
            let mut trace = Trace::new(
                vec![span],
                TraceIngestInfo::Otlp {
                    receiver_sampling_rate: 1.0,
                },
            );
            trace.payload.container_id = "pod-fallback".into();
            trace.payload.container_tags = Some(Arc::new(vec!["version:resource".into()]));
            trace.payload.receiver = Some(Arc::new(ReceiverMetadata {
                uses_legacy_otlp_container_tags: legacy,
                ..ReceiverMetadata::new()
            }));
            transform.process_trace(&trace, now_nanos());
            let mut stats = transform.flush_stats(false);
            if buffered {
                assert!(stats.is_empty());
                assert!(transform.tag_resolver.has_pending());
                provider.set_tags(
                    "pod-fallback",
                    &["version:refreshed", "image_tag:2", "kube_namespace:prod"],
                );
                stats = transform.retry_held_stats();
                assert!(!transform.tag_resolver.has_pending());
            }
            let [stats] = stats.as_slice() else {
                panic!("expected one stats payload: {stats:?}")
            };
            assert_eq!(stats.container_id(), "pod-fallback");
            assert_eq!(stats.version(), expected_version);
            assert_eq!(stats.image_tag(), "1");
            assert_eq!(!stats.tags().is_empty(), expect_wire_tags);
            if legacy {
                assert_eq!(provider.last_cardinality(), Some(OriginTagCardinality::High));
                assert_eq!(provider.lookups(), if buffered { 3 } else { 1 });
                if buffered {
                    assert_eq!(
                        sorted_tags(stats),
                        vec!["image_tag:2", "kube_namespace:prod", "version:refreshed"]
                    );
                }
            }
        }
    }

    #[test]
    fn a_flush_holds_the_stats_of_a_container_without_a_kube_tag_until_a_retry_finds_one() {
        use crate::common::datadog::container_tags::test_util::ScriptedProvider;

        let provider = Arc::new(ScriptedProvider::default());
        provider.set_tags("cid-1", &["image_tag:1"]);
        let (mut transform, at) = transform_waiting_for_container_tags(&provider);
        process_container_trace(&mut transform, "cid-1", at);
        process_container_trace(&mut transform, "", at);

        // The payload without a container ID leaves at once. The other one waits.
        let ready = transform.flush_stats(false);
        assert_eq!(vec![""], ready.iter().map(|p| p.container_id()).collect::<Vec<_>>());
        assert!(transform.tag_resolver.has_pending());
        assert!(transform.retry_held_stats().is_empty());

        provider.set_tags("cid-1", &["image_tag:1", "kube_namespace:prod"]);
        let retried = transform.retry_held_stats();

        assert_eq!(1, retried.len());
        assert_eq!("cid-1", retried[0].container_id());
        assert_eq!(vec!["image_tag:1", "kube_namespace:prod"], sorted_tags(&retried[0]));
        assert!(!transform.tag_resolver.has_pending());
        assert!(transform.released.is_empty());
        assert!(transform.retry_held_stats().is_empty());
    }

    #[test]
    fn the_final_flush_sends_held_stats_with_the_tags_known_now() {
        use crate::common::datadog::container_tags::test_util::ScriptedProvider;

        let provider = Arc::new(ScriptedProvider::default());
        provider.set_tags("cid-1", &["image_tag:1"]);
        let (mut transform, at) = transform_waiting_for_container_tags(&provider);
        process_container_trace(&mut transform, "cid-1", at);
        process_container_trace(&mut transform, "cid-unknown", at);
        assert!(transform.flush_stats(false).is_empty());
        assert!(transform.tag_resolver.has_pending());

        let mut sent = transform.flush_stats(true);
        sent.sort_by(|a, b| a.container_id().cmp(b.container_id()));

        assert!(!transform.tag_resolver.has_pending());
        assert_eq!(
            vec![
                ("cid-1", vec!["image_tag:1".to_string()]),
                ("cid-unknown", Vec::<String>::new())
            ],
            sent.iter()
                .map(|payload| (payload.container_id(), sorted_tags(payload)))
                .collect::<Vec<_>>()
        );
    }

    /// A measured span that ends at `end`, after lasting 100 milliseconds.
    fn measured_span_ending_at(end: u64) -> Span {
        let mut attrs = FastHashMap::default();
        attrs.insert(MetaString::from("_dd.measured"), AttributeValue::Float(1.0));
        Span::new("svc", "op", "res", "web", 1, 0, end - 100_000_000, 100_000_000, 0).with_attributes(attrs)
    }

    /// The `(start, duration)` of every bucket in the stats events.
    fn bucket_bounds(events: Vec<Event>) -> Vec<(u64, u64)> {
        let mut bounds = Vec::new();
        for event in events {
            let Event::TraceStats(stats) = event else {
                panic!("unexpected event: {event:?}");
            };
            for payload in stats.stats() {
                bounds.extend(payload.stats().iter().map(|bucket| (bucket.start(), bucket.duration())));
            }
        }
        bounds
    }

    #[tokio::test]
    async fn a_configured_bucket_duration_sets_the_start_and_duration_of_the_stats_buckets() {
        use saluki_core::components::test_util::TestComponentDriver;

        const THREE_SECONDS: u64 = 3_000_000_000;

        let config = ApmStatsTransformConfiguration {
            bucket_duration: Duration::from_nanos(THREE_SECONDS),
            ..stats_configuration(AgentEnv::resolve(None, None, &[], &[]))
        };
        let (control, mut outputs) = TestComponentDriver::transform(config)
            .await
            .expect("the transform should start");
        let trace = Trace::new(vec![measured_span_ending_at(now_nanos())], TraceIngestInfo::Datadog);
        control.send_event(Event::Trace(trace)).await;
        control.shutdown().await.expect("the transform should stop cleanly");

        let bounds = bucket_bounds(outputs.default_output().collect_events().await);
        assert_eq!(bounds.len(), 1);
        assert_eq!(bounds[0].0 % THREE_SECONDS, 0);
        assert_eq!(bounds[0].1, THREE_SECONDS);
    }

    #[tokio::test]
    async fn the_stats_flush_interval_is_the_configured_bucket_duration() {
        use saluki_core::components::test_util::TestComponentDriver;

        // A bucket flushes on the tick once the clock is two buckets past its start. With the default of 10
        // seconds, nothing would leave within the 5 second wait.
        let config = ApmStatsTransformConfiguration {
            bucket_duration: Duration::from_millis(200),
            ..stats_configuration(AgentEnv::resolve(None, None, &[], &[]))
        };
        let (control, mut outputs) = TestComponentDriver::options()
            .with_wait_timeout(Duration::from_secs(5))
            .transform(config)
            .await
            .expect("the transform should start");
        let trace = Trace::new(vec![measured_span_ending_at(now_nanos())], TraceIngestInfo::Datadog);
        control.send_event(Event::Trace(trace)).await;

        outputs
            .default_output()
            .next()
            .await
            .expect("the transform should flush the bucket on a tick, before it stops");

        control.shutdown().await.expect("the transform should stop cleanly");
    }

    #[tokio::test]
    async fn building_the_transform_rejects_a_bucket_duration_of_zero_or_beyond_64_bit_nanoseconds() {
        use saluki_core::components::test_util::TestComponentDriver;

        for bucket_duration in [Duration::ZERO, Duration::from_secs(u64::MAX)] {
            let config = ApmStatsTransformConfiguration {
                bucket_duration,
                ..stats_configuration(AgentEnv::resolve(None, None, &[], &[]))
            };
            assert!(
                TestComponentDriver::transform(config).await.is_err(),
                "{bucket_duration:?}"
            );
        }
    }
}
