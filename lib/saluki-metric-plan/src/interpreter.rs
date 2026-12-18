//! Deterministic single-threaded reference interpreter for [`MetricPlan`][crate::MetricPlan].
//!
//! This interpreter defines the exact executable semantics of every operator in the IR by directly invoking the pure
//! kernels in `saluki-transform-kernels`. Compiled execution engines and native pipeline lowering are tested
//! differentially against this interpreter.

use std::{collections::BTreeMap, num::NonZeroU64, time::Duration};

use saluki_core::data_model::{
    event::metric::{Metric, MetricValues},
    tags::SharedTagSet,
};
use saluki_error::{generic_error, GenericError};
use saluki_transform_kernels::{
    aggregate::AggregateCore,
    filterlist::{PostAggregateFilterKernel, PrefixFilterKernel},
    host_tags::HostTagsKernel,
    mapper::MapperKernel,
    routing_filter::{MetricAllowlistKernel, MetricMirroring},
    tag_filter::TagFilterKernel,
    timestamp_split::split_for_no_aggregation,
};

use crate::{
    ir::{NodeId, Op, RouteFilterKind, DEFAULT_OUT_PORT, SPLIT_TIMESTAMPED_PORT, SPLIT_UNTIMESTAMPED_PORT},
    validate::ValidatedPlan,
};

/// Runtime host facts and live operational signals supplied to a running plan.
///
/// Policy settings live as literals inside the IR; only host facts (such as host tags) and dynamic signals (such as
/// mirroring activation) cross this boundary.
#[derive(Clone, Debug, Default)]
pub struct RuntimeBindings {
    /// Named host-tag sets (for example, `"host_tags"`). `None` or missing disables enrichment.
    pub host_tags: BTreeMap<String, SharedTagSet>,

    /// Named mirroring signals overriding a [`RouteFilterKind::Mirroring`] node's literal policy.
    pub mirroring_signals: BTreeMap<String, MetricMirroring>,
}

impl RuntimeBindings {
    /// Inserts or updates a named host-tags binding.
    pub fn with_host_tags(mut self, name: impl Into<String>, tags: SharedTagSet) -> Self {
        self.host_tags.insert(name.into(), tags);
        self
    }

    /// Inserts or updates a named mirroring signal binding.
    pub fn with_mirroring_signal(mut self, name: impl Into<String>, mirroring: MetricMirroring) -> Self {
        self.mirroring_signals.insert(name.into(), mirroring);
        self
    }
}

enum RuntimeNode {
    Source,
    Map(MapperKernel),
    PrefixFilter(PrefixFilterKernel),
    TimestampSplit,
    TagFilter(TagFilterKernel),
    Aggregate {
        core: Box<AggregateCore<()>>,
        flush_open_windows: bool,
        rebucket_timestamped: bool,
    },
    HistogramSuffixFilter(PostAggregateFilterKernel),
    EnrichHostTags {
        binding: String,
    },
    RouteFilter {
        kind: RouteFilterKind,
        static_kernel: MetricAllowlistKernel,
    },
    Merge,
    Tee,
    Emit {
        target: String,
    },
    Drop,
}

/// Deterministic, single-threaded reference interpreter executing a [`ValidatedPlan`].
pub struct ReferenceInterpreter {
    topo_order: Vec<NodeId>,
    nodes: BTreeMap<NodeId, RuntimeNode>,
    /// Outgoing edges indexed by `(from_node, from_port) -> [to_node...]`.
    outgoing: BTreeMap<(NodeId, String), Vec<NodeId>>,
    /// Maps logical source stream names to their `Source` node IDs.
    source_nodes: BTreeMap<String, NodeId>,
    bindings: RuntimeBindings,
    /// Number of metrics dropped due to `context_limit` per aggregate node.
    dropped_by_context_limit: BTreeMap<NodeId, u64>,
}

