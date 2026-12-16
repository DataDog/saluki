//! Compiled single-region fused execution engine for [`MetricPlan`][crate::MetricPlan].
//!
//! Compiles a validated (and optimized) plan into a flat, index-addressed topological schedule with zero intermediate
//! channels and reusable per-step scratch buffers. Supports 0, 1, or N stateful [`AggregateCore`] operators natively
//! anywhere in the DAG.

use std::{collections::BTreeMap, time::Duration};

use saluki_core::data_model::event::metric::Metric;
use saluki_error::GenericError;
use saluki_transform_kernels::{
    aggregate::{AggregateContextSnapshotEntry, AggregateCore},
    filterlist::{PostAggregateFilterKernel, PrefixFilterKernel},
    host_tags::HostTagsKernel,
    mapper::MapperKernel,
    routing_filter::MetricAllowlistKernel,
    tag_filter::TagFilterKernel,
    timestamp_split::split_for_no_aggregation,
};

use crate::{
    interpreter::RuntimeBindings,
    ir::{NodeId, Op, RouteFilterKind, DEFAULT_OUT_PORT, SPLIT_TIMESTAMPED_PORT, SPLIT_UNTIMESTAMPED_PORT},
    optimize::{optimize_plan, OptimizationReport},
    validate::ValidatedPlan,
};

type StepIdx = usize;
type TargetIdx = usize;

enum CompiledOp {
    Source {
        next: Option<StepIdx>,
    },
    Map {
        kernel: MapperKernel,
        next: Option<StepIdx>,
    },
    PrefixFilter {
        kernel: PrefixFilterKernel,
        next: Option<StepIdx>,
    },
    TimestampSplit {
        agg_next: Option<StepIdx>,
        passthrough_next: Option<StepIdx>,
    },
    TagFilter {
        kernel: TagFilterKernel,
        next: Option<StepIdx>,
    },
    Aggregate {
        core: Box<AggregateCore<()>>,
        flush_open_windows: bool,
        rebucket_timestamped: bool,
        /// When `true`, another `Aggregate` is reachable downstream so flushed metrics are sorted canonically
        /// before forwarding (matching `ReferenceInterpreter` for non-commutative gauge merges without adding
        /// sorting overhead to single-aggregate pipelines).
        sort_flushed_output: bool,
        next: Option<StepIdx>,
    },
    HistogramSuffixFilter {
        kernel: PostAggregateFilterKernel,
        next: Option<StepIdx>,
    },
    EnrichHostTags {
        binding: String,
        kernel: HostTagsKernel,
        next: Option<StepIdx>,
    },
    RouteFilter {
        kind: RouteFilterKind,
        kernel: MetricAllowlistKernel,
        next: Option<StepIdx>,
    },
    Merge {
        next: Option<StepIdx>,
    },
    Tee {
        targets: Vec<StepIdx>,
    },
    Emit {
        target_idx: TargetIdx,
    },
    Drop,
}

/// A compiled single-region fused metric execution engine.
///
/// All synchronous and stateful metric operators execute inside one flat topological loop with reusable scratch
/// buffers and no intermediate task hops.
pub struct FusedMetricEngine {
    steps: Vec<CompiledOp>,
    step_ids: Vec<NodeId>,
    inboxes: Vec<Vec<Metric>>,
    stream_to_step: BTreeMap<String, StepIdx>,
    target_names: Vec<String>,
    stateful_steps: Vec<StepIdx>,
    bindings: RuntimeBindings,
    optimization_report: OptimizationReport,
}

impl FusedMetricEngine {
    /// Optimizes and compiles `validated` into a [`FusedMetricEngine`].
    pub fn compile(validated: &ValidatedPlan, bindings: RuntimeBindings) -> Result<Self, GenericError> {
        let (optimized, optimization_report) = optimize_plan(validated);
        Self::compile_unoptimized(&optimized, bindings, optimization_report)
    }

