//! Compiled single-region fused execution engine for [`MetricPlan`][crate::MetricPlan].
//!
//! Compiles a validated (and optimized) plan into a flat, index-addressed topological schedule with zero intermediate
//! channels and push-based pipelined execution around stateful [`AggregateCore`] pipeline breakers. Supports 0, 1, or
//! N stateful [`AggregateCore`] operators natively anywhere in the DAG while preserving exact per-operator telemetry.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use saluki_core::data_model::event::metric::{context::Context, Metric, MetricValues};
use saluki_error::GenericError;
use saluki_transform_kernels::{
    aggregate::{AggregateContextSnapshotEntry, AggregateContextStats, AggregateCore, FlushCursor},
    filterlist::{PostAggregateFilterKernel, PrefixFilterKernel},
    host_tags::HostTagsKernel,
    mapper::MapperKernel,
    routing_filter::MetricAllowlistKernel,
    tag_filter::{is_tag_filter_eligible, FilterMetricTagsOutcome, TagFilterKernel},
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

const CONTEXT_CACHE_SETS: usize = 2048;
const CONTEXT_CACHE_WAYS: usize = 4;
const CACHE_SAMPLE_WINDOW: u32 = 8192;
const CACHE_MIN_HITS_PER_WINDOW: u32 = 512;
const CACHE_BYPASS_COUNT: u32 = 32_768;
const CACHE_STATE_EMPTY: u8 = 0;
const CACHE_STATE_DROP: u8 = 1;
const CACHE_STATE_UNCHANGED: u8 = 2;
const CACHE_STATE_REWRITTEN: u8 = 3;
const CACHE_STATE_MASK: u8 = 0b11;

/// Structure-of-Arrays 4-way cache set: all 4 keys and tags sit in the first 44 bytes (one 64-byte cache line) so
/// probes never touch `rewritten` handles on a miss, while `aux` carries either the dropping op index (for `Drop`
/// entries) or the tag-filter removal count (for `Rewritten`/`Unchanged` entries) to preserve exact per-operator
/// telemetry on cache hits.
#[repr(align(64))]
#[derive(Default)]
struct CacheSet {
    keys: [u64; CONTEXT_CACHE_WAYS],
    /// Low 2 bits: `CACHE_STATE_*`; bits 2..4: `kind_bits`.
    tags: [u8; CONTEXT_CACHE_WAYS],
    next_evict: u8,
    /// For `CACHE_STATE_DROP`: index of the dropping op in `FusedContextChain::ops`.
    /// Otherwise: total tags removed by `TagFilter` steps in the chain (saturating `u16`).
    aux: [u16; CONTEXT_CACHE_WAYS],
    rewritten: [Option<Context>; CONTEXT_CACHE_WAYS],
}

enum CacheHit<'a> {
    Drop { drop_op_idx: u16 },
    Unchanged { tags_removed: u16 },
    Rewritten { ctx: &'a Context, tags_removed: u16 },
}

/// Strictly bounded, 4-way set-associative SoA cache memoizing pure `Context` transformations, with adaptive
/// hit-rate bypass under high-cardinality churn and exact hit/miss/eviction counters.
#[derive(Default)]
struct ContextTransformCache {
    sets: Option<Box<[CacheSet]>>,
    probes: u32,
    window_hits: u32,
    bypass_remaining: u32,
    consecutive_bypasses: u8,
    total_evictions: u64,
}

impl ContextTransformCache {
    #[inline]
    fn should_bypass(&mut self) -> bool {
        if self.bypass_remaining > 0 {
            self.bypass_remaining -= 1;
            return true;
        }
        false
    }

    #[inline]
    fn lookup(&mut self, key_hash: u64, kind_bits: u8) -> Option<CacheHit<'_>> {
        self.probes += 1;
        let sets = self.sets.as_deref()?;
        let set = &sets[(key_hash as usize) & (CONTEXT_CACHE_SETS - 1)];
        let shifted_kind = kind_bits << 2;
        for way in 0..CONTEXT_CACHE_WAYS {
            let tag = set.tags[way];
            let state = tag & CACHE_STATE_MASK;
            if state != CACHE_STATE_EMPTY && set.keys[way] == key_hash && (tag & !CACHE_STATE_MASK) == shifted_kind {
                let aux = set.aux[way];
                self.window_hits += 1;
                if self.probes >= CACHE_SAMPLE_WINDOW {
                    self.evaluate_window();
                }
                let set = &self.sets.as_deref().unwrap()[(key_hash as usize) & (CONTEXT_CACHE_SETS - 1)];
                return Some(match state {
                    CACHE_STATE_DROP => CacheHit::Drop { drop_op_idx: aux },
                    CACHE_STATE_UNCHANGED => CacheHit::Unchanged { tags_removed: aux },
                    _ => CacheHit::Rewritten {
                        ctx: set.rewritten[way].as_ref().expect("rewritten cache slot holds context"),
                        tags_removed: aux,
                    },
                });
            }
        }
        None
    }

    #[inline]
    fn insert(&mut self, key_hash: u64, kind_bits: u8, state: u8, aux: u16, rewritten: Option<Context>) {
        if self.probes >= CACHE_SAMPLE_WINDOW {
            self.evaluate_window();
            if self.bypass_remaining > 0 {
                return;
            }
        }

        let sets = self.sets.get_or_insert_with(|| {
            (0..CONTEXT_CACHE_SETS)
                .map(|_| CacheSet::default())
                .collect::<Vec<_>>()
                .into_boxed_slice()
        });
        let set = &mut sets[(key_hash as usize) & (CONTEXT_CACHE_SETS - 1)];
        let tag = (kind_bits << 2) | (state & CACHE_STATE_MASK);

        let way = if (set.tags[0] & CACHE_STATE_MASK) == CACHE_STATE_EMPTY {
            0
        } else if (set.tags[1] & CACHE_STATE_MASK) == CACHE_STATE_EMPTY {
            1
        } else if (set.tags[2] & CACHE_STATE_MASK) == CACHE_STATE_EMPTY {
            2
        } else if (set.tags[3] & CACHE_STATE_MASK) == CACHE_STATE_EMPTY {
            3
        } else {
            self.total_evictions += 1;
            let idx = (set.next_evict as usize) & (CONTEXT_CACHE_WAYS - 1);
            set.next_evict = set.next_evict.wrapping_add(1);
            idx
        };

        set.keys[way] = key_hash;
        set.tags[way] = tag;
        set.aux[way] = aux;
        set.rewritten[way] = rewritten;
    }

    #[cold]
    fn evaluate_window(&mut self) {
        if self.window_hits < CACHE_MIN_HITS_PER_WINDOW {
            self.consecutive_bypasses = self.consecutive_bypasses.saturating_add(1);
            let shift = (self.consecutive_bypasses - 1).min(4) as u32;
            self.bypass_remaining = CACHE_BYPASS_COUNT << shift;
            if self.consecutive_bypasses >= 2 {
                if let Some(sets) = self.sets.take() {
                    let occupied: u64 = sets
                        .iter()
                        .map(|s| {
                            s.tags
                                .iter()
                                .filter(|&&t| (t & CACHE_STATE_MASK) != CACHE_STATE_EMPTY)
                                .count() as u64
                        })
                        .sum();
                    self.total_evictions += occupied;
                }
            }
        } else {
            self.consecutive_bypasses = 0;
        }
        self.probes = 0;
        self.window_hits = 0;
    }

    fn take_evictions(&mut self) -> u64 {
        std::mem::take(&mut self.total_evictions)
    }

    fn clear(&mut self) {
        self.probes = 0;
        self.window_hits = 0;
        self.bypass_remaining = 0;
        self.consecutive_bypasses = 0;
        if let Some(sets) = self.sets.as_deref_mut() {
            for set in sets.iter_mut() {
                set.tags = [CACHE_STATE_EMPTY; CONTEXT_CACHE_WAYS];
                set.aux = [0; CONTEXT_CACHE_WAYS];
                set.rewritten = [None, None, None, None];
                set.next_evict = 0;
            }
        }
    }
}

enum ContextChainOp {
    Map(MapperKernel),
    PrefixFilter {
        kernel: PrefixFilterKernel,
        dropped_points: u64,
    },
    TagFilter {
        kernel: TagFilterKernel,
        tags_filtered: u64,
        cache_hits: u64,
        cache_misses: u64,
    },
}

struct ContextChainEntry {
    node_id: NodeId,
    op: ContextChainOp,
}

enum TeeAction {
    Emit(TargetIdx),
    Step(StepIdx),
    Drop,
}

struct TeeBranch {
    filter: Option<(RouteFilterKind, MetricAllowlistKernel)>,
    action: TeeAction,
}

impl TeeBranch {
    #[inline]
    fn drops_all(&self) -> bool {
        matches!(self.action, TeeAction::Drop) || self.filter.as_ref().is_some_and(|(_, k)| k.drops_all())
    }

    #[inline]
    fn matches(&self, metric: &Metric) -> bool {
        match &self.filter {
            Some((_, kernel)) => kernel.should_forward(metric),
            None => true,
        }
    }
}

struct FusedPostFilter {
    node_id: NodeId,
    kernel: PostAggregateFilterKernel,
    absorbed: bool,
    filtered_metrics: u64,
}

struct FusedHistogramHostTags {
    binding: String,
    kernel: HostTagsKernel,
    after_ht_next: Option<StepIdx>,
}

struct EnrichHostTagsState {
    binding: String,
    kernel: HostTagsKernel,
    cache: ContextTransformCache,
}

#[derive(Default)]
struct AggregateTelemetry {
    events_received: u64,
    events_dropped: u64,
    flushes: u64,
    flushed_series: u64,
    flushed_sketches: u64,
    last_flush_series: Option<u64>,
    last_flush_sketches: Option<u64>,
    last_flush_duration_ns: Option<u64>,
    context_stats: Option<AggregateContextStats>,
}