impl ReferenceInterpreter {
    /// Instantiates a `ReferenceInterpreter` from a validated plan and initial runtime bindings.
    pub fn new(validated: &ValidatedPlan, bindings: RuntimeBindings) -> Result<Self, GenericError> {
        let plan = validated.plan();
        let mut nodes = BTreeMap::new();
        let mut source_nodes = BTreeMap::new();

        for node in &plan.nodes {
            let runtime = match &node.op {
                Op::Source { stream } => {
                    source_nodes.insert(stream.clone(), node.id.clone());
                    RuntimeNode::Source
                }
                Op::Map { profiles } => RuntimeNode::Map(MapperKernel::compile(profiles)?),
                Op::PrefixFilter {
                    metric_prefix,
                    metric_prefix_blocklist,
                    filter,
                } => {
                    let (kernel, _) =
                        PrefixFilterKernel::from_filter(metric_prefix.clone(), metric_prefix_blocklist.clone(), filter);
                    RuntimeNode::PrefixFilter(kernel)
                }
                Op::TimestampSplit => RuntimeNode::TimestampSplit,
                Op::TagFilter {
                    entries,
                    value_allowlists,
                } => RuntimeNode::TagFilter(TagFilterKernel::new(entries, value_allowlists)),
                Op::Aggregate {
                    window_duration_secs,
                    context_limit,
                    counter_expiry_secs,
                    flush_open_windows,
                    histogram,
                } => {
                    let expiry = (*counter_expiry_secs > 0).then(|| Duration::from_secs(*counter_expiry_secs));
                    RuntimeNode::Aggregate {
                        core: Box::new(AggregateCore::new(
                            *window_duration_secs,
                            *context_limit,
                            expiry,
                            histogram.clone(),
                        )),
                        flush_open_windows: *flush_open_windows,
                        rebucket_timestamped: validated.has_upstream_aggregate(&node.id),
                    }
                }
                Op::HistogramSuffixFilter {
                    filter,
                    histogram_aggregates,
                    histogram_percentiles,
                } => RuntimeNode::HistogramSuffixFilter(PostAggregateFilterKernel::new(
                    filter,
                    histogram_aggregates,
                    histogram_percentiles,
                )),
                Op::EnrichHostTags { binding } => RuntimeNode::EnrichHostTags {
                    binding: binding.clone(),
                },
                Op::RouteFilter { kind } => {
                    let static_kernel = compile_route_filter(kind, &bindings);
                    RuntimeNode::RouteFilter {
                        kind: kind.clone(),
                        static_kernel,
                    }
                }
                Op::Merge => RuntimeNode::Merge,
                Op::Tee => RuntimeNode::Tee,
                Op::Emit { target } => RuntimeNode::Emit { target: target.clone() },
                Op::Drop => RuntimeNode::Drop,
            };

            nodes.insert(node.id.clone(), runtime);
        }

        let mut outgoing: BTreeMap<(NodeId, String), Vec<NodeId>> = BTreeMap::new();
        for edge in &plan.edges {
            outgoing
                .entry((edge.from.clone(), edge.from_port.clone()))
                .or_default()
                .push(edge.to.clone());
        }

        Ok(Self {
            topo_order: validated.topo_order().to_vec(),
            nodes,
            outgoing,
            source_nodes,
            bindings,
            dropped_by_context_limit: BTreeMap::new(),
        })
    }

    /// Returns the number of metrics dropped due to `context_limit` at `node`.
    pub fn dropped_by_context_limit(&self, node: &NodeId) -> u64 {
        self.dropped_by_context_limit.get(node).copied().unwrap_or(0)
    }

    /// Returns the total number of metrics dropped due to `context_limit` across all aggregate nodes.
    pub fn total_dropped_by_context_limit(&self) -> u64 {
        self.dropped_by_context_limit.values().sum()
    }

    /// Replaces the runtime bindings and refreshes signal-bound route filters.
    pub fn set_bindings(&mut self, bindings: RuntimeBindings) {
        self.bindings = bindings;
        for node in self.nodes.values_mut() {
            if let RuntimeNode::RouteFilter { kind, static_kernel } = node {
                *static_kernel = compile_route_filter(kind, &self.bindings);
            }
        }
    }

    /// Returns a reference to the current runtime bindings.
    pub fn bindings(&self) -> &RuntimeBindings {
        &self.bindings
    }