    fn compile_unoptimized(
        validated: &ValidatedPlan, bindings: RuntimeBindings, optimization_report: OptimizationReport,
    ) -> Result<Self, GenericError> {
        let plan = validated.plan();
        let topo = validated.topo_order();

        let id_to_idx: BTreeMap<&NodeId, StepIdx> = topo.iter().enumerate().map(|(i, id)| (id, i)).collect();
        let nodes_by_id: BTreeMap<&NodeId, &crate::ir::Node> = plan.nodes.iter().map(|n| (&n.id, n)).collect();

        let mut outgoing: BTreeMap<(StepIdx, &str), Vec<StepIdx>> = BTreeMap::new();
        for edge in &plan.edges {
            let from_idx = id_to_idx[&edge.from];
            let to_idx = id_to_idx[&edge.to];
            outgoing
                .entry((from_idx, edge.from_port.as_str()))
                .or_default()
                .push(to_idx);
        }

        let mut steps = Vec::with_capacity(topo.len());
        let mut step_ids = Vec::with_capacity(topo.len());
        let mut stream_to_step = BTreeMap::new();
        let mut target_names = Vec::new();
        let mut stateful_steps = Vec::new();

        for (idx, node_id) in topo.iter().enumerate() {
            let node = nodes_by_id[node_id];
            let default_next = outgoing
                .get(&(idx, DEFAULT_OUT_PORT))
                .and_then(|targets| targets.first().copied());

            let compiled = match &node.op {
                Op::Source { stream } => {
                    stream_to_step.insert(stream.clone(), idx);
                    CompiledOp::Source { next: default_next }
                }
                Op::Map { profiles } => CompiledOp::Map {
                    kernel: MapperKernel::compile(profiles)?,
                    next: default_next,
                },
                Op::PrefixFilter {
                    metric_prefix,
                    metric_prefix_blocklist,
                    filter,
                } => {
                    let (kernel, _) =
                        PrefixFilterKernel::from_filter(metric_prefix.clone(), metric_prefix_blocklist.clone(), filter);
                    CompiledOp::PrefixFilter {
                        kernel,
                        next: default_next,
                    }
                }
                Op::TimestampSplit => {
                    let agg_next = outgoing
                        .get(&(idx, SPLIT_UNTIMESTAMPED_PORT))
                        .and_then(|t| t.first().copied());
                    let passthrough_next = outgoing
                        .get(&(idx, SPLIT_TIMESTAMPED_PORT))
                        .and_then(|t| t.first().copied());
                    CompiledOp::TimestampSplit {
                        agg_next,
                        passthrough_next,
                    }
                }
                Op::TagFilter {
                    entries,
                    value_allowlists,
                } => CompiledOp::TagFilter {
                    kernel: TagFilterKernel::new(entries, value_allowlists),
                    next: default_next,
                },
                Op::Aggregate {
                    window_duration_secs,
                    context_limit,
                    counter_expiry_secs,
                    flush_open_windows,
                    histogram,
                } => {
                    let expiry = (*counter_expiry_secs > 0).then(|| Duration::from_secs(*counter_expiry_secs));
                    stateful_steps.push(idx);
                    CompiledOp::Aggregate {
                        core: Box::new(AggregateCore::new(
                            *window_duration_secs,
                            *context_limit,
                            expiry,
                            histogram.clone(),
                        )),
                        flush_open_windows: *flush_open_windows,
                        rebucket_timestamped: validated.has_upstream_aggregate(&node.id),
                        sort_flushed_output: false,
                        next: default_next,
                    }
                }
                Op::HistogramSuffixFilter {
                    filter,
                    histogram_aggregates,
                    histogram_percentiles,
                    histogram_copy_to_distribution,
                } => CompiledOp::HistogramSuffixFilter {
                    kernel: PostAggregateFilterKernel::new(
                        filter,
                        histogram_aggregates,
                        histogram_percentiles,
                        *histogram_copy_to_distribution,
                    ),
                    next: default_next,
                },
                Op::EnrichHostTags { binding } => {
                    let host_tags = bindings.host_tags.get(binding).cloned();
                    CompiledOp::EnrichHostTags {
                        binding: binding.clone(),
                        kernel: HostTagsKernel::new(host_tags),
                        next: default_next,
                    }
                }
                Op::RouteFilter { kind } => {
                    let kernel = compile_route_filter(kind, &bindings);
                    CompiledOp::RouteFilter {
                        kind: kind.clone(),
                        kernel,
                        next: default_next,
                    }
                }
                Op::Merge => CompiledOp::Merge { next: default_next },
                Op::Tee => {
                    let targets = outgoing.get(&(idx, DEFAULT_OUT_PORT)).cloned().unwrap_or_default();
                    CompiledOp::Tee { targets }
                }
                Op::Emit { target } => {
                    let target_idx = target_names.len();
                    target_names.push(target.clone());
                    CompiledOp::Emit { target_idx }
                }
                Op::Drop => CompiledOp::Drop,
            };

            steps.push(compiled);
            step_ids.push(node_id.clone());
        }

        // Compute which steps can reach a downstream `Aggregate` (reverse topological pass) so chained
        // aggregates sort their flushed output canonically while single-aggregate pipelines pay zero sort cost.
        let mut reaches_aggregate = vec![false; steps.len()];
        for idx in (0..steps.len()).rev() {
            let downstream = match &steps[idx] {
                CompiledOp::Source { next }
                | CompiledOp::Map { next, .. }
                | CompiledOp::PrefixFilter { next, .. }
                | CompiledOp::TagFilter { next, .. }
                | CompiledOp::HistogramSuffixFilter { next, .. }
                | CompiledOp::EnrichHostTags { next, .. }
                | CompiledOp::RouteFilter { next, .. }
                | CompiledOp::Merge { next } => next.is_some_and(|n| reaches_aggregate[n]),
                CompiledOp::TimestampSplit {
                    agg_next,
                    passthrough_next,
                } => {
                    agg_next.is_some_and(|n| reaches_aggregate[n])
                        || passthrough_next.is_some_and(|n| reaches_aggregate[n])
                }
                CompiledOp::Tee { targets } => targets.iter().any(|&n| reaches_aggregate[n]),
                CompiledOp::Aggregate { next, .. } => next.is_some_and(|n| reaches_aggregate[n]),
                CompiledOp::Emit { .. } | CompiledOp::Drop => false,
            };
            if let CompiledOp::Aggregate {
                sort_flushed_output, ..
            } = &mut steps[idx]
            {
                *sort_flushed_output = downstream;
                reaches_aggregate[idx] = true;
            } else {
                reaches_aggregate[idx] = downstream;
            }
        }

        let inboxes = (0..steps.len()).map(|_| Vec::new()).collect();

        Ok(Self {
            steps,
            step_ids,
            inboxes,
            stream_to_step,
            target_names,
            stateful_steps,
            bindings,
            optimization_report,
        })
    }

    /// Returns the optimization report produced when compiling this engine.
    pub fn optimization_report(&self) -> &OptimizationReport {
        &self.optimization_report
    }

    /// Returns the compiled step count.
    pub fn step_count(&self) -> usize {
        self.steps.len()
    }

    /// Returns the number of stateful aggregate operators inside this region.
    pub fn stateful_count(&self) -> usize {
        self.stateful_steps.len()
    }

    /// Returns the node IDs in compiled topological execution order.
    pub fn step_ids(&self) -> &[NodeId] {
        &self.step_ids
    }

    /// Resolves a logical source stream name to its dense step index.
    pub fn stream_index(&self, stream: &str) -> Option<StepIdx> {
        self.stream_to_step.get(stream).copied()
    }

    /// Returns the ordered emit target names corresponding to `target_idx` values passed to emit callbacks.
    pub fn target_names(&self) -> &[String] {
        &self.target_names
    }

    /// Returns `true` if any stateful aggregate operator currently holds retained contexts.
    pub fn has_buffered_state(&self) -> bool {
        self.stateful_steps
            .iter()
            .any(|&idx| matches!(&self.steps[idx], CompiledOp::Aggregate { core, .. } if !core.is_empty()))
    }

    /// Returns the shortest bucket window across all stateful aggregate operators, if any exist.
    pub fn shortest_window_secs(&self) -> Option<u64> {
        self.stateful_steps
            .iter()
            .filter_map(|&idx| match &self.steps[idx] {
                CompiledOp::Aggregate { core, .. } => Some(core.bucket_width_secs().get()),
                _ => None,
            })
            .min()
    }

    /// Snapshots retained contexts across all stateful aggregate operators in this region.
    pub fn snapshot_contexts(&self) -> Vec<AggregateContextSnapshotEntry> {
        let mut out = Vec::new();
        for &idx in &self.stateful_steps {
            if let CompiledOp::Aggregate { core, .. } = &self.steps[idx] {
                out.extend(core.snapshot_contexts());
            }
        }
        out
    }