enum CompiledOp {
    Source {
        next: Option<StepIdx>,
    },
    /// Fused linear chain of pure `Context`-transforming / filtering operators (`Map`, `PrefixFilter`, `TagFilter`)
    /// backed by a bounded 4-way set-associative memoization cache with exact per-node telemetry attribution.
    FusedContextChain {
        ops: Vec<ContextChainEntry>,
        reads_histogram: bool,
        reads_tag_eligible: bool,
        single_tag_filter: bool,
        /// Index of the sole `TagFilter` entry in `ops`, if the chain contains at most one (used to attribute cached
        /// `tags_removed` counts on cache hits; chains with multiple `TagFilter`s fall back cleanly to the first or
        /// disable caching if >1 `TagFilter` exists).
        tag_filter_op_idx: Option<usize>,
        cache: Box<ContextTransformCache>,
        next: Option<StepIdx>,
    },
    TimestampSplit {
        agg_next: Option<StepIdx>,
        passthrough_next: Option<StepIdx>,
        passthrough_metrics: u64,
        passthrough_flushes: u64,
        batch_had_passthrough: bool,
    },
    Aggregate {
        core: Box<AggregateCore<()>>,
        flush_open_windows: bool,
        rebucket_timestamped: bool,
        /// When `true`, another `Aggregate` is reachable downstream so flushed metrics are sorted canonically
        /// before forwarding (matching `ReferenceInterpreter` for non-commutative gauge merges without adding
        /// sorting overhead to single-aggregate pipelines).
        sort_flushed_output: bool,
        /// Optional downstream `HistogramSuffixFilter` pushed into histogram expansion (with exact drop attribution).
        post_filter: Option<Box<FusedPostFilter>>,
        /// Optional downstream `EnrichHostTags` fused directly into histogram expansion.
        histogram_host_tags: Option<Box<FusedHistogramHostTags>>,
        telemetry: Box<AggregateTelemetry>,
        next: Option<StepIdx>,
    },
    HistogramSuffixFilter {
        kernel: Box<PostAggregateFilterKernel>,
        next: Option<StepIdx>,
        filtered_metrics: u64,
    },
    EnrichHostTags {
        state: Box<EnrichHostTagsState>,
        next: Option<StepIdx>,
    },
    RouteFilter {
        kind: Box<RouteFilterKind>,
        kernel: Box<MetricAllowlistKernel>,
        next: Option<StepIdx>,
    },
    Merge {
        next: Option<StepIdx>,
    },
    Tee {
        branches: Vec<TeeBranch>,
        active_branches: Vec<usize>,
    },
    Emit {
        target_idx: TargetIdx,
    },
    Drop,
}

/// Opaque cursor driving a bounded, chunked flush pass over a [`FusedMetricEngine`].
///
/// Created by [`FusedMetricEngine::begin_flush`]. Repeatedly call [`FusedMetricEngine::flush_chunk`] or
/// [`FusedMetricEngine::flush_chunk_named`] until it returns `false` (or cancel early with
/// [`FusedMetricEngine::abort_flush`]).
pub struct EngineFlushCursor {
    current_time_secs: u64,
    shutdown: bool,
    force_open: bool,
    stateful_pos: usize,
    active_cursor: Option<FlushCursor>,
    agg_started: Option<Instant>,
    agg_series: u64,
    agg_sketches: u64,
    sorted_next_step: Option<StepIdx>,
}

/// A compiled single-region fused metric execution engine.
///
/// All synchronous and stateful metric operators execute inside one flat push-based schedule with zero intermediate
/// task hops or per-step inbox materialization.
pub struct FusedMetricEngine {
    steps: Vec<CompiledOp>,
    step_ids: Vec<NodeId>,
    stream_to_step: BTreeMap<String, StepIdx>,
    target_names: Vec<String>,
    stateful_steps: Vec<StepIdx>,
    timestamp_split_steps: Vec<StepIdx>,
    /// Reusable scratch buffer used only when a stateful step requires canonical sorting before a downstream
    /// `Aggregate`.
    flush_sort_scratch: Vec<Metric>,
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

        // Pre-assign emit target indices in topological order so `Tee` branch fusion can target them directly.
        let mut target_names = Vec::new();
        let mut emit_target_idx: BTreeMap<StepIdx, TargetIdx> = BTreeMap::new();
        for (idx, node_id) in topo.iter().enumerate() {
            if let Op::Emit { target } = &nodes_by_id[node_id].op {
                let target_idx = target_names.len();
                target_names.push(target.clone());
                emit_target_idx.insert(idx, target_idx);
            }
        }

        // Resolve a step index past pass-through `Merge` chains so push dispatch jumps directly to the next real op.
        let resolve_passthrough = |mut target: Option<StepIdx>| -> Option<StepIdx> {
            while let Some(idx) = target {
                if matches!(nodes_by_id[&topo[idx]].op, Op::Merge) {
                    target = outgoing
                        .get(&(idx, DEFAULT_OUT_PORT))
                        .and_then(|targets| targets.first().copied());
                } else {
                    break;
                }
            }
            target
        };

        let mut steps = Vec::with_capacity(topo.len());
        let mut step_ids = Vec::with_capacity(topo.len());
        let mut stream_to_step = BTreeMap::new();
        let mut stateful_steps = Vec::new();
        let mut timestamp_split_steps = Vec::new();
        let mut absorbed = vec![false; topo.len()];

        let is_context_chain_op =
            |op: &Op| matches!(op, Op::Map { .. } | Op::PrefixFilter { .. } | Op::TagFilter { .. });

        let compile_chain_op = |node: &crate::ir::Node| -> Result<(ContextChainEntry, bool, bool), GenericError> {
            match &node.op {
                Op::Map { profiles } => Ok((
                    ContextChainEntry {
                        node_id: node.id.clone(),
                        op: ContextChainOp::Map(MapperKernel::compile(profiles)?),
                    },
                    false,
                    false,
                )),
                Op::PrefixFilter {
                    metric_prefix,
                    metric_prefix_blocklist,
                    filter,
                } => {
                    let (kernel, _) =
                        PrefixFilterKernel::from_filter(metric_prefix.clone(), metric_prefix_blocklist.clone(), filter);
                    let reads_hist = kernel.has_histogram_exceptions();
                    Ok((
                        ContextChainEntry {
                            node_id: node.id.clone(),
                            op: ContextChainOp::PrefixFilter {
                                kernel,
                                dropped_points: 0,
                            },
                        },
                        reads_hist,
                        false,
                    ))
                }
                Op::TagFilter {
                    entries,
                    value_allowlists,
                } => Ok((
                    ContextChainEntry {
                        node_id: node.id.clone(),
                        op: ContextChainOp::TagFilter {
                            // Outer `FusedContextChain` owns the bounded 4-way SoA cache; disable the redundant inner
                            // `FastHashMap` cache on `TagFilterKernel`.
                            kernel: TagFilterKernel::new_without_cache(entries, value_allowlists),
                            tags_filtered: 0,
                            cache_hits: 0,
                            cache_misses: 0,
                        },
                    },
                    false,
                    true,
                )),
                _ => unreachable!("only context chain ops are compiled here"),
            }
        };

