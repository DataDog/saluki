//! Decides which incoming traces to forward before they reach the backend.
//!
//! The transform honors user sampling decisions and can keep traces through probabilistic,
//! priority, error, and rare sampling. It also handles OTLP sampling metadata. When given an
//! `APM_SAMPLING` subscription, it updates priority and error sampler targets and the rare sampler
//! switch before processing each buffer. Without a subscription, it uses local configuration.
//!
//! The transform sends its telemetry as metric events on its `metrics` output. The telemetry includes the
//! trace-agent's `datadog.trace_agent.sampler.*` metrics.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use datadog_agent_apm::sampling::{RemoteSampling, SamplerSettings, TraceSamplingSubscription};
use saluki_core::accounting::{MemoryBounds, MemoryBoundsBuilder};
use saluki_core::data_model::event::trace::AttributeValueExt;
use saluki_core::{
    components::{transforms::*, BuildContext},
    data_model::event::{
        trace::{AttributeValue, SamplingPriority, Span, Trace, TraceIngestInfo},
        EventType,
    },
    topology::{EventsBuffer, OutputDefinition},
};
use saluki_error::GenericError;
use stringtheory::MetaString;
use tokio::select;
use tracing::{debug, warn};

mod catalog;
mod core_sampler;
mod decision_maker;
mod errors;
mod event_processor;
mod priority_sampler;
mod priority_telemetry;
mod probabilistic;
mod rare_sampler;
mod score_sampler;
mod signature;
mod telemetry;

use self::event_processor::{set_client_rate, EventProcessor};
use self::priority_telemetry::PriorityWindow;
use self::probabilistic::PROB_RATE_KEY;
use self::score_sampler::get_global_rate;
use self::telemetry::{DecisionWindow, WINDOW};
use crate::common::datadog::{
    compute_top_level, get_root_span_index, get_trace_env, sample_by_rate, update_tracer_top_level,
    DECISION_MAKER_MANUAL, DECISION_MAKER_PROBABILISTIC, KEY_ANALYZED_SPANS, SAMPLING_PRIORITY_METRIC_KEY,
    TAG_DECISION_MAKER, TAG_ORIGIN,
};
use crate::config::AgentEnv;
use crate::transforms::ServiceRates;

// Single Span Sampling key
const KEY_SPAN_SAMPLING_MECHANISM: &str = "_dd.span_sampling.mechanism";

/// Configuration for the trace sampler transform.
#[derive(Debug)]
pub struct TraceSamplerConfiguration {
    /// Whether the probabilistic sampler decides traces, in place of the priority, error, and rare samplers.
    pub probabilistic_sampler_enabled: bool,

    /// Seed mixed into the trace-ID hash before probabilistic sampling.
    pub probabilistic_hash_seed: u32,

    /// Whether the probabilistic sampler hashes the full 128-bit trace ID instead of its low 64 bits.
    pub probabilistic_full_trace_id: bool,

    /// Percentage of traces the probabilistic sampler keeps.
    pub sampling_percentage: f64,

    /// Whether error traces are sampled independently of the base sampler.
    pub error_sampling_enabled: bool,

    /// Whether Error Tracking standalone mode is enabled.
    pub error_tracking_standalone: bool,

    /// Target number of error traces sampled per second.
    pub errors_per_second: f64,

    /// Target number of traces sampled per second.
    pub target_traces_per_second: f64,

    /// Multiplier applied to every learned keep-rate of the adaptive samplers.
    pub extra_sample_rate: f64,

    /// Maximum number of service signatures the priority sampler tracks rates for. If set to `0`, the catalog's
    /// default size applies.
    pub max_catalog_entries: usize,

    /// Environment the priority sampler uses for traces without one, and used to select a remote `by_env` entry.
    pub agent_env: AgentEnv,

    /// Whether the rare sampler is enabled.
    pub rare_sampler_enabled: bool,

    /// Target number of rare traces sampled per second.
    pub rare_sampler_tps: f64,

    /// Cooldown, in seconds, before a signature may be sampled again by the rare sampler.
    pub rare_sampler_cooldown_secs: f64,

    /// Maximum number of distinct signatures the rare sampler tracks.
    pub rare_sampler_cardinality: usize,

    /// Event extraction rates by service and operation name. Takes precedence over `analyzed_rate_by_service` when
    /// non-empty.
    pub analyzed_spans_by_service: HashMap<String, HashMap<String, f64>>,

    /// Event extraction rates by service, for the deprecated analytics configuration.
    ///
    /// Rates are ignored when `analyzed_spans_by_service` is non-empty. Building the sampler logs a deprecation warning
    /// whenever this map is non-empty, even when its rates are ignored.
    pub analyzed_rate_by_service: HashMap<String, f64>,

    /// Upper bound on the average number of extracted events sampled per second.
    pub max_events_per_second: f64,

    /// Remote `APM_SAMPLING` updates, or an inert subscription when remote sampling is not configured.
    ///
    /// Only priority and error sampling targets and rare sampling can change. For each field left unset by the remote
    /// configuration, the sampler uses its local setting.
    pub remote_sampling: TraceSamplingSubscription,

    /// Where the priority sampler publishes its rates by service, which the trace intake answers tracers with.
    pub service_rates: ServiceRates,

    /// Hostname the telemetry metrics carry, as the trace-agent's metrics carry the Agent's hostname.
    ///
    /// `None`, or an empty hostname, leaves the metrics without a host.
    pub default_hostname: Option<MetaString>,
}

impl TraceSamplerConfiguration {
    fn build_sampler(&self) -> TraceSampler {
        let telemetry = DecisionWindow::new();
        let event_processor = EventProcessor::new(
            &self.analyzed_spans_by_service,
            &self.analyzed_rate_by_service,
            self.max_events_per_second,
        );
        TraceSampler {
            sampling_rate: self.sampling_percentage / 100.0,
            error_sampling_enabled: self.error_sampling_enabled,
            error_tracking_standalone: self.error_tracking_standalone,
            probabilistic_sampler_enabled: self.probabilistic_sampler_enabled,
            probabilistic: probabilistic::ProbabilisticSampler::new(
                self.probabilistic_hash_seed,
                self.probabilistic_full_trace_id,
            ),
            error_sampler: errors::ErrorsSampler::new(self.errors_per_second, self.extra_sample_rate),
            priority_sampler: priority_sampler::PrioritySampler::new(
                self.agent_env.clone().into(),
                self.extra_sample_rate,
                self.target_traces_per_second,
                self.max_catalog_entries,
                self.service_rates.clone(),
            ),
            no_priority_sampler: score_sampler::NoPrioritySampler::new(
                self.target_traces_per_second,
                self.extra_sample_rate,
            ),
            rare_sampler: rare_sampler::RareSampler::new(
                self.rare_sampler_enabled,
                self.rare_sampler_tps,
                std::time::Duration::from_secs_f64(self.rare_sampler_cooldown_secs),
                self.rare_sampler_cardinality,
                telemetry.counters().clone(),
            ),
            event_processor,
            telemetry,
            priority_telemetry: PriorityWindow::new(self.default_hostname.clone().filter(|host| !host.is_empty())),
            static_settings: SamplerSettings {
                target_traces_per_second: self.target_traces_per_second,
                errors_per_second: self.errors_per_second,
                rare_sampler_enabled: self.rare_sampler_enabled,
            },
            agent_env: self.agent_env.clone().into(),
            remote_sampling: self.remote_sampling.clone(),
            applied_sampling: None,
        }
    }
}

#[async_trait]
impl TransformBuilder for TraceSamplerConfiguration {
    fn input_event_type(&self) -> EventType {
        EventType::Trace
    }

    fn outputs(&self) -> &[OutputDefinition<EventType>] {
        static OUTPUTS: LazyLock<Vec<OutputDefinition<EventType>>> = LazyLock::new(|| {
            vec![
                OutputDefinition::default_output(EventType::Trace),
                OutputDefinition::named_output("metrics", EventType::Metric),
            ]
        });
        &OUTPUTS
    }

    async fn build(&self, _context: BuildContext) -> Result<Box<dyn Transform + Send>, GenericError> {
        if !self.analyzed_rate_by_service.is_empty() {
            warn!("analyzed_rate_by_service is deprecated, please use analyzed_spans instead");
        }
        Ok(Box::new(self.build_sampler()))
    }
}

impl MemoryBounds for TraceSamplerConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder.minimum().with_single_value::<TraceSampler>("component struct");

        // The catalog holds a hash map slot plus one LRU slab entry per tracked signature. A
        // configured 0 selects the default cap, matching the catalog's own resolution.
        let catalog_capacity = if self.max_catalog_entries == 0 {
            catalog::MAX_CATALOG_ENTRIES
        } else {
            self.max_catalog_entries
        };
        builder
            .minimum()
            .with_map::<signature::ServiceSignature, u32>("priority sampler catalog map", catalog_capacity)
            .with_map::<signature::ServiceSignature, signature::Signature>(
                "priority sampler catalog entries",
                catalog_capacity,
            )
            // Each cataloged service is published under its environment and possibly an empty one, plus the default.
            .with_map::<String, (f64, bool)>("priority sampler published rates", 2 * catalog_capacity + 1);

        // Decision keys span the same (service, env) universe as the catalog, across a handful
        // of samplers. The window resets every ten seconds, so steady-state growth follows active
        // combinations; within a window, growth is capped at the telemetry's decision-key limit,
        // with excess combinations rolled into one bucket per sampler.
        builder
            .minimum()
            .with_map::<telemetry::DecisionKey, telemetry::DecisionCounts>("sampler decision window", catalog_capacity);

        // The priority telemetry window starts empty and grows up to its key cap.
        builder
            .firm()
            .with_map::<crate::common::traces::TracerTags, priority_telemetry::PriorityCounts>(
                "sampler priority telemetry window",
                priority_telemetry::MAX_TAG_KEYS + 1,
            );

        // Event extraction rates are bounded by their configured size, plus one nested operation
        // map per configured service.
        let analyzed_operations: usize = self.analyzed_spans_by_service.values().map(|ops| ops.len()).sum();
        builder
            .minimum()
            .with_map::<String, HashMap<String, f64>>(
                "analyzed spans service rates",
                self.analyzed_spans_by_service.len(),
            )
            .with_map::<String, f64>("analyzed spans operation rates", analyzed_operations)
            .with_map::<String, f64>("legacy analyzed service rates", self.analyzed_rate_by_service.len());
    }
}

pub struct TraceSampler {
    sampling_rate: f64,
    error_tracking_standalone: bool,
    error_sampling_enabled: bool,
    probabilistic_sampler_enabled: bool,
    probabilistic: probabilistic::ProbabilisticSampler,
    error_sampler: errors::ErrorsSampler,
    priority_sampler: priority_sampler::PrioritySampler,
    no_priority_sampler: score_sampler::NoPrioritySampler,
    rare_sampler: rare_sampler::RareSampler,
    event_processor: EventProcessor,
    telemetry: DecisionWindow,
    /// Sampling priorities of Datadog traces, keyed by receiver tags.
    priority_telemetry: PriorityWindow,
    /// Local settings used when a remote configuration leaves a field unset.
    static_settings: SamplerSettings,
    /// Agent environment, used to select a remote `by_env` entry.
    agent_env: MetaString,
    remote_sampling: TraceSamplingSubscription,
    /// Last update handled, so each buffer does not reapply the same settings.
    applied_sampling: Option<Arc<RemoteSampling>>,
}

/// The outcome of evaluating a trace against the configured samplers.
struct SamplerOutcome {
    /// Whether the trace should be kept.
    keep: bool,
    /// The final sampling priority.
    priority: SamplingPriority,
    /// The decision maker that the trace gets, if any.
    ///
    /// For an OTLP trace with the APM probabilistic sampler off, it is the decision maker of the OTLP receiver. The
    /// receiver of the Agent writes it before the samplers run, so the trace keeps it whichever sampler decides the
    /// trace. Otherwise, it is the decision maker of the APM probabilistic sampler when that sampler keeps the trace.
    decision_maker: Option<MetaString>,
    /// The index of the root span the samplers evaluated against, when one was found.
    root_span_idx: Option<usize>,
    /// The sampler that decided the trace.
    sampler: telemetry::SamplerName,
    /// Whether the samplers decided without short-circuiting, so event extraction should run.
    extract_events: bool,
}

impl SamplerOutcome {
    /// Creates an outcome without a decision maker.
    const fn new(
        keep: bool, priority: SamplingPriority, root_span_idx: Option<usize>, sampler: telemetry::SamplerName,
        extract_events: bool,
    ) -> Self {
        Self {
            keep,
            priority,
            decision_maker: None,
            root_span_idx,
            sampler,
            extract_events,
        }
    }
}

/// The priority and the decision maker that the OTLP receiver of the Agent gives a trace before its samplers run.
struct ReceiverDecision {
    priority: SamplingPriority,
    /// The decision maker that the receiver writes, only for the priorities 1 and 2.
    decision_maker: Option<MetaString>,
}

impl ReceiverDecision {
    /// Creates a decision with a decision maker only for a keep priority.
    fn new(priority: SamplingPriority, decision_maker: impl FnOnce() -> MetaString) -> Self {
        Self {
            priority,
            decision_maker: priority.is_keep().then(decision_maker),
        }
    }
}

/// Saves a copy of the root span before the sampler prunes the spans of `trace`, unless it already holds one.
///
/// The stats run after the sampler, so they read this copy instead of a root that may have been pruned or that no
/// longer anchors the surviving spans.
fn keep_original_root(trace: &mut Trace) {
    if trace.original_root.is_none() {
        trace.original_root = get_root_span_index(trace.spans()).map(|idx| Box::new(trace.spans()[idx].clone()));
    }
}

impl TraceSampler {
    /// Applies the latest accepted remote sampling configuration, if it has changed.
    ///
    /// Unset fields use local settings, not previous remote values. When the assignment becomes
    /// empty, the subscription keeps reporting the last configuration, as the Datadog Agent does. A newly published
    /// configuration can have the same values after a worker restart; applying it again preserves
    /// learned sampling rates and the rare sampler's record of seen span signatures.
    fn apply_remote_sampling(&mut self) {
        let Some(current) = self.remote_sampling.current() else {
            return;
        };
        if self
            .applied_sampling
            .as_ref()
            .is_some_and(|applied| Arc::ptr_eq(applied, &current))
        {
            return;
        }
        if let RemoteSampling::Remote { id, config } = &*current {
            let settings = config.resolve(&self.agent_env, &self.static_settings);
            debug!(config_id = %id, ?settings, "Applying remote sampling configuration.");
            // The Datadog Agent does not update the no-priority sampler from this product.
            self.priority_sampler
                .update_target_tps(settings.target_traces_per_second);
            self.error_sampler.update_target_tps(settings.errors_per_second);
            self.rare_sampler.set_enabled(settings.rare_sampler_enabled);
        }
        self.applied_sampling = Some(current);
    }

    /// Applies pending sampling settings, then samples every trace in the buffer with those settings.
    fn process_buffer(&mut self, events: &mut EventsBuffer) {
        self.apply_remote_sampling();
        events.retain_events::<Trace, _>(|trace| self.process_trace(trace));
    }

    /// Check for user-set sampling priority in trace
    fn get_user_priority(&self, trace: &Trace, root_span_idx: usize) -> Option<SamplingPriority> {
        // First check the trace-level sampling priority. The Datadog decoders always set it. The OTLP translator sets
        // it to the last priority that it finds on the spans.
        if let Some(priority) = trace.priority {
            return Some(priority);
        }

        if trace.spans().is_empty() {
            return None;
        }

        // Fall back to checking spans when the trace has no trace-level priority.
        // Prefer the root span (common case), but fall back to scanning all spans to be robust to ordering.
        if let Some(root) = trace.spans().get(root_span_idx) {
            if let Some(priority_metric) = root
                .attributes
                .get(SAMPLING_PRIORITY_METRIC_KEY)
                .and_then(AttributeValue::as_f64)
            {
                return Some(SamplingPriority::from_f64(priority_metric));
            }
        }
        let spans = trace.spans();
        spans.iter().find_map(|span| {
            span.attributes
                .get(SAMPLING_PRIORITY_METRIC_KEY)
                .and_then(AttributeValue::as_f64)
                .map(SamplingPriority::from_f64)
        })
    }

    /// Returns `true` if the given trace ID should be probabilistically sampled.
    fn sample_probabilistic(&self, trace_id_high: u64, trace_id_low: u64) -> bool {
        self.probabilistic
            .sample(trace_id_high, trace_id_low, self.sampling_rate)
    }

    /// Returns `true` if the trace contains a span with an error.
    fn trace_contains_error(&self, trace: &Trace, consider_exception_span_events: bool) -> bool {
        trace.spans().iter().any(|span| {
            span.error() != 0 || (consider_exception_span_events && self.span_contains_exception_span_event(span))
        })
    }

    /// Returns `true` if the span has exception span events.
    ///
    /// This checks for the `_dd.span_events.has_exception` meta field set to `"true"`.
    fn span_contains_exception_span_event(&self, span: &Span) -> bool {
        if let Some(has_exception) = span
            .attributes
            .get("_dd.span_events.has_exception")
            .and_then(AttributeValue::as_string)
        {
            return has_exception == "true";
        }
        false
    }

    /// Computes the priority and the decision maker that the OTLP receiver of the Agent gives a trace before its
    /// samplers run.
    ///
    /// The receiver keeps `user_priority`, the priority that the client set. It gives a trace without one the priority
    /// 1 or 0 from the receiver rate. It writes a decision maker only for the priorities 1 and 2:
    ///
    /// - for a client priority, the decision maker that a tracer set upstream, or `-4` if there is none
    /// - for a keep of the receiver rate, `-9`
    ///
    /// Returns `None` for a Datadog trace, and when the APM probabilistic sampler is on. With that sampler on, the
    /// receiver leaves the decision to the samplers.
    ///
    /// See `OTLPReceiver.createChunks`:
    /// <https://github.com/DataDog/datadog-agent/blob/30c1a0d7743c448dd1657f28e0c1782732c76f07/pkg/trace/api/otlp.go#L593-L641>
    fn otlp_pre_sample(&self, trace: &Trace, user_priority: Option<SamplingPriority>) -> Option<ReceiverDecision> {
        let TraceIngestInfo::Otlp { receiver_sampling_rate } = trace.ingest_info() else {
            return None;
        };
        if self.probabilistic_sampler_enabled {
            return None;
        }
        let decision = match user_priority {
            Some(priority) => ReceiverDecision::new(priority, || {
                decision_maker::from_upstream(trace.spans())
                    .unwrap_or_else(|| MetaString::from_static(DECISION_MAKER_MANUAL))
            }),
            None => {
                let priority = if sample_by_rate(trace.trace_id_low, receiver_sampling_rate) {
                    SamplingPriority::AutoKeep
                } else {
                    SamplingPriority::AutoDrop
                };
                ReceiverDecision::new(priority, || MetaString::from_static(DECISION_MAKER_PROBABILISTIC))
            }
        };
        Some(decision)
    }

    /// Retains only the spans that the event processor chose in a dropped trace, and forwards it as events.
    ///
    /// The Agent forwards the spans that its event processor returns. It does not read `_dd.analyzed` from the spans,
    /// so a span that a client marked is not an event.
    fn forward_analyzed_spans(
        &self, trace: &mut Trace, priority: SamplingPriority, event_span_indices: &[usize],
    ) -> bool {
        let events: Vec<_> = event_span_indices
            .iter()
            .filter_map(|&index| trace.spans().get(index).cloned())
            .collect();
        if !events.is_empty() {
            keep_original_root(trace);
            trace.set_spans(events);
            trace.dropped_trace = true;
            trace.priority = Some(priority);
            true
        } else {
            false
        }
    }

    /// Returns the priority that the Agent holds on the chunk of a trace without an OTLP pre-sampling decision.
    ///
    /// The Agent reads the priority of the chunk, or -128 when the chunk has none. With the probabilistic sampler on,
    /// its OTLP receiver sets -128 on every OTLP chunk and leaves the decision to the samplers.
    fn incoming_priority(&self, trace: &Trace, root_span_idx: usize) -> SamplingPriority {
        if self.probabilistic_sampler_enabled && matches!(trace.ingest_info(), TraceIngestInfo::Otlp { .. }) {
            return SamplingPriority::NoPriority;
        }
        self.get_user_priority(trace, root_span_idx)
            .unwrap_or(SamplingPriority::NoPriority)
    }

    /// Apply Single Span Sampling to the trace
    /// Returns true if the trace was modified
    ///
    /// A span asks for it with a numeric `_dd.span_sampling.mechanism`. The Agent reads the key as a metric, so a
    /// string or a bool does not ask for it.
    ///
    /// When it prunes the trace, a copy of the root span moves to `trace.original_root`, which the stats read.
    fn single_span_sampling(&self, trace: &mut Trace) -> bool {
        let is_sampled = |span: &Span| {
            span.attributes
                .get(KEY_SPAN_SAMPLING_MECHANISM)
                .and_then(AttributeValue::as_num)
                .is_some()
        };
        let sampled = trace.spans().iter().filter(|span| is_sampled(span)).count();
        if sampled == 0 {
            return false;
        }
        if sampled < trace.spans().len() {
            keep_original_root(trace);
        }

        trace.retain_spans(|_, span| is_sampled(span));
        trace.dropped_trace = false;
        trace.priority = Some(SamplingPriority::UserKeep);
        true
    }

    /// Evaluates the given trace against all configured samplers.
    fn run_samplers(&mut self, trace: &mut Trace) -> SamplerOutcome {
        let outcome = self.run_samplers_inner(trace);

        // Unclaimed decisions carry no sampler identity, so recording them would inflate a
        // series that exists only to expose attribution gaps; empty and rootless traces are the
        // only unclaimed cases.
        if outcome.sampler != telemetry::SamplerName::Unknown {
            let (service, env) = self.decision_dimensions(trace, outcome.root_span_idx);
            self.telemetry
                .record_decision(outcome.keep, outcome.sampler, outcome.priority, service, env);
        }

        outcome
    }

