//! Single-region fused metric execution transform with live generation switching.
//!
//! Hosts a [`GenerationManager`] inside one Saluki [`Transform`] task with zero intermediate channels between metric
//! operators. Supports 0, 1, or N stateful aggregate operators natively, atomic stateless generation reloads with
//! live state transfer, exact bucket-boundary cuts for stateful changes, and live runtime-binding updates.

mod telemetry;

use std::{collections::BTreeMap, future::pending, sync::Arc, time::Duration};

use async_trait::async_trait;
use saluki_common::{sync::live::Live, time::get_unix_timestamp};
use saluki_core::{
    accounting::{MemoryBounds, MemoryBoundsBuilder},
    components::{
        transforms::{Transform, TransformBuilder, TransformContext},
        BuildContext,
    },
    data_model::event::{metric::Metric, Event, EventType},
    topology::{EventsBuffer, EventsDispatcher, OutputDefinition, OutputName},
};
use saluki_error::{generic_error, GenericError};
use saluki_metric_plan::{
    validate_plan, GenerationManager, InstallOutcome, MetricPlan, Op, RuntimeBindings, ValidatedPlan,
};
use saluki_transform_kernels::{
    aggregate::AggregateContextSnapshotEntry, routing_filter::MetricMirroring,
    tag_filter::DEFAULT_CONTEXT_CACHE_CAPACITY as TAG_FILTER_CONTEXT_CACHE_CAPACITY,
};
use tokio::{
    select,
    time::{interval_at, sleep_until, Instant},
};
use tracing::{debug, error, info, trace, warn};

use self::telemetry::RegionTelemetryEmitter;
use crate::transforms::aggregate::{
    send_context_snapshot_if_open, AggregateContextSnapshotReceiver, AggregateContextSnapshotRequest,
    AggregateContextSnapshotRequestReceiver,
};

const DEFAULT_OUTPUT_TARGET: &str = "primary";
const MAX_RETAINED_DISPATCH_BUFFER_CAP: usize = 1024;
const FLUSH_CHUNK_ROWS: usize = 512;

/// Classifier mapping an incoming metric to a logical plan source stream name.
pub type StreamClassifier = Arc<dyn Fn(&Metric) -> &'static str + Send + Sync>;

/// Configuration for `MetricRegion`, a single fused transform running compiled [`MetricPlan`] generations.
pub struct MetricRegionConfiguration {
    plan: ValidatedPlan,
    default_stream: String,
    default_output_target: String,
    stream_classifier: Option<StreamClassifier>,
    flush_interval: Duration,
    initial_bindings: RuntimeBindings,
    live_plans: Option<Live<Result<MetricPlan, String>>>,
    live_mirroring: Option<(String, Live<MetricMirroring>)>,
    host_tags_expiry: Option<(String, Duration)>,
    context_snapshot_receiver: Option<AggregateContextSnapshotReceiver>,
    outputs: Vec<OutputDefinition<EventType>>,
}

fn build_output_definitions(plan: &ValidatedPlan, default_output_target: &str) -> Vec<OutputDefinition<EventType>> {
    let mut outputs = Vec::new();
    for node in &plan.plan().nodes {
        if let Op::Emit { target } = &node.op {
            if target == default_output_target {
                outputs.push(OutputDefinition::default_output(EventType::Metric));
            } else {
                outputs.push(OutputDefinition::named_output(target.clone(), EventType::Metric));
            }
        }
    }
    outputs
}

impl MetricRegionConfiguration {
    /// Creates a new `MetricRegionConfiguration` for `plan`.
    ///
    /// Metrics arriving on the transform's input enter at `default_stream` unless overridden with
    /// [`with_stream_classifier`][Self::with_stream_classifier]. By default, the plan's `"primary"` emit target (when
    /// present) binds to the transform's default output (customizable via
    /// [`with_default_output_target`][Self::with_default_output_target]); every other emit target binds to a named
    /// output of the same name.
    pub fn new(plan: ValidatedPlan, default_stream: impl Into<String>, flush_interval: Duration) -> Self {
        let default_output_target = DEFAULT_OUTPUT_TARGET.to_string();
        let outputs = build_output_definitions(&plan, &default_output_target);

        Self {
            plan,
            default_stream: default_stream.into(),
            default_output_target,
            stream_classifier: None,
            flush_interval,
            initial_bindings: RuntimeBindings::default(),
            live_plans: None,
            live_mirroring: None,
            host_tags_expiry: None,
            context_snapshot_receiver: None,
            outputs,
        }
    }

    /// Sets which logical emit target name binds to the transform's default output port.
    pub fn with_default_output_target(mut self, target: impl Into<String>) -> Self {
        self.default_output_target = target.into();
        self.outputs = build_output_definitions(&self.plan, &self.default_output_target);
        self
    }

    /// Supplies initial runtime bindings (host tags and mirroring signals).
    pub fn with_bindings(mut self, bindings: RuntimeBindings) -> Self {
        self.initial_bindings = bindings;
        self
    }

    /// Installs a per-metric stream classifier for regions accepting multiple logical source streams.
    pub fn with_stream_classifier(mut self, classifier: StreamClassifier) -> Self {
        self.stream_classifier = Some(classifier);
        self
    }

    /// Attaches a live stream of whole [`MetricPlan`] updates for atomic generation reloads and bucket-boundary cuts.
    ///
    /// `Err` updates are logged and ignored so the currently active generation remains intact.
    pub fn with_live_plans(mut self, live_plans: Live<Result<MetricPlan, String>>) -> Self {
        self.live_plans = Some(live_plans);
        self
    }

    /// Attaches a live mirroring signal bound to `binding_name` inside the active plan.
    pub fn with_live_mirroring(mut self, binding_name: impl Into<String>, signal: Live<MetricMirroring>) -> Self {
        self.live_mirroring = Some((binding_name.into(), signal));
        self
    }

    /// Clears `binding_name` from runtime host-tags bindings after `duration` elapses from region startup.
    pub fn with_host_tags_expiry(mut self, binding_name: impl Into<String>, duration: Duration) -> Self {
        self.host_tags_expiry = Some((binding_name.into(), duration));
        self
    }

    /// Attaches a retained-context snapshot receiver so diagnostics (such as `dogstatsd top`) can query stateful
    /// contexts inside this region.
    pub fn with_context_snapshot_receiver(mut self, receiver: AggregateContextSnapshotReceiver) -> Self {
        self.context_snapshot_receiver = Some(receiver);
        self
    }
}

#[async_trait]
impl TransformBuilder for MetricRegionConfiguration {
    fn input_event_type(&self) -> EventType {
        EventType::Metric
    }