        for (idx, node_id) in topo.iter().enumerate() {
            let node = nodes_by_id[node_id];
            let default_next = resolve_passthrough(
                outgoing
                    .get(&(idx, DEFAULT_OUT_PORT))
                    .and_then(|targets| targets.first().copied()),
            );

            let compiled = if absorbed[idx] {
                CompiledOp::Drop
            } else if is_context_chain_op(&node.op) {
                let mut ops = Vec::new();
                let mut reads_histogram = false;
                let mut reads_tag_eligible = false;
                let mut tag_filter_count = 0usize;
                let mut tag_filter_op_idx = None;

                let (first_entry, rh, rt) = compile_chain_op(node)?;
                if rt {
                    tag_filter_op_idx = Some(0);
                    tag_filter_count += 1;
                }
                ops.push(first_entry);
                reads_histogram |= rh;
                reads_tag_eligible |= rt;

                // Absorb subsequent directly-connected `{Map, PrefixFilter, TagFilter}` nodes into one fused chain
                // (stopping before a second `TagFilter` so per-node `tags_filtered` telemetry stays 1-to-1 exact).
                let mut cur = idx;
                loop {
                    let direct_next = outgoing
                        .get(&(cur, DEFAULT_OUT_PORT))
                        .and_then(|targets| targets.first().copied());
                    let Some(next_idx) = direct_next else {
                        break;
                    };
                    let next_node = nodes_by_id[&topo[next_idx]];
                    if !is_context_chain_op(&next_node.op) {
                        break;
                    }
                    if matches!(next_node.op, Op::TagFilter { .. }) && tag_filter_count >= 1 {
                        break;
                    }
                    let (compiled_next, rh, rt) = compile_chain_op(next_node)?;
                    if rt {
                        tag_filter_op_idx = Some(ops.len());
                        tag_filter_count += 1;
                    }
                    ops.push(compiled_next);
                    reads_histogram |= rh;
                    reads_tag_eligible |= rt;
                    absorbed[next_idx] = true;
                    cur = next_idx;
                }

                let chain_next = resolve_passthrough(
                    outgoing
                        .get(&(cur, DEFAULT_OUT_PORT))
                        .and_then(|targets| targets.first().copied()),
                );
                let single_tag_filter = ops.len() == 1 && matches!(ops[0].op, ContextChainOp::TagFilter { .. });
                CompiledOp::FusedContextChain {
                    ops,
                    reads_histogram,
                    reads_tag_eligible,
                    single_tag_filter,
                    tag_filter_op_idx,
                    cache: Box::default(),
                    next: chain_next,
                }
            } else {
                match &node.op {
                    Op::Source { stream } => {
                        stream_to_step.insert(stream.clone(), idx);
                        CompiledOp::Source { next: default_next }
                    }
                    Op::TimestampSplit => {
                        let agg_next = resolve_passthrough(
                            outgoing
                                .get(&(idx, SPLIT_UNTIMESTAMPED_PORT))
                                .and_then(|t| t.first().copied()),
                        );
                        let passthrough_next = resolve_passthrough(
                            outgoing
                                .get(&(idx, SPLIT_TIMESTAMPED_PORT))
                                .and_then(|t| t.first().copied()),
                        );
                        timestamp_split_steps.push(idx);
                        CompiledOp::TimestampSplit {
                            agg_next,
                            passthrough_next,
                            passthrough_metrics: 0,
                            passthrough_flushes: 0,
                            batch_had_passthrough: false,
                        }
                    }
                    Op::Aggregate {
                        window_duration_secs,
                        context_limit,
                        counter_expiry_secs,
                        flush_open_windows,
                        histogram,
                    } => {
                        let expiry = (*counter_expiry_secs > 0).then(|| Duration::from_secs(*counter_expiry_secs));
                        stateful_steps.push(idx);

                        // Push downstream `HistogramSuffixFilter` into histogram expansion so dropped suffixes are
                        // never computed or allocated, while preserving exact per-node drop telemetry.
                        let direct_next = outgoing
                            .get(&(idx, DEFAULT_OUT_PORT))
                            .and_then(|targets| targets.first().copied());
                        let mut post_filter = None;
                        let mut agg_next = default_next;

                        if let Some(pf_idx) = default_next {
                            if let Op::HistogramSuffixFilter {
                                filter,
                                histogram_aggregates,
                                histogram_percentiles,
                            } = &nodes_by_id[&topo[pf_idx]].op
                            {
                                let kernel =
                                    PostAggregateFilterKernel::new(filter, histogram_aggregates, histogram_percentiles);
                                if !kernel.is_noop() {
                                    let is_direct = direct_next == Some(pf_idx);
                                    if is_direct {
                                        absorbed[pf_idx] = true;
                                        agg_next = resolve_passthrough(
                                            outgoing
                                                .get(&(pf_idx, DEFAULT_OUT_PORT))
                                                .and_then(|t| t.first().copied()),
                                        );
                                    }
                                    post_filter = Some(Box::new(FusedPostFilter {
                                        node_id: topo[pf_idx].clone(),
                                        kernel,
                                        absorbed: is_direct,
                                        filtered_metrics: 0,
                                    }));
                                }
                            }
                        }

                        // Fuse an immediately downstream `EnrichHostTags` into histogram expansion so expanded
                        // histogram series compute tag hashes once and allocate a single enriched `Context`.
                        let ht_candidate = match agg_next {
                            Some(n) if matches!(nodes_by_id[&topo[n]].op, Op::EnrichHostTags { .. }) => Some(n),
                            Some(n)
                                if post_filter.is_some()
                                    && matches!(nodes_by_id[&topo[n]].op, Op::HistogramSuffixFilter { .. }) =>
                            {
                                let after_pf = resolve_passthrough(
                                    outgoing.get(&(n, DEFAULT_OUT_PORT)).and_then(|t| t.first().copied()),
                                );
                                after_pf.filter(|&ht_idx| {
                                    matches!(nodes_by_id[&topo[ht_idx]].op, Op::EnrichHostTags { .. })
                                })
                            }
                            _ => None,
                        };
                        let histogram_host_tags = ht_candidate.map(|ht_idx| {
                            let Op::EnrichHostTags { binding } = &nodes_by_id[&topo[ht_idx]].op else {
                                unreachable!()
                            };
                            let after_ht = resolve_passthrough(
                                outgoing
                                    .get(&(ht_idx, DEFAULT_OUT_PORT))
                                    .and_then(|t| t.first().copied()),
                            );
                            let kernel = HostTagsKernel::new(bindings.host_tags.get(binding).cloned());
                            Box::new(FusedHistogramHostTags {
                                binding: binding.clone(),
                                kernel,
                                after_ht_next: after_ht,
                            })
                        });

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
                            post_filter,
                            histogram_host_tags,
                            telemetry: Box::default(),
                            next: agg_next,
                        }
                    }
                    Op::HistogramSuffixFilter {
                        filter,
                        histogram_aggregates,
                        histogram_percentiles,
                    } => CompiledOp::HistogramSuffixFilter {
                        kernel: Box::new(PostAggregateFilterKernel::new(
                            filter,
                            histogram_aggregates,
                            histogram_percentiles,
                        )),
                        next: default_next,
                        filtered_metrics: 0,
                    },
                    Op::EnrichHostTags { binding } => {
                        let host_tags = bindings.host_tags.get(binding).cloned();
                        CompiledOp::EnrichHostTags {
                            state: Box::new(EnrichHostTagsState {
                                binding: binding.clone(),
                                kernel: HostTagsKernel::new(host_tags),
                                cache: ContextTransformCache::default(),
                            }),
                            next: default_next,
                        }
                    }
                    Op::RouteFilter { kind } => {
                        let kernel = compile_route_filter(kind, &bindings);
                        CompiledOp::RouteFilter {
                            kind: Box::new(kind.clone()),
                            kernel: Box::new(kernel),
                            next: default_next,
                        }
                    }
                    Op::Merge => CompiledOp::Merge { next: default_next },
                    Op::Tee => {
                        let raw_targets = outgoing.get(&(idx, DEFAULT_OUT_PORT)).cloned().unwrap_or_default();
                        let mut branches = Vec::with_capacity(raw_targets.len());
                        for target in raw_targets {
                            let (filter, next_step) = match &nodes_by_id[&topo[target]].op {
                                Op::RouteFilter { kind } => {
                                    let kernel = compile_route_filter(kind, &bindings);
                                    let after_filter = resolve_passthrough(
                                        outgoing
                                            .get(&(target, DEFAULT_OUT_PORT))
                                            .and_then(|t| t.first().copied()),
                                    );
                                    (Some((kind.clone(), kernel)), after_filter)
                                }
                                _ => (None, resolve_passthrough(Some(target))),
                            };
                            let action = match next_step {
                                None => TeeAction::Drop,
                                Some(step_idx) => match &nodes_by_id[&topo[step_idx]].op {
                                    Op::Emit { .. } => TeeAction::Emit(emit_target_idx[&step_idx]),
                                    Op::Drop => TeeAction::Drop,
                                    _ => TeeAction::Step(step_idx),
                                },
                            };
                            branches.push(TeeBranch { filter, action });
                        }
                        let active_branches = compute_active_branches(&branches);
                        CompiledOp::Tee {
                            branches,
                            active_branches,
                        }
                    }
                    Op::Emit { .. } => CompiledOp::Emit {
                        target_idx: emit_target_idx[&idx],
                    },
                    Op::Drop => CompiledOp::Drop,
                    Op::Map { .. } | Op::PrefixFilter { .. } | Op::TagFilter { .. } => unreachable!(),
                }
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
                | CompiledOp::FusedContextChain { next, .. }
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
                CompiledOp::Tee { branches, .. } => branches.iter().any(|b| match b.action {
                    TeeAction::Step(n) => reaches_aggregate[n],
                    TeeAction::Emit(_) | TeeAction::Drop => false,
                }),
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

        Ok(Self {
            steps,
            step_ids,
            stream_to_step,
            target_names,
            stateful_steps,
            timestamp_split_steps,
            flush_sort_scratch: Vec::new(),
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
                CompiledOp::Aggregate {
                    histogram_host_tags: Some(ht),
                    ..
                } => {
                    ht.kernel
                        .set_host_tags(self.bindings.host_tags.get(&ht.binding).cloned());
                }
                CompiledOp::EnrichHostTags { state, .. } => {
                    state
                        .kernel
                        .set_host_tags(self.bindings.host_tags.get(&state.binding).cloned());
                    state.cache.clear();
                }
                CompiledOp::RouteFilter { kind, kernel, .. } => {
                    **kernel = compile_route_filter(kind, &self.bindings);
                }
                CompiledOp::Tee {
                    branches,
                    active_branches,
                } => {
                    for branch in branches.iter_mut() {
                        if let Some((kind, kernel)) = &mut branch.filter {
                            *kernel = compile_route_filter(kind, &self.bindings);
                        }
                    }
                    *active_branches = compute_active_branches(branches);
                }
                _ => {}
            }
        }
    }

