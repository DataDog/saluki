//! Compiled single-region fused execution engine for [`MetricPlan`][crate::MetricPlan].
//!
//! Compiles a validated (and optimized) plan into a flat, index-addressed topological schedule with zero intermediate
//! channels and reusable per-step scratch buffers. Supports 0, 1, or N stateful [`AggregateCore`] operators natively
//! anywhere in the DAG.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use saluki_core::data_model::event::metric::{Metric, MetricValues};
use saluki_error::GenericError;
use saluki_transform_kernels::{
    aggregate::{AggregateContextSnapshotEntry, AggregateContextStats, AggregateCore},
    filterlist::{PostAggregateFilterKernel, PrefixFilterKernel},
    host_tags::HostTagsKernel,
    mapper::MapperKernel,
    routing_filter::MetricAllowlistKernel,
    tag_filter::{FilterMetricTagsOutcome, TagFilterKernel},
    timestamp_split::split_for_no_aggregation,
};

use crate::{
    interpreter::RuntimeBindings,
    ir::{NodeId, Op, RouteFilterKind, DEFAULT_OUT_PORT, SPLIT_TIMESTAMPED_PORT, SPLIT_UNTIMESTAMPED_PORT},
    optimize::{optimize_plan, OptimizationReport},
    telemetry::OperatorTelemetry,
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
        dropped_points: u64,
    },
    TimestampSplit {
        agg_next: Option<StepIdx>,
        passthrough_next: Option<StepIdx>,
        passthrough_metrics: u64,
        passthrough_flushes: u64,
    },
    TagFilter {
        kernel: TagFilterKernel,
        next: Option<StepIdx>,
        tags_filtered: u64,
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
        events_received: u64,
        flushes: u64,
        flushed_series: u64,
        flushed_sketches: u64,
        last_flush_series: Option<u64>,
        last_flush_sketches: Option<u64>,
        last_flush_duration_ns: Option<u64>,
        context_stats: Option<AggregateContextStats>,
    },
    HistogramSuffixFilter {
        kernel: PostAggregateFilterKernel,
        next: Option<StepIdx>,
        filtered_metrics: u64,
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
    scratch: Vec<Metric>,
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
                        dropped_points: 0,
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
                        passthrough_metrics: 0,
                        passthrough_flushes: 0,
                    }
                }
                Op::TagFilter {
                    entries,
                    value_allowlists,
                } => CompiledOp::TagFilter {
                    kernel: TagFilterKernel::new(entries, value_allowlists),
                    next: default_next,
                    tags_filtered: 0,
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
                        events_received: 0,
                        flushes: 0,
                        flushed_series: 0,
                        flushed_sketches: 0,
                        last_flush_series: None,
                        last_flush_sketches: None,
                        last_flush_duration_ns: None,
                        context_stats: None,
                    }
                }
                Op::HistogramSuffixFilter {
                    filter,
                    histogram_aggregates,
                    histogram_percentiles,
                } => CompiledOp::HistogramSuffixFilter {
                    kernel: PostAggregateFilterKernel::new(filter, histogram_aggregates, histogram_percentiles),
                    next: default_next,
                    filtered_metrics: 0,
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
                    ..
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
            scratch: Vec::new(),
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

    /// Returns the bucket widths (in seconds) of all stateful aggregate operators, keyed by node ID.
    pub fn stateful_window_widths(&self) -> BTreeMap<NodeId, u64> {
        let mut widths = BTreeMap::new();
        for &idx in &self.stateful_steps {
            if let CompiledOp::Aggregate { core, .. } = &self.steps[idx] {
                widths.insert(self.step_ids[idx].clone(), core.bucket_width_secs().get());
            }
        }
        widths
    }

    /// Extracts live [`AggregateCore`] state for every stateful node in `node_ids`, replacing them with empty cores.
    ///
    /// Used by generation switching to transfer unchanged stateful operators atomically across generations with zero
    /// data loss.
    pub fn take_stateful_cores(
        &mut self, node_ids: &std::collections::BTreeSet<NodeId>,
    ) -> BTreeMap<NodeId, AggregateCore<()>> {
        let mut taken = BTreeMap::new();
        for &idx in &self.stateful_steps {
            let id = &self.step_ids[idx];
            if !node_ids.contains(id) {
                continue;
            }
            if let CompiledOp::Aggregate { core, .. } = &mut self.steps[idx] {
                let replacement = AggregateCore::new(
                    core.bucket_width_secs(),
                    core.context_limit(),
                    None,
                    core.hist_config().clone(),
                );
                let live = std::mem::replace(core.as_mut(), replacement);
                taken.insert(id.clone(), live);
            }
        }
        taken
    }

    /// Restores transferred [`AggregateCore`] state into matching stateful nodes by node ID.
    pub fn restore_stateful_cores(&mut self, mut cores: BTreeMap<NodeId, AggregateCore<()>>) -> usize {
        let mut restored = 0;
        for &idx in &self.stateful_steps {
            let id = &self.step_ids[idx];
            if let Some(live) = cores.remove(id) {
                if let CompiledOp::Aggregate { core, .. } = &mut self.steps[idx] {
                    **core = live;
                    restored += 1;
                }
            }
        }
        restored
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
        run_steps_from(
            &mut self.steps,
            &mut self.inboxes,
            &mut self.scratch,
            stream_idx,
            timestamp_secs,
            &mut emit,
        );
    }

    /// Executes one batch entering at `stream_idx` at `timestamp_secs`, passing resolved target names to `emit`.
    pub fn ingest_named(
        &mut self, stream_idx: StepIdx, timestamp_secs: u64, metrics: impl IntoIterator<Item = Metric>,
        mut emit: impl FnMut(&str, Metric),
    ) {
        self.inboxes[stream_idx].extend(metrics);
        let target_names = &self.target_names;
        run_steps_from(
            &mut self.steps,
            &mut self.inboxes,
            &mut self.scratch,
            stream_idx,
            timestamp_secs,
            &mut |target_idx, metric| emit(&target_names[target_idx], metric),
        );
    }

    /// Flushes every stateful `Aggregate` step in topological order at `current_time_secs`, propagating emitted metrics
    /// through all downstream operators (including any downstream chained `Aggregate`).
    pub fn flush(&mut self, current_time_secs: u64, shutdown: bool, mut emit: impl FnMut(TargetIdx, Metric)) {
        flush_steps(
            &mut self.steps,
            &mut self.inboxes,
            &mut self.scratch,
            current_time_secs,
            shutdown,
            false,
            &mut emit,
        );
    }

    /// Flushes every stateful `Aggregate` step in topological order, passing resolved target names to `emit`.
    pub fn flush_named(&mut self, current_time_secs: u64, shutdown: bool, mut emit: impl FnMut(&str, Metric)) {
        let target_names = &self.target_names;
        flush_steps(
            &mut self.steps,
            &mut self.inboxes,
            &mut self.scratch,
            current_time_secs,
            shutdown,
            false,
            &mut |target_idx, metric| emit(&target_names[target_idx], metric),
        );
    }

    /// Unconditionally drains all remaining closed and open buckets across stateful operators, passing resolved target
    /// names to `emit`.
    pub(crate) fn drain_all_named(&mut self, current_time_secs: u64, mut emit: impl FnMut(&str, Metric)) {
        let target_names = &self.target_names;
        flush_steps(
            &mut self.steps,
            &mut self.inboxes,
            &mut self.scratch,
            current_time_secs,
            true,
            true,
            &mut |target_idx, metric| emit(&target_names[target_idx], metric),
        );
    }

    /// Drains accumulated per-operator telemetry deltas since the last call.
    ///
    /// When `include_gauges` is `true`, rule counts and active-context snapshots are included even for operators with
    /// zero counter deltas since the last drain (useful on startup and after live reloads).
    pub fn take_telemetry(&mut self, include_gauges: bool) -> Vec<(NodeId, OperatorTelemetry)> {
        let mut out = Vec::new();
        for (idx, step) in self.steps.iter_mut().enumerate() {
            let node_id = &self.step_ids[idx];
            match step {
                CompiledOp::PrefixFilter {
                    kernel, dropped_points, ..
                } => {
                    let dropped = std::mem::take(dropped_points);
                    if dropped > 0 || include_gauges {
                        out.push((
                            node_id.clone(),
                            OperatorTelemetry::PrefixFilter {
                                dropped_points: dropped,
                                rule_count: kernel.matcher().len(),
                            },
                        ));
                    }
                }
                CompiledOp::TimestampSplit {
                    passthrough_metrics,
                    passthrough_flushes,
                    ..
                } => {
                    let metrics = std::mem::take(passthrough_metrics);
                    let flushes = std::mem::take(passthrough_flushes);
                    if metrics > 0 || flushes > 0 {
                        out.push((
                            node_id.clone(),
                            OperatorTelemetry::TimestampSplit {
                                passthrough_metrics: metrics,
                                passthrough_flushes: flushes,
                            },
                        ));
                    }
                }
                CompiledOp::TagFilter {
                    kernel, tags_filtered, ..
                } => {
                    let filtered = std::mem::take(tags_filtered);
                    let cache = kernel.take_cache_stats();
                    if filtered > 0 || cache.hits > 0 || cache.misses > 0 || cache.evictions > 0 || include_gauges {
                        out.push((
                            node_id.clone(),
                            OperatorTelemetry::TagFilter {
                                tags_filtered: filtered,
                                cache_hits: cache.hits,
                                cache_misses: cache.misses,
                                cache_evictions: cache.evictions,
                                rule_count: kernel.rule_count(),
                            },
                        ));
                    }
                }
                CompiledOp::Aggregate {
                    core,
                    events_received,
                    flushes,
                    flushed_series,
                    flushed_sketches,
                    last_flush_series,
                    last_flush_sketches,
                    last_flush_duration_ns,
                    context_stats,
                    ..
                } => {
                    let received = std::mem::take(events_received);
                    let flush_count = std::mem::take(flushes);
                    let series = std::mem::take(flushed_series);
                    let sketches = std::mem::take(flushed_sketches);
                    let last_series = last_flush_series.take();
                    let last_sketches = last_flush_sketches.take();
                    let last_dur = last_flush_duration_ns.take();
                    let stats = context_stats
                        .take()
                        .or_else(|| include_gauges.then(|| core.context_stats()));
                    if received > 0 || flush_count > 0 || stats.is_some() {
                        out.push((
                            node_id.clone(),
                            OperatorTelemetry::Aggregate {
                                events_received: received,
                                flushes: flush_count,
                                flushed_series: series,
                                flushed_sketches: sketches,
                                last_flush_series: last_series,
                                last_flush_sketches: last_sketches,
                                last_flush_duration_ns: last_dur,
                                context_stats: stats,
                            },
                        ));
                    }
                }
                CompiledOp::HistogramSuffixFilter { filtered_metrics, .. } => {
                    let filtered = std::mem::take(filtered_metrics);
                    if filtered > 0 {
                        out.push((
                            node_id.clone(),
                            OperatorTelemetry::PostAggregateFilter {
                                filtered_metrics: filtered,
                            },
                        ));
                    }
                }
                _ => {}
            }
        }
        out
    }
}