    fn outputs(&self) -> &[OutputDefinition<EventType>] {
        &self.outputs
    }

    async fn build(&self, _context: BuildContext) -> Result<Box<dyn Transform + Send>, GenericError> {
        let mut bindings = self.initial_bindings.clone();
        if let Some((binding_name, signal)) = &self.live_mirroring {
            bindings
                .mirroring_signals
                .insert(binding_name.clone(), (**signal).clone());
        }

        let generations = GenerationManager::new(self.plan.clone(), bindings.clone())?;
        if generations.active_engine().stream_index(&self.default_stream).is_none() {
            return Err(generic_error!(
                "plan does not declare default stream `{}`",
                self.default_stream
            ));
        }

        let mut target_to_output = BTreeMap::new();
        for node in &self.plan.plan().nodes {
            if let Op::Emit { target } = &node.op {
                let output = if target == &self.default_output_target {
                    OutputName::Default
                } else {
                    OutputName::Given(target.clone().into())
                };
                target_to_output.insert(target.clone(), output);
            }
        }

        let context_snapshot_requests = self
            .context_snapshot_receiver
            .as_ref()
            .map(AggregateContextSnapshotReceiver::take_receiver)
            .transpose()?;

        Ok(Box::new(MetricRegion {
            generations,
            bindings,
            default_stream: self.default_stream.clone(),
            stream_classifier: self.stream_classifier.clone(),
            flush_interval: self.flush_interval,
            live_plans: self.live_plans.clone(),
            live_mirroring: self.live_mirroring.clone(),
            host_tags_expiry: self.host_tags_expiry.clone(),
            context_snapshot_requests,
            target_to_output,
        }))
    }
}

impl MemoryBounds for MetricRegionConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        use saluki_core::accounting::UsageExpr;
        use saluki_transform_kernels::aggregate::AggregateCore;

        builder.minimum().with_single_value::<MetricRegion>("component struct");
        for node in &self.plan.plan().nodes {
            match &node.op {
                Op::Aggregate { context_limit, .. } => {
                    builder
                        .firm()
                        .with_fixed_amount(
                            "partially filled and spare aggregation pages",
                            AggregateCore::<()>::page_overhead_bytes(),
                        )
                        .with_expr(UsageExpr::product(
                            "aggregation storage",
                            UsageExpr::constant("dense row and index slot", AggregateCore::<()>::entry_size_bytes()),
                            UsageExpr::config("aggregate_context_limit", *context_limit),
                        ))
                        .with_expr(UsageExpr::product(
                            "retained context snapshot",
                            UsageExpr::struct_size::<AggregateContextSnapshotEntry>("snapshot entry"),
                            UsageExpr::config("aggregate_context_limit", *context_limit),
                        ));
                }
                Op::TagFilter {
                    entries,
                    value_allowlists,
                } if !entries.is_empty() || !value_allowlists.is_empty() => {
                    builder.firm().with_fixed_amount(
                        "tag filter context cache",
                        TAG_FILTER_CONTEXT_CACHE_CAPACITY
                            * saluki_transform_kernels::tag_filter::TagFilterKernel::cache_entry_size_bytes(),
                    );
                }
                _ => {}
            }
        }
    }
}

struct MetricRegion {
    generations: GenerationManager,
    bindings: RuntimeBindings,
    default_stream: String,
    stream_classifier: Option<StreamClassifier>,
    flush_interval: Duration,
    live_plans: Option<Live<Result<MetricPlan, String>>>,
    live_mirroring: Option<(String, Live<MetricMirroring>)>,
    host_tags_expiry: Option<(String, Duration)>,
    context_snapshot_requests: Option<AggregateContextSnapshotRequestReceiver>,
    target_to_output: BTreeMap<String, OutputName>,
}

#[inline]
fn push_emitted(emitted: &mut BTreeMap<String, Vec<Metric>>, target: &str, metric: Metric) {
    if let Some(buf) = emitted.get_mut(target) {
        buf.push(metric);
    } else {
        emitted.insert(target.to_string(), vec![metric]);
    }
}