    /// Updates runtime bindings (host tags and mirroring signals) in place without rebuilding the schedule.
    pub fn set_bindings(&mut self, bindings: RuntimeBindings) {
        self.bindings = bindings;
        for step in &mut self.steps {
            match step {
                CompiledOp::EnrichHostTags { binding, kernel, .. } => {
                    kernel.set_host_tags(self.bindings.host_tags.get(binding).cloned());
                }
                CompiledOp::RouteFilter { kind, kernel, .. } => {
                    *kernel = compile_route_filter(kind, &self.bindings);
                }
                _ => {}
            }
        }
    }

    /// Executes one batch entering at `stream_idx` at `timestamp_secs`.
    ///
    /// Every metric reaching an `Emit` step is handed synchronously to `emit(target_idx, metric)`.
    pub fn ingest(
        &mut self, stream_idx: StepIdx, timestamp_secs: u64, metrics: impl IntoIterator<Item = Metric>,
        mut emit: impl FnMut(TargetIdx, Metric),
    ) {
        self.inboxes[stream_idx].extend(metrics);
        self.run_from(stream_idx, timestamp_secs, &mut emit);
    }

    /// Flushes every stateful `Aggregate` step in topological order at `current_time_secs`, propagating emitted metrics
    /// through all downstream operators (including any downstream chained `Aggregate`).
    pub fn flush(&mut self, current_time_secs: u64, shutdown: bool, mut emit: impl FnMut(TargetIdx, Metric)) {
        for idx in 0..self.steps.len() {
            if !self.inboxes[idx].is_empty() {
                let batch = std::mem::take(&mut self.inboxes[idx]);
                self.execute_step(idx, current_time_secs, batch, &mut emit);
            }

            if let CompiledOp::Aggregate {
                core,
                flush_open_windows,
                sort_flushed_output,
                next,
                ..
            } = &mut self.steps[idx]
            {
                if !core.is_empty() {
                    let flush_open = shutdown && *flush_open_windows;
                    if let Some(next_idx) = *next {
                        let dest = &mut self.inboxes[next_idx];
                        let start = dest.len();
                        core.flush_into(current_time_secs, flush_open, |metric| dest.push(metric));
                        if *sort_flushed_output {
                            crate::interpreter::sort_metrics_canonically(&mut dest[start..]);
                        }
                    } else {
                        core.flush_into(current_time_secs, flush_open, |_| {});
                    }
                }
            }
        }
    }

    fn run_from(&mut self, start_idx: StepIdx, timestamp_secs: u64, emit: &mut impl FnMut(TargetIdx, Metric)) {
        for idx in start_idx..self.steps.len() {
            if self.inboxes[idx].is_empty() {
                continue;
            }
            let batch = std::mem::take(&mut self.inboxes[idx]);
            self.execute_step(idx, timestamp_secs, batch, emit);
        }
    }

    fn execute_step(
        &mut self, idx: StepIdx, timestamp_secs: u64, mut batch: Vec<Metric>, emit: &mut impl FnMut(TargetIdx, Metric),
    ) {
        match &mut self.steps[idx] {
            CompiledOp::Source { next } | CompiledOp::Merge { next } => {
                if let Some(next_idx) = *next {
                    self.inboxes[next_idx].extend(batch);
                }
            }
            CompiledOp::Tee { targets } => {
                if let Some((&last, rest)) = targets.split_last() {
                    for &target in rest {
                        self.inboxes[target].extend(batch.iter().cloned());
                    }
                    self.inboxes[last].extend(batch);
                }
            }
            CompiledOp::Map { kernel, next } => {
                for metric in &mut batch {
                    kernel.apply(metric);
                }
                if let Some(next_idx) = *next {
                    self.inboxes[next_idx].extend(batch);
                }
            }
            CompiledOp::PrefixFilter { kernel, next } => {
                batch.retain_mut(|metric| kernel.apply(metric));
                if let Some(next_idx) = *next {
                    self.inboxes[next_idx].extend(batch);
                }
            }
            CompiledOp::TimestampSplit {
                agg_next,
                passthrough_next,
            } => {
                let mut timestamped = Vec::new();
                for metric in batch {
                    let outcome = split_for_no_aggregation(metric);
                    if let (Some(m), Some(next_idx)) = (outcome.aggregate, *agg_next) {
                        self.inboxes[next_idx].push(m);
                    }
                    if let Some(m) = outcome.passthrough {
                        timestamped.push(m);
                    }
                }
                if let Some(next_idx) = *passthrough_next {
                    self.inboxes[next_idx].extend(timestamped);
                }
            }
            CompiledOp::TagFilter { kernel, next } => {
                for metric in &mut batch {
                    kernel.apply(metric);
                }
                if let Some(next_idx) = *next {
                    self.inboxes[next_idx].extend(batch);
                }
            }
            CompiledOp::Aggregate {
                core,
                rebucket_timestamped,
                ..
            } => {
                for metric in batch {
                    let _ =
                        crate::interpreter::insert_into_aggregate(core, timestamp_secs, *rebucket_timestamped, metric);
                }
            }
            CompiledOp::HistogramSuffixFilter { kernel, next } => {
                batch.retain(|metric| kernel.should_keep(metric));
                if let Some(next_idx) = *next {
                    self.inboxes[next_idx].extend(batch);
                }
            }
            CompiledOp::EnrichHostTags { kernel, next, .. } => {
                if kernel.is_active() {
                    for metric in &mut batch {
                        kernel.apply(metric);
                    }
                }
                if let Some(next_idx) = *next {
                    self.inboxes[next_idx].extend(batch);
                }
            }
            CompiledOp::RouteFilter { kernel, next, .. } => {
                batch.retain(|metric| kernel.should_forward(metric));
                if let Some(next_idx) = *next {
                    self.inboxes[next_idx].extend(batch);
                }
            }
            CompiledOp::Emit { target_idx } => {
                let target_idx = *target_idx;
                for metric in batch {
                    emit(target_idx, metric);
                }
            }
            CompiledOp::Drop => {}
        }
    }
}