    /// Reads the service and env dimensions a decision is recorded under.
    fn decision_dimensions(&self, trace: &Trace, root_span_idx: Option<usize>) -> (MetaString, MetaString) {
        match root_span_idx {
            Some(root_span_idx) => {
                let service = trace
                    .spans()
                    .get(root_span_idx)
                    .map(|span| MetaString::from(span.service()))
                    .unwrap_or_default();
                let env = get_trace_env(trace, root_span_idx).cloned().unwrap_or_default();
                (service, env)
            }
            None => (MetaString::empty(), MetaString::empty()),
        }
    }

    fn run_samplers_inner(&mut self, trace: &mut Trace) -> SamplerOutcome {
        // The name starts unclaimed; whichever sampler decides the trace claims it, so every
        // decision is recorded under exactly one sampler.
        let mut sampler_name = telemetry::SamplerName::Unknown;

        // logic taken from: https://github.com/DataDog/datadog-agent/blob/main/pkg/trace/agent/agent.go#L1066
        // Empty trace check
        if trace.spans().is_empty() {
            return SamplerOutcome::new(false, SamplingPriority::AutoDrop, None, sampler_name, false);
        }

        let Some(root_span_idx) = get_root_span_index(trace.spans()) else {
            return SamplerOutcome::new(false, SamplingPriority::AutoDrop, None, sampler_name, false);
        };

        // The two modes below decide without counting the priority. The trace-agent still reports a zero
        // `priority:none` count for the receiver tags of their traces.
        if self.error_tracking_standalone || self.probabilistic_sampler_enabled {
            self.priority_telemetry.register(&trace.payload);
        }

        // ETS: only sample traces containing errors (including exception span events); skip all other samplers.
        // logic taken from: https://github.com/DataDog/datadog-agent/blob/be33ac1490c4a34602cbc65a211406b73ad6d00/pkg/trace/agent/agent.go#L1068
        if self.error_tracking_standalone {
            sampler_name = telemetry::SamplerName::Error;
            // The Agent does not change the priority of a chunk in this mode, whether it keeps the trace or not.
            let user_priority = self.get_user_priority(trace, root_span_idx);
            let receiver = self.otlp_pre_sample(trace, user_priority);
            let priority = match &receiver {
                Some(receiver) => receiver.priority,
                None => self.incoming_priority(trace, root_span_idx),
            };
            let keep = self.trace_contains_error(trace, true)
                && self
                    .error_sampler
                    .sample_error(std::time::SystemTime::now(), trace, root_span_idx);
            return SamplerOutcome {
                decision_maker: receiver.and_then(|receiver| receiver.decision_maker),
                ..SamplerOutcome::new(keep, priority, Some(root_span_idx), sampler_name, false)
            };
        }

        // Run the rare sampler early, before all other samplers. This mirrors the Go agent behavior
        // where the rare sampler runs first to catch traces that would otherwise be dropped entirely.
        // logic taken from: https://github.com/DataDog/datadog-agent/blob/main/pkg/trace/agent/agent.go#L1078
        let rare = self.rare_sampler.sample(trace, root_span_idx);

        // Modern path: ProbabilisticSamplerEnabled = true
        if self.probabilistic_sampler_enabled {
            sampler_name = telemetry::SamplerName::Probabilistic;
            let mut prob_keep = false;
            let mut decision_maker = None;

            if rare {
                // Rare sampler wins over probabilistic sampling.
                sampler_name = telemetry::SamplerName::Rare;
                prob_keep = true;
            } else {
                if self.sample_probabilistic(trace.trace_id_high, trace.trace_id_low) {
                    decision_maker = Some(MetaString::from_static(DECISION_MAKER_PROBABILISTIC));
                    prob_keep = true;

                    if let Some(root_span) = trace.spans_mut().get_mut(root_span_idx) {
                        root_span.attributes.insert(
                            MetaString::from_static(PROB_RATE_KEY),
                            AttributeValue::Float(self.sampling_rate),
                        );
                    }
                } else if self.error_sampling_enabled && self.trace_contains_error(trace, false) {
                    sampler_name = telemetry::SamplerName::Error;
                    let now = std::time::SystemTime::now();
                    prob_keep = self.error_sampler.sample_error(now, trace, root_span_idx);
                }
            }

            let priority = if prob_keep {
                SamplingPriority::AutoKeep
            } else {
                SamplingPriority::AutoDrop
            };

            return SamplerOutcome {
                decision_maker,
                ..SamplerOutcome::new(prob_keep, priority, Some(root_span_idx), sampler_name, true)
            };
        }

        let user_priority = self.get_user_priority(trace, root_span_idx);
        // The trace-agent counts the priority of each trace that reaches this point, -128 as no priority.
        self.priority_telemetry.record(&trace.payload, user_priority);
        // The OTLP receiver of the Agent decides before any sampler runs. It keeps the priority of the client, and
        // gives a trace without one the priority of its rate. Its decision maker stays on the trace, whichever
        // sampler decides it.
        let receiver = self.otlp_pre_sample(trace, user_priority);
        let receiver_priority = receiver.as_ref().map(|receiver| receiver.priority);
        SamplerOutcome {
            decision_maker: receiver.and_then(|receiver| receiver.decision_maker),
            ..self.run_priority_samplers(trace, root_span_idx, rare, user_priority, receiver_priority)
        }
    }

    /// Runs the samplers that decide a trace by its sampling priority, which apply when error tracking standalone mode
    /// and the APM probabilistic sampler are off.
    ///
    /// `rare` is the verdict of the rare sampler, and `receiver_priority` is the priority that the OTLP receiver gave
    /// the trace, if any.
    fn run_priority_samplers(
        &mut self, trace: &mut Trace, root_span_idx: usize, rare: bool, user_priority: Option<SamplingPriority>,
        receiver_priority: Option<SamplingPriority>,
    ) -> SamplerOutcome {
        let now = std::time::SystemTime::now();
        let mut sampler_name;
        // The Agent does not change the priority of a chunk in this mode. Whichever sampler keeps or drops the trace,
        // it leaves the priority that the trace arrived with. A trace without a priority holds -128.
        let mut chunk_priority = user_priority.unwrap_or(SamplingPriority::NoPriority);
        // The Agent reads the priority -128 as no priority. A trace with it skips the manual drop and the
        // priority sampler, and goes to the sampler for traces without a priority.
        if let Some(priority) = user_priority.filter(|priority| *priority != SamplingPriority::NoPriority) {
            sampler_name = telemetry::SamplerName::Priority;
            if Self::trace_chunk_contains_probability_sampling(trace) {
                // Traces already sampled probabilistically upstream count under the probabilistic
                // sampler; the priority sampler still decides them.
                sampler_name = telemetry::SamplerName::Probabilistic;
            }
            if priority.as_i32() < 0 {
                // Manual drop: short-circuit and skip other samplers.
                return SamplerOutcome::new(false, priority, Some(root_span_idx), sampler_name, false);
            }

            if rare {
                sampler_name = telemetry::SamplerName::Rare;
                return SamplerOutcome::new(true, priority, Some(root_span_idx), sampler_name, true);
            }

            let client_dropped_p0s_weight = trace.payload.receiver().client_dropped_p0s_weight;
            if self
                .priority_sampler
                .sample(now, trace, root_span_idx, priority, client_dropped_p0s_weight)
            {
                return SamplerOutcome::new(true, priority, Some(root_span_idx), sampler_name, true);
            }
        } else if let Some(receiver_priority) = receiver_priority.filter(|_| user_priority.is_none()) {
            // Only an OTLP trace without any priority gets the receiver rate. The Agent does not apply that rate to a
            // trace with a client priority of -128, because it has found a priority for it.
            // The rare sampler keeps the trace with the priority and the decision maker that the receiver gave it.
            let receiver_keeps = receiver_priority == SamplingPriority::AutoKeep;
            chunk_priority = receiver_priority;

            // Rare check mirrors agent behavior: https://github.com/DataDog/datadog-agent/blob/main/pkg/trace/agent/agent.go#L1129-L1140
            if rare {
                sampler_name = telemetry::SamplerName::Rare;
                return SamplerOutcome::new(true, chunk_priority, Some(root_span_idx), sampler_name, true);
            }

            // The receiver's decision is the chunk's priority, so the priority sampler counts the trace, and publishes
            // a rate for its service, as the trace-agent's does for an OTLP chunk.
            // The receiver marks only a keep with the probabilistic decision maker, so a drop records under the
            // priority sampler, as in the trace-agent.
            sampler_name = if receiver_keeps || Self::trace_chunk_contains_probability_sampling(trace) {
                telemetry::SamplerName::Probabilistic
            } else {
                telemetry::SamplerName::Priority
            };
            let client_dropped_p0s_weight = trace.payload.receiver().client_dropped_p0s_weight;
            if self
                .priority_sampler
                .sample(now, trace, root_span_idx, chunk_priority, client_dropped_p0s_weight)
            {
                return SamplerOutcome::new(true, chunk_priority, Some(root_span_idx), sampler_name, true);
            }
        } else {
            sampler_name = telemetry::SamplerName::NoPriority;
            if rare {
                sampler_name = telemetry::SamplerName::Rare;
                return SamplerOutcome::new(true, chunk_priority, Some(root_span_idx), sampler_name, true);
            }
            if self.no_priority_sampler.sample(now, trace, root_span_idx) {
                return SamplerOutcome::new(true, chunk_priority, Some(root_span_idx), sampler_name, true);
            }
        }

        if self.error_sampling_enabled && self.trace_contains_error(trace, false) {
            sampler_name = telemetry::SamplerName::Error;
            let keep = self.error_sampler.sample_error(now, trace, root_span_idx);
            if keep {
                return SamplerOutcome::new(true, chunk_priority, Some(root_span_idx), sampler_name, true);
            }
        }

        // Default: drop the trace
        SamplerOutcome::new(false, chunk_priority, Some(root_span_idx), sampler_name, true)
    }

    /// Returns whether the trace was already sampled probabilistically upstream.
    ///
    /// Tracer head sampling and receiver-side sampling both stamp the decision maker, so the
    /// first span carrying it identifies the trace.
    fn trace_chunk_contains_probability_sampling(trace: &Trace) -> bool {
        trace
            .spans()
            .iter()
            .find_map(|span| {
                span.attributes
                    .get(TAG_DECISION_MAKER)
                    .and_then(AttributeValue::as_string)
            })
            .is_some_and(|dm| dm == DECISION_MAKER_PROBABILISTIC)
    }

    /// Fills in trace-level metadata from the spans.
    ///
    /// Origin comes from the root span's `_dd.origin` tag, and the decision maker is the first
    /// span in chunk order carrying `_dd.p.dm` - both only when not already set. This runs here,
    /// downstream of span filtering, so the metadata anchors to the final span population rather
    /// than the one that arrived at decode time. Top-level marks are not part of it: they must exist before the
    /// samplers run, so `mark_top_level_spans` sets them.
    fn backfill_trace_metadata(&self, trace: &mut Trace, root_span_idx: usize) {
        if trace.origin.is_empty() {
            if let Some(origin) = trace.spans()[root_span_idx]
                .attributes
                .get(TAG_ORIGIN)
                .and_then(AttributeValue::as_string)
            {
                trace.origin = origin.clone();
            }
        }

        if trace.decision_maker.is_none() {
            let first_decision_maker = trace.spans().iter().find_map(|span| {
                span.attributes
                    .get(TAG_DECISION_MAKER)
                    .and_then(AttributeValue::as_string)
            });
            if let Some(dm) = first_decision_maker {
                trace.decision_maker = Some(dm.clone());
            }
        }
    }

    /// Marks the top-level spans of the trace.
    ///
    /// A client that computed top-level spans keeps its marks, with its `_dd.top_level` flags promoted to
    /// `_top_level`; otherwise the marks come from the span relationships. The OTLP translator sets the flag from
    /// `enable_otlp_compute_top_level_by_span_kind`.
    ///
    /// This runs before the samplers, like `ComputeTopLevel` in the Agent, because the rare sampler only considers
    /// spans that carry a mark.
    fn mark_top_level_spans(&self, trace: &mut Trace) {
        if trace.payload.receiver().client_computed_top_level {
            let ingest_info = trace.ingest_info();
            update_tracer_top_level(trace.spans_mut(), ingest_info);
        } else {
            compute_top_level(trace.spans_mut());
        }
    }

    /// Writes the decision maker of the sampling to the trace chunk, and to the span where the Agent writes it.
    ///
    /// The OTLP receiver of the Agent writes its decision maker to the first span of the trace, over the value that the
    /// span holds. The APM probabilistic sampler writes its decision maker to the root span of a Datadog trace, and to
    /// no span of an OTLP trace. The other spans keep their own decision makers, because downstream systems rely on
    /// them.
    ///
    /// This runs before the sampler prunes the spans, so the first span is the first one that the sampler received.
    fn apply_decision_maker(&self, trace: &mut Trace, decision_maker: MetaString, root_span_idx: usize) {
        let span_idx = match trace.ingest_info() {
            TraceIngestInfo::Otlp { .. } if self.probabilistic_sampler_enabled => None,
            TraceIngestInfo::Otlp { .. } => Some(0),
            TraceIngestInfo::Datadog => Some(root_span_idx),
        };
        if let Some(span) = span_idx.and_then(|idx| trace.spans_mut().get_mut(idx)) {
            span.attributes.insert(
                MetaString::from_static(TAG_DECISION_MAKER),
                AttributeValue::String(decision_maker.clone()),
            );
        }
        trace.decision_maker = Some(decision_maker);
    }

    /// Writes the sampling decision of a trace that the sampler keeps, or forwards as dropped, to its chunk.
    ///
    /// The chunk keeps the decision maker of the trace only for a priority above 0. That decision maker comes from the
    /// sampling, or else from the spans of the trace.
    fn apply_sampling_metadata(&self, trace: &mut Trace, keep: bool, priority: SamplingPriority) {
        trace.dropped_trace = !keep;
        trace.priority = Some(priority);
        if priority.as_i32() <= 0 {
            trace.decision_maker = None;
        }
    }

    fn process_trace(&mut self, trace: &mut Trace) -> bool {
        // The rare sampler reads the top-level marks.
        self.mark_top_level_spans(trace);

        // keep is a boolean that indicates if the trace should be kept or dropped
        // priority is the sampling priority
        // decision_maker is the tag that indicates the decision maker (probabilistic, error, etc.)
        // root_span_idx is the index of the root span of the trace
        let SamplerOutcome {
            keep,
            priority,
            decision_maker,
            root_span_idx,
            extract_events,
            ..
        } = self.run_samplers(trace);

        // Set the trace metadata before a forwarding path (keep, ETS, or single-span/analytics sampling) prunes the
        // spans, so every forwarded trace carries it. The spans are the ones that reach the sampler, after any span
        // filters.
        if let Some(root_idx) = root_span_idx {
            // The Agent sets the client rate of the root span from its `_sample_rate` before it samples the trace. No
            // sampler reads the client rate or writes `_sample_rate`, so setting it after them gives the same result.
            // TODO: set the client rate of Datadog traces too, as the Agent does.
            let ingest_info = trace.ingest_info();
            if matches!(ingest_info, TraceIngestInfo::Otlp { .. }) {
                if let Some(root) = trace.spans_mut().get_mut(root_idx) {
                    let rate = get_global_rate(root);
                    set_client_rate(root, rate, ingest_info);
                }
            }
            self.backfill_trace_metadata(trace, root_idx);
            if let Some(decision_maker) = decision_maker {
                self.apply_decision_maker(trace, decision_maker, root_idx);
            }
        }

        // Extract events from every trace the samplers did not short-circuit; surviving spans
        // carry the analyzed marker and their rate metadata whether the trace is kept or dropped,
        // and are forwarded as standalone events only when the trace is dropped.
        let events = if extract_events {
            self.event_processor.process(trace, root_span_idx, priority)
        } else {
            event_processor::EventCounts::default()
        };

        // Apply sampling metadata and forward if kept, or if ETS (dropped non-error traces are
        // forwarded with DroppedTrace=true, suppressing SSS/analytics).
        if keep || self.error_tracking_standalone {
            if root_span_idx.is_some() {
                self.apply_sampling_metadata(trace, keep, priority);
            }
            return true;
        }

        // logic taken from here: https://github.com/DataDog/datadog-agent/blob/main/pkg/trace/agent/agent.go#L980-L990
        // try single span sampling (keeps spans marked for sampling when trace would be dropped)
        let modified = self.single_span_sampling(trace);
        if !modified {
            // Fall back to extracted events if no SSS spans
            if self.forward_analyzed_spans(trace, priority, &events.sampled_span_indices) {
                return true;
            }
        } else if events.sampled > 0 {
            // Warn about both SSS and analytics events
            debug!(
                "Detected both analytics events AND single span sampling in the same trace. Single span sampling wins because App Analytics is deprecated."
            );
            return true;
        }

        // If we modified the trace with SSS, send it
        if modified {
            return true;
        }

        // Neither SSS nor analytics events found, drop the trace
        debug!(priority = priority.as_i32(), "Dropping trace.");
        false
    }
}

#[async_trait]
impl Transform for TraceSampler {
    async fn run(mut self: Box<Self>, mut context: TransformContext) -> Result<(), GenericError> {
        let mut health = context.take_health_handle();
        health.mark_ready();
        debug!("Trace sampler transform started.");

        let mut window = tokio::time::interval_at(tokio::time::Instant::now() + WINDOW, WINDOW);

        loop {
            select! {
                _ = health.live() => continue,
                _ = window.tick() => {
                    // Report the sampling telemetry through the dedicated metrics output, so the
                    // metrics flow into the metrics pipeline and on to the backend. The signature
                    // counts are read here, at report time, so a quiet window cannot republish
                    // stale gauges.
                    let mut events = self.telemetry.take_window_events(
                        self.priority_sampler.tracked_signature_count(),
                        self.no_priority_sampler.tracked_signature_count(),
                        self.error_sampler.tracked_signature_count(),
                    );
                    events.extend(self.event_processor.take_window_events());
                    events.extend(self.priority_telemetry.take_window_events());
                    context.dispatcher().buffered_named("metrics")?.send_all(events).await?;
                }
                maybe_events = context.events().next() => match maybe_events {
                    Some(mut events) => {
                        self.process_buffer(&mut events);
                        context.dispatcher().buffered()?.send_all(events).await?;
                    }
                    None => {
                        // The input stream has ended, so report the final window before stopping.
                        let mut events = self.telemetry.take_window_events(
                            self.priority_sampler.tracked_signature_count(),
                            self.no_priority_sampler.tracked_signature_count(),
                            self.error_sampler.tracked_signature_count(),
                        );
                        events.extend(self.event_processor.take_window_events());
                        events.extend(self.priority_telemetry.take_window_events());
                        context.dispatcher().buffered_named("metrics")?.send_all(events).await?;
                        break;
                    }
                }
            }
        }

        debug!("Trace sampler transform stopped.");
        Ok(())
    }
}