impl MetricRegion {
    async fn dispatch_emitted(
        &self, emitted: &mut BTreeMap<String, Vec<Metric>>, dispatcher: &EventsDispatcher,
    ) -> Result<(), GenericError> {
        let mut first_error = None;
        for (target, metrics) in emitted.iter_mut() {
            if metrics.is_empty() {
                continue;
            }
            let Some(output_name) = self.target_to_output.get(target) else {
                warn!(target = %target, count = metrics.len(), "Dropping metrics for undeclared region emit target.");
                metrics.clear();
                continue;
            };
            let result: Result<(), GenericError> = async {
                let mut buffered = match output_name {
                    OutputName::Default => dispatcher.buffered()?,
                    OutputName::Given(name) => dispatcher.buffered_named(name.as_ref())?,
                };
                for metric in metrics.drain(..) {
                    buffered.push(Event::Metric(metric)).await?;
                }
                buffered.flush().await?;
                Ok(())
            }
            .await;
            if let Err(error) = result {
                metrics.clear();
                first_error.get_or_insert(error);
            }
            if metrics.capacity() > MAX_RETAINED_DISPATCH_BUFFER_CAP {
                metrics.shrink_to(MAX_RETAINED_DISPATCH_BUFFER_CAP);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn ingest_buffer(&mut self, events: EventsBuffer, now: u64, emitted: &mut BTreeMap<String, Vec<Metric>>) {
        if let Some(classifier) = self.stream_classifier.as_ref() {
            if let Err(e) = self.generations.ingest_classified_with_fallback(
                &self.default_stream,
                now,
                events.into_events::<Metric>(),
                |metric| classifier(metric),
                |target, metric| {
                    push_emitted(emitted, target, metric);
                },
            ) {
                error!(error = %e, "Failed to ingest classified metrics into region.");
            }
        } else if let Err(e) = self.generations.ingest(
            &self.default_stream,
            now,
            events.into_events::<Metric>(),
            |target, metric| {
                push_emitted(emitted, target, metric);
            },
        ) {
            error!(stream = %self.default_stream, error = %e, "Failed to ingest metrics into region.");
        }
    }

    fn handle_plan_update(&mut self, candidate: Result<MetricPlan, String>, now: u64) {
        let candidate = match candidate {
            Ok(plan) => plan,
            Err(e) => {
                error!(error = %e, "Failed to lower live metric plan update; keeping active generation.");
                return;
            }
        };

        let validated = match validate_plan(&candidate) {
            Ok(validated) => validated,
            Err(errors) => {
                error!(
                    error_count = errors.len(),
                    first_error = %errors[0],
                    "Rejected invalid live metric plan update; keeping active generation."
                );
                return;
            }
        };

        // Ensure the candidate plan is compatible with the static topology outputs and default stream declared at
        // startup before installing it.
        let has_default_stream = validated
            .plan()
            .nodes
            .iter()
            .any(|node| matches!(&node.op, Op::Source { stream } if stream == &self.default_stream));
        if !has_default_stream {
            error!(
                default_stream = %self.default_stream,
                "Rejected live metric plan update missing default stream; keeping active generation."
            );
            return;
        }
        for node in &validated.plan().nodes {
            if let Op::Emit { target } = &node.op {
                if !self.target_to_output.contains_key(target) {
                    error!(
                        target = %target,
                        "Rejected live metric plan update with undeclared emit target; keeping active generation."
                    );
                    return;
                }
            }
        }

        match self.generations.install(validated, now) {
            Ok(InstallOutcome::SwitchedImmediately {
                generation,
                reused_stateful_nodes,
            }) => {
                info!(
                    generation = generation.0,
                    reused_stateful_nodes, "Installed live metric plan generation atomically."
                );
            }
            Ok(InstallOutcome::ScheduledCut {
                generation,
                cut_timestamp_secs,
            }) => {
                info!(
                    generation = generation.0,
                    cut_timestamp_secs, "Scheduled stateful metric plan cut at shared bucket boundary."
                );
            }
            Err(e) => {
                error!(error = %e, "Failed to compile live metric plan update; keeping active generation.");
            }
        }
    }
}

#[async_trait]
impl Transform for MetricRegion {
    async fn run(mut self: Box<Self>, mut context: TransformContext) -> Result<(), GenericError> {
        let mut health = context.take_health_handle();
        let mut flush_timer = self
            .generations
            .has_stateful_operators()
            .then(|| interval_at(tokio::time::Instant::now() + self.flush_interval, self.flush_interval));
        let mut host_tags_deadline = self
            .host_tags_expiry
            .take()
            .map(|(binding, duration)| (binding, Instant::now() + duration));
        let mut final_flush = false;
        let mut emitted: BTreeMap<String, Vec<Metric>> = BTreeMap::new();
        let mut telemetry = RegionTelemetryEmitter::default();

        // Publish initial operator rule-count and active-context gauges before marking ready.
        telemetry.publish(self.generations.take_telemetry(true));

        let mut cut_deadline = self.generations.pending_cut_timestamp().map(cut_deadline_instant);

        health.mark_ready();
        debug!(
            generation = self.generations.active_generation().0,
            steps = self.generations.active_engine().step_count(),
            stateful = self.generations.active_engine().stateful_count(),
            targets = self.target_to_output.len(),
            "Metric region transform started."
        );

        loop {
            select! {
                _ = health.live() => continue,
                _ = next_cut_deadline(&mut cut_deadline), if !final_flush => {
                    if let Some(cut_ts) = self.generations.pending_cut_timestamp() {
                        let now = get_unix_timestamp().max(cut_ts);
                        self.generations.flush(now, false, |target, metric| {
                            push_emitted(&mut emitted, target, metric);
                        });
                        telemetry.publish(self.generations.take_telemetry(false));
                        if let Err(e) = self.dispatch_emitted(&mut emitted, context.dispatcher()).await {
                            error!(error = %e, "Failed to dispatch metrics drained at stateful cut boundary.");
                        }
                    }
                    cut_deadline = self.generations.pending_cut_timestamp().map(cut_deadline_instant);
                },
                _ = next_flush_tick(&mut flush_timer) => {
                    if self.generations.has_buffered_state() || self.generations.pending_cut_timestamp().is_some() {
                        let now = get_unix_timestamp();
                        let mut cursor = self.generations.begin_flush(now, final_flush, |target, metric| {
                            push_emitted(&mut emitted, target, metric);
                        });
                        if let Err(e) = self.dispatch_emitted(&mut emitted, context.dispatcher()).await {
                            error!(error = %e, "Failed to dispatch metrics drained at stateful cut boundary.");
                        }
                        loop {
                            let more = self.generations.flush_chunk(&mut cursor, FLUSH_CHUNK_ROWS, |target, metric| {
                                push_emitted(&mut emitted, target, metric);
                            });
                            if let Err(e) = self.dispatch_emitted(&mut emitted, context.dispatcher()).await {
                                error!(error = %e, "Failed to dispatch flushed metrics from region.");
                                if !final_flush {
                                    self.generations.abort_flush(cursor);
                                    break;
                                }
                            }
                            if !more {
                                break;
                            }
                        }
                        telemetry.publish(self.generations.take_telemetry(false));
                        cut_deadline = self.generations.pending_cut_timestamp().map(cut_deadline_instant);
                    }

                    if final_flush {
                        break;
                    }
                },
                expired_binding = next_host_tags_expiry(&mut host_tags_deadline) => {
                    if let Some(binding) = expired_binding {
                        self.bindings.host_tags.remove(&binding);
                        self.generations.set_bindings(self.bindings.clone());
                        debug!(binding = %binding, "Host tags enrichment duration elapsed; cleared host tags binding.");
                    }
                },
                snapshot_request = receive_context_snapshot_request(&mut self.context_snapshot_requests) => {
                    match snapshot_request {
                        Some(response) => {
                            send_context_snapshot_if_open(response, || self.generations.snapshot_contexts());
                        }
                        None => self.context_snapshot_requests = None,
                    }
                },
                maybe_plan = next_live_plan(&mut self.live_plans), if !final_flush => {
                    if let Some(candidate) = maybe_plan {
                        self.handle_plan_update(candidate, get_unix_timestamp());
                        cut_deadline = self.generations.pending_cut_timestamp().map(cut_deadline_instant);
                        telemetry.publish(self.generations.take_telemetry(true));
                        if flush_timer.is_none() && self.generations.has_stateful_operators() {
                            flush_timer = Some(interval_at(
                                tokio::time::Instant::now() + self.flush_interval,
                                self.flush_interval,
                            ));
                        }
                    }
                },
                maybe_mirroring = next_live_mirroring(&mut self.live_mirroring), if !final_flush => {
                    if let Some((binding_name, mirroring)) = maybe_mirroring {
                        self.bindings.mirroring_signals.insert(binding_name, mirroring);
                        self.generations.set_bindings(self.bindings.clone());
                        debug!("Updated live mirroring signal on metric region.");
                    }
                },
                maybe_events = context.events().next(), if !final_flush => match maybe_events {
                    Some(events) => {
                        trace!(events_len = events.len(), "Metric region received events.");
                        let now = get_unix_timestamp();
                        self.ingest_buffer(events, now, &mut emitted);
                        telemetry.publish(self.generations.take_telemetry(false));
                        if let Err(e) = self.dispatch_emitted(&mut emitted, context.dispatcher()).await {
                            error!(error = %e, "Failed to dispatch metrics from region.");
                        }
                    }
                    None => {
                        if self.generations.has_stateful_operators() || self.generations.has_buffered_state() {
                            final_flush = true;
                            if let Some(timer) = flush_timer.as_mut() {
                                timer.reset_immediately();
                            } else {
                                flush_timer = Some(interval_at(tokio::time::Instant::now(), self.flush_interval));
                            }
                        } else {
                            break;
                        }
                    }
                },
            }
        }

        debug!("Metric region transform stopped.");
        Ok(())
    }
}

fn cut_deadline_instant(cut_timestamp_secs: u64) -> Instant {
    let now = get_unix_timestamp();
    Instant::now() + Duration::from_secs(cut_timestamp_secs.saturating_sub(now))
}

async fn next_cut_deadline(deadline: &mut Option<Instant>) {
    match deadline {
        Some(at) => {
            sleep_until(*at).await;
            *deadline = None;
        }
        None => pending::<()>().await,
    }
}

async fn next_flush_tick(timer: &mut Option<tokio::time::Interval>) {
    match timer {
        Some(interval) => {
            interval.tick().await;
        }
        None => pending::<()>().await,
    }
}

async fn next_live_plan(plans: &mut Option<Live<Result<MetricPlan, String>>>) -> Option<Result<MetricPlan, String>> {
    match plans {
        Some(live) => Some(live.changed().await),
        None => pending().await,
    }
}

async fn next_live_mirroring(
    mirroring: &mut Option<(String, Live<MetricMirroring>)>,
) -> Option<(String, MetricMirroring)> {
    match mirroring {
        Some((name, live)) => Some((name.clone(), live.changed().await)),
        None => pending().await,
    }
}

async fn next_host_tags_expiry(deadline: &mut Option<(String, Instant)>) -> Option<String> {
    match deadline {
        Some((_, at)) => {
            sleep_until(*at).await;
            deadline.take().map(|(binding, _)| binding)
        }
        None => pending().await,
    }
}

async fn receive_context_snapshot_request(
    receiver: &mut Option<AggregateContextSnapshotRequestReceiver>,
) -> Option<AggregateContextSnapshotRequest> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use saluki_common::sync::live;
    use saluki_core::{
        components::test_util::TestComponentDriver,
        data_model::event::{
            metric::{context::Context, Metric, MetricValues},
            Event,
        },
        topology::EventsBuffer,
    };
    use saluki_metric_plan::{
        ir::{RouteFilterKind, SPLIT_TIMESTAMPED_PORT, SPLIT_UNTIMESTAMPED_PORT},
        validate_plan, MetricPlan, Op,
    };
    use saluki_transform_kernels::{
        filterlist::MetricNameFilter,
        histogram::HistogramConfiguration,
        routing_filter::MetricMirroring,
        tag_filter::{FilterAction, MetricTagFilterEntry},
    };

    use super::*;

    fn events_from(metrics: Vec<Metric>) -> EventsBuffer {
        let mut buf = EventsBuffer::default();
        for metric in metrics {
            assert!(buf.try_push(Event::Metric(metric)).is_none());
        }
        buf
    }

    #[tokio::test]
    async fn single_region_executes_plan_with_named_routing_outputs() {
        let plan = MetricPlan::builder()
            .node(
                "src",
                Op::Source {
                    stream: "ingress".to_string(),
                },
            )
            .node(
                "prefix",
                Op::PrefixFilter {
                    metric_prefix: "acme".to_string(),
                    metric_prefix_blocklist: vec![],
                    filter: MetricNameFilter::default(),
                },
            )
            .node("split", Op::TimestampSplit)
            .node(
                "tag_filter",
                Op::TagFilter {
                    entries: vec![MetricTagFilterEntry {
                        metric_name: "acme.hits".to_string(),
                        action: FilterAction::Exclude,
                        tags: vec!["drop".to_string()],
                    }],
                    value_allowlists: vec![],
                },
            )
            .node(
                "agg",
                Op::Aggregate {
                    window_duration_secs: NonZeroU64::new(10).unwrap(),
                    context_limit: 10_000,
                    counter_expiry_secs: 0,
                    flush_open_windows: true,
                    histogram: HistogramConfiguration::default(),
                },
            )
            .node("rejoin", Op::Merge)
            .node("fanout", Op::Tee)
            .node(
                "primary_out",
                Op::Emit {
                    target: DEFAULT_OUTPUT_TARGET.to_string(),
                },
            )
            .node(
                "route_filter",
                Op::RouteFilter {
                    kind: RouteFilterKind::Allowlist {
                        names: vec!["acme.hits".to_string()],
                        prefixes: vec![],
                    },
                },
            )
            .node(
                "route_out",
                Op::Emit {
                    target: "routing_0".to_string(),
                },
            )
            .node(
                "mirror_filter",
                Op::RouteFilter {
                    kind: RouteFilterKind::Mirroring {
                        enabled: true,
                        policy: MetricMirroring {
                            enabled: true,
                            allowlist: vec!["acme.hits".to_string()],
                        },
                        signal_binding: None,
                    },
                },
            )
            .node(
                "mirror_out",
                Op::Emit {
                    target: "mrf".to_string(),
                },
            )
            .edge("src", "prefix")
            .edge("prefix", "split")
            .edge_port("split", SPLIT_UNTIMESTAMPED_PORT, "tag_filter")
            .edge("tag_filter", "agg")
            .edge("agg", "rejoin")
            .edge_port("split", SPLIT_TIMESTAMPED_PORT, "rejoin")
            .edge("rejoin", "fanout")
            .edge("fanout", "primary_out")
            .edge("fanout", "route_filter")
            .edge("route_filter", "route_out")
            .edge("fanout", "mirror_filter")
            .edge("mirror_filter", "mirror_out")
            .build();

        let validated = validate_plan(&plan).unwrap();
        let region_cfg = MetricRegionConfiguration::new(validated, "ingress", Duration::from_secs(60));

        let (control, mut outputs) = TestComponentDriver::options()
            .with_component_id("metrics_region")
            .transform(region_cfg)
            .await
            .expect("region should build");

        control
            .send(events_from(vec![
                Metric::counter(Context::from_static_parts("hits", &["drop:1", "env:prod"]), 3.0),
                Metric::counter(Context::from_static_parts("hits", &["drop:2", "env:prod"]), 5.0),
                Metric::gauge("ts.value", (1000, 9.0)),
            ]))
            .await;
        control.shutdown().await.expect("region shutdown");

        let primary: Vec<Metric> = outputs
            .default_output()
            .collect_events()
            .await
            .into_iter()
            .filter_map(Event::try_into_metric)
            .collect();
        let routed: Vec<Metric> = outputs
            .named_output("routing_0")
            .collect_events()
            .await
            .into_iter()
            .filter_map(Event::try_into_metric)
            .collect();
        let mrf: Vec<Metric> = outputs
            .named_output("mrf")
            .collect_events()
            .await
            .into_iter()
            .filter_map(Event::try_into_metric)
            .collect();

        // Primary receives both the immediate timestamped gauge and the merged aggregated counter (as rate).
        assert_eq!(primary.len(), 2);
        assert!(primary.iter().any(|m| m.context().name() == "acme.ts.value"));
        let hits = primary
            .iter()
            .find(|m| m.context().name() == "acme.hits")
            .expect("merged hits");
        assert!(matches!(hits.values(), MetricValues::Rate(_, _)));

        // Routing and MRF branches receive only `acme.hits`.
        assert_eq!(routed.len(), 1);
        assert_eq!(routed[0].context().name(), "acme.hits");
        assert_eq!(mrf.len(), 1);
        assert_eq!(mrf[0].context().name(), "acme.hits");
    }

    #[tokio::test]
    async fn single_region_runs_chained_two_aggregate_plan_to_completion() {
        let plan = MetricPlan::builder()
            .node(
                "in",
                Op::Source {
                    stream: "dsd".to_string(),
                },
            )
            .node(
                "agg1",
                Op::Aggregate {
                    window_duration_secs: NonZeroU64::new(10).unwrap(),
                    context_limit: 100,
                    counter_expiry_secs: 0,
                    flush_open_windows: true,
                    histogram: HistogramConfiguration::default(),
                },
            )
            .node(
                "agg2",
                Op::Aggregate {
                    window_duration_secs: NonZeroU64::new(60).unwrap(),
                    context_limit: 100,
                    counter_expiry_secs: 0,
                    flush_open_windows: true,
                    histogram: HistogramConfiguration::default(),
                },
            )
            .node(
                "out",
                Op::Emit {
                    target: DEFAULT_OUTPUT_TARGET.to_string(),
                },
            )
            .edge("in", "agg1")
            .edge("agg1", "agg2")
            .edge("agg2", "out")
            .build();

        let validated = validate_plan(&plan).unwrap();
        let region_cfg = MetricRegionConfiguration::new(validated, "dsd", Duration::from_secs(60));
        let (control, mut outputs) = TestComponentDriver::options()
            .with_component_id("chained_region")
            .transform(region_cfg)
            .await
            .expect("build");

        control.send(events_from(vec![Metric::gauge("temp", 42.0)])).await;
        control.shutdown().await.expect("shutdown");

        let emitted: Vec<Metric> = outputs
            .default_output()
            .collect_events()
            .await
            .into_iter()
            .filter_map(Event::try_into_metric)
            .collect();
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].context().name(), "temp");
    }