const FLUSH_CHUNK_SIZE: usize = 1024;
const MAX_RETAINED_BUFFER_CAP: usize = 256;

#[inline]
fn clear_and_cap(buf: &mut Vec<Metric>) {
    buf.clear();
    if buf.capacity() > MAX_RETAINED_BUFFER_CAP {
        buf.shrink_to(MAX_RETAINED_BUFFER_CAP);
    }
}

#[inline]
fn move_batch(dest: &mut Vec<Metric>, batch: &mut Vec<Metric>) {
    if dest.is_empty() {
        std::mem::swap(dest, batch);
    } else {
        dest.append(batch);
    }
}

fn flush_steps(
    steps: &mut [CompiledOp], inboxes: &mut [Vec<Metric>], scratch: &mut Vec<Metric>, current_time_secs: u64,
    shutdown: bool, force_open: bool, emit: &mut impl FnMut(TargetIdx, Metric),
) {
    for idx in 0..steps.len() {
        if !inboxes[idx].is_empty() {
            scratch.clear();
            std::mem::swap(scratch, &mut inboxes[idx]);
            execute_step(steps, inboxes, 0, idx, current_time_secs, scratch, emit);
            clear_and_cap(scratch);
            if inboxes[idx].capacity() > MAX_RETAINED_BUFFER_CAP {
                inboxes[idx].shrink_to(MAX_RETAINED_BUFFER_CAP);
            }
        }

        let (head, tail) = steps.split_at_mut(idx + 1);
        let (_, tail_inboxes) = inboxes.split_at_mut(idx + 1);
        if let CompiledOp::Aggregate {
            core,
            flush_open_windows,
            sort_flushed_output,
            next,
            flushes,
            flushed_series,
            flushed_sketches,
            last_flush_series,
            last_flush_sketches,
            last_flush_duration_ns,
            context_stats,
            ..
        } = &mut head[idx]
        {
            if !core.is_empty() {
                let flush_open = force_open || (shutdown && *flush_open_windows);
                let started = Instant::now();
                let mut batch_series: u64 = 0;
                let mut batch_sketches: u64 = 0;
                if let Some(next_idx) = *next {
                    let base = idx + 1;
                    let rel_next = next_idx - base;
                    if *sort_flushed_output {
                        let start = tail_inboxes[rel_next].len();
                        core.flush_into(current_time_secs, flush_open, |metric| {
                            if matches!(metric.values(), MetricValues::Distribution(_)) {
                                batch_sketches += 1;
                            } else {
                                batch_series += 1;
                            }
                            tail_inboxes[rel_next].push(metric);
                        });
                        crate::interpreter::sort_metrics_canonically(&mut tail_inboxes[rel_next][start..]);
                        if !tail_inboxes[rel_next].is_empty() {
                            run_steps_from_offset(tail, tail_inboxes, scratch, base, next_idx, current_time_secs, emit);
                        }
                    } else {
                        core.flush_into(current_time_secs, flush_open, |metric| {
                            if matches!(metric.values(), MetricValues::Distribution(_)) {
                                batch_sketches += 1;
                            } else {
                                batch_series += 1;
                            }
                            tail_inboxes[rel_next].push(metric);
                            if tail_inboxes[rel_next].len() >= FLUSH_CHUNK_SIZE {
                                run_steps_from_offset(
                                    tail,
                                    tail_inboxes,
                                    scratch,
                                    base,
                                    next_idx,
                                    current_time_secs,
                                    emit,
                                );
                            }
                        });
                        if !tail_inboxes[rel_next].is_empty() {
                            run_steps_from_offset(tail, tail_inboxes, scratch, base, next_idx, current_time_secs, emit);
                        }
                    }
                } else {
                    core.flush_into(current_time_secs, flush_open, |metric| {
                        if matches!(metric.values(), MetricValues::Distribution(_)) {
                            batch_sketches += 1;
                        } else {
                            batch_series += 1;
                        }
                    });
                }
                let elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                *flushes += 1;
                *flushed_series += batch_series;
                *flushed_sketches += batch_sketches;
                *last_flush_series = Some(batch_series);
                *last_flush_sketches = Some(batch_sketches);
                *last_flush_duration_ns = Some(elapsed_ns);
                *context_stats = Some(core.context_stats());
            }
        }
    }
}