/// Returns sampler settings carrying the configuration defaults.
#[cfg(test)]
pub(crate) fn sampler_configuration(agent_env: AgentEnv) -> TraceSamplerConfiguration {
    TraceSamplerConfiguration {
        probabilistic_sampler_enabled: false,
        probabilistic_hash_seed: 0,
        probabilistic_full_trace_id: false,
        sampling_percentage: 0.0,
        error_sampling_enabled: true,
        error_tracking_standalone: false,
        errors_per_second: 0.0,
        target_traces_per_second: 0.0,
        extra_sample_rate: 1.0,
        max_catalog_entries: 0,
        agent_env,
        rare_sampler_enabled: false,
        rare_sampler_tps: 5.0,
        rare_sampler_cooldown_secs: 300.0,
        rare_sampler_cardinality: 200,
        analyzed_spans_by_service: HashMap::new(),
        analyzed_rate_by_service: HashMap::new(),
        max_events_per_second: 0.0,
        remote_sampling: TraceSamplingSubscription::default(),
        service_rates: ServiceRates::default(),
        default_hostname: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use datadog_agent_apm::sampling::test_util::TestSamplingPublisher;
    use saluki_core::components::test_util::TestComponentDriver;
    use saluki_core::data_model::event::metric::MetricValues;
    use saluki_core::data_model::event::{
        trace::{AttributeValue, ReceiverMetadata, Span as DdSpan, Trace, TraceIngestInfo},
        Event,
    };

    use super::event_processor::KEY_CLIENT_RATE;
    use super::*;
    use crate::common::datadog::OTEL_TRACE_ID_META_KEY;
    use crate::common::otlp::traces::transform::W3C_TRACESTATE_META_KEY;

    // Deterministic receiver sampling decisions at a rate of 0.5, from the Go trace agent's `TestCreateChunks`:
    // https://github.com/DataDog/datadog-agent/blob/c6f7e0bc2d5744601a10f231751948ac7a4ee781/pkg/trace/api/otlp_test.go#L740-L810
    const OTLP_TEST_RECEIVER_SAMPLING_RATE: f64 = 0.5;
    const OTLP_RECEIVER_KEPT_TRACE_ID: u64 = 123;
    const OTLP_RECEIVER_DROPPED_TRACE_ID: u64 = 1237892138897;

    fn create_test_sampler() -> TraceSampler {
        TraceSampler {
            sampling_rate: 1.0,
            error_sampling_enabled: true,
            error_tracking_standalone: false,
            probabilistic_sampler_enabled: true,
            probabilistic: probabilistic::ProbabilisticSampler::new(0, false),
            error_sampler: errors::ErrorsSampler::new(10.0, 1.0),
            priority_sampler: priority_sampler::PrioritySampler::new(
                MetaString::from("agent-env"),
                1.0,
                10.0,
                5000,
                ServiceRates::default(),
            ),
            no_priority_sampler: score_sampler::NoPrioritySampler::new(10.0, 1.0),
            rare_sampler: rare_sampler::RareSampler::new(
                false,
                5.0,
                std::time::Duration::from_secs(300),
                200,
                telemetry::SamplerCounters::new(),
            ),
            event_processor: EventProcessor::for_tests(&HashMap::new(), &HashMap::new(), f64::INFINITY),
            telemetry: telemetry::DecisionWindow::new(),
            priority_telemetry: PriorityWindow::new(None),
            static_settings: SamplerSettings {
                target_traces_per_second: 10.0,
                errors_per_second: 10.0,
                rare_sampler_enabled: false,
            },
            agent_env: MetaString::from("agent-env"),
            remote_sampling: TraceSamplingSubscription::default(),
            applied_sampling: None,
        }
    }

    fn create_test_span(span_id: u64, error: i32) -> DdSpan {
        DdSpan::new(
            MetaString::from("test-service"),
            MetaString::from("test-operation"),
            MetaString::from("test-resource"),
            MetaString::from("test-type"),
            span_id,
            0,    // parent_id
            0,    // start
            1000, // duration
            error,
        )
    }

    fn create_test_span_with_metrics(span_id: u64, metrics: HashMap<String, f64>) -> DdSpan {
        let attrs: saluki_common::collections::FastHashMap<MetaString, AttributeValue> = metrics
            .into_iter()
            .map(|(k, v)| (MetaString::from(k), AttributeValue::Float(v)))
            .collect();
        create_test_span(span_id, 0).with_attributes(attrs)
    }

    #[allow(dead_code)]
    fn create_test_span_with_meta(span_id: u64, meta: HashMap<String, String>) -> DdSpan {
        let attrs: saluki_common::collections::FastHashMap<MetaString, AttributeValue> = meta
            .into_iter()
            .map(|(k, v)| (MetaString::from(k), AttributeValue::String(MetaString::from(v))))
            .collect();
        create_test_span(span_id, 0).with_attributes(attrs)
    }

    fn create_test_trace(spans: Vec<DdSpan>) -> Trace {
        Trace::new(spans, TraceIngestInfo::Datadog)
    }

    fn create_otlp_test_trace(spans: Vec<DdSpan>, receiver_sampling_rate: f64, trace_id_low: u64) -> Trace {
        let mut trace = Trace::new(spans, TraceIngestInfo::Otlp { receiver_sampling_rate });
        trace.trace_id_low = trace_id_low;
        trace
    }

    fn create_span_with_parent_and_service(
        span_id: u64, parent_id: u64, service: &str, meta: &[(&str, &str)],
    ) -> DdSpan {
        let mut attrs = saluki_common::collections::FastHashMap::default();
        for (k, v) in meta {
            attrs.insert(MetaString::from(*k), AttributeValue::String(MetaString::from(*v)));
        }
        DdSpan::new(
            MetaString::from(service),
            MetaString::from("operation"),
            MetaString::from("resource"),
            MetaString::from("type"),
            span_id,
            parent_id,
            0,
            1000,
            0,
        )
        .with_attributes(attrs)
    }

    #[test]
    fn priority_keep_backfills_the_chunk_decision_maker_and_keeps_the_span_tags() {
        let mut sampler = TraceSampler {
            probabilistic_sampler_enabled: false,
            ..create_test_sampler()
        };
        let child = create_span_with_parent_and_service(2, 1, "svc", &[(TAG_DECISION_MAKER, "-8")]);
        let root = create_span_with_parent_and_service(1, 0, "svc", &[(TAG_DECISION_MAKER, "-3")]);
        let mut trace = create_test_trace(vec![child, root]);
        trace.priority = Some(SamplingPriority::UserKeep);

        assert!(sampler.process_trace(&mut trace));
        assert_eq!(
            trace.decision_maker.as_deref(),
            Some("-8"),
            "the chunk gets the decision maker of the first span that carries one"
        );
        let span_decision_makers: Vec<_> = trace
            .spans()
            .iter()
            .map(|span| {
                span.attributes
                    .get(TAG_DECISION_MAKER)
                    .and_then(AttributeValue::as_string)
            })
            .collect();
        assert_eq!(
            span_decision_makers,
            [Some(&MetaString::from("-8")), Some(&MetaString::from("-3"))],
            "the spans keep their own decision makers"
        );
    }

    #[test]
    fn keep_with_priority_zero_clears_the_chunk_decision_maker() {
        let mut sampler = TraceSampler {
            probabilistic_sampler_enabled: false,
            ..create_test_sampler()
        };
        // The error sampler keeps the error trace, and leaves the priority 0 on it.
        let mut root = create_test_span(1, 1);
        root.attributes.insert(
            MetaString::from(TAG_DECISION_MAKER),
            AttributeValue::String(MetaString::from("-8")),
        );
        let mut trace = create_test_trace(vec![root]);
        trace.priority = Some(SamplingPriority::AutoDrop);

        assert!(sampler.process_trace(&mut trace));
        assert_eq!(trace.priority, Some(SamplingPriority::AutoDrop));
        assert_eq!(trace.decision_maker, None);
        assert_eq!(
            trace.spans()[0]
                .attributes
                .get(TAG_DECISION_MAKER)
                .and_then(AttributeValue::as_string)
                .map(|s| s.as_ref()),
            Some("-8"),
            "the span keeps its own decision maker"
        );
    }

    #[test]
    fn backfill_promotes_origin_from_root_span() {
        let sampler = create_test_sampler();
        // The root is reported last here.
        let child = create_span_with_parent_and_service(2, 1, "svc", &[]);
        let root = create_span_with_parent_and_service(1, 0, "svc", &[("_dd.origin", "lambda")]);
        let mut trace = create_test_trace(vec![child, root]);

        let root_idx = get_root_span_index(trace.spans()).unwrap();
        sampler.backfill_trace_metadata(&mut trace, root_idx);

        assert_eq!(trace.origin.as_ref(), "lambda");
    }

    #[test]
    fn backfill_keeps_an_origin_already_set() {
        let sampler = create_test_sampler();
        let root = create_span_with_parent_and_service(1, 0, "svc", &[("_dd.origin", "synthetics-browser")]);
        let mut trace = create_test_trace(vec![root]);
        trace.origin = "ecs_managed_instances".into();

        let root_idx = get_root_span_index(trace.spans()).unwrap();
        sampler.backfill_trace_metadata(&mut trace, root_idx);

        assert_eq!(trace.origin.as_ref(), "ecs_managed_instances");
    }

    #[test]
    fn backfill_ignores_origin_from_non_root_span() {
        let sampler = create_test_sampler();
        let root = create_span_with_parent_and_service(1, 0, "svc", &[]);
        let child = create_span_with_parent_and_service(2, 1, "svc", &[("_dd.origin", "rum")]);
        let mut trace = create_test_trace(vec![root, child]);

        let root_idx = get_root_span_index(trace.spans()).unwrap();
        sampler.backfill_trace_metadata(&mut trace, root_idx);

        assert!(trace.origin.as_ref().is_empty());
    }

    #[test]
    fn backfill_promotes_first_decision_maker() {
        let sampler = create_test_sampler();
        let root = create_span_with_parent_and_service(1, 0, "svc", &[]);
        let early = create_span_with_parent_and_service(2, 1, "svc", &[("_dd.p.dm", "-8")]);
        let late = create_span_with_parent_and_service(3, 1, "svc", &[("_dd.p.dm", "-9")]);
        let mut trace = create_test_trace(vec![root, early, late]);

        let root_idx = get_root_span_index(trace.spans()).unwrap();
        sampler.backfill_trace_metadata(&mut trace, root_idx);

        assert_eq!(
            trace.decision_maker.as_deref(),
            Some("-8"),
            "first span carrying the tag wins - not a root-based rule"
        );
    }

    #[test]
    fn marks_top_level_fallback_when_span_kind_computation_disabled() {
        let sampler = create_test_sampler();
        // Roots, orphans, and service boundaries get marked; interior same-service spans don't.
        let root = create_span_with_parent_and_service(1, 0, "svc-a", &[]);
        let child = create_span_with_parent_and_service(2, 1, "svc-a", &[]);
        let orphan = create_span_with_parent_and_service(3, 0xEE, "svc-a", &[]);
        let other_service = create_span_with_parent_and_service(5, 1, "svc-b", &[]);
        let local_entry = create_span_with_parent_and_service(6, 5, "svc-a", &[]);
        let mut trace = create_test_trace(vec![root, child, orphan, other_service, local_entry]);

        sampler.mark_top_level_spans(&mut trace);

        let spans = trace.spans();
        let top_level = |sid: u64| {
            spans
                .iter()
                .find(|s| s.span_id() == sid)
                .unwrap()
                .attributes
                .get(crate::common::datadog::TOP_LEVEL_KEY)
                .and_then(AttributeValue::as_f64)
        };
        assert_eq!(top_level(1), Some(1.0), "root spans are marked");
        assert_eq!(
            top_level(3),
            Some(1.0),
            "orphans whose parent is missing from the chunk are marked"
        );
        assert_eq!(top_level(5), Some(1.0), "spans entering a different service are marked");
        assert_eq!(
            top_level(6),
            Some(1.0),
            "spans crossing back into the resource service are marked (local root)"
        );
        assert_eq!(
            top_level(2),
            None,
            "same-service children with their parent present are not marked"
        );
    }

    fn with_receiver(mut trace: Trace, receiver: ReceiverMetadata) -> Trace {
        trace.payload.receiver = Some(Arc::new(receiver));
        trace
    }

    fn client_computed_top_level() -> ReceiverMetadata {
        ReceiverMetadata {
            client_computed_top_level: true,
            ..ReceiverMetadata::default()
        }
    }

    fn top_level_mark(trace: &Trace, span_id: u64) -> Option<f64> {
        trace
            .spans()
            .iter()
            .find(|s| s.span_id() == span_id)
            .unwrap()
            .attributes
            .get(crate::common::datadog::TOP_LEVEL_KEY)
            .and_then(AttributeValue::as_f64)
    }

    #[test]
    fn keeps_client_top_level_marks_for_otlp_traces() {
        // The OTLP translator sets `client_computed_top_level` when it marks top-level spans by span kind.
        let sampler = create_test_sampler();
        let root = create_span_with_parent_and_service(1, 0, "svc", &[]);
        let child = create_span_with_parent_and_service(2, 1, "svc", &[]);
        let orphan = create_span_with_parent_and_service(3, 0xEE, "svc", &[]);
        let mut trace = with_receiver(
            create_otlp_test_trace(vec![root, child, orphan], 1.0, 1),
            client_computed_top_level(),
        );

        sampler.mark_top_level_spans(&mut trace);

        for span in trace.spans() {
            assert!(
                !span.attributes.contains_key(crate::common::datadog::TOP_LEVEL_KEY),
                "no span should get a computed top-level mark"
            );
        }
    }

    #[test]
    fn promotes_tracer_top_level_marks_when_client_computed_top_level() {
        let sampler = create_test_sampler();
        let root = create_span_with_parent_and_service(1, 0, "svc", &[]);
        let mut child = create_span_with_parent_and_service(2, 1, "svc", &[]);
        child.attributes.insert(
            MetaString::from_static(crate::common::datadog::TRACER_TOP_LEVEL_KEY),
            AttributeValue::Float(1.0),
        );
        let mut other = create_span_with_parent_and_service(3, 1, "other", &[]);
        other.attributes.insert(
            MetaString::from_static(crate::common::datadog::TRACER_TOP_LEVEL_KEY),
            AttributeValue::Float(0.0),
        );
        let mut trace = with_receiver(create_test_trace(vec![root, child, other]), client_computed_top_level());

        sampler.mark_top_level_spans(&mut trace);

        assert_eq!(top_level_mark(&trace, 1), None, "the root is not computed as top-level");
        assert_eq!(
            top_level_mark(&trace, 2),
            Some(1.0),
            "the tracer's `_dd.top_level` mark is promoted"
        );
        assert_eq!(
            top_level_mark(&trace, 3),
            None,
            "a `_dd.top_level` other than 1 is not promoted"
        );
    }

    #[test]
    fn reads_tracer_top_level_like_go_for_each_ingest_protocol() {
        let sampler = create_test_sampler();
        let flagged = |span_id: u64, value: AttributeValue| {
            let mut span = create_span_with_parent_and_service(span_id, 1, "svc", &[]);
            span.attributes.insert(
                MetaString::from_static(crate::common::datadog::TRACER_TOP_LEVEL_KEY),
                value,
            );
            span
        };
        let spans = || {
            vec![
                create_span_with_parent_and_service(1, 0, "svc", &[]),
                flagged(2, AttributeValue::Float(1.0)),
                flagged(3, AttributeValue::String(MetaString::from("1"))),
                flagged(4, AttributeValue::Bool(true)),
                flagged(5, AttributeValue::String(MetaString::from("abc"))),
            ]
        };

        // Datadog traces read the flag from numbers, numeric strings, and bools.
        let mut trace = with_receiver(create_test_trace(spans()), client_computed_top_level());
        sampler.mark_top_level_spans(&mut trace);
        assert_eq!(top_level_mark(&trace, 2), Some(1.0));
        assert_eq!(top_level_mark(&trace, 3), Some(1.0));
        assert_eq!(top_level_mark(&trace, 4), Some(1.0));
        assert_eq!(top_level_mark(&trace, 5), None);

        // OTLP traces read it as a number only, as the trace-agent reads span metrics.
        let mut trace = with_receiver(create_otlp_test_trace(spans(), 1.0, 1), client_computed_top_level());
        sampler.mark_top_level_spans(&mut trace);
        assert_eq!(top_level_mark(&trace, 2), Some(1.0));
        assert_eq!(top_level_mark(&trace, 3), None);
        assert_eq!(top_level_mark(&trace, 4), None);
        assert_eq!(top_level_mark(&trace, 5), None);
    }

    #[test]
    fn computes_top_level_without_client_computed_top_level() {
        let sampler = create_test_sampler();
        for mut trace in [
            create_test_trace(vec![
                create_span_with_parent_and_service(1, 0, "svc", &[]),
                create_span_with_parent_and_service(2, 1, "svc", &[]),
            ]),
            create_otlp_test_trace(
                vec![
                    create_span_with_parent_and_service(1, 0, "svc", &[]),
                    create_span_with_parent_and_service(2, 1, "svc", &[]),
                ],
                1.0,
                1,
            ),
        ] {
            sampler.mark_top_level_spans(&mut trace);

            assert_eq!(top_level_mark(&trace, 1), Some(1.0), "the root span is marked");
            assert_eq!(top_level_mark(&trace, 2), None, "the same-service child is not marked");
        }
    }

    // In the trace-agent, the OTLP receiver's decision is the chunk's priority, which it hands to the priority sampler,
    // so OTLP services take part in the rates it publishes.
    #[test]
    fn otlp_receiver_decisions_feed_the_priority_sampler() {
        for trace_id in [OTLP_RECEIVER_KEPT_TRACE_ID, OTLP_RECEIVER_DROPPED_TRACE_ID] {
            let mut sampler = TraceSampler {
                probabilistic_sampler_enabled: false,
                error_sampling_enabled: false,
                ..create_test_sampler()
            };
            let mut trace =
                create_otlp_test_trace(vec![create_test_span(1, 0)], OTLP_TEST_RECEIVER_SAMPLING_RATE, trace_id);

            let outcome = sampler.run_samplers(&mut trace);

            let kept = trace_id == OTLP_RECEIVER_KEPT_TRACE_ID;
            assert_eq!(outcome.keep, kept);
            // `_dd.p.dm:-9` marks only a kept chunk, so a drop records under the priority sampler.
            let expected = if kept {
                telemetry::SamplerName::Probabilistic
            } else {
                telemetry::SamplerName::Priority
            };
            assert_eq!(outcome.sampler, expected, "trace {trace_id}");
            assert_eq!(
                outcome.priority,
                if kept {
                    SamplingPriority::AutoKeep
                } else {
                    SamplingPriority::AutoDrop
                }
            );
            assert_eq!(
                sampler.priority_sampler.test_total_seen_weight(),
                1.0,
                "trace {trace_id}"
            );
        }
    }

    /// Builds an OTLP trace of unmarked spans for the rare sampler: a root and a child that enters another service.
    ///
    /// The receiver rate is 0, so the OTLP pre-sampling drops the trace unless the rare sampler keeps it.
    fn unmarked_otlp_trace(first_span_id: u64) -> Trace {
        let root = create_span_with_parent_and_service(first_span_id, 0, "svc-a", &[]);
        let child = create_span_with_parent_and_service(first_span_id + 1, first_span_id, "svc-b", &[]);
        create_otlp_test_trace(vec![root, child], 0.0, 1)
    }

    fn has_rare_mark(trace: &Trace) -> bool {
        trace
            .spans()
            .iter()
            .any(|span| span.attributes.contains_key(rare_sampler::RARE_KEY))
    }

    #[test]
    fn rare_sampler_sees_top_level_fallback_marks_on_unmarked_otlp_traces() {
        // The translator does not mark spans by span kind here, so `client_computed_top_level` stays false and the
        // sampler computes the marks. The rare sampler must see them.
        let mut sampler = create_sampler_with_rare_enabled();
        sampler.probabilistic_sampler_enabled = false;

        let mut first = unmarked_otlp_trace(1);
        assert!(
            sampler.process_trace(&mut first),
            "the first trace holds new signatures, so the rare sampler keeps it"
        );
        assert!(has_rare_mark(&first), "the rare sampler writes `_dd.rare`");
        assert_eq!(top_level_mark(&first, 1), Some(1.0), "the root is marked");
        assert_eq!(
            top_level_mark(&first, 2),
            Some(1.0),
            "the span that enters another service is marked"
        );
        assert_eq!(first.priority, Some(SamplingPriority::AutoDrop));

        let mut second = unmarked_otlp_trace(11);
        assert!(
            !sampler.process_trace(&mut second),
            "the same signatures within the cooldown are not rare, and the receiver rate drops the trace"
        );
        assert!(
            !has_rare_mark(&second),
            "the rare sampler does not write `_dd.rare` again"
        );
        assert_eq!(
            top_level_mark(&second, 11),
            Some(1.0),
            "the marks are set on a dropped trace"
        );
    }

    #[test]
    fn rare_sampler_ignores_unmarked_otlp_traces_when_it_is_disabled() {
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false;

        let mut trace = unmarked_otlp_trace(1);
        assert!(!sampler.process_trace(&mut trace));
        assert!(!has_rare_mark(&trace));
        assert_eq!(top_level_mark(&trace, 1), Some(1.0));
    }

    #[test]
    fn priority_sampled_trace_is_unchanged_by_marking_before_the_samplers() {
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false;

        let mut root = create_span_with_parent_and_service(1, 0, "svc-a", &[]);
        root.attributes.insert(
            MetaString::from(SAMPLING_PRIORITY_METRIC_KEY),
            AttributeValue::Float(f64::from(SamplingPriority::UserKeep.as_i32())),
        );
        let child = create_span_with_parent_and_service(2, 1, "svc-b", &[]);
        let mut trace = create_test_trace(vec![root, child]);

        assert!(sampler.process_trace(&mut trace));
        assert!(!trace.dropped_trace);
        assert_eq!(trace.priority, Some(SamplingPriority::UserKeep));
        assert!(!has_rare_mark(&trace));
        assert_eq!(top_level_mark(&trace, 1), Some(1.0));
        assert_eq!(top_level_mark(&trace, 2), Some(1.0));

        let mut root = create_span_with_parent_and_service(3, 0, "svc-a", &[]);
        root.attributes.insert(
            MetaString::from(SAMPLING_PRIORITY_METRIC_KEY),
            AttributeValue::Float(f64::from(SamplingPriority::AutoDrop.as_i32())),
        );
        let mut dropped = create_test_trace(vec![root]);
        assert!(!sampler.process_trace(&mut dropped), "a client drop stays dropped");
    }

    #[test]
    fn priority_sampler_counts_client_dropped_p0s_weight() {
        let mut sampler = TraceSampler {
            probabilistic_sampler_enabled: false,
            ..create_test_sampler()
        };
        let mut metrics = HashMap::new();
        metrics.insert(
            SAMPLING_PRIORITY_METRIC_KEY.to_string(),
            f64::from(SamplingPriority::AutoKeep.as_i32()),
        );
        let mut trace = with_receiver(
            create_test_trace(vec![create_test_span_with_metrics(1, metrics)]),
            ReceiverMetadata {
                client_dropped_p0s_weight: 2.5,
                ..ReceiverMetadata::default()
            },
        );

        let outcome = sampler.run_samplers(&mut trace);

        assert!(outcome.keep);
        assert_eq!(outcome.sampler, telemetry::SamplerName::Priority);
        // The root weighs 1, plus the payload's per-chunk dropped-P0 weight.
        assert_eq!(sampler.priority_sampler.test_total_seen_weight(), 3.5);
    }

    #[test]
    fn process_trace_backfills_metadata_for_forwarded_traces() {
        let mut sampler = create_test_sampler();
        sampler.sampling_rate = 1.0; // keeps the trace, so it is forwarded
        sampler.probabilistic_sampler_enabled = true;

        let child = create_span_with_parent_and_service(2, 1, "svc", &[]);
        let root = create_span_with_parent_and_service(1, 0, "svc", &[("_dd.origin", "lambda")]);
        let mut trace = create_test_trace(vec![child, root]);

        let forwarded = sampler.process_trace(&mut trace);
        assert!(forwarded);
        assert_eq!(
            trace.origin.as_ref(),
            "lambda",
            "origin is backfilled for forwarded traces"
        );
        assert!(
            trace
                .spans()
                .iter()
                .any(|s| s.attributes.contains_key(crate::common::datadog::TOP_LEVEL_KEY)),
            "top-level marks are set for forwarded traces"
        );
    }

    #[test]
    fn sampler_decision_maker_overrides_backfill() {
        let sampler = create_test_sampler();
        let root = create_test_span(1, 0);
        let mut trace = create_test_trace(vec![root]);
        trace.decision_maker = Some(MetaString::from("-8"));

        sampler.apply_decision_maker(&mut trace, MetaString::from_static(DECISION_MAKER_PROBABILISTIC), 0);

        assert_eq!(trace.decision_maker.as_deref(), Some(DECISION_MAKER_PROBABILISTIC));
        assert_eq!(
            trace.spans()[0]
                .attributes
                .get(TAG_DECISION_MAKER)
                .and_then(AttributeValue::as_string)
                .map(|s| s.as_ref()),
            Some(DECISION_MAKER_PROBABILISTIC)
        );
    }

    #[test]
    fn user_priority_detection() {
        let sampler = create_test_sampler();

        // Test trace with user-set priority = 2 (UserKeep)
        let mut metrics = HashMap::new();
        metrics.insert(SAMPLING_PRIORITY_METRIC_KEY.to_string(), 2.0);
        let span = create_test_span_with_metrics(1, metrics);
        let trace = create_test_trace(vec![span]);
        let root_idx = get_root_span_index(trace.spans()).unwrap();

        assert_eq!(
            sampler.get_user_priority(&trace, root_idx),
            Some(SamplingPriority::UserKeep)
        );

        // Test trace with user-set priority = -1 (UserDrop)
        let mut metrics = HashMap::new();
        metrics.insert(SAMPLING_PRIORITY_METRIC_KEY.to_string(), -1.0);
        let span = create_test_span_with_metrics(1, metrics);
        let trace = create_test_trace(vec![span]);
        let root_idx = get_root_span_index(trace.spans()).unwrap();

        assert_eq!(
            sampler.get_user_priority(&trace, root_idx),
            Some(SamplingPriority::UserDrop)
        );

        // Test trace without user priority
        let span = create_test_span(1, 0);
        let trace = create_test_trace(vec![span]);
        let root_idx = get_root_span_index(trace.spans()).unwrap();

        assert_eq!(sampler.get_user_priority(&trace, root_idx), None);
    }

    #[test]
    fn trace_level_priority_takes_precedence() {
        let sampler = create_test_sampler();

        let mut metrics_root = HashMap::new();
        metrics_root.insert(SAMPLING_PRIORITY_METRIC_KEY.to_string(), 0.0);
        let root_span = create_test_span_with_metrics(1, metrics_root);

        let mut metrics_later = HashMap::new();
        metrics_later.insert(SAMPLING_PRIORITY_METRIC_KEY.to_string(), 1.0);
        let later_span = create_test_span_with_metrics(2, metrics_later).with_parent_id(1);

        let mut trace = create_test_trace(vec![root_span, later_span]);
        let root_idx = get_root_span_index(trace.spans()).unwrap();

        assert_eq!(
            sampler.get_user_priority(&trace, root_idx),
            Some(SamplingPriority::AutoDrop),
            "the root takes precedence over other spans"
        );

        trace.spans_mut()[root_idx]
            .attributes
            .remove(SAMPLING_PRIORITY_METRIC_KEY);
        assert_eq!(
            sampler.get_user_priority(&trace, root_idx),
            Some(SamplingPriority::AutoKeep),
            "a missing root priority leaves the child as a fallback"
        );

        trace.priority = Some(SamplingPriority::UserKeep);
        assert_eq!(
            sampler.get_user_priority(&trace, root_idx),
            Some(SamplingPriority::UserKeep),
            "the trace priority takes precedence over span metrics"
        );

        // Test that trace-level priority is used even when no span has priority
        let span_no_priority = create_test_span(3, 0);
        let mut trace_only_trace_level = create_test_trace(vec![span_no_priority]);
        trace_only_trace_level.priority = Some(SamplingPriority::AutoKeep);
        let root_idx = get_root_span_index(trace_only_trace_level.spans()).unwrap();

        assert_eq!(
            sampler.get_user_priority(&trace_only_trace_level, root_idx),
            Some(SamplingPriority::AutoKeep)
        );
    }

    #[test]
    fn manual_keep_with_trace_level_priority() {
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false; // Use legacy path that checks user priority

        // Test that manual keep (priority = 2) works via trace-level priority
        let span = create_test_span(1, 0);
        let mut trace = create_test_trace(vec![span]);
        trace.priority = Some(SamplingPriority::UserKeep);

        let SamplerOutcome {
            keep,
            priority,
            decision_maker,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep);
        assert_eq!(priority, SamplingPriority::UserKeep);
        assert_eq!(decision_maker, None);

        // Test manual drop (priority = -1) via trace-level priority
        let span = create_test_span(1, 0);
        let mut trace = create_test_trace(vec![span]);
        trace.priority = Some(SamplingPriority::UserDrop);

        let SamplerOutcome { keep, priority, .. } = sampler.run_samplers(&mut trace);
        assert!(!keep); // Should not keep when user drops
        assert_eq!(priority, SamplingPriority::UserDrop);

        // Test that priority = 1 (auto keep) via trace-level is also respected
        let span = create_test_span(1, 0);
        let mut trace = create_test_trace(vec![span]);
        trace.priority = Some(SamplingPriority::AutoKeep);

        let SamplerOutcome {
            keep,
            priority,
            decision_maker,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep);
        assert_eq!(priority, SamplingPriority::AutoKeep);
        assert_eq!(decision_maker, None);
    }

    #[test]
    fn probabilistic_sampling_known_decisions() {
        // The bucketed probabilistic sampler is fully deterministic: it hashes the trace ID into one of 0x4000
        // buckets and keeps the trace when `bucket < (rate * 0x4000)`. These cases pin the exact keep/drop decision
        // for known trace IDs at known rates, so a regression in the hash, the bucket mask, or the comparison is
        // caught (a determinism-only check would not catch any of those).
        //
        // Expected values were computed directly from the FNV-1a bucket math in `ProbabilisticSampler::sample`.
        // For reference, the trace IDs below hash to these buckets (out of 0x4000 = 16384):
        // 0x1234567890ABCDEF -> 1764, 0x0 -> 9301, u64::MAX -> 12365.
        struct Case {
            trace_id: u64,
            rate: f64,
            expected_keep: bool,
        }

        let cases = [
            // rate 1.0 keeps every trace (the maximum bucket, 16383, is always below 16384).
            Case {
                trace_id: 0x1234567890ABCDEF,
                rate: 1.0,
                expected_keep: true,
            },
            // rate 0.0 drops every trace (no bucket is below 0).
            Case {
                trace_id: 0x1234567890ABCDEF,
                rate: 0.0,
                expected_keep: false,
            },
            // Same trace ID (bucket 1764) flips from drop to keep as the rate crosses its bucket ratio (~0.108).
            Case {
                trace_id: 0x1234567890ABCDEF,
                rate: 0.10,
                expected_keep: false,
            },
            Case {
                trace_id: 0x1234567890ABCDEF,
                rate: 0.20,
                expected_keep: true,
            },
            // Trace ID 0 (bucket 9301) straddles rate 0.5 (scaled bucket 8192) vs 0.6 (scaled bucket 9830).
            Case {
                trace_id: 0,
                rate: 0.50,
                expected_keep: false,
            },
            Case {
                trace_id: 0,
                rate: 0.60,
                expected_keep: true,
            },
            // u64::MAX (bucket 12365) straddles rate 0.5 vs 0.8.
            Case {
                trace_id: u64::MAX,
                rate: 0.50,
                expected_keep: false,
            },
            Case {
                trace_id: u64::MAX,
                rate: 0.80,
                expected_keep: true,
            },
        ];

        for case in cases {
            let mut sampler = create_test_sampler();
            sampler.sampling_rate = case.rate;
            assert_eq!(
                sampler.sample_probabilistic(0, case.trace_id),
                case.expected_keep,
                "trace_id={:#018x} rate={}",
                case.trace_id,
                case.rate
            );
        }
    }

    #[test]
    fn probabilistic_sampling_is_deterministic() {
        // Determinism is a documented property of `ProbabilisticSampler::sample` (same trace ID + rate always yields
        // the same decision). This is intentionally a determinism-only check; correctness is covered by
        // `probabilistic_sampling_known_decisions`.
        let sampler = create_test_sampler();
        let trace_id = 0x1234567890ABCDEF_u64;
        assert_eq!(
            sampler.sample_probabilistic(0, trace_id),
            sampler.sample_probabilistic(0, trace_id)
        );
    }

    #[test]
    fn probabilistic_sampling_hash_seed_changes_decisions() {
        // A seed re-buckets every trace ID: 0x1234567890ABCDEF moves from bucket 1764 with seed 0 to
        // bucket 7338 with seed 22, so rates that straddle only one of the buckets flip decisions.
        let mut seeded = create_test_sampler();
        seeded.probabilistic = probabilistic::ProbabilisticSampler::new(22, false);

        // Bucket 7338 (7338/16384 = 0.4479): dropped below 0.45, kept above it.
        seeded.sampling_rate = 0.40;
        assert!(!seeded.sample_probabilistic(0, 0x1234567890ABCDEF));
        seeded.sampling_rate = 0.50;
        assert!(seeded.sample_probabilistic(0, 0x1234567890ABCDEF));

        // At rate 0.20 the zero-seed sampler keeps this trace (bucket 1764, pinned in
        // `probabilistic_sampling_known_decisions`) while the seeded sampler drops it.
        seeded.sampling_rate = 0.20;
        assert!(!seeded.sample_probabilistic(0, 0x1234567890ABCDEF));
        let mut unseeded = create_test_sampler();
        unseeded.sampling_rate = 0.20;
        assert!(unseeded.sample_probabilistic(0, 0x1234567890ABCDEF));
    }

    #[test]
    fn probabilistic_sampling_full_trace_id_mode_hashes_both_halves() {
        let high = 0xAABBCCDD00112233_u64;
        let low = 0x1234567890ABCDEF_u64;

        // Legacy mode buckets on the low half alone, so the high half cannot move the decision.
        let mut legacy = create_test_sampler();
        legacy.probabilistic = probabilistic::ProbabilisticSampler::new(22, false);
        legacy.sampling_rate = 0.45;
        assert_eq!(
            legacy.sample_probabilistic(0, low),
            legacy.sample_probabilistic(high, low)
        );

        // Full mode hashes the 16-byte big-endian ID, high half first: (high, low) lands in bucket
        // 454 (kept at 0.05, dropped at 0.02), moving the decision relative to legacy mode.
        let mut full = create_test_sampler();
        full.probabilistic = probabilistic::ProbabilisticSampler::new(22, true);
        full.sampling_rate = 0.02;
        assert!(!full.sample_probabilistic(high, low));
        full.sampling_rate = 0.05;
        assert!(full.sample_probabilistic(high, low));

        // A zero high half is still a different input than legacy mode: the halves swap byte
        // ranges, bucket 14666 versus 7338 (kept at 0.90, dropped at 0.89).
        full.sampling_rate = 0.89;
        assert!(!full.sample_probabilistic(0, low));
        full.sampling_rate = 0.90;
        assert!(full.sample_probabilistic(0, low));
    }

    #[test]
    fn every_trace_is_counted_under_exactly_one_sampler() {
        // With the probabilistic sampler enabled at rate 1.0, every trace is decided (and kept) by
        // it: the sum of seen across all decision keys must equal the number of traces, with no
        // double counting across samplers.
        let mut sampler = create_test_sampler();

        for i in 0..10 {
            let span = create_test_span(i, 0);
            let mut trace = create_test_trace(vec![span]);
            sampler.run_samplers(&mut trace);
        }

        let decisions = sampler.telemetry.snapshot_decisions();
        let total_seen: u64 = decisions.values().map(|counts| counts.seen).sum();
        let total_kept: u64 = decisions.values().map(|counts| counts.kept).sum();
        assert_eq!(total_seen, 10);
        assert_eq!(total_kept, 10);
        assert!(decisions
            .keys()
            .all(|key| key.sampler == telemetry::SamplerName::Probabilistic));
        assert!(decisions.keys().all(|key| key.service == "test-service"));
    }

    #[test]
    fn priority_decisions_are_counted_under_the_priority_sampler_with_priority_tag() {
        // A trace with a user-set sampling priority is decided by the priority sampler, and its
        // decision key carries that priority; no other sampler claims it.
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false;

        let mut metrics = HashMap::new();
        metrics.insert(SAMPLING_PRIORITY_METRIC_KEY.to_string(), 2.0);
        let span = create_test_span_with_metrics(1, metrics);
        let mut trace = create_test_trace(vec![span]);
        sampler.run_samplers(&mut trace);

        let decisions = sampler.telemetry.snapshot_decisions();
        assert_eq!(decisions.len(), 1);
        let (key, counts) = decisions.iter().next().unwrap();
        assert_eq!(key.sampler, telemetry::SamplerName::Priority);
        assert_eq!(key.priority, Some(SamplingPriority::UserKeep));
        assert_eq!(counts.seen, 1);
        assert_eq!(counts.kept, 1);
    }

    #[test]
    fn upstream_probability_sampling_reattributes_to_the_probabilistic_sampler() {
        // A trace already sampled probabilistically upstream carries the probabilistic decision
        // maker; its decision counts under the probabilistic sampler, without the priority
        // sampler's sampling_priority or target_env tags.
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false;

        let mut metrics = HashMap::new();
        metrics.insert(SAMPLING_PRIORITY_METRIC_KEY.to_string(), 2.0);
        let mut span = create_test_span_with_metrics(1, metrics);
        span.attributes.insert(
            MetaString::from_static(TAG_DECISION_MAKER),
            AttributeValue::String(MetaString::from_static(DECISION_MAKER_PROBABILISTIC)),
        );
        let mut trace = create_test_trace(vec![span]);
        sampler.run_samplers(&mut trace);

        let decisions = sampler.telemetry.snapshot_decisions();
        assert_eq!(decisions.len(), 1);
        let (key, _) = decisions.iter().next().unwrap();
        assert_eq!(key.sampler, telemetry::SamplerName::Probabilistic);
        assert_eq!(key.priority, None);
    }

    #[test]
    fn empty_traces_record_no_decision() {
        // Unclaimed decisions carry no sampler identity, so they never inflate the unknown series;
        // a real attribution gap remains the only thing that could produce one.
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false;

        let mut trace = create_test_trace(vec![]);
        sampler.run_samplers(&mut trace);
        assert!(sampler.telemetry.snapshot_decisions().is_empty());
    }

    #[test]
    fn error_detection() {
        let sampler = create_test_sampler();

        // Test trace with error field set
        let span_with_error = create_test_span(1, 1);
        let trace = create_test_trace(vec![span_with_error]);
        assert!(sampler.trace_contains_error(&trace, false));

        // Test trace without error
        let span_without_error = create_test_span(1, 0);
        let trace = create_test_trace(vec![span_without_error]);
        assert!(!sampler.trace_contains_error(&trace, false));
    }

    #[test]
    fn sampling_priority_order() {
        // Test modern path: error sampler overrides probabilistic drop
        let mut sampler = create_test_sampler();
        sampler.sampling_rate = 0.5; // 50% sampling rate
        sampler.probabilistic_sampler_enabled = true;

        // Create trace with error that would be dropped by probabilistic
        // Using a trace ID that we know will be dropped at 50% rate
        let span_with_error = create_test_span(1, 1);
        let mut trace = create_test_trace(vec![span_with_error]);
        trace.trace_id_low = u64::MAX - 1;

        let SamplerOutcome {
            keep,
            priority,
            decision_maker,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep);
        assert_eq!(priority, SamplingPriority::AutoKeep);
        assert_eq!(decision_maker, None); // Error sampler doesn't set decision_maker

        // Test legacy path: user priority is respected
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false; // Use legacy path

        let mut metrics = HashMap::new();
        metrics.insert(SAMPLING_PRIORITY_METRIC_KEY.to_string(), 2.0);
        let span = create_test_span_with_metrics(1, metrics);
        let mut trace = create_test_trace(vec![span]);

        let SamplerOutcome {
            keep,
            priority,
            decision_maker,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep);
        assert_eq!(priority, SamplingPriority::UserKeep);
        assert_eq!(decision_maker, None);
    }

    #[test]
    fn empty_trace_handling() {
        let mut sampler = create_test_sampler();
        let mut trace = create_test_trace(vec![]);

        let SamplerOutcome { keep, priority, .. } = sampler.run_samplers(&mut trace);
        assert!(!keep);
        assert_eq!(priority, SamplingPriority::AutoDrop);
    }

    #[test]
    fn root_span_detection() {
        // Test 1: Root span with parent_id = 0 (common case)
        let root_span = DdSpan::new(
            MetaString::from("service"),
            MetaString::from("operation"),
            MetaString::from("resource"),
            MetaString::from("type"),
            1,
            0, // parent_id = 0 indicates root
            0,
            1000,
            0,
        );
        let child_span = DdSpan::new(
            MetaString::from("service"),
            MetaString::from("child_op"),
            MetaString::from("resource"),
            MetaString::from("type"),
            2,
            1, // parent_id = 1 (points to root)
            100,
            500,
            0,
        );
        // Put root span second to test that we find it even when not first
        let trace = create_test_trace(vec![child_span.clone(), root_span.clone()]);
        let root_idx = get_root_span_index(trace.spans()).unwrap();
        assert_eq!(trace.spans()[root_idx].span_id(), 1);

        // Test 2: Orphaned span (parent not in trace)
        let orphan_span = DdSpan::new(
            MetaString::from("service"),
            MetaString::from("orphan"),
            MetaString::from("resource"),
            MetaString::from("type"),
            3,
            999, // parent_id = 999 (doesn't exist in trace)
            200,
            300,
            0,
        );
        let trace = create_test_trace(vec![orphan_span]);
        let root_idx = get_root_span_index(trace.spans()).unwrap();
        assert_eq!(trace.spans()[root_idx].span_id(), 3);

        // Test 3: Multiple root candidates: should return the last one found (index 1)
        let span1 = create_test_span(1, 0);
        let span2 = create_test_span(2, 0);
        let trace = create_test_trace(vec![span1, span2]);
        // Both have parent_id = 0, should return the last one found (span_id = 2)
        let root_idx = get_root_span_index(trace.spans()).unwrap();
        assert_eq!(trace.spans()[root_idx].span_id(), 2);
    }

    #[test]
    fn single_span_sampling() {
        let mut sampler = create_test_sampler();

        // Test 1: Trace with SSS tags should be kept even when probabilistic would drop it
        sampler.sampling_rate = 0.0; // 0% sampling rate - should drop everything
        sampler.probabilistic_sampler_enabled = true;

        // Create span with SSS metric
        let mut attrs_map = saluki_common::collections::FastHashMap::default();
        attrs_map.insert(
            MetaString::from(KEY_SPAN_SAMPLING_MECHANISM),
            AttributeValue::Float(8.0),
        );
        let sss_span = create_test_span(1, 0).with_attributes(attrs_map.clone());

        // Create regular span without SSS
        let regular_span = create_test_span(2, 0);

        let mut trace = create_test_trace(vec![sss_span.clone(), regular_span]);

        // Apply SSS
        let modified = sampler.single_span_sampling(&mut trace);
        assert!(modified);
        assert_eq!(trace.spans().len(), 1); // Only SSS span kept
        assert_eq!(trace.spans()[0].span_id(), 1); // It's the SSS span

        // Check that trace has been marked as kept with high priority
        assert_eq!(trace.priority, Some(SamplingPriority::UserKeep));

        // Test 2: Trace without SSS tags should not be modified
        let trace_without_sss = create_test_trace(vec![create_test_span(3, 0)]);
        let mut trace_copy = trace_without_sss.clone();
        let modified = sampler.single_span_sampling(&mut trace_copy);
        assert!(!modified);
        assert_eq!(trace_copy.spans().len(), trace_without_sss.spans().len());
    }

    #[test]
    fn probabilistic_sampling_with_prob_rate_key() {
        let mut sampler = create_test_sampler();
        sampler.sampling_rate = 0.75; // 75% sampling rate
        sampler.probabilistic_sampler_enabled = true;

        // Use a trace ID that we know will be sampled
        let trace_id = 12345_u64;
        let root_span = DdSpan::new(
            MetaString::from("service"),
            MetaString::from("operation"),
            MetaString::from("resource"),
            MetaString::from("type"),
            1,
            0, // parent_id = 0 indicates root
            0,
            1000,
            0,
        );
        let mut trace = create_test_trace(vec![root_span]);
        trace.trace_id_low = trace_id;

        let SamplerOutcome {
            keep,
            priority,
            decision_maker,
            root_span_idx,
            ..
        } = sampler.run_samplers(&mut trace);

        if keep && decision_maker.as_deref() == Some(DECISION_MAKER_PROBABILISTIC) {
            // If sampled probabilistically, check that probRateKey was already added
            assert_eq!(priority, SamplingPriority::AutoKeep);
            assert_eq!(decision_maker.as_deref(), Some(DECISION_MAKER_PROBABILISTIC)); // probabilistic sampling marker

            // Check that the root span already has the probRateKey (it should have been added in run_samplers)
            let root_idx = root_span_idx.unwrap_or(0);
            let root_span = &trace.spans()[root_idx];
            assert!(root_span.attributes.contains_key(PROB_RATE_KEY));
            assert_eq!(
                root_span
                    .attributes
                    .get(PROB_RATE_KEY)
                    .and_then(AttributeValue::as_float),
                Some(0.75)
            );

            // Test that the decision maker still reaches the root span of the native trace
            let mut trace_with_metadata = trace.clone();
            sampler.apply_decision_maker(&mut trace_with_metadata, decision_maker.unwrap(), root_idx);

            // Check that decision maker tag was added
            let modified_root = &trace_with_metadata.spans()[root_idx];
            assert!(modified_root.attributes.contains_key(TAG_DECISION_MAKER));
            assert_eq!(
                modified_root
                    .attributes
                    .get(TAG_DECISION_MAKER)
                    .and_then(AttributeValue::as_string),
                Some(&MetaString::from(DECISION_MAKER_PROBABILISTIC))
            );
        }
    }

    // ── Rare-sampler interaction tests ──────────────────────────────────────────
    // Adapted from datadog-agent/pkg/trace/agent/agent_test.go TestSampling cases:
    // "rare-sampler-catch-unsampled", "rare-sampler-catch-sampled",
    // "rare-sampler-disabled", and related probabilistic path interactions.

    /// Create a top-level span eligible for rare sampling.
    ///
    /// The rare sampler only considers spans that have `_top_level=1` or `_dd.measured=1`.
    /// This helper sets `_top_level=1` so that the rare sampler can consider the span.
    fn create_top_level_span(span_id: u64) -> DdSpan {
        let mut attrs = saluki_common::collections::FastHashMap::default();
        attrs.insert(MetaString::from("_top_level"), AttributeValue::Float(1.0));
        create_test_span(span_id, 0).with_attributes(attrs)
    }

    /// Create a `TraceSampler` with the rare sampler enabled and a very high TPS limit so it
    /// freely samples first occurrences, plus a long TTL so second occurrences stay within TTL.
    fn create_sampler_with_rare_enabled() -> TraceSampler {
        TraceSampler {
            rare_sampler: rare_sampler::RareSampler::new(
                true,
                1000.0,
                std::time::Duration::from_secs(300),
                200,
                telemetry::SamplerCounters::new(),
            ),
            ..create_test_sampler()
        }
    }

    /// Adapted from Go "rare-sampler-catch-unsampled":
    ///
    /// Rare is enabled + probabilistic would drop → rare catches it (first occurrence).
    #[test]
    fn rare_sampler_catches_unsampled_trace() {
        let mut sampler = create_sampler_with_rare_enabled();
        sampler.sampling_rate = 0.0; // probabilistic drops everything
        sampler.probabilistic_sampler_enabled = true;

        let span = create_top_level_span(1);
        let mut trace = create_test_trace(vec![span]);

        let SamplerOutcome {
            keep,
            priority,
            decision_maker,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep, "rare sampler should catch first occurrence");
        assert_eq!(priority, SamplingPriority::AutoKeep);
        assert_eq!(decision_maker, None, "rare sampler does not set _dd.p.dm");
    }

    /// Adapted from Go "rare-sampler-catch-sampled" (first trace):
    ///
    /// Rare is enabled, first occurrence—trace is kept and `_dd.rare` is set on the span.
    #[test]
    fn rare_sampler_sets_rare_metric_on_first_occurrence() {
        let mut sampler = create_sampler_with_rare_enabled();
        sampler.sampling_rate = 0.0;
        sampler.probabilistic_sampler_enabled = true;

        let span = create_top_level_span(1);
        let mut trace = create_test_trace(vec![span]);

        let SamplerOutcome {
            keep,
            root_span_idx: root_idx,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep);
        let root = &trace.spans()[root_idx.unwrap()];
        assert_eq!(
            root.attributes
                .get(rare_sampler::RARE_KEY)
                .and_then(AttributeValue::as_float),
            Some(1.0),
            "_dd.rare should be 1 on first occurrence"
        );
    }

    /// Adapted from Go "rare-sampler-catch-sampled" (second trace same signature):
    ///
    /// Within the TTL, the same signature is no longer "rare" and rare doesn't re-sample it.
    /// With probabilistic at 0%, the trace should be dropped.
    #[test]
    fn rare_sampler_does_not_resample_within_ttl() {
        let mut sampler = create_sampler_with_rare_enabled();
        sampler.sampling_rate = 0.0;
        sampler.probabilistic_sampler_enabled = true;

        // First trace: rare catches it.
        let span1 = create_top_level_span(1);
        let mut trace1 = create_test_trace(vec![span1]);
        let SamplerOutcome { keep: keep1, .. } = sampler.run_samplers(&mut trace1);
        assert!(keep1, "first occurrence should be kept by rare sampler");

        // Second trace: same signature (same service/operation/resource on the top-level span),
        // still within TTL → rare won't catch it; probabilistic at 0% drops it.
        let span2 = create_top_level_span(2);
        let mut trace2 = create_test_trace(vec![span2]);
        let SamplerOutcome {
            keep: keep2,
            priority: priority2,
            ..
        } = sampler.run_samplers(&mut trace2);
        assert!(!keep2, "second occurrence within TTL should be dropped");
        assert_eq!(priority2, SamplingPriority::AutoDrop);
    }

    /// Adapted from Go "rare-sampler-disabled":
    ///
    /// Rare is disabled + probabilistic at 0% → trace is dropped.
    #[test]
    fn rare_sampler_disabled_does_not_catch_unsampled() {
        let mut sampler = create_test_sampler(); // rare disabled by default
        sampler.sampling_rate = 0.0;
        sampler.probabilistic_sampler_enabled = true;

        let span = create_top_level_span(1);
        let mut trace = create_test_trace(vec![span]);

        let SamplerOutcome { keep, priority, .. } = sampler.run_samplers(&mut trace);
        assert!(!keep, "rare disabled should not catch the trace");
        assert_eq!(priority, SamplingPriority::AutoDrop);
    }

    /// Rare + non-probabilistic path (priority path): rare catches `PriorityAutoDrop` on first
    /// occurrence, preserving the tracer-set priority rather than upgrading to AutoKeep.
    #[test]
    fn rare_sampler_catches_priority_auto_drop_in_legacy_path() {
        let mut sampler = create_sampler_with_rare_enabled();
        sampler.probabilistic_sampler_enabled = false;

        let mut attrs = saluki_common::collections::FastHashMap::default();
        attrs.insert(MetaString::from("_top_level"), AttributeValue::Float(1.0));
        attrs.insert(
            MetaString::from(SAMPLING_PRIORITY_METRIC_KEY),
            AttributeValue::Float(f64::from(SamplingPriority::AutoDrop.as_i32())),
        );
        let span = create_test_span(1, 0).with_attributes(attrs);
        let mut trace = create_test_trace(vec![span]);

        let SamplerOutcome {
            keep,
            priority,
            decision_maker,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep, "rare sampler should catch PriorityAutoDrop on first occurrence");
        assert_eq!(
            priority,
            SamplingPriority::AutoDrop,
            "tracer-set priority should be preserved"
        );
        assert_eq!(decision_maker, None);
    }

    /// Rare + non-probabilistic path (priority path): UserKeep priority is preserved, not
    /// downgraded to AutoKeep. Mirrors Go agent behavior at agent.go#L1129-1131.
    #[test]
    fn rare_sampler_preserves_user_keep_priority_in_legacy_path() {
        let mut sampler = create_sampler_with_rare_enabled();
        sampler.probabilistic_sampler_enabled = false;

        let mut attrs = saluki_common::collections::FastHashMap::default();
        attrs.insert(MetaString::from("_top_level"), AttributeValue::Float(1.0));
        attrs.insert(
            MetaString::from(SAMPLING_PRIORITY_METRIC_KEY),
            AttributeValue::Float(2.0),
        ); // UserKeep
        let span = create_test_span(1, 0).with_attributes(attrs);
        let mut trace = create_test_trace(vec![span]);

        let SamplerOutcome { keep, priority, .. } = sampler.run_samplers(&mut trace);
        assert!(keep);
        assert_eq!(
            priority,
            SamplingPriority::UserKeep,
            "UserKeep priority must not be downgraded to AutoKeep"
        );
    }

    /// Probabilistic path with 100% rate and rare disabled: keep with `_dd.p.dm = "-9"`.
    #[test]
    fn probabilistic_100_percent_keeps_trace_with_decision_maker() {
        let mut sampler = create_test_sampler(); // rare disabled
        sampler.sampling_rate = 1.0;
        sampler.probabilistic_sampler_enabled = true;

        let span = create_top_level_span(1);
        let mut trace = create_test_trace(vec![span]);

        let SamplerOutcome {
            keep,
            priority,
            decision_maker,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep);
        assert_eq!(priority, SamplingPriority::AutoKeep);
        assert_eq!(decision_maker.as_deref(), Some(DECISION_MAKER_PROBABILISTIC));
    }

    /// Probabilistic path with 0% rate and rare disabled: drop.
    #[test]
    fn probabilistic_0_percent_drops_trace() {
        let mut sampler = create_test_sampler(); // rare disabled
        sampler.sampling_rate = 0.0;
        sampler.probabilistic_sampler_enabled = true;
        sampler.error_sampling_enabled = false;

        let span = create_top_level_span(1);
        let mut trace = create_test_trace(vec![span]);

        let SamplerOutcome { keep, priority, .. } = sampler.run_samplers(&mut trace);
        assert!(!keep);
        assert_eq!(priority, SamplingPriority::AutoDrop);
    }

    #[test]
    fn otlp_rate_drops_record_under_the_priority_sampler() {
        // The drop is the chunk's priority, without the probabilistic decision maker, so it records under the
        // priority sampler, as in the trace-agent, never under the no-priority bucket.
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false;
        sampler.error_sampling_enabled = false;

        let mut trace = create_otlp_test_trace(
            vec![create_top_level_span(1)],
            OTLP_TEST_RECEIVER_SAMPLING_RATE,
            OTLP_RECEIVER_DROPPED_TRACE_ID,
        );

        let SamplerOutcome { keep, priority, .. } = sampler.run_samplers(&mut trace);
        assert!(!keep);
        assert_eq!(priority, SamplingPriority::AutoDrop);

        let decisions = sampler.telemetry.snapshot_decisions();
        let (key, counts) = decisions.iter().next().unwrap();
        assert_eq!(key.sampler, telemetry::SamplerName::Priority);
        assert_eq!(counts.seen, 1);
        assert_eq!(counts.kept, 0);
    }

    /// Rare sampler should catch OTLP traces without a sampling priority on their first occurrence,
    /// matching the Go agent behavior: https://github.com/DataDog/datadog-agent/blob/main/pkg/trace/agent/agent.go#L1129-L1140
    #[test]
    fn rare_sampler_catches_otlp_no_priority_trace() {
        let mut sampler = create_sampler_with_rare_enabled();
        sampler.probabilistic_sampler_enabled = false;
        sampler.error_sampling_enabled = false;

        let mut trace = create_otlp_test_trace(
            vec![create_top_level_span(1)],
            OTLP_TEST_RECEIVER_SAMPLING_RATE,
            OTLP_RECEIVER_DROPPED_TRACE_ID,
        );

        let SamplerOutcome {
            keep,
            priority,
            decision_maker,
            root_span_idx: root_idx,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(
            keep,
            "rare sampler should keep OTLP trace with no priority on first occurrence"
        );
        // The receiver dropped the trace and gave it the priority 0. The Agent leaves it there when the rare sampler
        // keeps the trace.
        assert_eq!(priority, SamplingPriority::AutoDrop);
        assert_eq!(decision_maker, None);
        assert_eq!(
            trace.spans()[root_idx.unwrap()]
                .attributes
                .get(rare_sampler::RARE_KEY)
                .and_then(AttributeValue::as_float),
            Some(1.0),
            "_dd.rare should be set to 1 on first occurrence"
        );
    }

    /// The Agent reads the priority -128 as no priority, so a trace with it goes to the sampler for traces without a
    /// priority. It is not a manual drop.
    #[test]
    fn priority_none_goes_to_the_no_priority_sampler() {
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false;

        let mut trace = create_test_trace(vec![create_top_level_span(1)]);
        trace.priority = Some(SamplingPriority::NoPriority);

        let SamplerOutcome { keep, priority, .. } = sampler.run_samplers(&mut trace);
        assert!(
            keep,
            "the sampler for traces without a priority should keep the first trace"
        );
        // The Agent leaves the priority of the chunk alone, so the kept trace still holds -128.
        assert_eq!(priority, SamplingPriority::NoPriority);

        let decisions = sampler.telemetry.snapshot_decisions();
        let (key, _) = decisions.iter().next().unwrap();
        assert_eq!(key.sampler, telemetry::SamplerName::NoPriority);
    }

    /// The Agent reads a v1.0 chunk's priority only from the chunk. A chunk with the priority -128 goes to the sampler
    /// for traces without a priority, even when a span has the `_sampling_priority_v1` metric.
    #[test]
    fn priority_none_ignores_the_span_priority() {
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false;

        let mut metrics = HashMap::new();
        metrics.insert(
            SAMPLING_PRIORITY_METRIC_KEY.to_string(),
            f64::from(SamplingPriority::UserKeep.as_i32()),
        );
        let mut trace = create_test_trace(vec![create_test_span_with_metrics(1, metrics)]);
        trace.priority = Some(SamplingPriority::NoPriority);

        let SamplerOutcome { priority, .. } = sampler.run_samplers(&mut trace);
        assert_eq!(priority, SamplingPriority::NoPriority);

        let decisions = sampler.telemetry.snapshot_decisions();
        let (key, _) = decisions.iter().next().unwrap();
        assert_eq!(key.sampler, telemetry::SamplerName::NoPriority);
    }

    /// The Agent finds a priority for an OTLP trace with the priority -128, so its receiver does not apply its own
    /// rate to the trace. The sampler for traces without a priority decides, and the receiver rate does not.
    #[test]
    fn otlp_priority_none_skips_the_receiver_rate() {
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false;

        // The receiver rate drops this trace when the trace has no priority.
        let mut trace = create_otlp_test_trace(
            vec![create_top_level_span(1)],
            OTLP_TEST_RECEIVER_SAMPLING_RATE,
            OTLP_RECEIVER_DROPPED_TRACE_ID,
        );
        trace.priority = Some(SamplingPriority::NoPriority);

        let SamplerOutcome {
            keep, decision_maker, ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep, "the receiver rate should not drop a trace with the priority -128");
        assert_eq!(decision_maker, None);

        let decisions = sampler.telemetry.snapshot_decisions();
        let (key, _) = decisions.iter().next().unwrap();
        assert_eq!(key.sampler, telemetry::SamplerName::NoPriority);
    }

    #[test]
    fn unknown_negative_priorities_are_manual_drops() {
        for priority in [SamplingPriority::from(-127), SamplingPriority::from(-5)] {
            let mut sampler = create_sampler_with_rare_enabled();
            sampler.probabilistic_sampler_enabled = false;

            let mut trace = create_test_trace(vec![create_top_level_span(1)]);
            trace.priority = Some(priority);

            let outcome = sampler.run_samplers(&mut trace);
            assert!(!outcome.keep, "manual drop takes precedence over the rare sampler");
            assert!(!outcome.extract_events, "manual drop skips event extraction");
            assert_eq!(outcome.priority, priority);
        }
    }

    /// The Agent's receiver decides first and gives the trace its priority and decision maker. The rare sampler keeps
    /// the trace with them, so a receiver-kept OTLP trace that rare also catches holds the priority 1 and the decision
    /// maker of the receiver.
    #[test]
    fn rare_keeps_a_receiver_kept_otlp_trace_with_the_receiver_priority_and_decision_maker() {
        let mut sampler = create_sampler_with_rare_enabled();
        sampler.probabilistic_sampler_enabled = false;

        let mut trace = create_receiver_kept_otlp_test_trace(vec![create_top_level_span(1)]);

        let SamplerOutcome {
            keep,
            priority,
            decision_maker,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep);
        assert_eq!(priority, SamplingPriority::AutoKeep);
        assert_eq!(decision_maker.as_deref(), Some(DECISION_MAKER_PROBABILISTIC));
    }

    /// The Agent does not change the priority of a chunk in error tracking standalone mode, so a native trace keeps the
    /// priority that it arrived with, whether the mode keeps it or not.
    #[test]
    fn ets_leaves_the_priority_of_a_native_trace() {
        let mut sampler = create_sampler_with_ets_legacy();

        for (priority, error) in [
            (SamplingPriority::AutoDrop, 0),
            (SamplingPriority::AutoKeep, 1),
            (SamplingPriority::UserKeep, 0),
        ] {
            let mut trace = create_test_trace(vec![create_test_span(1, error)]);
            trace.priority = Some(priority);

            let SamplerOutcome {
                priority: held,
                decision_maker,
                ..
            } = sampler.run_samplers(&mut trace);
            assert_eq!(held, priority, "priority {priority:?} should stay");
            assert_eq!(decision_maker, None);
        }
    }

    /// With the probabilistic sampler on, the Agent's receiver sets -128 on every OTLP chunk, even when the client
    /// sent a priority, and error tracking standalone mode does not change it.
    #[test]
    fn ets_otlp_probabilistic_path_holds_none_whatever_the_client_priority() {
        let mut sampler = create_sampler_with_ets_legacy();
        sampler.probabilistic_sampler_enabled = true;

        let mut trace = create_receiver_kept_otlp_test_trace(vec![create_test_span(1, 1)]);
        trace.priority = Some(SamplingPriority::UserKeep);

        let SamplerOutcome { keep, priority, .. } = sampler.run_samplers(&mut trace);
        assert!(keep);
        assert_eq!(priority, SamplingPriority::NoPriority);
    }

    /// Adapted from Go "probabilistic-rare-100":
    ///
    /// Rare fires before probabilistic is consulted, so even at 100% sampling rate the decision
    /// maker tag isn't set—the trace is attributed to rare, not probabilistic.
    #[test]
    fn rare_wins_over_probabilistic_no_decision_maker_tag() {
        let mut sampler = create_sampler_with_rare_enabled();
        sampler.sampling_rate = 1.0;
        sampler.probabilistic_sampler_enabled = true;

        let span = create_top_level_span(1);
        let mut trace = create_test_trace(vec![span]);

        let SamplerOutcome {
            keep,
            priority,
            decision_maker,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep);
        assert_eq!(priority, SamplingPriority::AutoKeep);
        assert_eq!(decision_maker, None, "rare takes precedence—_dd.p.dm must not be set");
    }

    /// Adapted from Go "error-sampled-prio-unsampled":
    ///
    /// Rare fires before the error sampler is reached. A no-priority error trace on its first
    /// occurrence is kept by rare, not by the error sampler.
    #[test]
    fn rare_catches_error_trace_before_error_sampler() {
        let mut sampler = create_sampler_with_rare_enabled();
        sampler.probabilistic_sampler_enabled = false;
        sampler.error_sampling_enabled = true;

        let span = create_top_level_span(1);
        let error_span = create_test_span(2, 1); // error=1
        let mut trace = create_test_trace(vec![span, error_span]);

        let SamplerOutcome {
            keep,
            priority,
            decision_maker,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep, "rare should catch the trace before the error sampler");
        // A trace without a priority keeps holding none, as the Agent leaves the chunk alone.
        assert_eq!(priority, SamplingPriority::NoPriority);
        assert_eq!(decision_maker, None);
    }

    // `error_sampling_enabled` (`apm_config.error_sampling_enabled`) is an ADP-only key. It defaults to `true`, which
    // matches the Agent: `runSamplers` in `pkg/trace/agent/agent.go` runs the error sampler on every trace that the
    // other samplers drop, and turns it off only with `errors_per_second: 0`, which ADP honors too. These tests pin
    // what the extra key turns off.

    /// Samples an error trace that the OTLP receiver drops, with error sampling on or off, and returns whether the
    /// sampler forwards it, with the trace.
    fn process_receiver_dropped_otlp_error_trace(error_sampling_enabled: bool) -> (bool, Trace) {
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false;
        sampler.error_sampling_enabled = error_sampling_enabled;

        let mut trace = create_otlp_test_trace(
            vec![create_test_span(1, 1)],
            OTLP_TEST_RECEIVER_SAMPLING_RATE,
            OTLP_RECEIVER_DROPPED_TRACE_ID,
        );
        let forwarded = sampler.process_trace(&mut trace);
        (forwarded, trace)
    }

    /// With error sampling on, the error sampler keeps an error trace that the receiver dropped. With it off, nothing
    /// does, and the trace is dropped.
    #[test]
    fn disabling_error_sampling_skips_the_rescue_of_a_receiver_dropped_otlp_trace() {
        let (forwarded, trace) = process_receiver_dropped_otlp_error_trace(true);
        assert!(forwarded, "the error sampler should keep the error trace");
        assert!(!trace.dropped_trace);
        // The Agent leaves the priority 0 that the receiver gave the trace.
        assert_eq!(trace.priority, Some(SamplingPriority::AutoDrop));
        assert_eq!(trace.decision_maker, None);
        assert!(
            trace.spans()[0].attributes.contains_key(score_sampler::ERRORS_RATE_KEY),
            "the error sampler should mark the root span"
        );

        let (forwarded, _) = process_receiver_dropped_otlp_error_trace(false);
        assert!(!forwarded, "no sampler should keep the trace");
    }

    /// The error sampler keeps an error trace with the user priority 0, and the Agent leaves the priority 0 on it.
    #[test]
    fn error_sampler_leaves_the_user_priority_zero_on_a_kept_trace() {
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false;

        let mut trace = create_test_trace(vec![create_test_span(1, 1)]);
        trace.priority = Some(SamplingPriority::AutoDrop);

        assert!(
            sampler.process_trace(&mut trace),
            "the error sampler should keep the error trace"
        );
        assert!(!trace.dropped_trace);
        assert_eq!(trace.priority, Some(SamplingPriority::AutoDrop));
        assert_eq!(trace.decision_maker, None);
    }

    /// With the probabilistic sampler on and a rate of 0, the error sampler is the only way to keep an error trace.
    #[test]
    fn disabling_error_sampling_skips_the_rescue_in_probabilistic_mode() {
        let process_error_trace = |error_sampling_enabled: bool| {
            let mut sampler = create_test_sampler();
            sampler.sampling_rate = 0.0;
            sampler.probabilistic_sampler_enabled = true;
            sampler.error_sampling_enabled = error_sampling_enabled;

            let mut trace = create_test_trace(vec![create_test_span(1, 1)]);
            let forwarded = sampler.process_trace(&mut trace);
            (forwarded, trace)
        };

        let (forwarded, trace) = process_error_trace(true);
        assert!(forwarded, "the error sampler should keep the error trace");
        assert_eq!(trace.priority, Some(SamplingPriority::AutoKeep));

        let (forwarded, _) = process_error_trace(false);
        assert!(!forwarded, "no sampler should keep the trace");
    }

    /// Error tracking standalone mode calls the error sampler on its own, so the switch does not turn it off.
    #[test]
    fn error_tracking_standalone_ignores_the_error_sampling_switch() {
        let mut sampler = create_sampler_with_ets();
        sampler.error_sampling_enabled = false;

        let mut trace = create_test_trace(vec![create_test_span(1, 1)]);
        let SamplerOutcome { keep, priority, .. } = sampler.run_samplers(&mut trace);

        assert!(keep, "ETS should keep an error trace whatever the switch says");
        // The Agent does not change the priority of a chunk in this mode.
        assert_eq!(priority, SamplingPriority::NoPriority);
    }

    /// Adapted from Go manual-drop short-circuit behavior:
    ///
    /// UserDrop (-1) priority is checked before rare runs in the priority path. A UserDrop trace
    /// must be dropped even when rare is enabled and would otherwise match.
    #[test]
    fn manual_drop_short_circuits_before_rare() {
        let mut sampler = create_sampler_with_rare_enabled();
        sampler.probabilistic_sampler_enabled = false;

        let mut attrs = saluki_common::collections::FastHashMap::default();
        attrs.insert(MetaString::from("_top_level"), AttributeValue::Float(1.0));
        attrs.insert(
            MetaString::from(SAMPLING_PRIORITY_METRIC_KEY),
            AttributeValue::Float(-1.0),
        ); // UserDrop
        let span = create_test_span(1, 0).with_attributes(attrs);
        let mut trace = create_test_trace(vec![span]);

        let SamplerOutcome { keep, priority, .. } = sampler.run_samplers(&mut trace);
        assert!(!keep, "UserDrop must be dropped even when rare would match");
        assert_eq!(priority, SamplingPriority::UserDrop);
    }

    // ── Error Tracking Standalone tests ─────────────────────────────────────────
    // Adapted from datadog-agent/pkg/trace/agent/agent.go runSamplers ETS block.

    fn create_sampler_with_ets() -> TraceSampler {
        TraceSampler {
            error_tracking_standalone: true,
            ..create_test_sampler()
        }
    }

    /// ETS enabled + trace with error → kept by error sampler.
    #[test]
    fn ets_keeps_trace_with_error() {
        let mut sampler = create_sampler_with_ets();

        let span = create_test_span(1, 1); // error=1
        let mut trace = create_test_trace(vec![span]);

        let SamplerOutcome {
            keep,
            priority,
            decision_maker,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep, "ETS should keep traces with errors");
        // The Agent does not change the priority of a chunk in this mode.
        assert_eq!(priority, SamplingPriority::NoPriority);
        assert_eq!(decision_maker, None, "ETS does not set a decision maker");
    }

    /// ETS enabled + trace without error → dropped; rare/probabilistic/priority not consulted.
    #[test]
    fn ets_drops_trace_without_error() {
        let mut sampler = create_sampler_with_ets();

        let span = create_test_span(1, 0); // error=0
        let mut trace = create_test_trace(vec![span]);

        let SamplerOutcome { keep, priority, .. } = sampler.run_samplers(&mut trace);
        assert!(!keep, "ETS should drop traces without errors");
        // The Agent does not change the priority of a chunk in this mode.
        assert_eq!(priority, SamplingPriority::NoPriority);
    }

    /// ETS enabled + non-error trace → forwarded with DroppedTrace=true; SSS/analytics suppressed.
    #[test]
    fn ets_forwards_dropped_trace_with_dropped_flag() {
        let mut sampler = create_sampler_with_ets();

        // Span with SSS metric — would trigger single span sampling in non-ETS mode.
        let mut attrs = saluki_common::collections::FastHashMap::default();
        attrs.insert(
            MetaString::from(KEY_SPAN_SAMPLING_MECHANISM),
            AttributeValue::Float(8.0),
        );
        let span = create_test_span(1, 0).with_attributes(attrs);
        let mut trace = create_test_trace(vec![span]);

        let forwarded = sampler.process_trace(&mut trace);
        assert!(forwarded, "ETS should forward non-error traces to intake");
        assert!(trace.dropped_trace, "non-error ETS trace should have DroppedTrace=true");
    }

    /// ETS enabled + trace with exception span event → kept (exception events count as errors in ETS).
    #[test]
    fn ets_keeps_trace_with_exception_span_event() {
        let mut sampler = create_sampler_with_ets();

        // Span with error=0 but exception span event metadata.
        let mut attrs = saluki_common::collections::FastHashMap::default();
        attrs.insert(
            MetaString::from("_dd.span_events.has_exception"),
            AttributeValue::String(MetaString::from("true")),
        );
        let span = create_test_span(1, 0).with_attributes(attrs);
        let mut trace = create_test_trace(vec![span]);

        let SamplerOutcome { keep, .. } = sampler.run_samplers(&mut trace);
        assert!(keep, "ETS should treat exception span events as errors");
    }

    /// ETS disabled → normal sampling path (probabilistic) is used.
    #[test]
    fn ets_disabled_uses_normal_sampling() {
        let mut sampler = create_test_sampler(); // ETS disabled
        sampler.sampling_rate = 1.0;
        sampler.probabilistic_sampler_enabled = true;

        let span = create_test_span(1, 0); // no error
        let mut trace = create_test_trace(vec![span]);

        let SamplerOutcome {
            keep, decision_maker, ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep, "normal probabilistic sampling should keep the trace");
        assert_eq!(decision_maker.as_deref(), Some(DECISION_MAKER_PROBABILISTIC));
    }

    // ── ETS + OTLP pre-sampling tests ────────────────────────────────────────────
    // These mirror DDA's OTLPReceiver.createChunks behavior which pre-assigns
    // priority/dm before runSamplersV1, so ETS sees those values even when it
    // short-circuits. See: pkg/trace/api/otlp.go#L561-L585.

    fn create_receiver_kept_otlp_test_trace(spans: Vec<DdSpan>) -> Trace {
        create_otlp_test_trace(spans, OTLP_TEST_RECEIVER_SAMPLING_RATE, OTLP_RECEIVER_KEPT_TRACE_ID)
    }

    fn create_sampler_with_ets_legacy() -> TraceSampler {
        TraceSampler {
            error_tracking_standalone: true,
            probabilistic_sampler_enabled: false,
            ..create_test_sampler()
        }
    }

    /// ETS + OTLP non-error trace (legacy sampler path): pre-sampling sets priority=AutoKeep and dm=-9.
    /// Mirrors DDA `OTLPReceiver` assigning priority=1 + dm=-9 before ETS returns early.
    #[test]
    fn ets_otlp_non_error_gets_presample_priority_and_dm() {
        let mut sampler = create_sampler_with_ets_legacy();

        let span = create_test_span(1, 0); // no error
        let mut trace = create_receiver_kept_otlp_test_trace(vec![span]);

        let SamplerOutcome {
            keep,
            priority,
            decision_maker: dm,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(!keep, "ETS should drop non-error OTLP traces");
        assert_eq!(
            priority,
            SamplingPriority::AutoKeep,
            "OTLP pre-sampling sets priority=AutoKeep even for ETS-dropped traces"
        );
        assert_eq!(
            dm.as_deref(),
            Some(DECISION_MAKER_PROBABILISTIC),
            "OTLP pre-sampling sets dm=-9"
        );
    }

    /// ETS + OTLP error trace (legacy sampler path): pre-sampling sets priority=AutoKeep and dm=-9.
    #[test]
    fn ets_otlp_error_gets_presample_priority_and_dm() {
        let mut sampler = create_sampler_with_ets_legacy();

        let span = create_test_span(1, 1); // error=1
        let mut trace = create_receiver_kept_otlp_test_trace(vec![span]);

        let SamplerOutcome {
            keep,
            priority,
            decision_maker: dm,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep, "ETS should keep error OTLP traces");
        assert_eq!(
            priority,
            SamplingPriority::AutoKeep,
            "OTLP pre-sampling sets priority=AutoKeep"
        );
        assert_eq!(
            dm.as_deref(),
            Some(DECISION_MAKER_PROBABILISTIC),
            "OTLP pre-sampling sets dm=-9"
        );
    }

    /// ETS + OTLP trace dropped by the receiver rate (legacy sampler path): a drop is not stamped with a decision maker.
    #[test]
    fn ets_otlp_receiver_drop_gets_drop_priority_and_no_dm() {
        let mut sampler = create_sampler_with_ets_legacy();

        let mut trace = create_otlp_test_trace(
            vec![create_test_span(1, 0)],
            OTLP_TEST_RECEIVER_SAMPLING_RATE,
            OTLP_RECEIVER_DROPPED_TRACE_ID,
        );

        assert!(sampler.process_trace(&mut trace), "ETS forwards non-error traces");
        assert!(trace.dropped_trace);
        assert_eq!(trace.priority, Some(SamplingPriority::AutoDrop));
        assert_eq!(trace.decision_maker, None);
    }

    /// A kept OTLP trace keeps the `_dd.prob_sr` that its root span arrived with. The Agent does not read or change
    /// the key when its receiver keeps a trace.
    #[test]
    fn otlp_receiver_keep_leaves_the_prob_rate_on_the_root() {
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false;

        let mut root = create_top_level_span(1);
        root.attributes
            .insert(MetaString::from_static(PROB_RATE_KEY), AttributeValue::Float(0.5));
        let mut trace = create_otlp_test_trace(
            vec![root],
            OTLP_TEST_RECEIVER_SAMPLING_RATE,
            OTLP_RECEIVER_KEPT_TRACE_ID,
        );

        let SamplerOutcome {
            keep,
            decision_maker,
            root_span_idx,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(keep, "the receiver rate should keep the trace");
        assert_eq!(decision_maker.as_deref(), Some(DECISION_MAKER_PROBABILISTIC));
        assert_eq!(
            trace.spans()[root_span_idx.unwrap()]
                .attributes
                .get(PROB_RATE_KEY)
                .and_then(AttributeValue::as_num),
            Some(0.5)
        );
    }

    /// Error tracking standalone mode pre-samples an OTLP trace as the receiver does, and also leaves the
    /// `_dd.prob_sr` of the root span alone.
    #[test]
    fn ets_otlp_receiver_keep_leaves_the_prob_rate_on_the_root() {
        let mut sampler = create_sampler_with_ets_legacy();

        let mut root = create_test_span(1, 0);
        root.attributes
            .insert(MetaString::from_static(PROB_RATE_KEY), AttributeValue::Float(0.5));
        let mut trace = create_otlp_test_trace(
            vec![root],
            OTLP_TEST_RECEIVER_SAMPLING_RATE,
            OTLP_RECEIVER_KEPT_TRACE_ID,
        );

        let SamplerOutcome {
            priority,
            root_span_idx,
            ..
        } = sampler.run_samplers(&mut trace);
        assert_eq!(priority, SamplingPriority::AutoKeep);
        assert_eq!(
            trace.spans()[root_span_idx.unwrap()]
                .attributes
                .get(PROB_RATE_KEY)
                .and_then(AttributeValue::as_num),
            Some(0.5)
        );
    }

    /// ETS + OTLP + probabilistic_sampler_enabled=true: `OTLPReceiver` defers, no pre-sampling.
    /// DDA's `OTLPReceiver` sets PriorityNone and skips when ProbabilisticSamplerEnabled.
    #[test]
    fn ets_otlp_probabilistic_path_skips_presample() {
        let mut sampler = create_sampler_with_ets_legacy();
        sampler.probabilistic_sampler_enabled = true; // override to prob path

        let span = create_test_span(1, 0); // no error
        let mut trace = create_receiver_kept_otlp_test_trace(vec![span]);

        let SamplerOutcome {
            keep,
            priority,
            decision_maker: dm,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(!keep, "ETS should drop non-error traces");
        // The Agent's receiver sets -128 on the chunk when the probabilistic sampler is on, and its error tracking
        // standalone mode does not change it.
        assert_eq!(
            priority,
            SamplingPriority::NoPriority,
            "no pre-sampling when probabilistic path active"
        );
        assert_eq!(dm, None, "no dm when probabilistic path active");
    }

    /// ETS + non-OTLP trace (legacy sampler path): behavior unchanged—no pre-sampling.
    #[test]
    fn ets_non_otlp_unaffected_by_presample() {
        let mut sampler = create_sampler_with_ets_legacy();

        let span = create_test_span(1, 0); // no error, no OTLP meta
        let mut trace = create_test_trace(vec![span]);

        let SamplerOutcome {
            keep,
            priority,
            decision_maker: dm,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(!keep, "ETS should drop non-error non-OTLP traces");
        assert_eq!(
            priority,
            SamplingPriority::NoPriority,
            "non-OTLP traces keep the priority of the chunk"
        );
        assert_eq!(dm, None, "non-OTLP traces get no dm");
    }

    /// ETS + OTLP trace with user-set priority: dm="-4" (manual sampling), matching DDA.
    #[test]
    fn ets_otlp_user_priority_gets_manual_dm() {
        let mut sampler = create_sampler_with_ets_legacy();

        let mut span = create_test_span(1, 0);
        span.attributes.insert(
            MetaString::from(SAMPLING_PRIORITY_METRIC_KEY),
            AttributeValue::Float(2.0),
        ); // UserKeep
        let mut trace = create_receiver_kept_otlp_test_trace(vec![span]);

        let SamplerOutcome {
            keep,
            priority,
            decision_maker: dm,
            ..
        } = sampler.run_samplers(&mut trace);
        assert!(!keep, "ETS drops non-error traces regardless of user priority");
        assert_eq!(priority, SamplingPriority::UserKeep, "user priority is preserved");
        assert_eq!(
            dm.as_deref(),
            Some(DECISION_MAKER_MANUAL),
            "user-set priority gets dm=-4"
        );
    }

    // ── OTLP receiver sampling tags ─────────────────────────────────────────────
    // The OTLP receiver of the Agent writes its decision maker to the first span of a trace that it keeps, and the
    // Agent sets the client rate of the root span from its `_sample_rate`. Both happen before the samplers run:
    // https://github.com/DataDog/datadog-agent/blob/30c1a0d7743c448dd1657f28e0c1782732c76f07/pkg/trace/api/otlp.go#L593-L641
    // https://github.com/DataDog/datadog-agent/blob/30c1a0d7743c448dd1657f28e0c1782732c76f07/pkg/trace/agent/agent.go#L444-L448

    fn decision_maker_of(span: &DdSpan) -> Option<&str> {
        span.attributes
            .get(TAG_DECISION_MAKER)
            .and_then(AttributeValue::as_string)
            .map(|decision_maker| decision_maker.as_ref())
    }

    fn with_attribute(mut span: DdSpan, key: &str, value: AttributeValue) -> DdSpan {
        span.attributes.insert(MetaString::from(key), value);
        span
    }

    fn string_value(value: &str) -> AttributeValue {
        AttributeValue::String(MetaString::from(value))
    }

    fn receiver_sampler() -> TraceSampler {
        TraceSampler {
            probabilistic_sampler_enabled: false,
            ..create_test_sampler()
        }
    }

    /// Builds an OTLP trace whose child comes before its root.
    fn child_first_otlp_trace(trace_id: u64, child: DdSpan, root: DdSpan) -> Trace {
        create_otlp_test_trace(
            vec![child.with_parent_id(1), root.with_span_id(1).with_parent_id(0)],
            OTLP_TEST_RECEIVER_SAMPLING_RATE,
            trace_id,
        )
    }

    #[test]
    fn receiver_keep_writes_its_decision_maker_to_the_first_span() {
        let mut sampler = receiver_sampler();
        let mut trace = child_first_otlp_trace(
            OTLP_RECEIVER_KEPT_TRACE_ID,
            create_test_span(2, 0),
            create_test_span(1, 0),
        );

        assert!(sampler.process_trace(&mut trace));
        assert_eq!(trace.priority, Some(SamplingPriority::AutoKeep));
        assert_eq!(decision_maker_of(&trace.spans()[0]), Some(DECISION_MAKER_PROBABILISTIC));
        assert_eq!(
            decision_maker_of(&trace.spans()[1]),
            None,
            "the root gets no decision maker"
        );
        assert_eq!(trace.decision_maker.as_deref(), Some(DECISION_MAKER_PROBABILISTIC));
    }

    #[test]
    fn client_keep_gets_the_upstream_or_the_manual_decision_maker() {
        // The receiver rate drops these traces, so only the client priority keeps them.
        let cases = [
            ("auto keep", SamplingPriority::AutoKeep, vec![], vec![], "-4"),
            ("user keep", SamplingPriority::UserKeep, vec![], vec![], "-4"),
            (
                "an upstream tag on another span",
                SamplingPriority::UserKeep,
                vec![],
                vec![(TAG_DECISION_MAKER, string_value("-3"))],
                "-3",
            ),
            (
                "a tracestate over a tag of mechanism 0 on the first span",
                SamplingPriority::UserKeep,
                vec![(TAG_DECISION_MAKER, string_value("-0"))],
                vec![(W3C_TRACESTATE_META_KEY, string_value("dd=s:2;t.dm:-5"))],
                "-5",
            ),
            (
                "an invalid upstream tag",
                SamplingPriority::AutoKeep,
                vec![(TAG_DECISION_MAKER, string_value("5"))],
                vec![],
                "-4",
            ),
        ];
        for (name, priority, child_attributes, root_attributes, expected) in cases {
            let mut child = create_test_span(2, 0);
            child
                .attributes
                .extend(child_attributes.into_iter().map(|(k, v)| (MetaString::from(k), v)));
            let mut root = create_test_span(1, 0);
            root.attributes
                .extend(root_attributes.iter().cloned().map(|(k, v)| (MetaString::from(k), v)));
            let mut trace = child_first_otlp_trace(OTLP_RECEIVER_DROPPED_TRACE_ID, child, root);
            trace.priority = Some(priority);

            let mut sampler = receiver_sampler();
            assert!(sampler.process_trace(&mut trace), "{name}");
            assert_eq!(trace.priority, Some(priority), "{name}");
            assert_eq!(decision_maker_of(&trace.spans()[0]), Some(expected), "{name}");
            assert_eq!(trace.decision_maker.as_deref(), Some(expected), "{name}");
            // The other spans keep their own tags.
            let root_decision_maker = root_attributes
                .iter()
                .find(|(key, _)| *key == TAG_DECISION_MAKER)
                .and_then(|(_, value)| value.as_string())
                .map(|value| value.as_ref());
            assert_eq!(decision_maker_of(&trace.spans()[1]), root_decision_maker, "{name}");
        }
    }

    #[test]
    fn ets_writes_the_receiver_decision_maker_only_for_a_keep_priority() {
        let cases = [
            (SamplingPriority::AutoKeep, Some(DECISION_MAKER_MANUAL)),
            (SamplingPriority::UserKeep, Some(DECISION_MAKER_MANUAL)),
            (SamplingPriority::AutoDrop, None),
            (SamplingPriority::UserDrop, None),
            (SamplingPriority::from(3), None),
            (SamplingPriority::NoPriority, None),
        ];
        for (priority, expected) in cases {
            let mut sampler = create_sampler_with_ets_legacy();
            let mut trace = child_first_otlp_trace(
                OTLP_RECEIVER_KEPT_TRACE_ID,
                create_test_span(2, 0),
                create_test_span(1, 0),
            );
            trace.priority = Some(priority);

            assert!(sampler.process_trace(&mut trace), "ETS forwards every trace");
            assert!(trace.dropped_trace);
            assert_eq!(trace.priority, Some(priority));
            assert_eq!(decision_maker_of(&trace.spans()[0]), expected, "priority {priority:?}");
            assert_eq!(decision_maker_of(&trace.spans()[1]), None, "priority {priority:?}");
            assert_eq!(trace.decision_maker.as_deref(), expected, "priority {priority:?}");
        }
    }

    #[test]
    fn otlp_root_gets_the_client_rate_of_its_sample_rate() {
        let cases = [
            (
                "a rate below 1",
                Some(AttributeValue::Float(0.25)),
                None,
                Some(AttributeValue::Float(0.25)),
            ),
            (
                "an integer rate of 0",
                Some(AttributeValue::Int(0)),
                None,
                Some(AttributeValue::Float(0.0)),
            ),
            (
                "a negative rate",
                Some(AttributeValue::Float(-0.5)),
                None,
                Some(AttributeValue::Float(-0.5)),
            ),
            ("no rate", None, Some(AttributeValue::Float(0.3)), None),
            (
                "a rate of 1",
                Some(AttributeValue::Float(1.0)),
                Some(AttributeValue::Float(0.3)),
                None,
            ),
            (
                "a rate above 1",
                Some(AttributeValue::Float(1.5)),
                Some(AttributeValue::Float(0.3)),
                None,
            ),
            (
                "a NaN rate",
                Some(AttributeValue::Float(f64::NAN)),
                Some(AttributeValue::Float(0.3)),
                None,
            ),
            (
                "a string rate",
                Some(string_value("0.5")),
                Some(AttributeValue::Float(0.3)),
                None,
            ),
            (
                "a string client rate",
                None,
                Some(string_value("0.3")),
                Some(string_value("0.3")),
            ),
            (
                "a rate below 1 and a string client rate",
                Some(AttributeValue::Float(0.25)),
                Some(string_value("0.3")),
                Some(AttributeValue::Float(0.25)),
            ),
        ];
        for (name, sample_rate, client_rate, expected) in cases {
            let mut root = create_test_span(1, 0);
            if let Some(sample_rate) = sample_rate {
                root = with_attribute(root, "_sample_rate", sample_rate);
            }
            if let Some(client_rate) = client_rate {
                root = with_attribute(root, KEY_CLIENT_RATE, client_rate);
            }
            let mut trace = child_first_otlp_trace(OTLP_RECEIVER_KEPT_TRACE_ID, create_test_span(2, 0), root);

            let mut sampler = receiver_sampler();
            assert!(sampler.process_trace(&mut trace), "{name}");
            assert_eq!(
                trace.spans()[1].attributes.get(KEY_CLIENT_RATE),
                expected.as_ref(),
                "{name}"
            );
            assert_eq!(trace.spans()[0].attributes.get(KEY_CLIENT_RATE), None, "{name}");
        }
    }

    #[test]
    fn otlp_root_gets_the_client_rate_in_every_sampling_mode() {
        let modes = [
            ("receiver", receiver_sampler()),
            ("error tracking standalone", create_sampler_with_ets_legacy()),
            ("APM probabilistic sampler", create_test_sampler()),
        ];
        for (name, mut sampler) in modes {
            // The receiver and the APM probabilistic sampler keep the trace, and error tracking standalone mode
            // forwards it as dropped.
            let root = with_attribute(create_test_span(1, 0), "_sample_rate", AttributeValue::Float(0.25));
            let mut trace = child_first_otlp_trace(OTLP_RECEIVER_KEPT_TRACE_ID, create_test_span(2, 0), root);

            assert!(sampler.process_trace(&mut trace), "{name}");
            assert_eq!(
                trace.spans()[1].attributes.get(KEY_CLIENT_RATE),
                Some(&AttributeValue::Float(0.25)),
                "{name}"
            );
        }
    }

    #[test]
    fn datadog_root_keeps_its_client_rate() {
        let root = with_attribute(create_top_level_span(1), "_sample_rate", AttributeValue::Float(0.25));
        let mut trace = create_test_trace(vec![root]);
        let mut sampler = create_test_sampler();

        assert!(sampler.process_trace(&mut trace));
        assert_eq!(trace.spans()[0].attributes.get(KEY_CLIENT_RATE), None);

        let root = with_attribute(create_top_level_span(1), KEY_CLIENT_RATE, AttributeValue::Float(0.3));
        let mut trace = create_test_trace(vec![root]);
        assert!(sampler.process_trace(&mut trace));
        assert_eq!(
            trace.spans()[0].attributes.get(KEY_CLIENT_RATE),
            Some(&AttributeValue::Float(0.3))
        );
    }

    #[test]
    fn events_of_a_dropped_otlp_trace_copy_the_client_rate_of_the_root() {
        let mut sampler = TraceSampler {
            error_sampling_enabled: false,
            ..receiver_sampler()
        };
        let child = with_attribute(create_test_span(2, 0), "_dd1.sr.eausr", AttributeValue::Float(1.0));
        let root = with_attribute(create_test_span(1, 0), "_sample_rate", AttributeValue::Float(0.25));
        let mut trace = child_first_otlp_trace(OTLP_RECEIVER_DROPPED_TRACE_ID, child, root);

        assert!(sampler.process_trace(&mut trace));
        assert!(trace.dropped_trace);
        assert_eq!(trace.spans().len(), 1);
        assert_eq!(trace.spans()[0].span_id(), 2);
        assert_eq!(
            trace.spans()[0].attributes.get(KEY_CLIENT_RATE),
            Some(&AttributeValue::Float(0.25))
        );
        assert_eq!(
            trace.decision_maker, None,
            "the receiver writes no decision maker for a drop"
        );
    }

    // ── Ingest information tests ────────────────────────────────────────────────
    // Regression tests: the sampler once classified a trace as OTLP by the `otel.trace_id` attribute on its root
    // span. Removing that attribute, or filtering out the original root, sent OTLP traces down the native path, and
    // a native trace carrying the attribute was sampled at the OTLP receiver rate. Classification now uses the
    // ingest information fixed when the trace is constructed.

    #[test]
    fn otlp_receiver_sampling_does_not_depend_on_span_attributes_or_root() {
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false;

        let span_sets = [
            ("rooted", vec![create_test_span(1, 0)]),
            (
                "original root removed",
                vec![
                    create_test_span(2, 0).with_parent_id(1),
                    create_test_span(3, 0).with_parent_id(2),
                ],
            ),
        ];
        let cases = [
            (
                OTLP_RECEIVER_KEPT_TRACE_ID,
                true,
                SamplingPriority::AutoKeep,
                Some(DECISION_MAKER_PROBABILISTIC),
            ),
            (OTLP_RECEIVER_DROPPED_TRACE_ID, false, SamplingPriority::AutoDrop, None),
        ];
        for (name, spans) in &span_sets {
            for (trace_id, want_keep, want_priority, want_dm) in cases {
                let mut trace = create_otlp_test_trace(spans.clone(), OTLP_TEST_RECEIVER_SAMPLING_RATE, trace_id);

                let SamplerOutcome {
                    keep,
                    priority,
                    decision_maker,
                    ..
                } = sampler.run_samplers(&mut trace);
                assert_eq!(keep, want_keep, "{name}, trace ID {trace_id}");
                assert_eq!(priority, want_priority, "{name}, trace ID {trace_id}");
                assert_eq!(decision_maker.as_deref(), want_dm, "{name}, trace ID {trace_id}");
            }
        }
    }

    #[test]
    fn native_trace_with_otel_trace_id_attribute_is_not_sampled_as_otlp() {
        let spoofed_trace = || {
            let mut span = create_top_level_span(1);
            span.attributes.insert(
                MetaString::from_static(OTEL_TRACE_ID_META_KEY),
                AttributeValue::String(MetaString::from("0000000000000000000000000000007b")),
            );
            let mut trace = create_test_trace(vec![span]);
            trace.trace_id_low = OTLP_RECEIVER_KEPT_TRACE_ID;
            trace
        };

        // Legacy path: the no-priority sampler decides, not the OTLP receiver rate.
        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false;
        let SamplerOutcome { decision_maker, .. } = sampler.run_samplers(&mut spoofed_trace());
        assert_eq!(decision_maker, None);
        let decisions = sampler.telemetry.snapshot_decisions();
        let (key, _) = decisions.iter().next().unwrap();
        assert_eq!(key.sampler, telemetry::SamplerName::NoPriority);

        // Error tracking standalone: no OTLP pre-sampling priority or decision maker.
        let mut sampler = create_sampler_with_ets_legacy();
        let SamplerOutcome {
            keep,
            priority,
            decision_maker,
            ..
        } = sampler.run_samplers(&mut spoofed_trace());
        assert!(!keep);
        assert_eq!(priority, SamplingPriority::NoPriority);
        assert_eq!(decision_maker, None);
    }

    #[test]
    fn probabilistic_decision_maker_placement_follows_ingest_info() {
        // The APM probabilistic sampler is enabled at a rate of 1.0, so both traces are kept by it. The OTLP trace
        // carries no `otel.trace_id` attribute but still gets its decision maker on the chunk only.
        let mut sampler = create_test_sampler();

        let mut otlp = create_receiver_kept_otlp_test_trace(vec![create_test_span(1, 0)]);
        assert!(sampler.process_trace(&mut otlp));
        assert_eq!(otlp.decision_maker.as_deref(), Some(DECISION_MAKER_PROBABILISTIC));
        assert!(!otlp.spans()[0].attributes.contains_key(TAG_DECISION_MAKER));

        let mut native = create_test_trace(vec![create_test_span(1, 0)]);
        assert!(sampler.process_trace(&mut native));
        assert_eq!(native.decision_maker.as_deref(), Some(DECISION_MAKER_PROBABILISTIC));
        assert_eq!(
            decision_maker_of(&native.spans()[0]),
            Some(DECISION_MAKER_PROBABILISTIC),
            "the root span of a Datadog trace gets the decision maker"
        );
    }

    #[test]
    fn analytics_events_forward_dropped_traces_with_only_event_spans() {
        let rates = HashMap::from([("test-service".to_string(), 1.0)]);
        let mut sampler = create_test_sampler();
        sampler.sampling_rate = 0.0; // probabilistic drops everything
        sampler.probabilistic_sampler_enabled = true;
        sampler.event_processor = EventProcessor::for_tests(&HashMap::new(), &rates, f64::INFINITY);

        let root = create_test_span(1, 0);
        let child = create_span_with_parent_and_service(2, 1, "other-service", &[]);
        let mut trace = create_test_trace(vec![root, child]);

        assert!(sampler.process_trace(&mut trace));
        // Only the extracted event spans are forwarded; the trace stays marked dropped so the
        // backend indexes them as standalone events, carrying the sampling priority.
        assert_eq!(trace.spans().len(), 1);
        assert!(trace.dropped_trace);
        assert_eq!(trace.priority, Some(SamplingPriority::AutoDrop));
        let event_span = &trace.spans()[0];
        assert!(event_span.attributes.contains_key(KEY_ANALYZED_SPANS));
        // Extraction rates of 1.0 are not written; the backend assumes 1.0.
        assert!(!event_span.attributes.contains_key("_dd1.sr.eausr"));
    }

    #[test]
    fn analytics_events_dropped_trace_without_survivors_is_not_forwarded() {
        let mut sampler = create_test_sampler();
        sampler.sampling_rate = 0.0; // probabilistic drops everything
        sampler.probabilistic_sampler_enabled = true;

        let mut trace = create_test_trace(vec![create_test_span(1, 0)]);
        // No extractor nominates the span, so the trace is dropped without events.
        assert!(!sampler.process_trace(&mut trace));
    }

    /// A span that a client marked with `_dd.analyzed`, and that no event rule chose, is not an event. The Agent drops
    /// a trace whose only candidate is such a span.
    #[test]
    fn client_analyzed_marker_does_not_forward_a_dropped_trace() {
        let mut sampler = create_test_sampler();
        sampler.sampling_rate = 0.0; // probabilistic drops everything
        sampler.probabilistic_sampler_enabled = true;

        let mut marked = create_test_span(1, 0);
        marked
            .attributes
            .insert(MetaString::from_static(KEY_ANALYZED_SPANS), AttributeValue::Int(1));
        let mut trace = create_test_trace(vec![marked]);

        assert!(!sampler.process_trace(&mut trace));
    }

    /// A dropped trace forwards the spans that the event processor chose, and not a span that a client marked.
    #[test]
    fn dropped_trace_forwards_only_the_events_that_the_processor_chose() {
        let rates = HashMap::from([("test-service".to_string(), 1.0)]);
        let mut sampler = create_test_sampler();
        sampler.sampling_rate = 0.0; // probabilistic drops everything
        sampler.probabilistic_sampler_enabled = true;
        sampler.event_processor = EventProcessor::for_tests(&HashMap::new(), &rates, f64::INFINITY);

        let root = create_test_span(1, 0);
        let mut marked_child = create_span_with_parent_and_service(2, 1, "other-service", &[]);
        marked_child
            .attributes
            .insert(MetaString::from_static(KEY_ANALYZED_SPANS), AttributeValue::Int(1));
        let mut trace = create_test_trace(vec![root, marked_child]);

        assert!(sampler.process_trace(&mut trace));
        let forwarded: Vec<u64> = trace.spans().iter().map(|span| span.span_id()).collect();
        assert_eq!(
            forwarded,
            vec![1],
            "only the span that the processor chose should be forwarded"
        );
        assert!(trace.dropped_trace);
    }

    /// A span that a client marked can share its ID with the span that the processor chose. Only the chosen span is
    /// forwarded.
    #[test]
    fn dropped_trace_forwards_the_chosen_event_when_a_marked_span_shares_its_id() {
        let rates = HashMap::from([("test-service".to_string(), 1.0)]);
        let mut sampler = create_test_sampler();
        sampler.sampling_rate = 0.0; // probabilistic drops everything
        sampler.probabilistic_sampler_enabled = true;
        sampler.event_processor = EventProcessor::for_tests(&HashMap::new(), &rates, f64::INFINITY);

        let root = create_test_span(1, 0);
        let mut marked_twin = create_span_with_parent_and_service(1, 1, "other-service", &[]);
        marked_twin
            .attributes
            .insert(MetaString::from_static(KEY_ANALYZED_SPANS), AttributeValue::Int(1));
        let mut trace = create_test_trace(vec![root, marked_twin]);

        assert!(sampler.process_trace(&mut trace));
        assert_eq!(trace.spans().len(), 1);
        assert_eq!(trace.spans()[0].service(), "test-service");
    }

    /// A kept trace carries the `_dd.analyzed` that a client set, as the Agent sends the spans of a kept trace as they
    /// are.
    #[test]
    fn kept_trace_keeps_the_client_analyzed_marker() {
        let mut sampler = create_test_sampler(); // probabilistic keeps everything
        let mut marked = create_test_span(1, 0);
        marked
            .attributes
            .insert(MetaString::from_static(KEY_ANALYZED_SPANS), AttributeValue::Int(1));
        let mut trace = create_test_trace(vec![marked, create_span_with_parent_and_service(2, 1, "child", &[])]);

        assert!(sampler.process_trace(&mut trace));
        assert!(!trace.dropped_trace);
        assert_eq!(trace.spans().len(), 2);
        assert!(trace.spans()[0].attributes.contains_key(KEY_ANALYZED_SPANS));
    }

    #[test]
    fn analytics_events_marks_ride_along_on_kept_traces() {
        let rates = HashMap::from([("test-service".to_string(), 1.0)]);
        let mut sampler = create_test_sampler();
        sampler.event_processor = EventProcessor::for_tests(&HashMap::new(), &rates, f64::INFINITY);

        let root = create_test_span(1, 0);
        let child = create_span_with_parent_and_service(2, 1, "other-service", &[]);
        let mut trace = create_test_trace(vec![root, child]);

        assert!(sampler.process_trace(&mut trace));
        // The full span payload is forwarded, with the analyzed mark riding along on the root.
        assert_eq!(trace.spans().len(), 2);
        assert!(!trace.dropped_trace);
        assert!(trace.spans()[0].attributes.contains_key(KEY_ANALYZED_SPANS));
        assert!(!trace.spans()[1].attributes.contains_key(KEY_ANALYZED_SPANS));
    }

    /// The Agent keeps a span for single span sampling only if its `_dd.span_sampling.mechanism` is a number, because
    /// it reads the key as a metric. A string or a bool does not ask for it.
    #[test]
    fn single_span_sampling_keeps_only_spans_with_a_numeric_mechanism() {
        let sampler = create_test_sampler();
        let span_with = |span_id: u64, value: AttributeValue| {
            let mut attrs = saluki_common::collections::FastHashMap::default();
            attrs.insert(MetaString::from(KEY_SPAN_SAMPLING_MECHANISM), value);
            create_test_span(span_id, 0).with_attributes(attrs)
        };

        let mut trace = create_test_trace(vec![
            span_with(1, AttributeValue::Int(8)),
            span_with(2, AttributeValue::Float(8.0)),
            span_with(3, AttributeValue::String(MetaString::from("8"))),
            span_with(4, AttributeValue::Bool(true)),
            create_test_span(5, 0),
        ]);

        assert!(sampler.single_span_sampling(&mut trace));
        let kept: Vec<u64> = trace.spans().iter().map(|span| span.span_id()).collect();
        assert_eq!(kept, vec![1, 2]);
        assert_eq!(trace.priority, Some(SamplingPriority::UserKeep));

        // Spans that only carry a string or a bool do not modify the trace.
        let mut trace = create_test_trace(vec![
            span_with(1, AttributeValue::String(MetaString::from("8"))),
            span_with(2, AttributeValue::Bool(true)),
        ]);
        assert!(!sampler.single_span_sampling(&mut trace));
        assert_eq!(trace.spans().len(), 2);
    }

    #[test]
    fn single_span_sampling_wins_over_analytics_events() {
        let rates = HashMap::from([("test-service".to_string(), 1.0)]);
        let mut sampler = create_test_sampler();
        sampler.sampling_rate = 0.0; // probabilistic drops everything
        sampler.probabilistic_sampler_enabled = true;
        sampler.event_processor = EventProcessor::for_tests(&HashMap::new(), &rates, f64::INFINITY);

        let mut attrs = saluki_common::collections::FastHashMap::default();
        attrs.insert(
            MetaString::from(KEY_SPAN_SAMPLING_MECHANISM),
            AttributeValue::Float(8.0),
        );
        let sss_span = create_test_span(1, 0).with_attributes(attrs);
        let mut trace = create_test_trace(vec![sss_span]);

        assert!(sampler.process_trace(&mut trace));
        // The trace is forwarded as kept by single span sampling, not as dropped events.
        assert_eq!(trace.spans().len(), 1);
        assert!(!trace.dropped_trace);
        assert_eq!(trace.priority, Some(SamplingPriority::UserKeep));
    }

    /// The APM stats transform reads the chunk origin only, so the sampler must copy the origin of the root span
    /// before single span sampling drops the root.
    #[test]
    fn single_span_sampling_keeps_the_origin_of_the_dropped_root() {
        let mut sampler = create_test_sampler();
        sampler.sampling_rate = 0.0;
        sampler.probabilistic_sampler_enabled = true;

        let root = create_span_with_parent_and_service(1, 0, "svc", &[("_dd.origin", "synthetics-browser")]);
        let mut attrs = saluki_common::collections::FastHashMap::default();
        attrs.insert(
            MetaString::from(KEY_SPAN_SAMPLING_MECHANISM),
            AttributeValue::Float(8.0),
        );
        let child = create_span_with_parent_and_service(2, 1, "svc", &[]).with_attributes(attrs);
        let mut trace = create_test_trace(vec![root, child]);

        assert!(sampler.process_trace(&mut trace));
        assert_eq!(trace.spans().len(), 1);
        assert_eq!(trace.origin.as_ref(), "synthetics-browser");
    }

    /// The stats run after the sampler, so the sampler keeps a copy of the root whenever single span sampling prunes
    /// the trace, even when the root survives, and keeps none when it prunes nothing.
    #[test]
    fn single_span_sampling_keeps_a_copy_of_the_root_only_when_it_prunes_the_trace() {
        let sampled = |span_id, parent_id, base: &[(&str, &str)]| {
            let mut span = create_span_with_parent_and_service(span_id, parent_id, "svc", base);
            span.attributes.insert(
                MetaString::from(KEY_SPAN_SAMPLING_MECHANISM),
                AttributeValue::Float(8.0),
            );
            span
        };
        let plain = |span_id, parent_id, base: &[(&str, &str)]| {
            create_span_with_parent_and_service(span_id, parent_id, "svc", base)
        };
        let base = [("_dd.base_service", "base")];
        let child = [("_dd.base_service", "child")];

        // Each row holds the spans, whether the trace is modified, how many spans survive, and whether a copy is kept.
        let cases = [
            (
                "root pruned",
                vec![plain(1, 0, &base), sampled(2, 1, &child)],
                true,
                1,
                true,
            ),
            (
                "root pruned without a base service",
                vec![plain(1, 0, &[]), sampled(2, 1, &child)],
                true,
                1,
                true,
            ),
            (
                "root kept and a child pruned",
                vec![sampled(1, 0, &base), plain(2, 1, &child)],
                true,
                1,
                true,
            ),
            (
                "root and a grandchild kept with the span between them pruned",
                vec![sampled(1, 0, &base), plain(2, 1, &child), sampled(3, 2, &child)],
                true,
                2,
                true,
            ),
            (
                "every span sampled",
                vec![sampled(1, 0, &base), sampled(2, 1, &child)],
                true,
                2,
                false,
            ),
            (
                "no span sampled",
                vec![plain(1, 0, &base), plain(2, 1, &child)],
                false,
                2,
                false,
            ),
        ];
        for (name, spans, modified, surviving, copied) in cases {
            let original_root = spans[0].clone();
            let sampler = create_test_sampler();
            let mut trace = create_test_trace(spans);

            assert_eq!(sampler.single_span_sampling(&mut trace), modified, "{name}");
            assert_eq!(trace.spans().len(), surviving, "{name}");
            match (trace.original_root.as_deref(), copied) {
                (Some(copy), true) => {
                    assert_eq!(copy.span_id(), original_root.span_id(), "{name}");
                    assert_eq!(copy.attributes, original_root.attributes, "{name}");
                }
                (None, false) => {}
                (copy, _) => panic!("{name}: unexpected original root {copy:?}"),
            }
        }
    }

    /// Forwarding the event spans of a rejected trace replaces its spans, so the sampler keeps a copy of the root
    /// first, and keeps none when no span is forwarded.
    #[test]
    fn forwarding_event_spans_keeps_a_copy_of_the_root_only_when_it_forwards_spans() {
        let base = [("_dd.base_service", "base")];
        let child = [("_dd.base_service", "child")];

        // Each row holds the indices of the event spans, whether spans are forwarded, and how many spans survive.
        let cases = [
            ("a child forwarded", vec![1], true, 1),
            ("the root forwarded", vec![0], true, 1),
            ("no span forwarded", vec![], false, 2),
        ];
        for (name, event_span_indices, forwarded, surviving) in cases {
            let sampler = create_test_sampler();
            let root = create_span_with_parent_and_service(1, 0, "svc", &base);
            let mut trace = create_test_trace(vec![
                root.clone(),
                create_span_with_parent_and_service(2, 1, "svc", &child),
            ]);

            assert_eq!(
                sampler.forward_analyzed_spans(&mut trace, SamplingPriority::AutoDrop, &event_span_indices),
                forwarded,
                "{name}"
            );
            assert_eq!(trace.spans().len(), surviving, "{name}");
            assert_eq!(trace.original_root.as_deref(), forwarded.then_some(&root), "{name}");
        }
    }

    #[test]
    fn manual_drop_skips_event_extraction() {
        let rates = HashMap::from([("test-service".to_string(), 1.0)]);
        let mut sampler = create_test_sampler();
        // The legacy path is the one that consults user priority.
        sampler.probabilistic_sampler_enabled = false;
        sampler.event_processor = EventProcessor::for_tests(&HashMap::new(), &rates, f64::INFINITY);

        // Manual drop short-circuits the samplers, and the trace is not promoted to events.
        let root = create_test_span(1, 0);
        let mut trace = create_test_trace(vec![root]);
        trace.priority = Some(SamplingPriority::UserDrop);

        assert!(!sampler.process_trace(&mut trace));
        assert!(!trace.spans()[0].attributes.contains_key(KEY_ANALYZED_SPANS));
    }

    // Remote sampling tests based on the Datadog Agent's remote configuration tests:
    // https://github.com/DataDog/datadog-agent/blob/17ecddf4e3e/pkg/trace/remoteconfighandler/remote_config_handler_test.go

    // With probabilistic sampling set to 0, only the rare sampler can keep test traces.
    fn create_remote_sampler(errors_per_second: f64) -> (TestSamplingPublisher, TraceSampler) {
        let (publisher, remote_sampling) = TestSamplingPublisher::new();
        let sampler = TraceSampler {
            sampling_rate: 0.0,
            error_sampler: errors::ErrorsSampler::new(errors_per_second, 1.0),
            rare_sampler: rare_sampler::RareSampler::new(
                false,
                1000.0,
                std::time::Duration::from_secs(300),
                200,
                telemetry::SamplerCounters::new(),
            ),
            static_settings: SamplerSettings {
                target_traces_per_second: 10.0,
                errors_per_second,
                rare_sampler_enabled: false,
            },
            remote_sampling,
            ..create_test_sampler()
        };
        (publisher, sampler)
    }

    /// The agent environment resolved from `env: Prod`.
    fn prod_env() -> AgentEnv {
        AgentEnv::resolve(None, Some("Prod"), &[], &[])
    }

    /// Sampler settings where probabilistic sampling drops every trace, so only the rare sampler keeps one.
    fn rare_only_sampler(agent_env: AgentEnv, remote_sampling: TraceSamplingSubscription) -> TraceSamplerConfiguration {
        TraceSamplerConfiguration {
            target_traces_per_second: 7.0,
            errors_per_second: 9.0,
            rare_sampler_enabled: true,
            probabilistic_sampler_enabled: true,
            sampling_percentage: 0.0,
            remote_sampling,
            ..sampler_configuration(agent_env)
        }
    }

    fn transform_empty_buffer(sampler: &mut TraceSampler) {
        sampler.process_buffer(&mut EventsBuffer::default());
    }

    fn live_tps(sampler: &TraceSampler) -> (f64, f64) {
        (
            sampler.priority_sampler.get_target_tps(),
            sampler.error_sampler.get_target_tps(),
        )
    }

    fn rare_keeps_new_trace(sampler: &mut TraceSampler, span_id: u64) -> bool {
        let mut trace = create_test_trace(vec![
            create_top_level_span(span_id).with_service(MetaString::from(format!("rare-probe-{span_id}")))
        ]);
        sampler.run_samplers(&mut trace).keep
    }

    /// Covers the Datadog Agent's priority, error, and rare sampler update cases.
    #[test]
    fn remote_configuration_changes_live_sampler_settings() {
        let (publisher, mut sampler) = create_remote_sampler(10.0);
        publisher.assign([(
            "sampling",
            r#"{"all_envs":{"priority_sampler_target_TPS":41,"errors_sampler_target_TPS":42,
                "rare_sampler_enabled":true}}"#,
        )]);
        assert_eq!(live_tps(&sampler), (10.0, 10.0), "nothing applies before a buffer");
        assert!(!rare_keeps_new_trace(&mut sampler, 1));

        transform_empty_buffer(&mut sampler);
        assert_eq!(live_tps(&sampler), (41.0, 42.0));
        assert!(rare_keeps_new_trace(&mut sampler, 2));
        // Remote settings do not change the no-priority sampler.
        assert_eq!(sampler.no_priority_sampler.test_target_tps(), 10.0);
    }

    #[test]
    fn more_than_one_remote_configuration_changes_nothing() {
        let (publisher, mut sampler) = create_remote_sampler(10.0);
        publisher.assign([
            (
                "a",
                r#"{"all_envs":{"priority_sampler_target_TPS":41,"rare_sampler_enabled":true}}"#,
            ),
            ("b", r#"{"all_envs":{"errors_sampler_target_TPS":42}}"#),
        ]);
        transform_empty_buffer(&mut sampler);
        assert_eq!(live_tps(&sampler), (10.0, 10.0));
        assert!(!rare_keeps_new_trace(&mut sampler, 1));
    }

    #[test]
    fn more_than_one_remote_configuration_after_one_keeps_remote_settings() {
        let (publisher, mut sampler) = create_remote_sampler(10.0);
        publisher.assign([(
            "a",
            r#"{"all_envs":{"priority_sampler_target_TPS":41,"errors_sampler_target_TPS":42,
                "rare_sampler_enabled":true}}"#,
        )]);
        transform_empty_buffer(&mut sampler);
        assert_eq!(live_tps(&sampler), (41.0, 42.0));

        publisher.assign([
            ("a", r#"{"all_envs":{"priority_sampler_target_TPS":7}}"#),
            ("b", r#"{"all_envs":{"errors_sampler_target_TPS":8}}"#),
        ]);
        transform_empty_buffer(&mut sampler);
        assert_eq!(
            live_tps(&sampler),
            (41.0, 42.0),
            "the rejected assignment changes nothing"
        );
        assert!(rare_keeps_new_trace(&mut sampler, 1));
    }

    /// Remote sampling uses the resolved agent environment to select a `by_env` entry.
    #[test]
    fn remote_sampling_subscription_reaches_the_built_sampler() {
        let (publisher, subscription) = TestSamplingPublisher::new();
        let config = rare_only_sampler(prod_env(), subscription);
        let mut sampler = config.build_sampler();
        assert_eq!(live_tps(&sampler), (7.0, 9.0));
        assert!(rare_keeps_new_trace(&mut sampler, 1));

        // The Datadog Agent's tests send unset fields as `null`.
        publisher.assign([(
            "sampling",
            r#"{"all_envs":{"priority_sampler_target_TPS":null,"errors_sampler_target_TPS":null,
                "rare_sampler_enabled":null},
                "by_env":[{"env":"prod","config":{"priority_sampler_target_TPS":41,"errors_sampler_target_TPS":42,
                "rare_sampler_enabled":false}}]}"#,
        )]);
        transform_empty_buffer(&mut sampler);
        assert_eq!(live_tps(&sampler), (41.0, 42.0), "the normalized env selects `prod`");
        assert!(!rare_keeps_new_trace(&mut sampler, 2));

        publisher.assign([(
            "sampling",
            r#"{"all_envs":{"priority_sampler_target_TPS":null,"errors_sampler_target_TPS":null,
                "rare_sampler_enabled":null},"by_env":null}"#,
        )]);
        transform_empty_buffer(&mut sampler);
        assert_eq!(
            live_tps(&sampler),
            (7.0, 9.0),
            "each setting reverts to its static value"
        );
        assert!(rare_keeps_new_trace(&mut sampler, 3));
    }

    /// Remote selection matches the resolved agent environment exactly.
    #[test]
    fn remote_selection_matches_the_resolved_agent_env() {
        let payload = r#"{"all_envs":{"errors_sampler_target_TPS":30},
            "by_env":[{"env":"prod","config":{"priority_sampler_target_TPS":42}},
                      {"env":"none","config":{"priority_sampler_target_TPS":41}}]}"#;
        let cases = [
            // Nothing configured resolves to `none`.
            (AgentEnv::resolve(None, None, &[], &[]), (41.0, 30.0)),
            (prod_env(), (42.0, 30.0)),
            // `!!!` normalizes to empty, which matches no entry: `none` is not applied after normalization.
            (AgentEnv::resolve(Some("!!!"), None, &[], &[]), (7.0, 30.0)),
        ];
        for (agent_env, expected) in cases {
            let (publisher, subscription) = TestSamplingPublisher::new();
            let env = agent_env.as_str().to_owned();
            let mut sampler = rare_only_sampler(agent_env, subscription).build_sampler();
            publisher.assign([("sampling", payload)]);
            transform_empty_buffer(&mut sampler);
            assert_eq!(live_tps(&sampler), expected, "agent env {env:?}");
        }
    }

    /// Remote selection and the priority sampler's fallback for traces without an env use the same agent environment.
    ///
    /// Regression: remote selection followed `env` while the priority sampler used a separate default, so the two
    /// could disagree.
    #[test]
    fn remote_selection_and_priority_sampling_share_agent_env() {
        let (publisher, subscription) = TestSamplingPublisher::new();
        let agent_env = AgentEnv::resolve(Some("Staging"), Some("prod"), &[], &[]);
        let mut sampler = rare_only_sampler(agent_env, subscription).build_sampler();
        publisher.assign([(
            "sampling",
            r#"{"by_env":[{"env":"staging","config":{"priority_sampler_target_TPS":43}},
                          {"env":"prod","config":{"priority_sampler_target_TPS":42}}]}"#,
        )]);
        transform_empty_buffer(&mut sampler);
        assert_eq!(live_tps(&sampler).0, 43.0, "remote selection uses the agent env");

        // Traces without an env learn their rate under the agent env. Counts in one bucket become rates when the next
        // begins.
        let start = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        for now in [start, start + std::time::Duration::from_secs(10)] {
            for trace_id in 0..100 {
                let mut trace = create_test_trace(vec![create_test_span(trace_id, 0)]);
                sampler
                    .priority_sampler
                    .sample(now, &mut trace, 0, SamplingPriority::AutoKeep, 0.0);
            }
        }
        let learned: Vec<_> = sampler
            .priority_sampler
            .test_signature_sample_rates()
            .0
            .into_keys()
            .collect();
        assert_eq!(
            learned,
            vec![signature::ServiceSignature::new("test-service", "staging").hash()],
            "priority sampling uses the agent env"
        );
    }

    /// The run loop applies a published update before sampling the next buffer.
    #[tokio::test]
    async fn run_loop_samples_with_the_published_remote_settings() {
        let (publisher, subscription) = TestSamplingPublisher::new();
        let config = rare_only_sampler(prod_env(), subscription);
        let (control, mut outputs) = TestComponentDriver::transform(config)
            .await
            .expect("the sampler should start");
        let new_service_trace = |span_id: u64| {
            Event::Trace(create_test_trace(vec![
                create_top_level_span(span_id).with_service(MetaString::from(format!("rare-probe-{span_id}")))
            ]))
        };

        // The rare sampler keeps the first trace. Waiting for it makes sure the update is published after it.
        control.send_event(new_service_trace(1)).await;
        outputs
            .default_output()
            .next()
            .await
            .expect("the rare sampler should keep the first trace");

        publisher.assign([("sampling", r#"{"all_envs":{"rare_sampler_enabled":false}}"#)]);
        control.send_event(new_service_trace(2)).await;
        control.shutdown().await.expect("the sampler should stop cleanly");

        let kept = outputs.default_output().collect_events().await;
        assert!(
            kept.is_empty(),
            "the second trace should be dropped now that remote settings disable the rare sampler: {kept:?}"
        );
    }

    #[test]
    fn remote_field_removed_later_falls_back_to_static() {
        let (publisher, mut sampler) = create_remote_sampler(10.0);
        publisher.assign([(
            "sampling",
            r#"{"all_envs":{"priority_sampler_target_TPS":41,"rare_sampler_enabled":true}}"#,
        )]);
        transform_empty_buffer(&mut sampler);
        assert_eq!(live_tps(&sampler), (41.0, 10.0));

        publisher.assign([("sampling", r#"{"all_envs":{"errors_sampler_target_TPS":42}}"#)]);
        transform_empty_buffer(&mut sampler);
        assert_eq!(
            live_tps(&sampler),
            (10.0, 42.0),
            "the priority target reverts to static, not to 41"
        );
        assert!(
            !rare_keeps_new_trace(&mut sampler, 1),
            "the rare sampler reverts to static, not to enabled"
        );
    }

    /// Starting with a zero target disables error sampling; a remote update cannot re-enable it.
    #[test]
    fn static_zero_errors_tps_stays_disabled_under_remote_configuration() {
        let (publisher, mut sampler) = create_remote_sampler(0.0);
        publisher.assign([("sampling", r#"{"all_envs":{"errors_sampler_target_TPS":5}}"#)]);
        transform_empty_buffer(&mut sampler);
        assert_eq!(sampler.error_sampler.get_target_tps(), 5.0);

        let mut trace = create_test_trace(vec![create_test_span(1, 1)]);
        assert!(!sampler
            .error_sampler
            .sample_error(std::time::SystemTime::now(), &mut trace, 0));
    }

    #[test]
    fn inert_remote_sampling_changes_nothing() {
        let mut sampler = TraceSampler {
            remote_sampling: TraceSamplingSubscription::default(),
            ..create_remote_sampler(10.0).1
        };
        // An inert subscription must not reset these overrides.
        sampler.priority_sampler.update_target_tps(41.0);
        sampler.error_sampler.update_target_tps(42.0);
        sampler.rare_sampler.set_enabled(true);

        transform_empty_buffer(&mut sampler);
        assert_eq!(live_tps(&sampler), (41.0, 42.0));
        assert!(rare_keeps_new_trace(&mut sampler, 1));
    }

    /// Removing the remote assignment does not undo previously applied settings.
    #[test]
    fn unassigned_after_remote_configuration_keeps_remote_settings() {
        let (publisher, mut sampler) = create_remote_sampler(10.0);
        publisher.assign([(
            "sampling",
            r#"{"all_envs":{"priority_sampler_target_TPS":41,"errors_sampler_target_TPS":42,
                "rare_sampler_enabled":true}}"#,
        )]);
        transform_empty_buffer(&mut sampler);
        let applied = sampler.remote_sampling.current().expect("a configuration is accepted");

        publisher.assign(std::iter::empty::<(&str, &str)>());
        assert!(Arc::ptr_eq(
            &applied,
            &sampler.remote_sampling.current().expect("the configuration is kept")
        ));
        transform_empty_buffer(&mut sampler);
        assert_eq!(live_tps(&sampler), (41.0, 42.0));
        assert!(rare_keeps_new_trace(&mut sampler, 1));
    }

    // The subscription keeps only the latest state, and the sampler reads it once per buffer. Publications the sampler
    // has not yet read must not erase the newest accepted configuration, since the Datadog Agent applies each update
    // as it arrives, ignores an empty one, and rejects arrays where its JSON decoder expects an object:
    // https://github.com/DataDog/datadog-agent/blob/17ecddf4e3e83ccbb0e68aeb99461d1a1d902927/pkg/trace/remoteconfighandler/remote_config_handler.go#L234-L295
    #[test]
    fn unread_publications_keep_the_newest_accepted_configuration() {
        const A: &str = r#"{"all_envs":{"priority_sampler_target_TPS":41,"errors_sampler_target_TPS":42,
            "rare_sampler_enabled":true}}"#;
        const B: &str = r#"{"all_envs":{"priority_sampler_target_TPS":43,"errors_sampler_target_TPS":44}}"#;
        // Each case is a name, the payload applied before the publications under test, those publications (`None`
        // for an empty assignment), and the expected targets and rare sampler state.
        type Case<'a> = (&'a str, Option<&'a str>, &'a [Option<&'a str>], (f64, f64), bool);
        let cases: [Case; 7] = [
            ("initial empty assignment", None, &[None], (10.0, 10.0), false),
            (
                "A then empty before the first buffer",
                None,
                &[Some(A), None],
                (41.0, 42.0),
                true,
            ),
            (
                "B then empty after A is applied",
                Some(A),
                &[Some(B), None],
                (43.0, 44.0),
                false,
            ),
            (
                "malformed after A is applied",
                Some(A),
                &[Some("not json")],
                (41.0, 42.0),
                true,
            ),
            (
                "array payload after A is applied",
                Some(A),
                &[Some("[]")],
                (41.0, 42.0),
                true,
            ),
            (
                "array settings after A is applied",
                Some(A),
                &[Some(r#"{"all_envs":[0,0,false]}"#)],
                (41.0, 42.0),
                true,
            ),
            (
                "accepted {} after A is applied",
                Some(A),
                &[Some("{}")],
                (10.0, 10.0),
                false,
            ),
        ];

        for (name, applied, pending, tps, rare) in cases {
            let (publisher, mut sampler) = create_remote_sampler(10.0);
            let publish = |payload: &Option<&str>| match payload {
                Some(payload) => publisher.assign([("sampling", *payload)]),
                None => publisher.assign(std::iter::empty::<(&str, &str)>()),
            };
            if let Some(applied) = applied {
                publish(&Some(applied));
                transform_empty_buffer(&mut sampler);
            }
            pending.iter().for_each(publish);
            transform_empty_buffer(&mut sampler);
            assert_eq!(live_tps(&sampler), tps, "{name}");
            assert_eq!(rare_keeps_new_trace(&mut sampler, 1), rare, "{name}");
        }
    }

    /// The run loop applies a configuration whose withdrawal was published before the sampler's first buffer.
    #[tokio::test]
    async fn run_loop_applies_a_configuration_withdrawn_before_the_first_buffer() {
        let (publisher, subscription) = TestSamplingPublisher::new();
        let config = rare_only_sampler(prod_env(), subscription);
        publisher.assign([("sampling", r#"{"all_envs":{"rare_sampler_enabled":false}}"#)]);
        publisher.assign(std::iter::empty::<(&str, &str)>());

        let (control, mut outputs) = TestComponentDriver::transform(config)
            .await
            .expect("the sampler should start");
        control
            .send_event(Event::Trace(create_test_trace(vec![
                create_top_level_span(1).with_service(MetaString::from("rare-probe-1"))
            ])))
            .await;
        control.shutdown().await.expect("the sampler should stop cleanly");

        let kept = outputs.default_output().collect_events().await;
        assert!(
            kept.is_empty(),
            "the remote configuration disables the rare sampler, which would otherwise keep the trace: {kept:?}"
        );
    }

    /// Changing the target scales rates already learned for trace signatures.
    #[test]
    fn remote_configuration_scales_learned_rates() {
        let (publisher, mut sampler) = create_remote_sampler(10.0);

        // 100 traces in one 5-second bucket are 20 traces per second, so a target of 10 learns a rate of 0.5 once the
        // next bucket begins.
        let start = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        for now in [start, start + std::time::Duration::from_secs(10)] {
            for trace_id in 0..100 {
                let mut trace = create_test_trace(vec![create_test_span(trace_id, 1)]);
                sampler
                    .priority_sampler
                    .sample(now, &mut trace, 0, SamplingPriority::AutoKeep, 0.0);
                sampler.error_sampler.sample_error(now, &mut trace, 0);
            }
        }
        let learned_rates = |sampler: &TraceSampler| {
            let priority: Vec<f64> = sampler
                .priority_sampler
                .test_signature_sample_rates()
                .0
                .into_values()
                .collect();
            let errors: Vec<f64> = sampler
                .error_sampler
                .test_signature_sample_rates()
                .0
                .into_values()
                .collect();
            (priority, errors)
        };
        assert_eq!(learned_rates(&sampler), (vec![0.5], vec![0.5]));

        publisher.assign([(
            "sampling",
            r#"{"all_envs":{"priority_sampler_target_TPS":5,"errors_sampler_target_TPS":2}}"#,
        )]);
        transform_empty_buffer(&mut sampler);

        assert_eq!(live_tps(&sampler), (5.0, 2.0));
        assert_eq!(
            learned_rates(&sampler),
            (vec![0.5 * (5.0 / 10.0)], vec![0.5 * (2.0 / 10.0)]),
            "each learned rate scales by the ratio of the new target to the old one"
        );
    }

    /// Republishing the same settings must not clear learned rates or rare-trace history.
    #[test]
    fn reapplying_equal_remote_settings_keeps_sampler_state() {
        let (publisher, mut sampler) = create_remote_sampler(10.0);
        let payload = r#"{"all_envs":{"priority_sampler_target_TPS":5,"errors_sampler_target_TPS":4,
            "rare_sampler_enabled":true}}"#;
        publisher.assign([("sampling", payload)]);
        transform_empty_buffer(&mut sampler);

        // Learn a rate for one signature in each sampler: counts in one bucket become rates when the next begins.
        let start = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        for now in [start, start + std::time::Duration::from_secs(10)] {
            for trace_id in 0..100 {
                let mut trace = create_test_trace(vec![create_test_span(trace_id, 1)]);
                sampler
                    .priority_sampler
                    .sample(now, &mut trace, 0, SamplingPriority::AutoKeep, 0.0);
                sampler.error_sampler.sample_error(now, &mut trace, 0);
            }
        }
        assert!(rare_keeps_new_trace(&mut sampler, 1));

        #[derive(Debug, PartialEq)]
        struct LearnedState {
            priority_rates: (saluki_common::collections::FastHashMap<signature::Signature, f64>, f64),
            priority_size: i64,
            errors_rates: (saluki_common::collections::FastHashMap<signature::Signature, f64>, f64),
            errors_size: i64,
            tps: (f64, f64),
        }
        let state = |sampler: &TraceSampler| LearnedState {
            priority_rates: sampler.priority_sampler.test_signature_sample_rates(),
            priority_size: sampler.priority_sampler.test_size(),
            errors_rates: sampler.error_sampler.test_signature_sample_rates(),
            errors_size: sampler.error_sampler.test_size(),
            tps: live_tps(sampler),
        };
        let before = state(&sampler);
        assert_eq!(
            before.priority_rates.0.len(),
            1,
            "the priority sampler has learned a rate"
        );
        assert_eq!(before.errors_rates.0.len(), 1, "the errors sampler has learned a rate");

        let applied = sampler.remote_sampling.current().expect("a configuration is accepted");
        publisher.assign([("sampling", payload)]);
        let republished = sampler.remote_sampling.current().expect("a configuration is accepted");
        assert!(
            !Arc::ptr_eq(&applied, &republished),
            "the equal snapshot is a new allocation"
        );
        transform_empty_buffer(&mut sampler);

        assert_eq!(state(&sampler), before);
        let mut seen = create_test_trace(vec![
            create_top_level_span(1).with_service(MetaString::from("rare-probe-1"))
        ]);
        let SamplerOutcome { keep, .. } = sampler.run_samplers(&mut seen);
        assert!(!keep, "the rare sampler still remembers the signature it kept");
    }

    /// The sampler counts the priority of each Datadog trace it samples under the receiver tags, as the trace-agent
    /// counts `receiver.traces_priority`. When the probabilistic sampler or Error Tracking standalone mode decides, only
    /// a zero `priority:none` count is reported.
    #[test]
    fn sampled_traces_count_their_priority_under_receiver_tags() {
        let receiver = ReceiverMetadata {
            lang: MetaString::from("go"),
            endpoint_version: MetaString::from("v1.0"),
            ..ReceiverMetadata::new()
        };
        let traces_priority = |sampler: &mut TraceSampler| -> Vec<(Vec<String>, f64)> {
            let mut counts: Vec<_> = sampler
                .priority_telemetry
                .take_window_events()
                .iter()
                .map(|event| {
                    let metric = event.try_as_metric().unwrap();
                    assert_eq!(metric.context().name(), "datadog.trace_agent.receiver.traces_priority");
                    let MetricValues::Rate(points, _) = metric.values() else {
                        panic!("expected a rate: {metric:?}");
                    };
                    let tags: Vec<String> = metric.context().tags().into_iter().map(|tag| tag.to_string()).collect();
                    (tags, points.into_iter().map(|(_, value)| value).sum())
                })
                .collect();
            counts.sort_by(|a, b| a.0.cmp(&b.0));
            counts
        };

        let mut sampler = create_test_sampler();
        sampler.probabilistic_sampler_enabled = false;
        for priority in [
            Some(SamplingPriority::AutoKeep),
            Some(SamplingPriority::UserKeep),
            Some(SamplingPriority::NoPriority),
            Some(SamplingPriority::from(-5)),
            Some(SamplingPriority::from(3)),
            Some(SamplingPriority::from(257)),
            None,
        ] {
            let mut trace = with_receiver(create_test_trace(vec![create_test_span(1, 0)]), receiver.clone());
            trace.priority = priority;
            sampler.run_samplers(&mut trace);
        }
        let tags = |priority: &str| {
            vec![
                "lang:go".to_string(),
                "endpoint_version:v1.0".to_string(),
                format!("priority:{priority}"),
            ]
        };
        assert_eq!(
            traces_priority(&mut sampler),
            [
                (tags("-5"), 1.0),
                (tags("1"), 1.0),
                (tags("2"), 1.0),
                (tags("3"), 1.0),
                (tags("none"), 2.0)
            ]
        );

        // The probabilistic sampler and Error Tracking standalone mode decide without reading the priority, so only
        // the tags are reported, with a zero `priority:none` count.
        for error_tracking_standalone in [false, true] {
            let mut sampler = create_test_sampler();
            sampler.error_tracking_standalone = error_tracking_standalone;
            let mut trace = with_receiver(create_test_trace(vec![create_test_span(1, 0)]), receiver.clone());
            trace.priority = Some(SamplingPriority::AutoKeep);
            sampler.run_samplers(&mut trace);
            assert_eq!(traces_priority(&mut sampler), [(tags("none"), 0.0)]);
        }
    }
}