    #[test]
    fn metric_region_memory_bounds_account_for_aggregate_storage() {
        use saluki_core::{accounting::ComponentRegistry, support::SubsystemIdentifier};
        use saluki_transform_kernels::aggregate::AggregateCore;

        let context_limit = 23;
        let plan = MetricPlan::builder()
            .node(
                "src",
                Op::Source {
                    stream: "ingress".to_string(),
                },
            )
            .node(
                "agg",
                Op::Aggregate {
                    window_duration_secs: NonZeroU64::new(10).unwrap(),
                    context_limit,
                    counter_expiry_secs: 0,
                    flush_open_windows: true,
                    histogram: HistogramConfiguration::default(),
                },
            )
            .node(
                "out",
                Op::Emit {
                    target: DEFAULT_OUTPUT_TARGET.to_string(),
                },
            )
            .edge("src", "agg")
            .edge("agg", "out")
            .build();

        let validated = validate_plan(&plan).unwrap();
        let cfg = MetricRegionConfiguration::new(validated, "ingress", Duration::from_secs(10));
        let registry = ComponentRegistry::default();
        cfg.specify_bounds(&mut registry.bounds_builder(&SubsystemIdentifier::from_dotted("test")));
        let bounds = registry.as_bounds();

        let expected_minimum = std::mem::size_of::<MetricRegion>();
        let expected_agg = AggregateCore::<()>::page_overhead_bytes()
            + context_limit * AggregateCore::<()>::entry_size_bytes()
            + context_limit * std::mem::size_of::<AggregateContextSnapshotEntry>();

        assert_eq!(bounds.total_minimum_required_bytes(), expected_minimum);
        assert_eq!(bounds.total_firm_limit_bytes(), expected_minimum + expected_agg);
    }