    fn finish_timestamp_split_batch(&mut self) {
        for &idx in &self.timestamp_split_steps {
            if let CompiledOp::TimestampSplit {
                passthrough_flushes,
                batch_had_passthrough,
                ..
            } = &mut self.steps[idx]
            {
                if std::mem::take(batch_had_passthrough) {
                    *passthrough_flushes += 1;
                }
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
        let entry = match &self.steps[stream_idx] {
            CompiledOp::Source { next } => *next,
            _ => Some(stream_idx),
        };
        let Some(start_idx) = entry else {
            return;
        };

        // Specialized tight hot loop when a stream feeds `Aggregate` directly.
        if let CompiledOp::Aggregate {
            core,
            rebucket_timestamped: false,
            telemetry,
            ..
        } = &mut self.steps[start_idx]
        {
            for metric in metrics {
                telemetry.events_received += 1;
                if !core.insert(timestamp_secs, metric) {
                    telemetry.events_dropped += 1;
                }
            }
            return;
        }

        let steps = &mut self.steps[start_idx..];
        for metric in metrics {
            push_metric(steps, start_idx, start_idx, timestamp_secs, metric, &mut emit);
        }
        if !self.timestamp_split_steps.is_empty() {
            self.finish_timestamp_split_batch();
        }
    }

    /// Executes one batch entering at `stream_idx` at `timestamp_secs`, passing resolved target names to `emit`.
    pub fn ingest_named(
        &mut self, stream_idx: StepIdx, timestamp_secs: u64, metrics: impl IntoIterator<Item = Metric>,
        mut emit: impl FnMut(&str, Metric),
    ) {
        let entry = match &self.steps[stream_idx] {
            CompiledOp::Source { next } => *next,
            _ => Some(stream_idx),
        };
        let Some(start_idx) = entry else {
            return;
        };

        if let CompiledOp::Aggregate {
            core,
            rebucket_timestamped: false,
            telemetry,
            ..
        } = &mut self.steps[start_idx]
        {
            for metric in metrics {
                telemetry.events_received += 1;
                if !core.insert(timestamp_secs, metric) {
                    telemetry.events_dropped += 1;
                }
            }
            return;
        }

        let target_names = &self.target_names;
        let steps = &mut self.steps[start_idx..];
        let mut emit_idx = |target_idx: TargetIdx, metric: Metric| emit(&target_names[target_idx], metric);
        for metric in metrics {
            push_metric(steps, start_idx, start_idx, timestamp_secs, metric, &mut emit_idx);
        }
        if !self.timestamp_split_steps.is_empty() {
            self.finish_timestamp_split_batch();
        }
    }

    /// Executes a mixed batch where each metric is routed dynamically to its source `stream_idx` via `classify`,
    /// passing resolved target names to `emit` without intermediate per-stream buffers.
    pub fn ingest_classified_named(
        &mut self, timestamp_secs: u64, metrics: impl IntoIterator<Item = Metric>,
        mut classify: impl FnMut(&Metric) -> StepIdx, mut emit: impl FnMut(&str, Metric),
    ) {
        let target_names = &self.target_names;
        let steps = &mut self.steps;
        let mut emit_idx = |target_idx: TargetIdx, metric: Metric| emit(&target_names[target_idx], metric);
        for metric in metrics {
            let stream_idx = classify(&metric);
            let entry = match &steps[stream_idx] {
                CompiledOp::Source { next } => *next,
                _ => Some(stream_idx),
            };
            if let Some(start_idx) = entry {
                push_metric(
                    &mut steps[start_idx..],
                    start_idx,
                    start_idx,
                    timestamp_secs,
                    metric,
                    &mut emit_idx,
                );
            }
        }
        if !self.timestamp_split_steps.is_empty() {
            self.finish_timestamp_split_batch();
        }
    }

    /// Begins a bounded, chunked flush pass across all stateful `Aggregate` steps in topological order.
    pub fn begin_flush(&mut self, current_time_secs: u64, shutdown: bool) -> EngineFlushCursor {
        EngineFlushCursor {
            current_time_secs,
            shutdown,
            force_open: false,
            stateful_pos: 0,
            active_cursor: None,
            agg_started: None,
            agg_series: 0,
            agg_sketches: 0,
            sorted_next_step: None,
        }
    }

    /// Advances a chunked flush pass by visiting up to `max_rows` retained aggregate contexts and propagating emitted
    /// metrics through all downstream operators into `emit(target_idx, metric)`.
    ///
    /// Returns `true` when more flush work remains, or `false` once every stateful step has finished flushing.
    pub fn flush_chunk(
        &mut self, cursor: &mut EngineFlushCursor, max_rows: usize, mut emit: impl FnMut(TargetIdx, Metric),
    ) -> bool {
        flush_chunk_inner(
            &mut self.steps,
            &self.stateful_steps,
            &mut self.flush_sort_scratch,
            cursor,
            max_rows,
            &mut emit,
        )
    }

    /// Advances a chunked flush pass, passing resolved target names to `emit`.
    pub fn flush_chunk_named(
        &mut self, cursor: &mut EngineFlushCursor, max_rows: usize, mut emit: impl FnMut(&str, Metric),
    ) -> bool {
        let target_names = &self.target_names;
        let mut emit_idx = |target_idx: TargetIdx, metric: Metric| emit(&target_names[target_idx], metric);
        flush_chunk_inner(
            &mut self.steps,
            &self.stateful_steps,
            &mut self.flush_sort_scratch,
            cursor,
            max_rows,
            &mut emit_idx,
        )
    }

    /// Cancels an in-progress chunked flush pass cleanly so the engine can resume normal ingestion.
    pub fn abort_flush(&mut self, mut cursor: EngineFlushCursor) {
        self.flush_sort_scratch.clear();
        if let Some(agg_cursor) = cursor.active_cursor.take() {
            if let Some(&agg_idx) = self.stateful_steps.get(cursor.stateful_pos) {
                if let CompiledOp::Aggregate { core, .. } = &mut self.steps[agg_idx] {
                    core.abort_flush(agg_cursor);
                }
            }
        }
    }

    /// Flushes every stateful `Aggregate` step in topological order at `current_time_secs`, propagating emitted metrics
    /// through all downstream operators (including any downstream chained `Aggregate`).
    pub fn flush(&mut self, current_time_secs: u64, shutdown: bool, mut emit: impl FnMut(TargetIdx, Metric)) {
        flush_all_inner(
            &mut self.steps,
            &self.stateful_steps,
            &mut self.flush_sort_scratch,
            current_time_secs,
            shutdown,
            false,
            &mut emit,
        );
    }

    /// Flushes every stateful `Aggregate` step in topological order, passing resolved target names to `emit`.
    pub fn flush_named(&mut self, current_time_secs: u64, shutdown: bool, mut emit: impl FnMut(&str, Metric)) {
        let target_names = &self.target_names;
        let mut emit_idx = |target_idx: TargetIdx, metric: Metric| emit(&target_names[target_idx], metric);
        flush_all_inner(
            &mut self.steps,
            &self.stateful_steps,
            &mut self.flush_sort_scratch,
            current_time_secs,
            shutdown,
            false,
            &mut emit_idx,
        );
    }

    /// Unconditionally drains all remaining closed and open buckets across stateful operators, passing resolved target
    /// names to `emit`.
    pub(crate) fn drain_all_named(&mut self, current_time_secs: u64, mut emit: impl FnMut(&str, Metric)) {
        let target_names = &self.target_names;
        let mut emit_idx = |target_idx: TargetIdx, metric: Metric| emit(&target_names[target_idx], metric);
        flush_all_inner(
            &mut self.steps,
            &self.stateful_steps,
            &mut self.flush_sort_scratch,
            current_time_secs,
            true,
            true,
            &mut emit_idx,
        );
    }

    /// Drains accumulated per-operator telemetry deltas since the last call.
    ///
    /// When `include_gauges` is `true`, rule counts and active-context snapshots are included even for operators with
    /// zero counter deltas since the last drain (useful on startup and after live reloads).
    pub fn take_telemetry(&mut self, include_gauges: bool) -> Vec<(NodeId, OperatorTelemetry)> {
        let mut out = Vec::new();
        let mut post_filter_totals: BTreeMap<NodeId, u64> = BTreeMap::new();

        for (idx, step) in self.steps.iter_mut().enumerate() {
            let node_id = &self.step_ids[idx];
            match step {
                CompiledOp::FusedContextChain {
                    ops,
                    tag_filter_op_idx,
                    cache,
                    ..
                } => {
                    let cache_evictions = if tag_filter_op_idx.is_some() {
                        cache.take_evictions()
                    } else {
                        0
                    };
                    for (op_idx, entry) in ops.iter_mut().enumerate() {
                        match &mut entry.op {
                            ContextChainOp::PrefixFilter { kernel, dropped_points } => {
                                let dropped = std::mem::take(dropped_points);
                                if dropped > 0 || include_gauges {
                                    out.push((
                                        entry.node_id.clone(),
                                        OperatorTelemetry::PrefixFilter {
                                            dropped_points: dropped,
                                            rule_count: kernel.matcher().len(),
                                        },
                                    ));
                                }
                            }
                            ContextChainOp::TagFilter {
                                kernel,
                                tags_filtered,
                                cache_hits,
                                cache_misses,
                            } => {
                                let filtered = std::mem::take(tags_filtered);
                                let hits = std::mem::take(cache_hits);
                                let misses = std::mem::take(cache_misses);
                                let evictions = if *tag_filter_op_idx == Some(op_idx) {
                                    cache_evictions
                                } else {
                                    0
                                };
                                if filtered > 0 || hits > 0 || misses > 0 || evictions > 0 || include_gauges {
                                    out.push((
                                        entry.node_id.clone(),
                                        OperatorTelemetry::TagFilter {
                                            tags_filtered: filtered,
                                            cache_hits: hits,
                                            cache_misses: misses,
                                            cache_evictions: evictions,
                                            rule_count: kernel.rule_count(),
                                        },
                                    ));
                                }
                            }
                            ContextChainOp::Map(_) => {}
                        }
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
                CompiledOp::Aggregate {
                    core,
                    post_filter,
                    telemetry,
                    ..
                } => {
                    let received = std::mem::take(&mut telemetry.events_received);
                    let dropped = std::mem::take(&mut telemetry.events_dropped);
                    let flush_count = std::mem::take(&mut telemetry.flushes);
                    let series = std::mem::take(&mut telemetry.flushed_series);
                    let sketches = std::mem::take(&mut telemetry.flushed_sketches);
                    let last_series = telemetry.last_flush_series.take();
                    let last_sketches = telemetry.last_flush_sketches.take();
                    let last_dur = telemetry.last_flush_duration_ns.take();
                    let stats = telemetry
                        .context_stats
                        .take()
                        .or_else(|| include_gauges.then(|| core.context_stats()));
                    if received > 0 || dropped > 0 || flush_count > 0 || stats.is_some() {
                        out.push((
                            node_id.clone(),
                            OperatorTelemetry::Aggregate {
                                events_received: received,
                                events_dropped: dropped,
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
                    if let Some(pf) = post_filter.as_deref_mut() {
                        let filtered = std::mem::take(&mut pf.filtered_metrics);
                        if filtered > 0 {
                            *post_filter_totals.entry(pf.node_id.clone()).or_insert(0) += filtered;
                        }
                    }
                }
                CompiledOp::HistogramSuffixFilter { filtered_metrics, .. } => {
                    let filtered = std::mem::take(filtered_metrics);
                    if filtered > 0 {
                        *post_filter_totals.entry(node_id.clone()).or_insert(0) += filtered;
                    }
                }
                _ => {}
            }
        }

        for (pf_id, filtered_metrics) in post_filter_totals {
            out.push((pf_id, OperatorTelemetry::PostAggregateFilter { filtered_metrics }));
        }

        out
    }
}

fn compute_active_branches(branches: &[TeeBranch]) -> Vec<usize> {
    branches
        .iter()
        .enumerate()
        .filter_map(|(i, b)| (!b.drops_all()).then_some(i))
        .collect()
}

fn record_aggregate_flush_telemetry(
    core: &AggregateCore<()>, telemetry: &mut AggregateTelemetry, started: Instant, batch_series: u64,
    batch_sketches: u64,
) {
    let elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    telemetry.flushes += 1;
    telemetry.flushed_series += batch_series;
    telemetry.flushed_sketches += batch_sketches;
    telemetry.last_flush_series = Some(batch_series);
    telemetry.last_flush_sketches = Some(batch_sketches);
    telemetry.last_flush_duration_ns = Some(elapsed_ns);
    telemetry.context_stats = Some(core.context_stats());
}

fn flush_all_inner(
    steps: &mut [CompiledOp], stateful_steps: &[StepIdx], flush_sort_scratch: &mut Vec<Metric>, current_time_secs: u64,
    shutdown: bool, force_open: bool, emit: &mut impl FnMut(TargetIdx, Metric),
) {
    for &agg_idx in stateful_steps {
        let base = agg_idx + 1;
        let (head, tail) = steps.split_at_mut(base);
        let CompiledOp::Aggregate {
            core,
            flush_open_windows,
            sort_flushed_output,
            post_filter,
            histogram_host_tags,
            telemetry,
            next,
            ..
        } = &mut head[agg_idx]
        else {
            continue;
        };

        if core.is_empty() {
            continue;
        }

        let flush_open = force_open || (shutdown && *flush_open_windows);
        let started = Instant::now();
        let mut batch_series: u64 = 0;
        let mut batch_sketches: u64 = 0;
        let mut record_closed = |values: &MetricValues| {
            if values.is_serie() {
                batch_series += 1;
            } else if values.is_sketch() {
                batch_sketches += 1;
            }
        };

        let (pf_kernel, filter_all, mut pf_dropped) = match post_filter.as_deref() {
            Some(pf) => (Some(&pf.kernel), pf.absorbed, 0u64),
            None => (None, false, 0u64),
        };
        let mut record_filtered = || {
            pf_dropped += 1;
        };

        if let Some(next_idx) = *next {
            if *sort_flushed_output {
                flush_sort_scratch.clear();
                core.flush_into_fused(
                    current_time_secs,
                    flush_open,
                    pf_kernel,
                    filter_all,
                    None,
                    &mut record_closed,
                    &mut record_filtered,
                    |metric, _| {
                        flush_sort_scratch.push(metric);
                    },
                );
                crate::interpreter::sort_metrics_canonically(flush_sort_scratch);
                for metric in flush_sort_scratch.drain(..) {
                    push_metric(tail, base, next_idx, current_time_secs, metric, emit);
                }
            } else {
                let (ht_pair, after_ht_next) = match histogram_host_tags.as_deref() {
                    Some(ht) => (ht.kernel.host_tags_and_hashes(), ht.after_ht_next),
                    None => (None, None),
                };
                core.flush_into_fused(
                    current_time_secs,
                    flush_open,
                    pf_kernel,
                    filter_all,
                    ht_pair,
                    &mut record_closed,
                    &mut record_filtered,
                    |metric, host_applied| {
                        let target_step = if host_applied { after_ht_next } else { Some(next_idx) };
                        if let Some(step_idx) = target_step {
                            push_metric(tail, base, step_idx, current_time_secs, metric, emit);
                        }
                    },
                );
            }
        } else {
            core.flush_into_fused(
                current_time_secs,
                flush_open,
                pf_kernel,
                filter_all,
                None,
                &mut record_closed,
                &mut record_filtered,
                |_, _| {},
            );
        }

        if let Some(pf) = post_filter.as_deref_mut() {
            pf.filtered_metrics += pf_dropped;
        }
        record_aggregate_flush_telemetry(core, telemetry, started, batch_series, batch_sketches);
    }
}

fn flush_chunk_inner(
    steps: &mut [CompiledOp], stateful_steps: &[StepIdx], flush_sort_scratch: &mut Vec<Metric>,
    cursor: &mut EngineFlushCursor, max_rows: usize, emit: &mut impl FnMut(TargetIdx, Metric),
) -> bool {
    let max_rows = max_rows.max(1);

    while cursor.stateful_pos < stateful_steps.len() {
        let agg_idx = stateful_steps[cursor.stateful_pos];
        let base = agg_idx + 1;
        let (head, tail) = steps.split_at_mut(base);

        if let Some(next_idx) = cursor.sorted_next_step {
            let end = max_rows.min(flush_sort_scratch.len());
            for metric in flush_sort_scratch.drain(0..end) {
                push_metric(tail, base, next_idx, cursor.current_time_secs, metric, emit);
            }
            if flush_sort_scratch.is_empty() {
                cursor.sorted_next_step = None;
                cursor.stateful_pos += 1;
                continue;
            }
            return true;
        }

        let CompiledOp::Aggregate {
            core,
            flush_open_windows,
            sort_flushed_output,
            post_filter,
            histogram_host_tags,
            telemetry,
            next,
            ..
        } = &mut head[agg_idx]
        else {
            cursor.stateful_pos += 1;
            continue;
        };

        let flush_open = cursor.force_open || (cursor.shutdown && *flush_open_windows);
        let (pf_kernel, filter_all, mut pf_dropped) = match post_filter.as_deref() {
            Some(pf) => (Some(&pf.kernel), pf.absorbed, 0u64),
            None => (None, false, 0u64),
        };

        if cursor.active_cursor.is_none() {
            if core.is_empty() {
                cursor.stateful_pos += 1;
                continue;
            }

            if *sort_flushed_output {
                let started = Instant::now();
                let mut batch_series: u64 = 0;
                let mut batch_sketches: u64 = 0;
                flush_sort_scratch.clear();
                core.flush_into_fused(
                    cursor.current_time_secs,
                    flush_open,
                    pf_kernel,
                    filter_all,
                    None,
                    |values| {
                        if values.is_serie() {
                            batch_series += 1;
                        } else if values.is_sketch() {
                            batch_sketches += 1;
                        }
                    },
                    || {
                        pf_dropped += 1;
                    },
                    |metric, _| {
                        flush_sort_scratch.push(metric);
                    },
                );
                if let Some(pf) = post_filter.as_deref_mut() {
                    pf.filtered_metrics += pf_dropped;
                }
                record_aggregate_flush_telemetry(core, telemetry, started, batch_series, batch_sketches);

                if flush_sort_scratch.is_empty() || next.is_none() {
                    flush_sort_scratch.clear();
                    cursor.stateful_pos += 1;
                    continue;
                }
                crate::interpreter::sort_metrics_canonically(flush_sort_scratch);
                let next_idx = next.unwrap();
                cursor.sorted_next_step = Some(next_idx);
                let end = max_rows.min(flush_sort_scratch.len());
                for metric in flush_sort_scratch.drain(0..end) {
                    push_metric(tail, base, next_idx, cursor.current_time_secs, metric, emit);
                }
                if flush_sort_scratch.is_empty() {
                    cursor.sorted_next_step = None;
                    cursor.stateful_pos += 1;
                    continue;
                }
                return true;
            }

            cursor.agg_started = Some(Instant::now());
            cursor.agg_series = 0;
            cursor.agg_sketches = 0;
            cursor.active_cursor = Some(core.begin_flush(cursor.current_time_secs, flush_open));
        }

        let agg_cursor = cursor.active_cursor.as_mut().expect("active aggregate flush cursor");
        let (ht_pair, after_ht_next) = match histogram_host_tags.as_deref() {
            Some(ht) => (ht.kernel.host_tags_and_hashes(), ht.after_ht_next),
            None => (None, None),
        };
        let next_step = *next;
        let more = core.flush_chunk_fused(
            agg_cursor,
            max_rows,
            pf_kernel,
            filter_all,
            ht_pair,
            |values| {
                if values.is_serie() {
                    cursor.agg_series += 1;
                } else if values.is_sketch() {
                    cursor.agg_sketches += 1;
                }
            },
            || {
                pf_dropped += 1;
            },
            |metric, host_applied| {
                let target_step = if host_applied { after_ht_next } else { next_step };
                if let Some(step_idx) = target_step {
                    push_metric(tail, base, step_idx, cursor.current_time_secs, metric, emit);
                }
            },
        );
        if let Some(pf) = post_filter.as_deref_mut() {
            pf.filtered_metrics += pf_dropped;
        }

        if !more {
            let done = cursor.active_cursor.take().expect("active cursor");
            core.finish_flush(done);
            let started = cursor.agg_started.take().unwrap_or_else(Instant::now);
            record_aggregate_flush_telemetry(core, telemetry, started, cursor.agg_series, cursor.agg_sketches);
            cursor.stateful_pos += 1;
            return cursor.stateful_pos < stateful_steps.len();
        }

        return true;
    }

    false
}

/// Pushes a single `metric` through the topological slice `steps` (whose index 0 corresponds to global step `base`)
/// starting at global step `idx`.
#[inline]
fn push_metric(
    steps: &mut [CompiledOp], base: StepIdx, mut idx: StepIdx, timestamp_secs: u64, mut metric: Metric,
    emit: &mut impl FnMut(TargetIdx, Metric),
) {
    loop {
        match &mut steps[idx - base] {
            CompiledOp::Source { next } | CompiledOp::Merge { next } => match *next {
                Some(n) => idx = n,
                None => return,
            },
            CompiledOp::FusedContextChain {
                ops,
                reads_histogram,
                reads_tag_eligible,
                single_tag_filter,
                tag_filter_op_idx,
                cache,
                next,
            } => {
                if *single_tag_filter && !is_tag_filter_eligible(&metric) {
                    match *next {
                        Some(n) => idx = n,
                        None => return,
                    }
                    continue;
                }

                if cache.should_bypass() {
                    for entry in ops.iter_mut() {
                        match &mut entry.op {
                            ContextChainOp::Map(kernel) => {
                                kernel.apply(&mut metric);
                            }
                            ContextChainOp::PrefixFilter { kernel, dropped_points } => {
                                if !kernel.apply(&mut metric) {
                                    *dropped_points += 1;
                                    return;
                                }
                            }
                            ContextChainOp::TagFilter {
                                kernel,
                                tags_filtered,
                                cache_misses,
                                ..
                            } => {
                                if is_tag_filter_eligible(&metric) {
                                    *cache_misses += 1;
                                    if let FilterMetricTagsOutcome::Modified { removed_tags } =
                                        kernel.apply(&mut metric)
                                    {
                                        *tags_filtered += removed_tags as u64;
                                    }
                                }
                            }
                        }
                    }
                    match *next {
                        Some(n) => idx = n,
                        None => return,
                    }
                    continue;
                }

                let orig_key = metric.context().key().as_u64();
                let mut kind_bits = 0u8;
                let tag_eligible = *reads_tag_eligible && is_tag_filter_eligible(&metric);
                if *reads_histogram && matches!(metric.values(), MetricValues::Histogram(_)) {
                    kind_bits |= 1;
                }
                if tag_eligible {
                    kind_bits |= 2;
                }

                if let Some(hit) = cache.lookup(orig_key, kind_bits) {
                    match hit {
                        CacheHit::Drop { drop_op_idx } => {
                            if tag_eligible {
                                if let Some(tf_idx) = *tag_filter_op_idx {
                                    if tf_idx < usize::from(drop_op_idx) {
                                        if let ContextChainOp::TagFilter { cache_hits, .. } = &mut ops[tf_idx].op {
                                            *cache_hits += 1;
                                        }
                                    }
                                }
                            }
                            if let Some(ContextChainEntry {
                                op: ContextChainOp::PrefixFilter { dropped_points, .. },
                                ..
                            }) = ops.get_mut(usize::from(drop_op_idx))
                            {
                                *dropped_points += 1;
                            }
                            return;
                        }
                        CacheHit::Unchanged { tags_removed } => {
                            if tag_eligible {
                                if let Some(tf_idx) = *tag_filter_op_idx {
                                    if let ContextChainOp::TagFilter {
                                        tags_filtered,
                                        cache_hits,
                                        ..
                                    } = &mut ops[tf_idx].op
                                    {
                                        *cache_hits += 1;
                                        *tags_filtered += u64::from(tags_removed);
                                    }
                                }
                            }
                        }
                        CacheHit::Rewritten { ctx, tags_removed } => {
                            *metric.context_mut() = ctx.clone();
                            if tag_eligible {
                                if let Some(tf_idx) = *tag_filter_op_idx {
                                    if let ContextChainOp::TagFilter {
                                        tags_filtered,
                                        cache_hits,
                                        ..
                                    } = &mut ops[tf_idx].op
                                    {
                                        *cache_hits += 1;
                                        *tags_filtered += u64::from(tags_removed);
                                    }
                                }
                            }
                        }
                    }
                } else {
                    let mut dropped_by: Option<u16> = None;
                    let mut total_tags_removed: usize = 0;
                    for (op_idx, entry) in ops.iter_mut().enumerate() {
                        match &mut entry.op {
                            ContextChainOp::Map(kernel) => {
                                kernel.apply(&mut metric);
                            }
                            ContextChainOp::PrefixFilter { kernel, dropped_points } => {
                                if !kernel.apply(&mut metric) {
                                    *dropped_points += 1;
                                    dropped_by = Some(op_idx as u16);
                                    break;
                                }
                            }
                            ContextChainOp::TagFilter {
                                kernel,
                                tags_filtered,
                                cache_misses,
                                ..
                            } => {
                                if is_tag_filter_eligible(&metric) {
                                    *cache_misses += 1;
                                    if let FilterMetricTagsOutcome::Modified { removed_tags } =
                                        kernel.apply(&mut metric)
                                    {
                                        *tags_filtered += removed_tags as u64;
                                        total_tags_removed += removed_tags;
                                    }
                                }
                            }
                        }
                    }
                    if let Some(drop_idx) = dropped_by {
                        cache.insert(orig_key, kind_bits, CACHE_STATE_DROP, drop_idx, None);
                        return;
                    }
                    let aux = u16::try_from(total_tags_removed).unwrap_or(u16::MAX);
                    if metric.context().key().as_u64() == orig_key {
                        cache.insert(orig_key, kind_bits, CACHE_STATE_UNCHANGED, aux, None);
                    } else {
                        cache.insert(
                            orig_key,
                            kind_bits,
                            CACHE_STATE_REWRITTEN,
                            aux,
                            Some(metric.context().clone()),
                        );
                    }
                }

                match *next {
                    Some(n) => idx = n,
                    None => return,
                }
            }
            CompiledOp::TimestampSplit {
                agg_next,
                passthrough_next,
                passthrough_metrics,
                batch_had_passthrough,
                ..
            } => {
                let agg_next = *agg_next;
                let passthrough_next = *passthrough_next;
                if !metric.values().any_timestamped() {
                    match agg_next {
                        Some(n) => idx = n,
                        None => return,
                    }
                    continue;
                }
                let outcome = split_for_no_aggregation(metric);
                if outcome.passthrough.is_some() && passthrough_next.is_some() {
                    *passthrough_metrics += 1;
                    *batch_had_passthrough = true;
                }
                match (outcome.aggregate, outcome.passthrough) {
                    (Some(agg_m), None) => match agg_next {
                        Some(n) => {
                            metric = agg_m;
                            idx = n;
                        }
                        None => return,
                    },
                    (None, Some(pt_m)) => match passthrough_next {
                        Some(n) => {
                            metric = pt_m;
                            idx = n;
                        }
                        None => return,
                    },
                    (Some(agg_m), Some(pt_m)) => {
                        if let Some(pt_idx) = passthrough_next {
                            push_metric(steps, base, pt_idx, timestamp_secs, pt_m, emit);
                        }
                        match agg_next {
                            Some(n) => {
                                metric = agg_m;
                                idx = n;
                            }
                            None => return,
                        }
                    }
                    (None, None) => return,
                }
            }
            CompiledOp::Aggregate {
                core,
                rebucket_timestamped,
                telemetry,
                ..
            } => {
                telemetry.events_received += 1;
                if !crate::interpreter::insert_into_aggregate(core, timestamp_secs, *rebucket_timestamped, metric) {
                    telemetry.events_dropped += 1;
                }
                return;
            }
            CompiledOp::HistogramSuffixFilter {
                kernel,
                next,
                filtered_metrics,
            } => {
                if !kernel.should_keep(&metric) {
                    *filtered_metrics += 1;
                    return;
                }
                match *next {
                    Some(n) => idx = n,
                    None => return,
                }
            }
            CompiledOp::EnrichHostTags { state, next } => {
                if state.kernel.is_active() {
                    if state.cache.should_bypass() {
                        state.kernel.apply(&mut metric);
                    } else {
                        let orig_key = metric.context().key().as_u64();
                        if let Some(CacheHit::Rewritten { ctx, .. }) = state.cache.lookup(orig_key, 0) {
                            *metric.context_mut() = ctx.clone();
                        } else {
                            state.kernel.apply(&mut metric);
                            state
                                .cache
                                .insert(orig_key, 0, CACHE_STATE_REWRITTEN, 0, Some(metric.context().clone()));
                        }
                    }
                }
                match *next {
                    Some(n) => idx = n,
                    None => return,
                }
            }
            CompiledOp::RouteFilter { kernel, next, .. } => {
                if !kernel.should_forward(&metric) {
                    return;
                }
                match *next {
                    Some(n) => idx = n,
                    None => return,
                }
            }
            CompiledOp::Tee { .. } => {
                let local = idx - base;
                let (head, tail) = steps.split_at_mut(local + 1);
                let CompiledOp::Tee {
                    branches,
                    active_branches,
                } = &head[local]
                else {
                    unreachable!()
                };

                let tail_base = idx + 1;
                match active_branches.as_slice() {
                    [] => return,
                    [only] => {
                        let branch = &branches[*only];
                        if !branch.matches(&metric) {
                            return;
                        }
                        match branch.action {
                            TeeAction::Emit(target_idx) => emit(target_idx, metric),
                            TeeAction::Step(next_idx) => {
                                push_metric(tail, tail_base, next_idx, timestamp_secs, metric, emit);
                            }
                            TeeAction::Drop => {}
                        }
                        return;
                    }
                    active => {
                        if active.len() <= 64 {
                            let mut mask = 0u64;
                            for (bit, &b_idx) in active.iter().enumerate() {
                                if branches[b_idx].matches(&metric) {
                                    mask |= 1u64 << bit;
                                }
                            }
                            let count = mask.count_ones();
                            if count == 0 {
                                return;
                            }
                            if count == 1 {
                                let bit = mask.trailing_zeros() as usize;
                                match branches[active[bit]].action {
                                    TeeAction::Emit(target_idx) => emit(target_idx, metric),
                                    TeeAction::Step(next_idx) => {
                                        push_metric(tail, tail_base, next_idx, timestamp_secs, metric, emit);
                                    }
                                    TeeAction::Drop => {}
                                }
                                return;
                            }
                            let last_bit = 63 - mask.leading_zeros() as usize;
                            let mut prefix_mask = mask & !(1u64 << last_bit);
                            while prefix_mask != 0 {
                                let bit = prefix_mask.trailing_zeros() as usize;
                                prefix_mask &= prefix_mask - 1;
                                let cloned = metric.clone();
                                match branches[active[bit]].action {
                                    TeeAction::Emit(target_idx) => emit(target_idx, cloned),
                                    TeeAction::Step(next_idx) => {
                                        push_metric(tail, tail_base, next_idx, timestamp_secs, cloned, emit);
                                    }
                                    TeeAction::Drop => {}
                                }
                            }
                            match branches[active[last_bit]].action {
                                TeeAction::Emit(target_idx) => emit(target_idx, metric),
                                TeeAction::Step(next_idx) => {
                                    push_metric(tail, tail_base, next_idx, timestamp_secs, metric, emit);
                                }
                                TeeAction::Drop => {}
                            }
                            return;
                        }

                        let mut matched: Vec<usize> = Vec::new();
                        for &b_idx in active {
                            if branches[b_idx].matches(&metric) {
                                matched.push(b_idx);
                            }
                        }
                        if let Some((&last, rest)) = matched.split_last() {
                            for &b_idx in rest {
                                let cloned = metric.clone();
                                match branches[b_idx].action {
                                    TeeAction::Emit(target_idx) => emit(target_idx, cloned),
                                    TeeAction::Step(next_idx) => {
                                        push_metric(tail, tail_base, next_idx, timestamp_secs, cloned, emit);
                                    }
                                    TeeAction::Drop => {}
                                }
                            }
                            match branches[last].action {
                                TeeAction::Emit(target_idx) => emit(target_idx, metric),
                                TeeAction::Step(next_idx) => {
                                    push_metric(tail, tail_base, next_idx, timestamp_secs, metric, emit);
                                }
                                TeeAction::Drop => {}
                            }
                        }
                        return;
                    }
                }
            }
            CompiledOp::Emit { target_idx } => {
                emit(*target_idx, metric);
                return;
            }
            CompiledOp::Drop => return,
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

    #[test]
    fn chunked_flush_matches_full_flush_and_preserves_telemetry() {
        let spec = TestPlanSpec {
            include_passthrough: true,
            metric_prefix: "svc".to_string(),
            host_tags_enabled: true,
            routing_allowlist: Some(("routing_0".to_string(), vec!["svc.hits".to_string()])),
            ..TestPlanSpec::default()
        };
        let validated = validate_plan(&build_test_plan(&spec)).unwrap();
        let bindings = RuntimeBindings::default()
            .with_host_tags(HOST_TAGS_BINDING, SharedTagSet::from_iter([Tag::from("az:us-east-1a")]));

        let mut interp = ReferenceInterpreter::new(&validated, bindings.clone()).unwrap();
        let mut engine = FusedMetricEngine::compile(&validated, bindings).unwrap();
        let names = engine.target_names().to_vec();
        let s_idx = engine.stream_index(STREAM_INGRESS).unwrap();

        let batch: Vec<Metric> = (0..15)
            .map(|i| {
                let tags = saluki_core::data_model::tags::TagSet::default();
                match i % 3 {
                    0 => Metric::counter(Context::from_parts(format!("hits_{i}"), tags), 2.0),
                    1 => Metric::gauge(Context::from_parts(format!("g_{i}"), tags), 5.0),
                    _ => Metric::histogram(Context::from_parts(format!("h_{i}"), tags), 10.0),
                }
            })
            .collect();

        let mut expected = interp.ingest(STREAM_INGRESS, 12, batch.clone()).unwrap();
        for (target, metrics) in interp.flush(20, false) {
            expected.entry(target).or_default().extend(metrics);
        }

        let mut actual: BTreeMap<String, Vec<Metric>> = BTreeMap::new();
        engine.ingest(s_idx, 12, batch, |t_idx, m| {
            actual.entry(names[t_idx].clone()).or_default().push(m);
        });
        let mut cursor = engine.begin_flush(20, false);
        let mut chunks = 0usize;
        loop {
            chunks += 1;
            let more = engine.flush_chunk(&mut cursor, 2, |t_idx, m| {
                actual.entry(names[t_idx].clone()).or_default().push(m);
            });
            if !more {
                break;
            }
        }
        assert!(chunks >= 7, "expected multiple bounded flush chunks, got {chunks}");

        for list in expected.values_mut().chain(actual.values_mut()) {
            list.sort_by(|a, b| a.context().name().cmp(b.context().name()));
        }
        assert_eq!(actual, expected);

        let telemetry = engine.take_telemetry(false);
        assert!(telemetry.iter().any(|(_, t)| matches!(
            t,
            OperatorTelemetry::Aggregate {
                events_received: 15,
                flushes: 1,
                ..
            }
        )));
    }

    #[test]
    fn context_cache_churn_bypass_and_recovery_matches_interpreter_and_telemetry() {
        use std::collections::HashMap;

        use saluki_transform_kernels::{
            filterlist::MetricPrefixRule,
            mapper::{DogStatsDMapperProfile, DogStatsDMetricMapping},
            tag_filter::{MetricTagValueAllowlistEntry, TagValueMismatchAction},
        };

        let spec = TestPlanSpec {
            mapper_profiles: vec![DogStatsDMapperProfile {
                name: "jobs".into(),
                prefix: "raw.job.".into(),
                mappings: vec![DogStatsDMetricMapping {
                    metric_match: "raw.job.*.hits".into(),
                    match_type: "wildcard".into(),
                    name: "mapped.hits".into(),
                    tags: HashMap::from([("job".into(), "$1".into())]),
                }],
            }],
            metric_prefix: "svc".into(),
            metric_filter: MetricNameFilter {
                values: vec!["svc.drop_me".into()],
                match_prefix: false,
                prefix_rules: vec![MetricPrefixRule {
                    prefix: "svc.hist.".into(),
                    except_exact: vec!["svc.hist.lat.avg".into()],
                    except_prefix: vec![],
                }],
            },
            split_timestamps: false,
            tag_filter_entries: vec![MetricTagFilterEntry {
                metric_name: "svc.mapped.hits".into(),
                action: FilterAction::Exclude,
                tags: vec!["ephemeral".into()],
            }],
            tag_value_allowlists: vec![MetricTagValueAllowlistEntry {
                metric_prefix: "svc.mapped.".into(),
                tag_name: "env".into(),
                values: vec!["prod".into()],
                on_miss: TagValueMismatchAction::Replace,
                replacement: "other".into(),
            }],
            window_secs: 10,
            histogram_copy_to_distribution: true,
            histogram_copy_to_distribution_prefix: "dist.".into(),
            host_tags_enabled: true,
            routing_allowlist: Some(("routing_0".into(), vec!["svc.mapped.hits".into()])),
            ..TestPlanSpec::default()
        };

        // Use a high context limit so none of the 20k churn contexts drop due to limit.
        let mut plan = build_test_plan(&spec);
        for node in &mut plan.nodes {
            if let Op::Aggregate { context_limit, .. } = &mut node.op {
                *context_limit = 100_000;
            }
        }
        let validated = validate_plan(&plan).unwrap();
        let bindings = RuntimeBindings::default()
            .with_host_tags(HOST_TAGS_BINDING, SharedTagSet::from_iter([Tag::from("az:us-east-1a")]));

        let mut interp = ReferenceInterpreter::new(&validated, bindings.clone()).unwrap();
        let mut engine = FusedMetricEngine::compile(&validated, bindings).unwrap();
        let target_names = engine.target_names().to_vec();
        let s_idx = engine.stream_index(STREAM_INGRESS).unwrap();

        // Phase 1: 18,000 unique contexts (> 2 * CACHE_SAMPLE_WINDOW = 16,384) to exercise cold fill -> first bypass ->
        // re-sample -> second bypass & cache eviction.
        let mut batch = Vec::with_capacity(20_000);
        for i in 0..18_000usize {
            let mut tags = saluki_core::data_model::tags::TagSet::default();
            tags.insert_tag(format!("ephemeral:{i}").as_str());
            tags.insert_tag(if i % 2 == 0 { "env:prod" } else { "env:dev" });
            let metric = match i % 10 {
                0 => Metric::counter(Context::from_parts("drop_me", tags), 1.0),
                1 => Metric::histogram(Context::from_parts("hist.lat", tags), (i % 50) as f64 + 1.0),
                _ => Metric::counter(Context::from_parts(format!("raw.job.j{}.hits", i % 64), tags), 1.0),
            };
            batch.push(metric);
        }
        // Phase 2: 2,000 repeated steady-state metrics on a tiny 10-context hot set.
        for i in 0..2_000usize {
            let mut tags = saluki_core::data_model::tags::TagSet::default();
            tags.insert_tag(format!("ephemeral:hot{}", i % 10).as_str());
            tags.insert_tag("env:dev");
            batch.push(Metric::counter(Context::from_parts("raw.job.hot.hits", tags), 2.0));
        }

        let mut expected = interp.ingest(STREAM_INGRESS, 12, batch.clone()).unwrap();
        for (target, metrics) in interp.flush(20, false) {
            expected.entry(target).or_default().extend(metrics);
        }

        let mut actual: BTreeMap<String, Vec<Metric>> = BTreeMap::new();
        engine.ingest(s_idx, 12, batch, |t_idx, m| {
            actual.entry(target_names[t_idx].clone()).or_default().push(m);
        });
        engine.flush(20, false, |t_idx, m| {
            actual.entry(target_names[t_idx].clone()).or_default().push(m);
        });

        let canonicalize = |list: &mut Vec<Metric>| {
            list.sort_by(|a, b| {
                a.context()
                    .name()
                    .cmp(b.context().name())
                    .then_with(|| a.context().key().as_u64().cmp(&b.context().key().as_u64()))
            });
        };
        for target in ["primary", "routing_0"] {
            let mut exp = expected.remove(target).unwrap_or_default();
            let mut act = actual.remove(target).unwrap_or_default();
            canonicalize(&mut exp);
            canonicalize(&mut act);
            assert_eq!(act.len(), exp.len(), "output count mismatch on `{target}`");
            assert_eq!(act, exp, "output mismatch on `{target}`");
        }

        // Exact per-operator telemetry across fused Map -> PrefixFilter -> TagFilter and absorbed HistogramSuffixFilter:
        // - 1,800 dropped by `prefix_filter` (`i % 10 == 0` out of 18,000)
        // - 14,400 Phase-1 `svc.mapped.hits` (7,200 with env:prod -> 1 tag removed; 7,200 with env:dev -> 2 tags
        //   removed) + 2,000 Phase-2 `svc.mapped.hits` (all env:dev -> 2 tags removed) = 25,600 tags filtered!
        // - 1,800 histograms expanded into 5 stats, 4 of which (`max`, `median`, `count`, `95percentile`) are dropped
        //   by absorbed `hist_filter` = 7,200 post-aggregate filtered metrics!
        let telemetry = engine.take_telemetry(false);
        assert!(
            telemetry.iter().any(|(id, t)| {
                id.as_str() == "prefix_filter"
                    && matches!(
                        t,
                        OperatorTelemetry::PrefixFilter {
                            dropped_points: 1_800,
                            ..
                        }
                    )
            }),
            "unexpected prefix_filter telemetry: {telemetry:?}"
        );
        assert!(
            telemetry.iter().any(|(id, t)| {
                id.as_str() == "tag_filter"
                    && matches!(
                        t,
                        OperatorTelemetry::TagFilter {
                            tags_filtered: 25_600,
                            ..
                        }
                    )
            }),
            "unexpected tag_filter telemetry: {telemetry:?}"
        );
        assert!(
            telemetry.iter().any(|(id, t)| {
                id.as_str() == "agg"
                    && matches!(
                        t,
                        OperatorTelemetry::Aggregate {
                            events_received: 18_200,
                            flushes: 1,
                            ..
                        }
                    )
            }),
            "unexpected agg telemetry: {telemetry:?}"
        );
        assert!(
            telemetry.iter().any(|(id, t)| {
                id.as_str() == "hist_filter"
                    && matches!(
                        t,
                        OperatorTelemetry::PostAggregateFilter {
                            filtered_metrics: 7_200
                        }
                    )
            }),
            "unexpected hist_filter telemetry: {telemetry:?}"
        );
    }

    mod proptest_sim {
        use std::{collections::HashMap, num::NonZeroUsize};

        use proptest::prelude::*;
        use saluki_core::data_model::event::metric::{context::ContextResolverBuilder, MetricValues};
        use saluki_transform_kernels::{
            filterlist::MetricPrefixRule,
            mapper::{DogStatsDMapperProfile, DogStatsDMetricMapping},
            tag_filter::{MetricTagValueAllowlistEntry, TagValueMismatchAction},
        };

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
            has_host: bool,
            has_origin: bool,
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

        const NAMES: &[&str] = &[
            "hits",
            "hist.lat",
            "drop_me",
            "datadog.agent.up",
            "raw.job.alpha.dur",
            "raw.job.beta.dur",
            "123",
            "1app.req",
        ];

        fn build_metric(
            spec: &SimMetricSpec, resolver: &mut saluki_core::data_model::event::metric::context::ContextResolver,
        ) -> Metric {
            let name = NAMES[spec.name_idx % NAMES.len()];
            let t1 = format!("ephemeral:{}", spec.tag_a % 3);
            let t2 = format!("env:e{}", spec.tag_b % 2);
            let mut tags = saluki_core::data_model::tags::TagSet::default();
            tags.insert_tag(t1.as_str());
            tags.insert_tag(t2.as_str());
            let mut origin = saluki_core::data_model::tags::TagSet::default();
            if spec.has_origin {
                origin.insert_tag("origin:pod-sim");
            }
            let host = spec.has_host.then_some("sim-host-01");
            let ctx = resolver
                .resolve_with_optional_host_and_origin_tags(name, host, tags, origin)
                .expect("resolver builds context");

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
            (0usize..NAMES.len(), 0u8..3, 0u8..2, any::<bool>(), any::<bool>(), kind).prop_map(
                |(name_idx, tag_a, tag_b, has_host, has_origin, kind)| SimMetricSpec {
                    name_idx,
                    tag_a,
                    tag_b,
                    has_host,
                    has_origin,
                    kind,
                },
            )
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

        fn canonical_key(m: &Metric) -> (String, Option<String>, Vec<String>, Vec<String>, &'static str, String) {
            let mut tags: Vec<String> = m.context().tags().into_iter().map(str::to_owned).collect();
            tags.sort();
            let mut origin: Vec<String> = m
                .context()
                .origin_tags()
                .into_iter()
                .map(|t| t.as_str().to_owned())
                .collect();
            origin.sort();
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
            (
                m.context().name().to_string(),
                m.context().host().map(str::to_owned),
                tags,
                origin,
                kind,
                value_repr,
            )
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(128))]

            /// Deterministic simulation: across randomized native pipeline configurations (including wildcard mappers,
            /// histogram descendant exceptions, `copy_to_distribution`, `Domain`-backed `ContextResolver` contexts with
            /// host and origin tags, unstorable metric names, mixed DogStatsD/OTLP streams, timestamped & non-
            /// timestamped metrics, binding toggles, and full/chunked flush schedules), the optimized compiled
            /// `FusedMetricEngine` must produce the exact same metrics on every output target as `ReferenceInterpreter`.
            #[test]
            fn property_test_fused_engine_matches_reference_interpreter_across_random_timelines(
                no_agg in any::<bool>(),
                use_mapper in any::<bool>(),
                use_prefix in any::<bool>(),
                use_filter in any::<bool>(),
                use_hist_exceptions in any::<bool>(),
                use_tag_filter in any::<bool>(),
                copy_to_dist in any::<bool>(),
                use_chunked_flush in any::<bool>(),
                window_secs in prop_oneof![Just(5u64), Just(10u64), Just(15u64)],
                counter_expiry in prop_oneof![Just(0u64), Just(20u64)],
                mrf_enabled in any::<bool>(),
                events in prop::collection::vec(sim_event_strategy(), 1..25),
            ) {
                let prefix = if use_prefix { "svc".to_string() } else { String::new() };
                let blocked_name = if use_prefix { "svc.drop_me" } else { "drop_me" };
                let hits_name = if use_prefix { "svc.hits" } else { "hits" };
                let hist_prefix = if use_prefix { "svc.hist." } else { "hist." };
                let hist_keep = if use_prefix { "svc.hist.lat.avg" } else { "hist.lat.avg" };

                let mapper_profiles = if use_mapper {
                    vec![DogStatsDMapperProfile {
                        name: "jobs".to_string(),
                        prefix: "raw.job.".to_string(),
                        mappings: vec![DogStatsDMetricMapping {
                            metric_match: "raw.job.*.dur".to_string(),
                            match_type: "wildcard".to_string(),
                            name: "hits".to_string(),
                            tags: HashMap::from([("job".to_string(), "$1".to_string())]),
                        }],
                    }]
                } else {
                    vec![]
                };

                let prefix_rules = if use_hist_exceptions {
                    vec![MetricPrefixRule {
                        prefix: hist_prefix.to_string(),
                        except_exact: vec![hist_keep.to_string()],
                        except_prefix: vec![],
                    }]
                } else {
                    vec![]
                };

                let spec = TestPlanSpec {
                    include_passthrough: true,
                    mapper_profiles,
                    metric_prefix: prefix,
                    metric_prefix_blocklist: vec!["datadog.".to_string()],
                    metric_filter: MetricNameFilter {
                        values: if use_filter { vec![blocked_name.to_string()] } else { vec![] },
                        match_prefix: false,
                        prefix_rules,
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
                    histogram_copy_to_distribution: copy_to_dist,
                    histogram_copy_to_distribution_prefix: if copy_to_dist { "dist.".to_string() } else { String::new() },
                    host_tags_enabled: true,
                    routing_allowlist: Some(("routing_0".to_string(), vec![hits_name.to_string()])),
                    include_mirror_branch: true,
                    mirror_enabled: mrf_enabled,
                    ..TestPlanSpec::default()
                };

                let validated = validate_plan(&build_test_plan(&spec)).unwrap();
                let mut bindings = RuntimeBindings::default()
                    .with_host_tags(HOST_TAGS_BINDING, SharedTagSet::from_iter([Tag::from("host:sim")]));

                let mut resolver = ContextResolverBuilder::for_tests()
                    .with_interner_capacity_bytes(NonZeroUsize::new(256 * 1024).unwrap())
                    .build();

                let mut interp = ReferenceInterpreter::new(&validated, bindings.clone()).unwrap();
                let mut engine = FusedMetricEngine::compile(&validated, bindings.clone()).unwrap();
                let target_names = engine.target_names().to_vec();

                let mut now = 1_700_000_000u64;

                let run_engine_flush = |engine: &mut FusedMetricEngine, ts: u64, shutdown: bool| {
                    let mut actual: BTreeMap<String, Vec<Metric>> = BTreeMap::new();
                    if use_chunked_flush {
                        let mut cursor = engine.begin_flush(ts, shutdown);
                        loop {
                            let more = engine.flush_chunk(&mut cursor, 2, |t_idx, m| {
                                actual.entry(target_names[t_idx].clone()).or_default().push(m);
                            });
                            if !more {
                                break;
                            }
                        }
                    } else {
                        engine.flush(ts, shutdown, |t_idx, m| {
                            actual.entry(target_names[t_idx].clone()).or_default().push(m);
                        });
                    }
                    actual
                };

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
                            let batch: Vec<Metric> = metrics.iter().map(|s| build_metric(s, &mut resolver)).collect();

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
                            let actual = run_engine_flush(&mut engine, now, false);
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
                let actual = run_engine_flush(&mut engine, now + 1, true);
                assert_step_eq(now + 1, expected, actual)?;
            }
        }
    }
}