    /// Feeds `metrics` into the named `stream` at `timestamp_secs` and returns all metrics emitted immediately by
    /// terminal `Emit` nodes, grouped by target name.
    pub fn ingest(
        &mut self, stream: &str, timestamp_secs: u64, metrics: Vec<Metric>,
    ) -> Result<BTreeMap<String, Vec<Metric>>, GenericError> {
        let Some(source_id) = self.source_nodes.get(stream).cloned() else {
            return Err(generic_error!("unknown source stream `{stream}`"));
        };

        let mut inboxes: BTreeMap<NodeId, Vec<Metric>> = BTreeMap::new();
        inboxes.insert(source_id, metrics);

        let mut emitted: BTreeMap<String, Vec<Metric>> = BTreeMap::new();
        self.propagate_inboxes(timestamp_secs, &mut inboxes, &mut emitted);

        Ok(emitted)
    }

    /// Flushes every stateful `Aggregate` node in topological order at `current_time_secs` and returns all metrics
    /// reaching terminal `Emit` nodes, grouped by target name.
    ///
    /// When `shutdown` is `true`, each `Aggregate` node respects its `flush_open_windows` setting. When `shutdown` is
    /// `false`, only closed buckets are flushed.
    pub fn flush(&mut self, current_time_secs: u64, shutdown: bool) -> BTreeMap<String, Vec<Metric>> {
        let mut inboxes: BTreeMap<NodeId, Vec<Metric>> = BTreeMap::new();
        let mut emitted: BTreeMap<String, Vec<Metric>> = BTreeMap::new();
        let topo = self.topo_order.clone();

        for node_id in &topo {
            // First process any metrics that arrived from upstream nodes (for example, an upstream aggregate).
            if let Some(incoming) = inboxes.remove(node_id) {
                self.execute_node(node_id, current_time_secs, incoming, &mut inboxes, &mut emitted);
            }

            // Then, if this node is an Aggregate, flush its buckets and route them downstream in canonical order.
            let flushed = match self.nodes.get_mut(node_id) {
                Some(RuntimeNode::Aggregate {
                    core,
                    flush_open_windows,
                    ..
                }) => {
                    let mut out = Vec::new();
                    if !core.is_empty() {
                        let flush_open = shutdown && *flush_open_windows;
                        core.flush_into(current_time_secs, flush_open, |metric| out.push(metric));
                        sort_metrics_canonically(&mut out);
                    }
                    out
                }
                _ => Vec::new(),
            };

            if !flushed.is_empty() {
                self.route_out(node_id, DEFAULT_OUT_PORT, flushed, &mut inboxes);
            }
        }

        emitted
    }

    fn propagate_inboxes(
        &mut self, timestamp_secs: u64, inboxes: &mut BTreeMap<NodeId, Vec<Metric>>,
        emitted: &mut BTreeMap<String, Vec<Metric>>,
    ) {
        let topo = self.topo_order.clone();
        for node_id in &topo {
            let Some(incoming) = inboxes.remove(node_id) else {
                continue;
            };
            if incoming.is_empty() {
                continue;
            }
            self.execute_node(node_id, timestamp_secs, incoming, inboxes, emitted);
        }
    }