    #[tokio::test]
    async fn live_plan_reload_preserves_state_and_live_mirroring_toggles_mrf() {
        use saluki_metric_plan::RouteFilterKind;
        use saluki_transform_kernels::filterlist::MetricNameFilter;
        const MIRROR_SIGNAL: &str = "mrf_mirroring";

        let make_plan = |filter: MetricNameFilter| {
            MetricPlan::builder()
                .node(
                    "src",
                    Op::Source {
                        stream: "ingress".to_string(),
                    },
                )
                .node(
                    "prefix",
                    Op::PrefixFilter {
                        metric_prefix: String::new(),
                        metric_prefix_blocklist: vec![],
                        filter,
                    },
                )
                .node(
                    "agg",
                    Op::Aggregate {
                        window_duration_secs: NonZeroU64::new(10).unwrap(),
                        context_limit: 10_000,
                        counter_expiry_secs: 0,
                        flush_open_windows: true,
                        histogram: HistogramConfiguration::default(),
                    },
                )
                .node("fanout", Op::Tee)
                .node(
                    "primary_out",
                    Op::Emit {
                        target: DEFAULT_OUTPUT_TARGET.to_string(),
                    },
                )
                .node(
                    "mirror_filter",
                    Op::RouteFilter {
                        kind: RouteFilterKind::Mirroring {
                            enabled: true,
                            policy: MetricMirroring {
                                enabled: false,
                                allowlist: vec![],
                            },
                            signal_binding: Some(MIRROR_SIGNAL.to_string()),
                        },
                    },
                )
                .node(
                    "mirror_out",
                    Op::Emit {
                        target: "mrf".to_string(),
                    },
                )
                .edge("src", "prefix")
                .edge("prefix", "agg")
                .edge("agg", "fanout")
                .edge("fanout", "primary_out")
                .edge("fanout", "mirror_filter")
                .edge("mirror_filter", "mirror_out")
                .build()
        };

        let initial_plan = make_plan(MetricNameFilter::default());
        let validated = validate_plan(&initial_plan).unwrap();

        let (mut plan_publisher, plan_source) = live::channel(initial_plan);
        let (mut mrf_publisher, mrf_source) = live::channel(MetricMirroring {
            enabled: false,
            allowlist: vec![],
        });

        let region_cfg = MetricRegionConfiguration::new(validated, "ingress", Duration::from_secs(60))
            .with_live_plans(plan_source.live(|p| p).map(|p| Ok(p.clone())))
            .with_live_mirroring(MIRROR_SIGNAL, mrf_source.live(|m| m));

        let (control, mut outputs) = TestComponentDriver::options()
            .with_component_id("live_region")
            .transform(region_cfg)
            .await
            .expect("region should build");

        // 1. Send a counter before any reload (retained in AggregateCore).
        control.send(events_from(vec![Metric::counter("keep.me", 4.0)])).await;
        control.wait_until_input_drained().await;

        // 2. Publish a live filterlist update dropping `block.me`, and enable live MRF mirroring.
        plan_publisher.publish(make_plan(MetricNameFilter {
            values: vec!["block.me".to_string()],
            match_prefix: false,
            prefix_rules: vec![],
        }));
        mrf_publisher.publish(MetricMirroring {
            enabled: true,
            allowlist: vec!["keep.me".to_string()],
        });

        // Yield briefly so the region task processes both live updates before admitting the next batch.
        tokio::time::sleep(Duration::from_millis(25)).await;

        // 3. Admit another `keep.me` sample (must merge with pre-reload 4.0 -> 10.0) and a now-blocked `block.me`.
        control
            .send(events_from(vec![
                Metric::counter("keep.me", 6.0),
                Metric::counter("block.me", 99.0),
            ]))
            .await;
        control.shutdown().await.expect("shutdown");

        let primary: Vec<Metric> = outputs
            .default_output()
            .collect_events()
            .await
            .into_iter()
            .filter_map(Event::try_into_metric)
            .collect();
        let mrf: Vec<Metric> = outputs
            .named_output("mrf")
            .collect_events()
            .await
            .into_iter()
            .filter_map(Event::try_into_metric)
            .collect();

        assert_eq!(primary.len(), 1);
        assert_eq!(primary[0].context().name(), "keep.me");
        let total: f64 = match primary[0].values() {
            MetricValues::Rate(points, _) => points.into_iter().map(|(_, v)| v).sum(),
            other => panic!("expected rate, got {other:?}"),
        };
        assert_eq!(total, 10.0, "pre-reload and post-reload samples must both be preserved");

        // MRF received `keep.me` after live mirroring was enabled.
        assert_eq!(mrf.len(), 1);
        assert_eq!(mrf[0].context().name(), "keep.me");
    }