fn run_steps_from(
    steps: &mut [CompiledOp], inboxes: &mut [Vec<Metric>], scratch: &mut Vec<Metric>, start_idx: StepIdx,
    timestamp_secs: u64, emit: &mut impl FnMut(TargetIdx, Metric),
) {
    run_steps_from_offset(steps, inboxes, scratch, 0, start_idx, timestamp_secs, emit);
}

fn run_steps_from_offset(
    steps: &mut [CompiledOp], inboxes: &mut [Vec<Metric>], scratch: &mut Vec<Metric>, base_idx: StepIdx,
    start_idx: StepIdx, timestamp_secs: u64, emit: &mut impl FnMut(TargetIdx, Metric),
) {
    let rel_start = start_idx.saturating_sub(base_idx);
    for rel_idx in rel_start..steps.len() {
        if inboxes[rel_idx].is_empty() {
            continue;
        }
        scratch.clear();
        std::mem::swap(scratch, &mut inboxes[rel_idx]);
        execute_step(steps, inboxes, base_idx, rel_idx, timestamp_secs, scratch, emit);
        clear_and_cap(scratch);
        if inboxes[rel_idx].capacity() > MAX_RETAINED_BUFFER_CAP {
            inboxes[rel_idx].shrink_to(MAX_RETAINED_BUFFER_CAP);
        }
    }
}