    fn execute_node(
        &mut self, node_id: &NodeId, timestamp_secs: u64, incoming: Vec<Metric>,
        inboxes: &mut BTreeMap<NodeId, Vec<Metric>>, emitted: &mut BTreeMap<String, Vec<Metric>>,
    ) {
        let Some(node) = self.nodes.get_mut(node_id) else {
            return;
        };

        match node {
            RuntimeNode::Source | RuntimeNode::Merge => {
                self.route_out(node_id, DEFAULT_OUT_PORT, incoming, inboxes);
            }
            RuntimeNode::Tee => {
                if let Some(targets) = self.outgoing.get(&(node_id.clone(), DEFAULT_OUT_PORT.to_string())) {
                    if let Some((last, rest)) = targets.split_last() {
                        for target in rest {
                            inboxes
                                .entry(target.clone())
                                .or_default()
                                .extend(incoming.iter().cloned());
                        }
                        inboxes.entry(last.clone()).or_default().extend(incoming);
                    }
                }
            }
            RuntimeNode::Map(kernel) => {
                let mut out = incoming;
                for metric in &mut out {
                    kernel.apply(metric);
                }
                self.route_out(node_id, DEFAULT_OUT_PORT, out, inboxes);
            }
            RuntimeNode::PrefixFilter(kernel) => {
                let mut out = incoming;
                out.retain_mut(|metric| kernel.apply(metric));
                self.route_out(node_id, DEFAULT_OUT_PORT, out, inboxes);
            }
            RuntimeNode::TimestampSplit => {
                let mut untimestamped = Vec::new();
                let mut timestamped = Vec::new();
                for metric in incoming {
                    let outcome = split_for_no_aggregation(metric);
                    if let Some(m) = outcome.aggregate {
                        untimestamped.push(m);
                    }
                    if let Some(m) = outcome.passthrough {
                        timestamped.push(m);
                    }
                }
                if !untimestamped.is_empty() {
                    self.route_out(node_id, SPLIT_UNTIMESTAMPED_PORT, untimestamped, inboxes);
                }
                if !timestamped.is_empty() {
                    self.route_out(node_id, SPLIT_TIMESTAMPED_PORT, timestamped, inboxes);
                }
            }
            RuntimeNode::TagFilter(kernel) => {
                let mut out = incoming;
                for metric in &mut out {
                    kernel.apply(metric);
                }
                self.route_out(node_id, DEFAULT_OUT_PORT, out, inboxes);
            }
            RuntimeNode::Aggregate {
                core,
                rebucket_timestamped,
                ..
            } => {
                let mut dropped = 0u64;
                for metric in incoming {
                    if !insert_into_aggregate(core, timestamp_secs, *rebucket_timestamped, metric) {
                        dropped += 1;
                    }
                }
                if dropped > 0 {
                    *self.dropped_by_context_limit.entry(node_id.clone()).or_insert(0) += dropped;
                }
            }
            RuntimeNode::HistogramSuffixFilter(kernel) => {
                let mut out = incoming;
                out.retain(|metric| kernel.should_keep(metric));
                self.route_out(node_id, DEFAULT_OUT_PORT, out, inboxes);
            }
            RuntimeNode::EnrichHostTags { binding } => {
                let mut out = incoming;
                if let Some(tags) = self.bindings.host_tags.get(binding) {
                    let kernel = HostTagsKernel::new(Some(tags.clone()));
                    for metric in &mut out {
                        kernel.apply(metric);
                    }
                }
                self.route_out(node_id, DEFAULT_OUT_PORT, out, inboxes);
            }
            RuntimeNode::RouteFilter { static_kernel, .. } => {
                let mut out = incoming;
                out.retain(|metric| static_kernel.should_forward(metric));
                self.route_out(node_id, DEFAULT_OUT_PORT, out, inboxes);
            }
            RuntimeNode::Emit { target } => {
                emitted.entry(target.clone()).or_default().extend(incoming);
            }
            RuntimeNode::Drop => {}
        }
    }

    fn route_out(&self, from: &NodeId, port: &str, metrics: Vec<Metric>, inboxes: &mut BTreeMap<NodeId, Vec<Metric>>) {
        if metrics.is_empty() {
            return;
        }
        if let Some(targets) = self.outgoing.get(&(from.clone(), port.to_string())) {
            if let Some(target) = targets.first() {
                inboxes.entry(target.clone()).or_default().extend(metrics);
            }
        }
    }
}