fn compile_route_filter(kind: &RouteFilterKind, bindings: &RuntimeBindings) -> MetricAllowlistKernel {
    match kind {
        RouteFilterKind::Allowlist { names, prefixes } => MetricAllowlistKernel::for_allowlist(names, prefixes),
        RouteFilterKind::Mirroring {
            enabled,
            policy,
            signal_binding,
        } => {
            let effective = signal_binding
                .as_ref()
                .and_then(|name| bindings.mirroring_signals.get(name))
                .unwrap_or(policy);
            MetricAllowlistKernel::for_mirroring(*enabled, effective)
        }
        RouteFilterKind::SeriesAllowlist { enabled, metrics } => {
            MetricAllowlistKernel::for_series_allowlist(*enabled, metrics)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use saluki_core::data_model::{
        event::metric::context::Context,
        tags::{SharedTagSet, Tag},
    };
    use saluki_transform_kernels::{
        filterlist::MetricNameFilter,
        histogram::HistogramConfiguration,
        routing_filter::MetricMirroring,
        tag_filter::{FilterAction, MetricTagFilterEntry},
    };

    use super::*;
    use crate::{
        interpreter::ReferenceInterpreter,
        ir::MetricPlan,
        test_plans::{
            build_test_plan, TestPlanSpec, HOST_TAGS_BINDING, MIRROR_SIGNAL_BINDING, STREAM_INGRESS, STREAM_PASSTHROUGH,
        },
        validate::validate_plan,
    };

    fn collect_engine_outputs(
        engine: &mut FusedMetricEngine, stream: &str, ts: u64, batch: Vec<Metric>, flush_ts: Option<u64>,
    ) -> BTreeMap<String, Vec<Metric>> {
        let mut emitted: BTreeMap<String, Vec<Metric>> = BTreeMap::new();
        let names = engine.target_names().to_vec();
        let idx = engine.stream_index(stream).expect("stream exists");
        engine.ingest(idx, ts, batch, |t_idx, metric| {
            emitted.entry(names[t_idx].clone()).or_default().push(metric);
        });
        if let Some(ft) = flush_ts {
            engine.flush(ft, false, |t_idx, metric| {
                emitted.entry(names[t_idx].clone()).or_default().push(metric);
            });
        }
        emitted
    }

    #[test]
    fn differential_fused_engine_matches_interpreter_on_full_plan() {
        let spec = TestPlanSpec {
            include_passthrough: true,
            metric_prefix: "svc".to_string(),
            metric_prefix_blocklist: vec!["datadog.".to_string()],
            metric_filter: MetricNameFilter {
                values: vec!["svc.drop_me".to_string()],
                match_prefix: false,
                prefix_rules: vec![],
            },
            tag_filter_entries: vec![MetricTagFilterEntry {
                metric_name: "svc.hits".to_string(),
                action: FilterAction::Exclude,
                tags: vec!["ephemeral".to_string()],
            }],
            host_tags_enabled: true,
            routing_allowlist: Some(("routing_0".to_string(), vec!["svc.hits".to_string()])),
            include_mirror_branch: true,
            mirror_enabled: true,
            ..TestPlanSpec::default()
        };

        let validated = validate_plan(&build_test_plan(&spec)).unwrap();
        let bindings = RuntimeBindings::default()
            .with_host_tags(HOST_TAGS_BINDING, SharedTagSet::from_iter([Tag::from("az:us-east-1a")]))
            .with_mirroring_signal(
                MIRROR_SIGNAL_BINDING,
                MetricMirroring {
                    enabled: true,
                    allowlist: vec!["svc.hits".to_string()],
                },
            );

        let mut interp = ReferenceInterpreter::new(&validated, bindings.clone()).unwrap();
        let mut engine = FusedMetricEngine::compile(&validated, bindings).unwrap();

        let batch = vec![
            Metric::counter(Context::from_static_parts("hits", &["ephemeral:1", "env:prod"]), 4.0),
            Metric::gauge("drop_me", 1.0),
            Metric::gauge("ts.value", (1000, 9.0)),
        ];

        let mut expected = interp.ingest(STREAM_INGRESS, 12, batch.clone()).unwrap();
        for (target, metrics) in interp.flush(20, false) {
            expected.entry(target).or_default().extend(metrics);
        }

        let mut actual = collect_engine_outputs(&mut engine, STREAM_INGRESS, 12, batch, Some(20));

        for list in expected.values_mut().chain(actual.values_mut()) {
            list.sort_by(|a, b| a.context().name().cmp(b.context().name()));
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn supports_zero_one_and_two_stateful_operators_natively() {
        // 0 stateful operators (pure routing).
        let zero_plan = MetricPlan::builder()
            .node(
                "in",
                Op::Source {
                    stream: "otlp".to_string(),
                },
            )
            .node(
                "out",
                Op::Emit {
                    target: "primary".to_string(),
                },
            )
            .edge("in", "out")
            .build();
        let zero_validated = validate_plan(&zero_plan).unwrap();
        let mut zero_engine = FusedMetricEngine::compile(&zero_validated, RuntimeBindings::default()).unwrap();
        assert_eq!(zero_engine.stateful_count(), 0);
        assert_eq!(zero_engine.shortest_window_secs(), None);
        let out = collect_engine_outputs(&mut zero_engine, "otlp", 10, vec![Metric::gauge("g", 1.0)], None);
        assert_eq!(out["primary"].len(), 1);

        // 1 stateful operator.
        let one_plan = MetricPlan::builder()
            .node(
                "in",
                Op::Source {
                    stream: "dsd".to_string(),
                },
            )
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
                    target: "primary".to_string(),
                },
            )
            .edge("in", "agg")
            .edge("agg", "out")
            .build();
        let one_validated = validate_plan(&one_plan).unwrap();
        let mut one_engine = FusedMetricEngine::compile(&one_validated, RuntimeBindings::default()).unwrap();
        assert_eq!(one_engine.stateful_count(), 1);
        assert_eq!(one_engine.shortest_window_secs(), Some(10));
        let out = collect_engine_outputs(&mut one_engine, "dsd", 12, vec![Metric::gauge("g", 2.0)], Some(20));
        assert_eq!(out["primary"].len(), 1);

        // 2 chained stateful operators (10-second -> 60-second).
        let two_plan = MetricPlan::builder()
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
                    target: "rollup".to_string(),
                },
            )
            .edge("in", "agg1")
            .edge("agg1", "agg2")
            .edge("agg2", "out")
            .build();
        let two_validated = validate_plan(&two_plan).unwrap();
        let mut two_engine = FusedMetricEngine::compile(&two_validated, RuntimeBindings::default()).unwrap();
        assert_eq!(two_engine.stateful_count(), 2);
        assert_eq!(two_engine.shortest_window_secs(), Some(10));

        let idx = two_engine.stream_index("dsd").unwrap();
        let mut emitted = Vec::new();
        two_engine.ingest(idx, 72, vec![Metric::gauge("temp", 5.0)], |_, m| emitted.push(m));
        assert!(emitted.is_empty());
        two_engine.flush(80, false, |_, m| emitted.push(m));
        assert!(emitted.is_empty());
        two_engine.ingest(idx, 82, vec![Metric::gauge("temp", 20.0)], |_, m| emitted.push(m));
        two_engine.flush(90, false, |_, m| emitted.push(m));
        assert!(emitted.is_empty());
        two_engine.flush(120, false, |_, m| emitted.push(m));
        assert_eq!(emitted.len(), 1);
    }

    #[test]
    fn chained_aggregate_with_colliding_gauge_mapper_matches_interpreter() {
        use saluki_transform_kernels::mapper::{DogStatsDMapperProfile, DogStatsDMetricMapping};

        let plan = MetricPlan::builder()
            .node(
                "src",
                Op::Source {
                    stream: "ingress".to_string(),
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
                "map",
                Op::Map {
                    profiles: vec![DogStatsDMapperProfile {
                        name: "collapse".to_string(),
                        prefix: "svc.".to_string(),
                        mappings: vec![DogStatsDMetricMapping {
                            metric_match: "svc.*".to_string(),
                            match_type: "wildcard".to_string(),
                            name: "svc.merged".to_string(),
                            tags: Default::default(),
                        }],
                    }],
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
                    target: "rollup".to_string(),
                },
            )
            .edge("src", "agg1")
            .edge("agg1", "map")
            .edge("map", "agg2")
            .edge("agg2", "out")
            .build();

        let validated = validate_plan(&plan).expect("valid plan");
        let batch = vec![Metric::gauge("svc.a", 1.0), Metric::gauge("svc.b", 2.0)];

        let mut interp = ReferenceInterpreter::new(&validated, RuntimeBindings::default()).unwrap();
        interp.ingest("ingress", 72, batch.clone()).unwrap();
        interp.flush(80, false);
        let expected = interp.flush(120, false);

        let mut engine = FusedMetricEngine::compile(&validated, RuntimeBindings::default()).unwrap();
        let s_idx = engine.stream_index("ingress").unwrap();
        engine.ingest(s_idx, 72, batch, |_, _| {});
        engine.flush(80, false, |_, _| {});
        let mut actual = Vec::new();
        engine.flush(120, false, |_, m| actual.push(m));

        assert_eq!(actual, expected["rollup"]);
    }

    mod proptest_sim {
        use proptest::prelude::*;
        use saluki_core::data_model::event::metric::MetricValues;
        use saluki_transform_kernels::tag_filter::{MetricTagValueAllowlistEntry, TagValueMismatchAction};

        use super::*;

        #[derive(Clone, Debug)]
        enum SimMetricKind {
            Counter(u16, bool),
            Gauge(u16, bool),
            Histogram(u16),
            Distribution(u16),
            Set(u8),
        }

        #[derive(Clone, Debug)]
        struct SimMetricSpec {
            name_idx: usize,
            tag_a: u8,
            tag_b: u8,
            kind: SimMetricKind,
        }

        #[derive(Clone, Debug)]
        enum SimEvent {
            Ingest {
                to_otlp: bool,
                dt: u64,
                metrics: Vec<SimMetricSpec>,
            },
            Flush {
                dt: u64,
            },
            ToggleMrf {
                enabled: bool,
                allow_all: bool,
            },
            ToggleHostTags {
                active: bool,
            },
        }

        const NAMES: &[&str] = &["hits", "latency", "drop_me", "datadog.agent.up", "special"];

        fn build_metric(spec: &SimMetricSpec) -> Metric {
            let name = NAMES[spec.name_idx % NAMES.len()];
            let t1 = format!("ephemeral:{}", spec.tag_a % 3);
            let t2 = format!("env:e{}", spec.tag_b % 2);
            let mut tags = saluki_core::data_model::tags::TagSet::default();
            tags.insert_tag(t1.as_str());
            tags.insert_tag(t2.as_str());
            let ctx = Context::from_parts(name.to_string(), tags);

            match spec.kind {
                SimMetricKind::Counter(v, true) => Metric::counter(ctx, (1_700_000_000u64, f64::from(v) + 1.0)),
                SimMetricKind::Counter(v, false) => Metric::counter(ctx, f64::from(v) + 1.0),
                SimMetricKind::Gauge(v, true) => Metric::gauge(ctx, (1_700_000_000u64, f64::from(v))),
                SimMetricKind::Gauge(v, false) => Metric::gauge(ctx, f64::from(v)),
                SimMetricKind::Histogram(v) => Metric::histogram(ctx, f64::from(v) + 1.0),
                SimMetricKind::Distribution(v) => Metric::distribution(ctx, f64::from(v) + 1.0),
                SimMetricKind::Set(s) => Metric::set(ctx, format!("v{}", s % 4)),
            }
        }

        fn metric_spec_strategy() -> impl Strategy<Value = SimMetricSpec> {
            let kind = prop_oneof![
                (0u16..50, any::<bool>()).prop_map(|(v, ts)| SimMetricKind::Counter(v, ts)),
                (0u16..50, any::<bool>()).prop_map(|(v, ts)| SimMetricKind::Gauge(v, ts)),
                (0u16..50).prop_map(SimMetricKind::Histogram),
                (0u16..50).prop_map(SimMetricKind::Distribution),
                (0u8..4).prop_map(SimMetricKind::Set),
            ];
            (0usize..NAMES.len(), 0u8..3, 0u8..2, kind).prop_map(|(name_idx, tag_a, tag_b, kind)| SimMetricSpec {
                name_idx,
                tag_a,
                tag_b,
                kind,
            })
        }

        fn sim_event_strategy() -> impl Strategy<Value = SimEvent> {
            prop_oneof![
                (
                    any::<bool>(),
                    0u64..8,
                    prop::collection::vec(metric_spec_strategy(), 1..6)
                )
                    .prop_map(|(to_otlp, dt, metrics)| SimEvent::Ingest { to_otlp, dt, metrics }),
                (1u64..16).prop_map(|dt| SimEvent::Flush { dt }),
                (any::<bool>(), any::<bool>())
                    .prop_map(|(enabled, allow_all)| SimEvent::ToggleMrf { enabled, allow_all }),
                any::<bool>().prop_map(|active| SimEvent::ToggleHostTags { active }),
            ]
        }

        fn canonical_key(m: &Metric) -> (String, Vec<String>, &'static str, String) {
            let mut tags: Vec<String> = m.context().tags().into_iter().map(str::to_owned).collect();
            tags.sort();
            let (kind, value_repr) = match m.values() {
                MetricValues::Counter(_) => ("counter", format!("{:?}", m.values())),
                MetricValues::Rate(_, _) => ("rate", format!("{:?}", m.values())),
                MetricValues::Gauge(_) => ("gauge", format!("{:?}", m.values())),
                MetricValues::Set(points) => {
                    let counts: Vec<_> = points.into_iter().collect();
                    ("set", format!("{counts:?}"))
                }
                MetricValues::Histogram(_) => ("histogram", format!("{:?}", m.values())),
                MetricValues::Distribution(_) => ("distribution", format!("{:?}", m.values())),
            };
            (m.context().name().to_string(), tags, kind, value_repr)
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(64))]

            /// Deterministic simulation: across randomized native pipeline configurations, mixed DogStatsD/OTLP
            /// streams, timestamped & non-timestamped metrics, binding toggles, and flush schedules, the optimized
            /// compiled `FusedMetricEngine` must produce the exact same metrics on every output target as the
            /// raw `ReferenceInterpreter`.
            #[test]
            fn property_test_fused_engine_matches_reference_interpreter_across_random_timelines(
                no_agg in any::<bool>(),
                use_prefix in any::<bool>(),
                use_filter in any::<bool>(),
                use_tag_filter in any::<bool>(),
                window_secs in prop_oneof![Just(5u64), Just(10u64), Just(15u64)],
                counter_expiry in prop_oneof![Just(0u64), Just(20u64)],
                mrf_enabled in any::<bool>(),
                events in prop::collection::vec(sim_event_strategy(), 1..25),
            ) {
                let prefix = if use_prefix { "svc".to_string() } else { String::new() };
                let blocked_name = if use_prefix { "svc.drop_me" } else { "drop_me" };
                let hits_name = if use_prefix { "svc.hits" } else { "hits" };

                let spec = TestPlanSpec {
                    include_passthrough: true,
                    metric_prefix: prefix,
                    metric_prefix_blocklist: vec!["datadog.".to_string()],
                    metric_filter: if use_filter {
                        MetricNameFilter {
                            values: vec![blocked_name.to_string()],
                            match_prefix: false,
                            prefix_rules: vec![],
                        }
                    } else {
                        MetricNameFilter::default()
                    },
                    split_timestamps: no_agg,
                    tag_filter_entries: if use_tag_filter {
                        vec![MetricTagFilterEntry {
                            metric_name: hits_name.to_string(),
                            action: FilterAction::Exclude,
                            tags: vec!["ephemeral".to_string()],
                        }]
                    } else {
                        vec![]
                    },
                    tag_value_allowlists: if use_tag_filter {
                        vec![MetricTagValueAllowlistEntry {
                            metric_prefix: hits_name.to_string(),
                            tag_name: "env".to_string(),
                            values: vec!["e0".to_string()],
                            on_miss: TagValueMismatchAction::Replace,
                            replacement: "other".to_string(),
                        }]
                    } else {
                        vec![]
                    },
                    window_secs,
                    counter_expiry_secs: counter_expiry,
                    host_tags_enabled: true,
                    routing_allowlist: Some(("routing_0".to_string(), vec![hits_name.to_string()])),
                    include_mirror_branch: true,
                    mirror_enabled: mrf_enabled,
                };

                let validated = validate_plan(&build_test_plan(&spec)).unwrap();
                let mut bindings = RuntimeBindings::default()
                    .with_host_tags(HOST_TAGS_BINDING, SharedTagSet::from_iter([Tag::from("host:sim")]));

                let mut interp = ReferenceInterpreter::new(&validated, bindings.clone()).unwrap();
                let mut engine = FusedMetricEngine::compile(&validated, bindings.clone()).unwrap();
                let target_names = engine.target_names().to_vec();

                let mut now = 1_700_000_000u64;

                let assert_step_eq =
                    |ts: u64, expected: BTreeMap<String, Vec<Metric>>, actual: BTreeMap<String, Vec<Metric>>| {
                        let mut all_targets: std::collections::BTreeSet<String> = expected.keys().cloned().collect();
                        all_targets.extend(actual.keys().cloned());
                        for target in all_targets {
                            let mut exp: Vec<_> =
                                expected.get(&target).into_iter().flatten().map(canonical_key).collect();
                            let mut act: Vec<_> =
                                actual.get(&target).into_iter().flatten().map(canonical_key).collect();
                            exp.sort();
                            act.sort();
                            prop_assert_eq!(act, exp, "mismatch on target `{}` at t={}", target, ts);
                        }
                        Ok(())
                    };

                for event in events {
                    match event {
                        SimEvent::Ingest { to_otlp, dt, metrics } => {
                            now += dt;
                            let stream = if to_otlp { STREAM_PASSTHROUGH } else { STREAM_INGRESS };
                            let batch: Vec<Metric> = metrics.iter().map(build_metric).collect();

                            let expected = interp.ingest(stream, now, batch.clone()).unwrap();
                            let mut actual: BTreeMap<String, Vec<Metric>> = BTreeMap::new();
                            let s_idx = engine.stream_index(stream).unwrap();
                            engine.ingest(s_idx, now, batch, |t_idx, m| {
                                actual.entry(target_names[t_idx].clone()).or_default().push(m);
                            });
                            assert_step_eq(now, expected, actual)?;
                        }
                        SimEvent::Flush { dt } => {
                            now += dt;
                            let expected = interp.flush(now, false);
                            let mut actual: BTreeMap<String, Vec<Metric>> = BTreeMap::new();
                            engine.flush(now, false, |t_idx, m| {
                                actual.entry(target_names[t_idx].clone()).or_default().push(m);
                            });
                            assert_step_eq(now, expected, actual)?;
                        }
                        SimEvent::ToggleMrf { enabled, allow_all } => {
                            let policy = MetricMirroring {
                                enabled,
                                allowlist: if allow_all { vec![] } else { vec![hits_name.to_string()] },
                            };
                            bindings.mirroring_signals.insert(MIRROR_SIGNAL_BINDING.to_string(), policy);
                            interp.set_bindings(bindings.clone());
                            engine.set_bindings(bindings.clone());
                        }
                        SimEvent::ToggleHostTags { active } => {
                            if active {
                                bindings.host_tags.insert(
                                    HOST_TAGS_BINDING.to_string(),
                                    SharedTagSet::from_iter([Tag::from("host:sim")]),
                                );
                            } else {
                                bindings.host_tags.remove(HOST_TAGS_BINDING);
                            }
                            interp.set_bindings(bindings.clone());
                            engine.set_bindings(bindings.clone());
                        }
                    }
                }

                // Final shutdown flush must match identically on every target.
                let expected = interp.flush(now + 1, true);
                let mut actual: BTreeMap<String, Vec<Metric>> = BTreeMap::new();
                engine.flush(now + 1, true, |t_idx, m| {
                    actual.entry(target_names[t_idx].clone()).or_default().push(m);
                });
                assert_step_eq(now + 1, expected, actual)?;
            }
        }
    }

    mod filterlist_invariant_sim {
        use proptest::prelude::*;
        use saluki_transform_kernels::{
            filterlist::{compile_metric_filter, MetricNameFilter, MetricPrefixRule},
            histogram::HistogramConfiguration,
        };

        use super::*;
        use crate::ir::{SPLIT_TIMESTAMPED_PORT, SPLIT_UNTIMESTAMPED_PORT};

        const VOCAB: &[&str] = &[
            "a", "b", "a.b", "a-b", "a b", "1a.b", "a.b.avg", "d.a", "d.a.b", "ns.a", "ns.a.b",
        ];
        const PREFIX_VOCAB: &[&str] = &["a.", "a.b.", "a_b.", "d.", "ns."];

        #[derive(Clone, Debug)]
        enum Kind {
            Counter(bool),
            Gauge(bool),
            Histogram,
            Distribution,
            Set,
        }

        #[derive(Clone, Debug)]
        struct InputMetric {
            name: &'static str,
            kind: Kind,
        }

        fn input_metric_strategy() -> impl Strategy<Value = InputMetric> {
            (
                prop::sample::select(VOCAB),
                prop_oneof![
                    any::<bool>().prop_map(Kind::Counter),
                    any::<bool>().prop_map(Kind::Gauge),
                    Just(Kind::Histogram),
                    Just(Kind::Distribution),
                    Just(Kind::Set),
                ],
            )
                .prop_map(|(name, kind)| InputMetric { name, kind })
        }

        fn prefix_rule_strategy() -> impl Strategy<Value = MetricPrefixRule> {
            (
                prop::sample::select(PREFIX_VOCAB),
                prop::collection::vec(prop::sample::select(PREFIX_VOCAB), 0..2),
                prop::collection::vec(prop::sample::select(VOCAB), 0..2),
            )
                .prop_map(|(prefix, except_prefix, except_exact)| MetricPrefixRule {
                    prefix: prefix.to_string(),
                    except_prefix: except_prefix.into_iter().map(str::to_string).collect(),
                    except_exact: except_exact.into_iter().map(str::to_string).collect(),
                })
        }

        fn filter_strategy() -> impl Strategy<Value = MetricNameFilter> {
            (
                prop::collection::vec(prop::sample::select(VOCAB), 0..3),
                any::<bool>(),
                prop::collection::vec(prefix_rule_strategy(), 0..2),
            )
                .prop_map(|(values, match_prefix, prefix_rules)| MetricNameFilter {
                    values: values.into_iter().map(str::to_string).collect(),
                    match_prefix,
                    prefix_rules,
                })
        }

        fn materialize(spec: &InputMetric) -> Metric {
            let ctx = Context::from_parts(spec.name.to_string(), saluki_core::data_model::tags::TagSet::default());
            match spec.kind {
                Kind::Counter(true) => Metric::counter(ctx, (1_700_000_000u64, 1.0)),
                Kind::Counter(false) => Metric::counter(ctx, 1.0),
                Kind::Gauge(true) => Metric::gauge(ctx, (1_700_000_000u64, 1.0)),
                Kind::Gauge(false) => Metric::gauge(ctx, 1.0),
                Kind::Histogram => Metric::histogram(ctx, 1.0),
                Kind::Distribution => Metric::distribution(ctx, 1.0),
                Kind::Set => Metric::set(ctx, "v"),
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(1024))]

            /// Invariant: no metric emitted by a DogStatsD pipeline may match the compiled metric filterlist.
            #[test]
            fn invariant_no_blocked_metric_is_ever_emitted(
                metric_prefix in prop_oneof![Just(""), Just("ns.")],
                filter in filter_strategy(),
                copy_to_dist in any::<bool>(),
                copy_prefix in prop_oneof![Just(""), Just("d.")],
                no_agg in any::<bool>(),
                inputs in prop::collection::vec(input_metric_strategy(), 1..8),
            ) {
                let agg_stats = vec!["avg".to_string()];
                let pcts: Vec<String> = vec![];
                let hist = HistogramConfiguration::new(&agg_stats, &pcts, copy_to_dist, copy_prefix.to_string());

                let mut b = MetricPlan::builder()
                    .node("src", Op::Source { stream: STREAM_INGRESS.to_string() })
                    .node(
                        "prefix_filter",
                        Op::PrefixFilter {
                            metric_prefix: metric_prefix.to_string(),
                            metric_prefix_blocklist: vec![],
                            filter: filter.clone(),
                        },
                    )
                    .node(
                        "agg",
                        Op::Aggregate {
                            window_duration_secs: NonZeroU64::new(10).unwrap(),
                            context_limit: 1000,
                            counter_expiry_secs: 0,
                            flush_open_windows: true,
                            histogram: hist,
                        },
                    )
                    .node(
                        "post_filter",
                        Op::HistogramSuffixFilter {
                            filter: filter.clone(),
                            histogram_aggregates: agg_stats,
                            histogram_percentiles: pcts,
                            histogram_copy_to_distribution: copy_to_dist,
                        },
                    )
                    .node("out", Op::Emit { target: "primary".to_string() })
                    .edge("src", "prefix_filter");

                if no_agg {
                    b = b
                        .node("split", Op::TimestampSplit)
                        .node("rejoin", Op::Merge)
                        .edge("prefix_filter", "split")
                        .edge_port("split", SPLIT_UNTIMESTAMPED_PORT, "agg")
                        .edge("agg", "rejoin")
                        .edge_port("split", SPLIT_TIMESTAMPED_PORT, "rejoin")
                        .edge("rejoin", "post_filter");
                } else {
                    b = b.edge("prefix_filter", "agg").edge("agg", "post_filter");
                }
                let plan = b.edge("post_filter", "out").build();

                let validated = validate_plan(&plan).unwrap();
                let mut engine = FusedMetricEngine::compile(&validated, RuntimeBindings::default()).unwrap();
                let s_idx = engine.stream_index(STREAM_INGRESS).unwrap();

                let (oracle_blocklist, _) = compile_metric_filter(&filter);

                let batch: Vec<Metric> = inputs.iter().map(materialize).collect();
                let mut emitted = Vec::new();
                engine.ingest(s_idx, 1_700_000_005, batch, |_, m| emitted.push(m));
                engine.flush(1_700_000_020, true, |_, m| emitted.push(m));

                for m in &emitted {
                    prop_assert!(
                        !oracle_blocklist.contains(m.context().name()),
                        "leaked blocked metric `{}` ({:?})!",
                        m.context().name(),
                        m.values()
                    );
                }
            }

            /// Invariant: `optimize_plan` preserves exact semantics of `ReferenceInterpreter` across randomized
            /// branching/merging/filtering plans and live binding updates.
            #[test]
            fn invariant_optimize_plan_preserves_semantics(
                drop_branch_a in any::<bool>(),
                drop_branch_b in any::<bool>(),
                mirror_enabled in any::<bool>(),
                mirror_has_binding in any::<bool>(),
                mirror_allow_empty in any::<bool>(),
                toggle_mrf in any::<bool>(),
                noop_prefix in any::<bool>(),
                noop_tag in any::<bool>(),
                inputs in prop::collection::vec(input_metric_strategy(), 1..8),
            ) {
                use crate::optimize::optimize_plan;

                let b = MetricPlan::builder()
                    .node("src", Op::Source { stream: STREAM_INGRESS.to_string() })
                    .node(
                        "pf",
                        Op::PrefixFilter {
                            metric_prefix: if noop_prefix { String::new() } else { "p.".to_string() },
                            metric_prefix_blocklist: vec![],
                            filter: MetricNameFilter::default(),
                        },
                    )
                    .node(
                        "tf",
                        Op::TagFilter {
                            entries: if noop_tag { vec![] } else { vec![] },
                            value_allowlists: vec![],
                        },
                    )
                    .node("tee", Op::Tee)
                    .node(
                        "rf_a",
                        Op::RouteFilter {
                            kind: RouteFilterKind::Allowlist {
                                names: if drop_branch_a { vec![] } else { vec!["a".to_string(), "p.a".to_string()] },
                                prefixes: vec![],
                            },
                        },
                    )
                    .node(
                        "rf_b",
                        Op::RouteFilter {
                            kind: RouteFilterKind::SeriesAllowlist {
                                enabled: !drop_branch_b,
                                metrics: if drop_branch_b { vec![] } else { vec!["a".to_string(), "p.a".to_string()] },
                            },
                        },
                    )
                    .node(
                        "rf_m",
                        Op::RouteFilter {
                            kind: RouteFilterKind::Mirroring {
                                enabled: mirror_enabled,
                                policy: MetricMirroring {
                                    enabled: mirror_enabled,
                                    allowlist: if mirror_allow_empty { vec![] } else { vec!["a".to_string()] },
                                },
                                signal_binding: mirror_has_binding.then(|| MIRROR_SIGNAL_BINDING.to_string()),
                            },
                        },
                    )
                    .node("out_a", Op::Emit { target: "a".to_string() })
                    .node("out_b", Op::Emit { target: "b".to_string() })
                    .node("out_m", Op::Emit { target: "m".to_string() })
                    .edge("src", "pf")
                    .edge("pf", "tf")
                    .edge("tf", "tee")
                    .edge("tee", "rf_a")
                    .edge("rf_a", "out_a")
                    .edge("tee", "rf_b")
                    .edge("rf_b", "out_b")
                    .edge("tee", "rf_m")
                    .edge("rf_m", "out_m");

                let validated = validate_plan(&b.build()).unwrap();
                let (optimized, _) = optimize_plan(&validated);

                let mut bindings = RuntimeBindings::default();
                let mut raw_interp = ReferenceInterpreter::new(&validated, bindings.clone()).unwrap();
                let mut opt_engine = FusedMetricEngine::compile(&optimized, bindings.clone()).unwrap();
                let opt_targets = opt_engine.target_names().to_vec();
                let s_idx = opt_engine.stream_index(STREAM_INGRESS).unwrap();

                if toggle_mrf {
                    bindings.mirroring_signals.insert(
                        MIRROR_SIGNAL_BINDING.to_string(),
                        MetricMirroring {
                            enabled: !mirror_enabled,
                            allowlist: vec![],
                        },
                    );
                    raw_interp.set_bindings(bindings.clone());
                    opt_engine.set_bindings(bindings);
                }

                let batch: Vec<Metric> = inputs.iter().map(materialize).collect();
                let raw_out = raw_interp.ingest(STREAM_INGRESS, 1_700_000_005, batch.clone()).unwrap();
                let mut opt_out: BTreeMap<String, Vec<Metric>> = BTreeMap::new();
                opt_engine.ingest(s_idx, 1_700_000_005, batch, |t_idx, m| {
                    opt_out.entry(opt_targets[t_idx].clone()).or_default().push(m);
                });

                for target in ["a", "b", "m"] {
                    let raw_m = raw_out.get(target).cloned().unwrap_or_default();
                    let opt_m = opt_out.get(target).cloned().unwrap_or_default();
                    prop_assert_eq!(opt_m, raw_m, "optimizer mismatch on target `{}`", target);
                }
            }
        }
    }
}