    #[tokio::test]
    async fn region_serves_context_snapshots_and_expires_host_tags() {
        use saluki_core::data_model::tags::{SharedTagSet, Tag};
        use saluki_metric_plan::ir::{SPLIT_TIMESTAMPED_PORT, SPLIT_UNTIMESTAMPED_PORT};

        use crate::transforms::aggregate_context_snapshot_channel;

        const HOST_TAGS_BINDING: &str = "host_tags";

        let plan = MetricPlan::builder()
            .node(
                "src",
                Op::Source {
                    stream: "ingress".to_string(),
                },
            )
            .node("split", Op::TimestampSplit)
            .node(
                "agg",
                Op::Aggregate {
                    window_duration_secs: NonZeroU64::new(10).unwrap(),
                    context_limit: 10_000,
                    counter_expiry_secs: 0,
                    flush_open_windows: true,
                    histogram: HistogramConfiguration::default(),
                },
            )
            .node("rejoin", Op::Merge)
            .node(
                "host_tags",
                Op::EnrichHostTags {
                    binding: HOST_TAGS_BINDING.to_string(),
                },
            )
            .node(
                "out",
                Op::Emit {
                    target: DEFAULT_OUTPUT_TARGET.to_string(),
                },
            )
            .edge("src", "split")
            .edge_port("split", SPLIT_UNTIMESTAMPED_PORT, "agg")
            .edge("agg", "rejoin")
            .edge_port("split", SPLIT_TIMESTAMPED_PORT, "rejoin")
            .edge("rejoin", "host_tags")
            .edge("host_tags", "out")
            .build();
        let validated = validate_plan(&plan).unwrap();
        let (snapshot_handle, snapshot_rx) = aggregate_context_snapshot_channel();
        let bindings = RuntimeBindings::default()
            .with_host_tags(HOST_TAGS_BINDING, SharedTagSet::from_iter([Tag::from("host_tag:v1")]));

        let region_cfg = MetricRegionConfiguration::new(validated, "ingress", Duration::from_secs(60))
            .with_bindings(bindings)
            .with_host_tags_expiry(HOST_TAGS_BINDING, Duration::from_millis(40))
            .with_context_snapshot_receiver(snapshot_rx);

        let (control, mut outputs) = TestComponentDriver::options()
            .with_component_id("snapshot_and_expiry_region")
            .transform(region_cfg)
            .await
            .expect("region should build");

        // Send a non-timestamped metric (retained in AggregateCore) and a timestamped gauge (emitted immediately with host tags).
        control
            .send(events_from(vec![
                Metric::counter("retained.counter", 1.0),
                Metric::gauge("before.expiry", (1000, 1.0)),
            ]))
            .await;
        control.wait_until_input_drained().await;

        // Context snapshot must return the retained counter context.
        let snapshot = snapshot_handle.snapshot().await.expect("snapshot succeeds");
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].context().name(), "retained.counter");

        // Wait past `expected_tags_duration` and send another timestamped gauge; it must NOT get `host_tag:v1`.
        tokio::time::sleep(Duration::from_millis(60)).await;
        control
            .send(events_from(vec![Metric::gauge("after.expiry", (1001, 2.0))]))
            .await;
        control.shutdown().await.expect("shutdown");

        let emitted: Vec<Metric> = outputs
            .default_output()
            .collect_events()
            .await
            .into_iter()
            .filter_map(Event::try_into_metric)
            .collect();

        let before = emitted
            .iter()
            .find(|m| m.context().name() == "before.expiry")
            .expect("before.expiry emitted");
        assert!(before.context().tags().has_tag(Tag::from("host_tag:v1")));

        let after = emitted
            .iter()
            .find(|m| m.context().name() == "after.expiry")
            .expect("after.expiry emitted");
        assert!(!after.context().tags().has_tag(Tag::from("host_tag:v1")));
    }

    #[tokio::test]
    async fn live_plan_update_rejects_undeclared_target_and_keeps_active_generation() {
        let initial_plan = MetricPlan::builder()
            .node(
                "src",
                Op::Source {
                    stream: "ingress".to_string(),
                },
            )
            .node(
                "out",
                Op::Emit {
                    target: DEFAULT_OUTPUT_TARGET.to_string(),
                },
            )
            .edge("src", "out")
            .build();
        let validated = validate_plan(&initial_plan).unwrap();

        let (mut plan_tx, plan_source) = live::channel(Ok(initial_plan.clone()));
        let region_cfg = MetricRegionConfiguration::new(validated, "ingress", Duration::from_secs(60))
            .with_live_plans(plan_source.live(|p| p));

        let (control, mut outputs) = TestComponentDriver::options()
            .with_component_id("incompatible_update_region")
            .transform(region_cfg)
            .await
            .expect("region should build");

        // Push a lowering error first; the active generation must stay intact.
        plan_tx.publish(Err("simulated lowering failure".to_string()));
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Push a valid plan with an undeclared emit target; it must be rejected cleanly.
        let incompatible_plan = MetricPlan::builder()
            .node(
                "src",
                Op::Source {
                    stream: "ingress".to_string(),
                },
            )
            .node(
                "out",
                Op::Emit {
                    target: "undeclared_target".to_string(),
                },
            )
            .edge("src", "out")
            .build();
        plan_tx.publish(Ok(incompatible_plan));
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Metrics must still flow through the original active generation to the default output.
        control
            .send(events_from(vec![Metric::gauge("still.alive", 42.0)]))
            .await;
        control.wait_until_input_drained().await;
        control.shutdown().await.expect("shutdown");

        let emitted: Vec<Metric> = outputs
            .default_output()
            .collect_events()
            .await
            .into_iter()
            .filter_map(Event::try_into_metric)
            .collect();
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].context().name(), "still.alive");
    }

    #[test]
    fn stream_classifier_cut_boundary_resolves_against_post_cut_generation() {
        // Gen 1 declares both `"default"` and `"extra"` (with W=10); Gen 2 drops `"extra"` (with W=15).
        // A boundary batch classified as `"extra"` arriving at `t >= t_cut` must fall back to `"default"` after
        // completing the cut instead of failing stream lookup against the retiring generation.
        let gen1 = validate_plan(
            &MetricPlan::builder()
                .node(
                    "src_default",
                    Op::Source {
                        stream: "default".to_string(),
                    },
                )
                .node(
                    "src_extra",
                    Op::Source {
                        stream: "extra".to_string(),
                    },
                )
                .node("merge", Op::Merge)
                .node(
                    "agg",
                    Op::Aggregate {
                        window_duration_secs: NonZeroU64::new(10).unwrap(),
                        context_limit: 100,
                        counter_expiry_secs: 0,
                        flush_open_windows: true,
                        histogram: HistogramConfiguration::default(),
                    },
                )
                .node(
                    "out",
                    Op::Emit {
                        target: DEFAULT_OUTPUT_TARGET.to_string(),
                    },
                )
                .edge("src_default", "merge")
                .edge("src_extra", "merge")
                .edge("merge", "agg")
                .edge("agg", "out")
                .build(),
        )
        .unwrap();

        let gen2 = validate_plan(
            &MetricPlan::builder()
                .node(
                    "src_default",
                    Op::Source {
                        stream: "default".to_string(),
                    },
                )
                .node(
                    "agg",
                    Op::Aggregate {
                        window_duration_secs: NonZeroU64::new(15).unwrap(),
                        context_limit: 100,
                        counter_expiry_secs: 0,
                        flush_open_windows: true,
                        histogram: HistogramConfiguration::default(),
                    },
                )
                .node(
                    "out",
                    Op::Emit {
                        target: DEFAULT_OUTPUT_TARGET.to_string(),
                    },
                )
                .edge("src_default", "agg")
                .edge("agg", "out")
                .build(),
        )
        .unwrap();

        let mut mgr = GenerationManager::new(gen1, RuntimeBindings::default()).unwrap();
        let mut emitted = Vec::new();
        mgr.ingest_with_fallback(
            "extra",
            Some("default"),
            12,
            vec![Metric::counter("boundary.metric", 3.0)],
            |_, m| emitted.push(m),
        )
        .unwrap();
        let outcome = mgr.install(gen2, 14).unwrap();
        assert!(matches!(
            outcome,
            InstallOutcome::ScheduledCut {
                cut_timestamp_secs: 30,
                ..
            }
        ));

        // Boundary batch classified as `"extra"` arrives at `t = 30`: cut completes to Gen 2 (which dropped `"extra"`)
        // and falls back cleanly to `"default"` with zero dropped metrics.
        mgr.ingest_with_fallback(
            "extra",
            Some("default"),
            30,
            vec![Metric::counter("boundary.metric", 7.0)],
            |_, m| emitted.push(m),
        )
        .unwrap();
        mgr.flush(45, false, |_, m| emitted.push(m));

        let total: f64 = emitted
            .iter()
            .filter(|m| m.context().name() == "boundary.metric")
            .map(|m| match m.values() {
                MetricValues::Rate(points, _) => points.into_iter().map(|(_, v)| v).sum::<f64>(),
                _ => 0.0,
            })
            .sum();
        assert_eq!(total, 10.0);
    }

    #[test]
    fn region_telemetry_captures_rar_compatible_filter_tag_and_aggregate_deltas() {
        use saluki_metric_plan::OperatorTelemetry;
        use saluki_transform_kernels::{
            filterlist::MetricNameFilter,
            tag_filter::{FilterAction, MetricTagFilterEntry},
        };

        let plan = MetricPlan::builder()
            .node(
                "src",
                Op::Source {
                    stream: "ingress".to_string(),
                },
            )
            .node(
                "dsd_prefix_filter",
                Op::PrefixFilter {
                    metric_prefix: String::new(),
                    metric_prefix_blocklist: vec![],
                    filter: MetricNameFilter {
                        values: vec!["blocked.metric".to_string()],
                        match_prefix: false,
                        prefix_rules: vec![],
                    },
                },
            )
            .node(
                "dsd_tag_filterlist",
                Op::TagFilter {
                    entries: vec![MetricTagFilterEntry {
                        metric_name: "kept.metric".to_string(),
                        action: FilterAction::Exclude,
                        tags: vec!["drop_me".to_string()],
                    }],
                    value_allowlists: vec![],
                },
            )
            .node(
                "dsd_agg",
                Op::Aggregate {
                    window_duration_secs: NonZeroU64::new(10).unwrap(),
                    context_limit: 10_000,
                    counter_expiry_secs: 0,
                    flush_open_windows: true,
                    histogram: HistogramConfiguration::default(),
                },
            )
            .node(
                "out",
                Op::Emit {
                    target: DEFAULT_OUTPUT_TARGET.to_string(),
                },
            )
            .edge("src", "dsd_prefix_filter")
            .edge("dsd_prefix_filter", "dsd_tag_filterlist")
            .edge("dsd_tag_filterlist", "dsd_agg")
            .edge("dsd_agg", "out")
            .build();
        let validated = validate_plan(&plan).unwrap();
        let mut mgr = GenerationManager::new(validated, RuntimeBindings::default()).unwrap();

        let init = mgr.take_telemetry(true);
        assert!(init.operators.iter().any(|(id, op)| id.as_str() == "dsd_prefix_filter"
            && matches!(op, OperatorTelemetry::PrefixFilter { rule_count: 1, .. })));
        assert!(init.operators.iter().any(|(id, op)| id.as_str() == "dsd_tag_filterlist"
            && matches!(op, OperatorTelemetry::TagFilter { rule_count: 1, .. })));

        let batch = vec![
            Metric::counter("blocked.metric", 1.0),
            Metric::counter(
                Context::from_static_parts("kept.metric", &["drop_me:1", "env:prod"]),
                1.0,
            ),
            Metric::counter(
                Context::from_static_parts("kept.metric", &["drop_me:1", "env:prod"]),
                2.0,
            ),
        ];
        mgr.ingest("ingress", 1_700_000_005, batch, |_, _| {}).unwrap();
        let ingest_delta = mgr.take_telemetry(false);
        assert!(ingest_delta.operators.iter().any(|(id, op)| {
            id.as_str() == "dsd_prefix_filter"
                && matches!(op, OperatorTelemetry::PrefixFilter { dropped_points: 1, .. })
        }));
        assert!(ingest_delta.operators.iter().any(|(id, op)| {
            id.as_str() == "dsd_tag_filterlist"
                && matches!(
                    op,
                    OperatorTelemetry::TagFilter {
                        tags_filtered: 2,
                        cache_hits: 1,
                        cache_misses: 1,
                        ..
                    }
                )
        }));
        assert!(ingest_delta.operators.iter().any(|(id, op)| {
            id.as_str() == "dsd_agg" && matches!(op, OperatorTelemetry::Aggregate { events_received: 2, .. })
        }));

        mgr.flush(1_700_000_020, true, |_, _| {});
        let flush_delta = mgr.take_telemetry(false);
        assert!(flush_delta.operators.iter().any(|(id, op)| {
            id.as_str() == "dsd_agg"
                && matches!(
                    op,
                    OperatorTelemetry::Aggregate {
                        flushes: 1,
                        flushed_series: 1,
                        last_flush_series: Some(1),
                        last_flush_duration_ns: Some(_),
                        context_stats: Some(_),
                        ..
                    }
                )
        }));
    }

    #[tokio::test]
    async fn multi_chunk_flush_and_classified_streams_conserve_all_metrics() {
        use saluki_core::data_model::tags::TagSet;

        let plan = MetricPlan::builder()
            .node("dsd_in", Op::Source { stream: "dsd".into() })
            .node("otlp_in", Op::Source { stream: "otlp".into() })
            .node(
                "agg",
                Op::Aggregate {
                    window_duration_secs: NonZeroU64::new(10).unwrap(),
                    context_limit: 5_000,
                    counter_expiry_secs: 0,
                    flush_open_windows: true,
                    histogram: HistogramConfiguration::default(),
                },
            )
            .node("merge", Op::Merge)
            .node(
                "out",
                Op::Emit {
                    target: DEFAULT_OUTPUT_TARGET.into(),
                },
            )
            .edge("dsd_in", "agg")
            .edge("agg", "merge")
            .edge("otlp_in", "merge")
            .edge("merge", "out")
            .build();

        let validated = validate_plan(&plan).unwrap();
        let cfg = MetricRegionConfiguration::new(validated, "dsd", Duration::from_secs(60)).with_stream_classifier(
            Arc::new(|metric: &Metric| {
                if metric.context().name().starts_with("otlp.") {
                    "otlp"
                } else {
                    "dsd"
                }
            }),
        );

        let (control, mut outputs) = TestComponentDriver::options()
            .with_component_id("multi_chunk_region")
            .transform(cfg)
            .await
            .expect("build");

        // Send 1,300 unique DogStatsD contexts (> 2 * FLUSH_CHUNK_ROWS = 1,024 -> >= 3 flush chunks) interleaved with
        // 100 immediate OTLP passthrough metrics across multiple EventsBuffers.
        let mut dsd_total = 0usize;
        let mut otlp_total = 0usize;
        let mut buf = EventsBuffer::default();
        for i in 0..1_400usize {
            let metric = if i % 14 == 0 {
                otlp_total += 1;
                Metric::gauge(Context::from_parts(format!("otlp.m.{i}"), TagSet::default()), i as f64)
            } else {
                dsd_total += 1;
                Metric::counter(Context::from_parts(format!("dsd.c.{i}"), TagSet::default()), 1.0)
            };
            if let Some(rejected) = buf.try_push(Event::Metric(metric)) {
                control.send(std::mem::take(&mut buf)).await;
                assert!(buf.try_push(rejected).is_none());
            }
        }
        if !buf.is_empty() {
            control.send(buf).await;
        }
        control.shutdown().await.expect("shutdown");

        let emitted: Vec<Metric> = outputs
            .default_output()
            .collect_events()
            .await
            .into_iter()
            .filter_map(Event::try_into_metric)
            .collect();

        assert_eq!(emitted.len(), dsd_total + otlp_total);
        let emitted_otlp = emitted
            .iter()
            .filter(|m| m.context().name().starts_with("otlp."))
            .count();
        let emitted_dsd = emitted
            .iter()
            .filter(|m| m.context().name().starts_with("dsd."))
            .count();
        assert_eq!(emitted_otlp, otlp_total);
        assert_eq!(emitted_dsd, dsd_total);
    }
}