/// Inserts `metric` into `core`, re-bucketing timestamped upstream aggregate outputs when `rebucket_timestamped` is set.
///
/// When `rebucket_timestamped` is `false` (for example, the first aggregate stage receiving raw ingress), `metric` is
/// passed straight through to `AggregateCore::insert_with` so client-provided timestamps are preserved verbatim.
///
/// When `rebucket_timestamped` is `true` (a downstream aggregate stage in a chained roll-up), each point's own
/// timestamp is used to bucket it into the downstream window, and upstream `Rate` values (which carry raw counts over
/// their upstream interval) are converted back to `Counter` so the downstream aggregate sums them and emits a `Rate`
/// with its own window interval.
pub(crate) fn insert_into_aggregate(
    core: &mut AggregateCore<()>, current_time_secs: u64, rebucket_timestamped: bool, metric: Metric,
) -> bool {
    if !rebucket_timestamped {
        return core.insert(current_time_secs, metric);
    }

    let (context, values, metadata) = metric.into_parts();
    let mut all_inserted = true;

    match values {
        MetricValues::Counter(points) | MetricValues::Rate(points, _) => {
            if let Some((ts, val)) = points.single_point() {
                let insert_ts = ts.map_or(current_time_secs, NonZeroU64::get);
                let point = Metric::from_parts(context, MetricValues::counter(val), metadata);
                return core.insert(insert_ts, point);
            }
            for (ts, val) in points {
                let insert_ts = ts.map_or(current_time_secs, NonZeroU64::get);
                let point = Metric::from_parts(context.clone(), MetricValues::counter(val), metadata.clone());
                all_inserted &= core.insert(insert_ts, point);
            }
        }
        MetricValues::Gauge(points) => {
            if let Some((ts, val)) = points.single_point() {
                let insert_ts = ts.map_or(current_time_secs, NonZeroU64::get);
                let point = Metric::from_parts(context, MetricValues::gauge(val), metadata);
                return core.insert(insert_ts, point);
            }
            for (ts, val) in points {
                let insert_ts = ts.map_or(current_time_secs, NonZeroU64::get);
                let point = Metric::from_parts(context.clone(), MetricValues::gauge(val), metadata.clone());
                all_inserted &= core.insert(insert_ts, point);
            }
        }
        MetricValues::Set(points) => {
            let mut timestamps: Vec<NonZeroU64> = (&points).into_iter().filter_map(|(ts, _)| ts).collect();
            timestamps.sort_unstable();
            timestamps.dedup();
            let mut set_values = MetricValues::Set(points);
            for ts in timestamps {
                if let Some(mut bucket_values) = set_values.split_at_timestamp(ts.get()) {
                    bucket_values.set_timestamp(0);
                    let point = Metric::from_parts(context.clone(), bucket_values, metadata.clone());
                    all_inserted &= core.insert(ts.get(), point);
                }
            }
            if !set_values.is_empty() {
                let point = Metric::from_parts(context, set_values, metadata);
                all_inserted &= core.insert(current_time_secs, point);
            }
        }
        MetricValues::Histogram(points) => {
            if points.len() == 1 {
                let (ts, hist) = points.into_iter().next().expect("points.len() == 1");
                let insert_ts = ts.map_or(current_time_secs, NonZeroU64::get);
                let point = Metric::from_parts(context, MetricValues::histogram(hist), metadata);
                return core.insert(insert_ts, point);
            }
            for (ts, hist) in points {
                let insert_ts = ts.map_or(current_time_secs, NonZeroU64::get);
                let point = Metric::from_parts(context.clone(), MetricValues::histogram(hist), metadata.clone());
                all_inserted &= core.insert(insert_ts, point);
            }
        }
        MetricValues::Distribution(points) => {
            if points.len() == 1 {
                let (ts, sketch) = points.into_iter().next().expect("points.len() == 1");
                let insert_ts = ts.map_or(current_time_secs, NonZeroU64::get);
                let point = Metric::from_parts(context, MetricValues::distribution(sketch), metadata);
                return core.insert(insert_ts, point);
            }
            for (ts, sketch) in points {
                let insert_ts = ts.map_or(current_time_secs, NonZeroU64::get);
                let point = Metric::from_parts(context.clone(), MetricValues::distribution(sketch), metadata.clone());
                all_inserted &= core.insert(insert_ts, point);
            }
        }
    }

    all_inserted
}

fn earliest_timestamp(values: &MetricValues) -> u64 {
    match values {
        MetricValues::Counter(p) | MetricValues::Gauge(p) | MetricValues::Rate(p, _) => p
            .into_iter()
            .filter_map(|(ts, _)| ts)
            .map(NonZeroU64::get)
            .min()
            .unwrap_or(0),
        MetricValues::Set(p) => p
            .into_iter()
            .filter_map(|(ts, _)| ts)
            .map(NonZeroU64::get)
            .min()
            .unwrap_or(0),
        MetricValues::Histogram(p) => p
            .into_iter()
            .filter_map(|(ts, _)| ts)
            .map(NonZeroU64::get)
            .min()
            .unwrap_or(0),
        MetricValues::Distribution(p) => p
            .into_iter()
            .filter_map(|(ts, _)| ts)
            .map(NonZeroU64::get)
            .min()
            .unwrap_or(0),
    }
}