fn execute_step(
    steps: &mut [CompiledOp], inboxes: &mut [Vec<Metric>], base_idx: StepIdx, rel_idx: StepIdx, timestamp_secs: u64,
    batch: &mut Vec<Metric>, emit: &mut impl FnMut(TargetIdx, Metric),
) {
    let (through_current, downstream) = steps.split_at_mut(rel_idx + 1);
    let downstream_base = base_idx + rel_idx + 1;
    match &mut through_current[rel_idx] {
        CompiledOp::Source { next } | CompiledOp::Merge { next } => {
            if let Some(next_idx) = *next {
                move_batch(&mut inboxes[next_idx - base_idx], batch);
            }
        }
        CompiledOp::Tee { targets } => {
            // Skip targets whose immediate downstream step is a `DropAll` route filter (for example, an MRF
            // failover branch while mirroring is disabled) so we avoid cloning the batch only to discard it.
            let mut active = targets.iter().copied().filter(|&target| {
                !matches!(
                    downstream.get(target.saturating_sub(downstream_base)),
                    Some(CompiledOp::RouteFilter {
                        kernel: MetricAllowlistKernel::DropAll,
                        ..
                    })
                )
            });
            if let Some(first) = active.next() {
                let mut prev = first;
                for target in active {
                    inboxes[prev - base_idx].extend(batch.iter().cloned());
                    prev = target;
                }
                move_batch(&mut inboxes[prev - base_idx], batch);
            }
        }
        CompiledOp::Map { kernel, next } => {
            for metric in batch.iter_mut() {
                kernel.apply(metric);
            }
            if let Some(next_idx) = *next {
                move_batch(&mut inboxes[next_idx - base_idx], batch);
            }
        }
        CompiledOp::PrefixFilter {
            kernel,
            next,
            dropped_points,
        } => {
            let before = batch.len();
            batch.retain_mut(|metric| kernel.apply(metric));
            *dropped_points += (before - batch.len()) as u64;
            if let Some(next_idx) = *next {
                move_batch(&mut inboxes[next_idx - base_idx], batch);
            }
        }
        CompiledOp::TimestampSplit {
            agg_next,
            passthrough_next,
            passthrough_metrics,
            passthrough_flushes,
        } => {
            if !batch.iter().any(|metric| metric.values().any_timestamped()) {
                if let Some(next_idx) = *agg_next {
                    move_batch(&mut inboxes[next_idx - base_idx], batch);
                }
            } else {
                let mut timestamped = Vec::new();
                for metric in batch.drain(..) {
                    let outcome = split_for_no_aggregation(metric);
                    if let (Some(m), Some(next_idx)) = (outcome.aggregate, *agg_next) {
                        inboxes[next_idx - base_idx].push(m);
                    }
                    if let Some(m) = outcome.passthrough {
                        timestamped.push(m);
                    }
                }
                if let Some(next_idx) = *passthrough_next {
                    let sent_passthrough = timestamped.len() as u64;
                    inboxes[next_idx - base_idx].extend(timestamped);
                    if sent_passthrough > 0 {
                        *passthrough_metrics += sent_passthrough;
                        *passthrough_flushes += 1;
                    }
                }
            }
        }
        CompiledOp::TagFilter {
            kernel,
            next,
            tags_filtered,
        } => {
            for metric in batch.iter_mut() {
                if let FilterMetricTagsOutcome::Modified { removed_tags } = kernel.apply(metric) {
                    *tags_filtered += removed_tags as u64;
                }
            }
            if let Some(next_idx) = *next {
                move_batch(&mut inboxes[next_idx - base_idx], batch);
            }
        }
        CompiledOp::Aggregate {
            core,
            rebucket_timestamped,
            events_received,
            ..
        } => {
            *events_received += batch.len() as u64;
            for metric in batch.drain(..) {
                let _ = crate::interpreter::insert_into_aggregate(core, timestamp_secs, *rebucket_timestamped, metric);
            }
        }
        CompiledOp::HistogramSuffixFilter {
            kernel,
            next,
            filtered_metrics,
        } => {
            let before = batch.len();
            batch.retain(|metric| kernel.should_keep(metric));
            *filtered_metrics += (before - batch.len()) as u64;
            if let Some(next_idx) = *next {
                move_batch(&mut inboxes[next_idx - base_idx], batch);
            }
        }
        CompiledOp::EnrichHostTags { kernel, next, .. } => {
            if kernel.is_active() {
                for metric in batch.iter_mut() {
                    kernel.apply(metric);
                }
            }
            if let Some(next_idx) = *next {
                move_batch(&mut inboxes[next_idx - base_idx], batch);
            }
        }
        CompiledOp::RouteFilter { kernel, next, .. } => {
            batch.retain(|metric| kernel.should_forward(metric));
            if let Some(next_idx) = *next {
                move_batch(&mut inboxes[next_idx - base_idx], batch);
            }
        }
        CompiledOp::Emit { target_idx } => {
            let target_idx = *target_idx;
            for metric in batch.drain(..) {
                emit(target_idx, metric);
            }
        }
        CompiledOp::Drop => {}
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
}