pub(crate) fn sort_metrics_canonically(metrics: &mut [Metric]) {
    if metrics.len() <= 1 {
        return;
    }

    // Build a single flat arena of pre-sorted borrowed `&str` tags once per metric (O(N) tag sorts total instead of
    // O(N log N) during comparisons, with zero per-metric `String` or `format!("{:?}")` allocations).
    let total_tags: usize = metrics
        .iter()
        .map(|m| m.context().tags().len() + m.context().origin_tags().len())
        .sum();
    let mut tag_arena: Vec<&str> = Vec::with_capacity(total_tags);

    struct SortEntry<'a> {
        ts: u64,
        name: &'a str,
        host: Option<&'a str>,
        tags_start: u32,
        tags_end: u32,
        orig_start: u32,
        orig_end: u32,
        orig_idx: usize,
    }

    let mut entries: Vec<SortEntry<'_>> = Vec::with_capacity(metrics.len());
    for (orig_idx, metric) in metrics.iter().enumerate() {
        let ctx = metric.context();
        let tags_start = tag_arena.len();
        tag_arena.extend(ctx.tags());
        let tags_end = tag_arena.len();
        tag_arena[tags_start..tags_end].sort_unstable();

        let orig_start = tag_arena.len();
        if !ctx.origin_tags().is_empty() {
            tag_arena.extend(ctx.origin_tags().into_iter().map(|t| t.as_str()));
            let orig_end = tag_arena.len();
            tag_arena[orig_start..orig_end].sort_unstable();
        }
        let orig_end = tag_arena.len();

        entries.push(SortEntry {
            ts: earliest_timestamp(metric.values()),
            name: ctx.name(),
            host: ctx.host(),
            tags_start: tags_start as u32,
            tags_end: tags_end as u32,
            orig_start: orig_start as u32,
            orig_end: orig_end as u32,
            orig_idx,
        });
    }

    entries.sort_unstable_by(|a, b| {
        a.ts.cmp(&b.ts)
            .then_with(|| a.name.cmp(b.name))
            .then_with(|| a.host.cmp(&b.host))
            .then_with(|| {
                tag_arena[a.tags_start as usize..a.tags_end as usize]
                    .cmp(&tag_arena[b.tags_start as usize..b.tags_end as usize])
            })
            .then_with(|| {
                tag_arena[a.orig_start as usize..a.orig_end as usize]
                    .cmp(&tag_arena[b.orig_start as usize..b.orig_end as usize])
            })
            .then_with(|| {
                format!("{:?}", metrics[a.orig_idx].values()).cmp(&format!("{:?}", metrics[b.orig_idx].values()))
            })
    });

    // Apply permutation `perm[dst] = src` in place using cycle decomposition (no cloning of `Metric`s!).
    let mut perm: Vec<usize> = entries.into_iter().map(|e| e.orig_idx).collect();
    drop(tag_arena);
    for i in 0..perm.len() {
        let mut cur = i;
        while perm[cur] != i {
            let next = perm[cur];
            metrics.swap(cur, next);
            perm[cur] = cur;
            cur = next;
        }
        perm[cur] = cur;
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
        event::metric::{context::Context, MetricValues},
        tags::{SharedTagSet, Tag},
    };
    use saluki_transform_kernels::{
        filterlist::MetricNameFilter,
        histogram::HistogramConfiguration,
        routing_filter::MetricMirroring,
        tag_filter::{FilterAction, MetricTagFilterEntry},
    };

    use super::*;
    use crate::{ir::MetricPlan, validate::validate_plan};

    #[test]
    fn executes_full_dogstatsd_graph_with_timestamp_split_and_routing() {
        let plan = MetricPlan::builder()
            .node(
                "dsd_in",
                Op::Source {
                    stream: "dogstatsd".to_string(),
                },
            )
            .node(
                "prefix",
                Op::PrefixFilter {
                    metric_prefix: "acme".to_string(),
                    metric_prefix_blocklist: vec!["datadog.".to_string()],
                    filter: MetricNameFilter {
                        values: vec!["acme.dropped".to_string()],
                        match_prefix: false,
                        prefix_rules: vec![],
                    },
                },
            )
            .node("split", Op::TimestampSplit)
            .node(
                "tag_filter",
                Op::TagFilter {
                    entries: vec![MetricTagFilterEntry {
                        metric_name: "acme.hits".to_string(),
                        action: FilterAction::Exclude,
                        tags: vec!["noisy".to_string()],
                    }],
                    value_allowlists: vec![],
                },
            )
            .node(
                "agg",
                Op::Aggregate {
                    window_duration_secs: NonZeroU64::new(10).unwrap(),
                    context_limit: 1000,
                    counter_expiry_secs: 0,
                    flush_open_windows: true,
                    histogram: HistogramConfiguration::default(),
                },
            )
            .node("rejoin", Op::Merge)
            .node(
                "host_tags",
                Op::EnrichHostTags {
                    binding: "host_tags".to_string(),
                },
            )
            .node("fanout", Op::Tee)
            .node(
                "primary",
                Op::Emit {
                    target: "primary".to_string(),
                },
            )
            .node(
                "mrf_filter",
                Op::RouteFilter {
                    kind: RouteFilterKind::Mirroring {
                        enabled: true,
                        policy: MetricMirroring {
                            enabled: false,
                            allowlist: vec![],
                        },
                        signal_binding: Some("mrf".to_string()),
                    },
                },
            )
            .node(
                "mrf",
                Op::Emit {
                    target: "mrf".to_string(),
                },
            )
            .edge("dsd_in", "prefix")
            .edge("prefix", "split")
            .edge_port("split", SPLIT_UNTIMESTAMPED_PORT, "tag_filter")
            .edge("tag_filter", "agg")
            .edge("agg", "rejoin")
            .edge_port("split", SPLIT_TIMESTAMPED_PORT, "rejoin")
            .edge("rejoin", "host_tags")
            .edge("host_tags", "fanout")
            .edge("fanout", "primary")
            .edge("fanout", "mrf_filter")
            .edge("mrf_filter", "mrf")
            .build();

        let validated = validate_plan(&plan).expect("plan should be valid");
        let bindings = RuntimeBindings::default()
            .with_host_tags("host_tags", SharedTagSet::from_iter([Tag::from("region:us-east-1")]))
            .with_mirroring_signal(
                "mrf",
                MetricMirroring {
                    enabled: true,
                    allowlist: vec!["acme.hits".to_string()],
                },
            );

        let mut interp = ReferenceInterpreter::new(&validated, bindings).expect("interpreter init");

        // Ingest: 1 dropped metric, 2 non-timestamped counters (same series after tag drop), 1 timestamped gauge.
        let immediate = interp
            .ingest(
                "dogstatsd",
                12,
                vec![
                    Metric::counter("dropped", 1.0),
                    Metric::counter(Context::from_static_parts("hits", &["noisy:a", "env:prod"]), 2.0),
                    Metric::counter(Context::from_static_parts("hits", &["noisy:b", "env:prod"]), 3.0),
                    Metric::gauge("ts_gauge", (1000, 9.0)),
                ],
            )
            .expect("ingest");

        // Timestamped gauge bypasses aggregation and arrives immediately on `primary`, enriched with host tags,
        // while `mrf` drops it because its allowlist only permits `acme.hits`.
        assert_eq!(immediate.get("primary").map(Vec::len), Some(1));
        assert_eq!(immediate["primary"][0].context().name(), "acme.ts_gauge");
        assert!(immediate["primary"][0]
            .context()
            .tags()
            .has_tag(Tag::from("region:us-east-1")));
        assert!(immediate.get("mrf").is_none_or(Vec::is_empty));

        // Flush at t=20 closes bucket [10, 20): merged `acme.hits` arrives on BOTH `primary` and `mrf`!
        let flushed = interp.flush(20, false);
        assert_eq!(flushed.get("primary").map(Vec::len), Some(1));
        assert_eq!(flushed.get("mrf").map(Vec::len), Some(1));
        let hit = &flushed["primary"][0];
        assert_eq!(hit.context().name(), "acme.hits");
        assert!(hit.context().tags().has_tag(Tag::from("env:prod")));
        assert!(hit.context().tags().has_tag(Tag::from("region:us-east-1")));
        assert!(!hit.context().tags().has_tag(Tag::from("noisy:a")));
        assert!(matches!(hit.values(), MetricValues::Rate(_, _)));
    }

    #[test]
    fn supports_chained_stateful_aggregations_natively() {
        // Two chained aggregations: 10-second primary roll-up -> 60-second secondary roll-up.
        let plan = MetricPlan::builder()
            .node(
                "src",
                Op::Source {
                    stream: "dogstatsd".to_string(),
                },
            )
            .node(
                "agg_10s",
                Op::Aggregate {
                    window_duration_secs: NonZeroU64::new(10).unwrap(),
                    context_limit: 100,
                    counter_expiry_secs: 0,
                    flush_open_windows: true,
                    histogram: HistogramConfiguration::default(),
                },
            )
            .node(
                "agg_60s",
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
            .edge("src", "agg_10s")
            .edge("agg_10s", "agg_60s")
            .edge("agg_60s", "out")
            .build();

        let validated = validate_plan(&plan).expect("valid chained aggregate plan");
        assert_eq!(validated.stateful_node_count(), 2);

        let mut interp = ReferenceInterpreter::new(&validated, RuntimeBindings::default()).expect("init");

        // Ingest two gauges and two counters into the same 60-second bucket [60, 120) via separate 10-second buckets.
        assert!(interp
            .ingest(
                "dogstatsd",
                72,
                vec![Metric::gauge("temp", 10.0), Metric::counter("req", 10.0)]
            )
            .unwrap()
            .is_empty());
        assert!(interp.flush(80, false).is_empty());

        assert!(interp
            .ingest(
                "dogstatsd",
                82,
                vec![Metric::gauge("temp", 20.0), Metric::counter("req", 20.0)]
            )
            .unwrap()
            .is_empty());
        assert!(interp.flush(90, false).is_empty());

        // Flush at t=120: agg_60s closes [60, 120) and emits one rolled-up gauge (20.0 @ 60) and one 60-second rate (30.0 @ 60).
        let at_120 = interp.flush(120, false);
        let emitted = at_120.get("rollup").expect("rollup target should emit");
        assert_eq!(emitted.len(), 2);

        let gauge = emitted
            .iter()
            .find(|m| m.context().name() == "temp")
            .expect("temp gauge");
        match gauge.values() {
            MetricValues::Gauge(points) => {
                let pts: Vec<(Option<NonZeroU64>, f64)> = points.into_iter().collect();
                assert_eq!(pts, vec![(NonZeroU64::new(60), 20.0)]);
            }
            other => panic!("expected Gauge, got {other:?}"),
        }

        let rate = emitted.iter().find(|m| m.context().name() == "req").expect("req rate");
        match rate.values() {
            MetricValues::Rate(points, interval) => {
                assert_eq!(*interval, Duration::from_secs(60));
                let pts: Vec<(Option<NonZeroU64>, f64)> = points.into_iter().collect();
                assert_eq!(pts, vec![(NonZeroU64::new(60), 30.0)]);
            }
            other => panic!("expected Rate, got {other:?}"),
        }
    }

    #[test]
    fn aggregate_flush_order_is_deterministic_across_interpreter_instances() {
        use saluki_transform_kernels::mapper::{DogStatsDMapperProfile, DogStatsDMetricMapping};

        let plan = MetricPlan::builder()
            .node(
                "src",
                Op::Source {
                    stream: "dogstatsd".to_string(),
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

        let run_once = || {
            let mut interp = ReferenceInterpreter::new(&validated, RuntimeBindings::default()).expect("init");
            interp
                .ingest(
                    "dogstatsd",
                    72,
                    vec![Metric::gauge("svc.a", 1.0), Metric::gauge("svc.b", 2.0)],
                )
                .unwrap();
            interp.flush(80, false);
            let at_120 = interp.flush(120, false);
            match at_120["rollup"][0].values() {
                MetricValues::Gauge(points) => points.into_iter().collect::<Vec<_>>(),
                other => panic!("expected Gauge, got {other:?}"),
            }
        };

        let baseline = run_once();
        for _ in 0..8 {
            assert_eq!(run_once(), baseline);
        }
    }
}
