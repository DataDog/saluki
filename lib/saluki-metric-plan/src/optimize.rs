//! Static compiler optimization passes for [`MetricPlan`][crate::MetricPlan].
//!
//! Runs a fixed-point pass pipeline over the plan DAG:
//! - Semantic static drop folding (always-dropping `RouteFilter` nodes).
//! - Backward dead-code elimination (pruning `Tee -> Drop` edges and folding pure nodes feeding only `Drop`).
//! - Unreachable sub-graph pruning.
//! - Semantic kernel no-op elimination (compiled `PrefixFilter`, `TagFilter`, `HistogramSuffixFilter`, `Map`, and
//!   unary `Merge`/`Tee` bypass).
//! - Adjacent `Merge -> Merge` and `Tee -> Tee` flattening.
//! - Effect-based predicate pushdown (hoisting pure read-only filters before disjoint pure non-telemetry operators
//!   such as `EnrichHostTags`).

use std::collections::{BTreeMap, BTreeSet};

use saluki_transform_kernels::{
    filterlist::{PostAggregateFilterKernel, PrefixFilterKernel},
    routing_filter::MetricAllowlistKernel,
    tag_filter::TagFilterKernel,
};

use crate::{
    effects::{operator_spec, EffectFlags},
    ir::{Edge, NodeId, Op, RouteFilterKind, DEFAULT_OUT_PORT},
    validate::{validate_plan, ValidatedPlan},
};

/// Summary of nodes simplified, rewritten, or removed by [`optimize_plan`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OptimizationReport {
    /// Node IDs eliminated because they were no-ops, flattened `Merge`/`Tee`, unary `Merge`/`Tee`, or unreachable.
    pub eliminated_nodes: Vec<NodeId>,

    /// Node IDs folded into [`Op::Drop`] because they statically dropped every metric or fed only `Drop`.
    pub folded_drops: Vec<NodeId>,

    /// Filter node IDs pushed earlier past a disjoint pure operator.
    pub pushed_down_filters: Vec<NodeId>,
}

/// Applies static compiler optimization passes to `validated`, returning a re-validated plan and an
/// [`OptimizationReport`].
pub fn optimize_plan(validated: &ValidatedPlan) -> (ValidatedPlan, OptimizationReport) {
    let mut plan = validated.plan().clone();
    let mut report = OptimizationReport::default();

    // Iterate to a fixed point. Every rewrite strictly reduces node count, edge count, or the topological distance of
    // a `may_drop` filter from its source, guaranteeing termination.
    loop {
        let mut changed = false;

        // 1. Fold statically always-dropping filters into `Op::Drop` and disconnect their outgoing edges.
        let mut newly_dropped: BTreeSet<NodeId> = BTreeSet::new();
        for node in &mut plan.nodes {
            if is_static_drop_filter(&node.op) {
                node.op = Op::Drop;
                newly_dropped.insert(node.id.clone());
                report.folded_drops.push(node.id.clone());
                changed = true;
            }
        }
        if !newly_dropped.is_empty() {
            plan.edges.retain(|edge| !newly_dropped.contains(&edge.from));
        }

        // Build incoming/outgoing adjacency maps and node lookup for structural passes.
        let mut incoming: BTreeMap<NodeId, Vec<Edge>> = BTreeMap::new();
        let mut outgoing: BTreeMap<NodeId, Vec<Edge>> = BTreeMap::new();
        for edge in &plan.edges {
            incoming.entry(edge.to.clone()).or_default().push(edge.clone());
            outgoing.entry(edge.from.clone()).or_default().push(edge.clone());
        }
        let op_by_id: BTreeMap<NodeId, &Op> = plan.nodes.iter().map(|n| (n.id.clone(), &n.op)).collect();

        // 2. Prune non-source nodes that have become unreachable (0 incoming edges).
        let unreachable: BTreeSet<NodeId> = plan
            .nodes
            .iter()
            .filter(|node| !matches!(node.op, Op::Source { .. }))
            .filter(|node| incoming.get(&node.id).is_none_or(Vec::is_empty))
            .map(|node| node.id.clone())
            .collect();
        if !unreachable.is_empty() {
            report.eliminated_nodes.extend(unreachable.iter().cloned());
            plan.nodes.retain(|n| !unreachable.contains(&n.id));
            plan.edges
                .retain(|e| !unreachable.contains(&e.from) && !unreachable.contains(&e.to));
            continue;
        }

        // 3. Backward DCE (a): disconnect dead `Tee -> Drop` edges when the `Tee` feeds other outputs, and fold
        //    0-output `Tee` nodes into `Op::Drop`.
        let dead_tee_edges: BTreeSet<(NodeId, NodeId)> = plan
            .edges
            .iter()
            .filter(|edge| {
                matches!(op_by_id.get(&edge.from), Some(Op::Tee)) && matches!(op_by_id.get(&edge.to), Some(Op::Drop))
            })
            .map(|edge| (edge.from.clone(), edge.to.clone()))
            .collect();
        if !dead_tee_edges.is_empty() {
            plan.edges
                .retain(|edge| !dead_tee_edges.contains(&(edge.from.clone(), edge.to.clone())));
            continue;
        }

        let empty_tees: BTreeSet<NodeId> = plan
            .nodes
            .iter()
            .filter(|node| matches!(node.op, Op::Tee) && outgoing.get(&node.id).is_none_or(Vec::is_empty))
            .map(|node| node.id.clone())
            .collect();
        if !empty_tees.is_empty() {
            for node in &mut plan.nodes {
                if empty_tees.contains(&node.id) {
                    node.op = Op::Drop;
                    report.folded_drops.push(node.id.clone());
                }
            }
            continue;
        }
        let _ = changed;

        // 4. Backward DCE (b): fold any pure non-source, non-terminal node whose outgoing edges all target `Op::Drop`
        //    into `Op::Drop`.
        let dead_pure_nodes: BTreeSet<NodeId> = plan
            .nodes
            .iter()
            .filter(|node| {
                !matches!(node.op, Op::Source { .. } | Op::Emit { .. } | Op::Drop) && !operator_spec(&node.op).stateful
            })
            .filter(|node| {
                outgoing.get(&node.id).is_some_and(|outs| {
                    !outs.is_empty() && outs.iter().all(|e| matches!(op_by_id.get(&e.to), Some(Op::Drop)))
                })
            })
            .map(|node| node.id.clone())
            .collect();
        if !dead_pure_nodes.is_empty() {
            for node in &mut plan.nodes {
                if dead_pure_nodes.contains(&node.id) {
                    node.op = Op::Drop;
                    report.folded_drops.push(node.id.clone());
                }
            }
            plan.edges.retain(|e| !dead_pure_nodes.contains(&e.from));
            continue;
        }

        // 5. Flatten adjacent `Merge -> Merge` chains into a single `Merge`.
        let merge_flatten = plan.nodes.iter().find_map(|node| {
            if !matches!(node.op, Op::Merge) {
                return None;
            }
            let out_edges = outgoing.get(&node.id)?;
            if out_edges.len() != 1 {
                return None;
            }
            let target = &out_edges[0].to;
            if matches!(op_by_id.get(target), Some(Op::Merge)) {
                Some((node.id.clone(), target.clone()))
            } else {
                None
            }
        });
        if let Some((upstream_merge, downstream_merge)) = merge_flatten {
            plan.nodes.retain(|n| n.id != upstream_merge);
            plan.edges
                .retain(|e| !(e.from == upstream_merge && e.to == downstream_merge));
            for edge in &mut plan.edges {
                if edge.to == upstream_merge {
                    edge.to = downstream_merge.clone();
                }
            }
            report.eliminated_nodes.push(upstream_merge);
            continue;
        }

        // 6. Flatten adjacent `Tee -> Tee` chains into a single `Tee`.
        let tee_flatten = plan.nodes.iter().find_map(|node| {
            if !matches!(node.op, Op::Tee) {
                return None;
            }
            let in_edges = incoming.get(&node.id)?;
            if in_edges.len() != 1 {
                return None;
            }
            let source = &in_edges[0].from;
            if matches!(op_by_id.get(source), Some(Op::Tee)) {
                Some((source.clone(), node.id.clone()))
            } else {
                None
            }
        });
        if let Some((upstream_tee, downstream_tee)) = tee_flatten {
            plan.nodes.retain(|n| n.id != downstream_tee);
            plan.edges
                .retain(|e| !(e.from == upstream_tee && e.to == downstream_tee));
            for edge in &mut plan.edges {
                if edge.from == downstream_tee {
                    edge.from = upstream_tee.clone();
                }
            }
            report.eliminated_nodes.push(downstream_tee);
            continue;
        }

        // 7. Bypass a single pass-through no-op node (1 incoming edge -> 1 outgoing edge).
        let bypass_candidate = plan.nodes.iter().find_map(|node| {
            let in_edges = incoming.get(&node.id)?;
            let out_edges = outgoing.get(&node.id)?;
            if in_edges.len() == 1 && out_edges.len() == 1 && is_passthrough_noop(&node.op) {
                Some((node.id.clone(), in_edges[0].clone(), out_edges[0].clone()))
            } else {
                None
            }
        });

        if let Some((node_id, in_edge, out_edge)) = bypass_candidate {
            // Replace `in_edge -> node -> out_edge` with `in_edge.from[in_edge.from_port] -> out_edge.to`.
            plan.nodes.retain(|n| n.id != node_id);
            plan.edges.retain(|e| e.to != node_id && e.from != node_id);
            plan.edges.push(Edge::new(in_edge.from, in_edge.from_port, out_edge.to));
            report.eliminated_nodes.push(node_id);
            continue;
        }

        // 8. Effect-based predicate pushdown: hoist a pure read-only filter (`B`) ahead of a disjoint pure
        //    non-dropping operator (`A`) with no per-metric telemetry side effects (`EnrichHostTags`) on a linear
        //    1-to-1 edge `P -> A -> B -> S`.
        let pushdown_candidate = plan.nodes.iter().find_map(|node_a| {
            if !matches!(node_a.op, Op::EnrichHostTags { .. }) {
                return None;
            }
            let spec_a = operator_spec(&node_a.op);
            if spec_a.stateful || spec_a.may_drop {
                return None;
            }
            let a_in = incoming.get(&node_a.id)?;
            let a_out = outgoing.get(&node_a.id)?;
            if a_in.len() != 1 || a_out.len() != 1 {
                return None;
            }
            let node_b_id = &a_out[0].to;
            let op_b = *op_by_id.get(node_b_id)?;
            let b_in = incoming.get(node_b_id)?;
            let b_out = outgoing.get(node_b_id)?;
            if b_in.len() != 1 || b_out.len() != 1 {
                return None;
            }
            let spec_b = operator_spec(op_b);
            if spec_b.stateful || !spec_b.may_drop || !is_read_only_filter(op_b) {
                return None;
            }
            if spec_a.writes.intersects(spec_b.reads) {
                return None;
            }
            Some((a_in[0].clone(), node_a.id.clone(), node_b_id.clone(), b_out[0].clone()))
        });

        if let Some((p_to_a, a_id, b_id, b_to_s)) = pushdown_candidate {
            // Rewire `P[port] -> A -> B -> S` to `P[port] -> B -> A -> S`.
            plan.edges.retain(|e| {
                let is_p_to_a = e.from == p_to_a.from && e.from_port == p_to_a.from_port && e.to == a_id;
                let is_a_to_b = e.from == a_id && e.to == b_id;
                let is_b_to_s = e.from == b_id && e.to == b_to_s.to;
                !(is_p_to_a || is_a_to_b || is_b_to_s)
            });
            plan.edges.push(Edge::new(p_to_a.from, p_to_a.from_port, b_id.clone()));
            plan.edges.push(Edge::new(b_id.clone(), DEFAULT_OUT_PORT, a_id.clone()));
            plan.edges.push(Edge::new(a_id, DEFAULT_OUT_PORT, b_to_s.to));
            report.pushed_down_filters.push(b_id);
            continue;
        }

        break;
    }

    let optimized = validate_plan(&plan).expect("optimization preserves plan validity");
    (optimized, report)
}

fn is_read_only_filter(op: &Op) -> bool {
    match op {
        Op::RouteFilter { .. } | Op::HistogramSuffixFilter { .. } => true,
        Op::PrefixFilter { metric_prefix, .. } => metric_prefix.is_empty(),
        _ => operator_spec(op).writes == EffectFlags::NONE,
    }
}

fn is_static_drop_filter(op: &Op) -> bool {
    let Op::RouteFilter { kind } = op else {
        return false;
    };
    match kind {
        RouteFilterKind::Allowlist { names, prefixes } => {
            MetricAllowlistKernel::for_allowlist(names, prefixes).drops_all()
        }
        RouteFilterKind::Mirroring {
            enabled,
            policy,
            signal_binding: None,
        } => MetricAllowlistKernel::for_mirroring(*enabled, policy).drops_all(),
        RouteFilterKind::Mirroring {
            enabled: false,
            signal_binding: Some(_),
            ..
        } => true,
        RouteFilterKind::SeriesAllowlist { enabled, metrics } => {
            MetricAllowlistKernel::for_series_allowlist(*enabled, metrics).drops_all()
        }
        RouteFilterKind::Mirroring {
            enabled: true,
            signal_binding: Some(_),
            ..
        } => false,
    }
}

fn is_passthrough_noop(op: &Op) -> bool {
    match op {
        Op::Map { profiles } => profiles.is_empty(),
        Op::PrefixFilter {
            metric_prefix,
            metric_prefix_blocklist,
            filter,
        } => {
            metric_prefix.is_empty()
                && (filter.is_empty()
                    || PrefixFilterKernel::from_filter(String::new(), metric_prefix_blocklist.clone(), filter)
                        .0
                        .is_noop())
        }
        Op::TagFilter {
            entries,
            value_allowlists,
        } => {
            (entries.is_empty() && value_allowlists.is_empty())
                || TagFilterKernel::new(entries, value_allowlists).is_noop()
        }
        Op::HistogramSuffixFilter {
            filter,
            histogram_aggregates,
            histogram_percentiles,
        } => {
            filter.is_empty()
                || PostAggregateFilterKernel::new(filter, histogram_aggregates, histogram_percentiles).is_noop()
        }
        Op::RouteFilter {
            kind:
                RouteFilterKind::Mirroring {
                    enabled: true,
                    policy,
                    signal_binding: None,
                },
        } => policy.enabled && policy.allowlist.is_empty(),
        Op::Merge | Op::Tee => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use saluki_core::data_model::event::metric::Metric;

    use super::*;
    use crate::{
        interpreter::{ReferenceInterpreter, RuntimeBindings},
        test_plans::{build_test_plan, TestPlanSpec, STREAM_INGRESS, TARGET_PRIMARY},
    };

    #[test]
    fn eliminates_noop_operators_from_default_plan() {
        let plan = build_test_plan(&TestPlanSpec::default());
        let validated = validate_plan(&plan).expect("valid plan");
        let before_count = validated.plan().nodes.len();

        let (optimized, report) = optimize_plan(&validated);
        assert!(optimized.plan().nodes.len() < before_count);
        assert!(report.eliminated_nodes.contains(&NodeId::from("mapper")));
        assert!(report.eliminated_nodes.contains(&NodeId::from("prefix_filter")));
        assert!(report.eliminated_nodes.contains(&NodeId::from("tag_filter")));
        assert!(report.eliminated_nodes.contains(&NodeId::from("hist_filter")));

        // Differential check: optimized plan produces identical outputs to the raw plan.
        let mut raw_interp = ReferenceInterpreter::new(&validated, RuntimeBindings::default()).unwrap();
        let mut opt_interp = ReferenceInterpreter::new(&optimized, RuntimeBindings::default()).unwrap();

        let batch = vec![
            Metric::counter("req.count", 3.0),
            Metric::gauge("ts.gauge", (1000, 7.0)),
            Metric::histogram("req.latency", [1.0, 5.0]),
        ];

        let raw_imm = raw_interp.ingest(STREAM_INGRESS, 12, batch.clone()).unwrap();
        let opt_imm = opt_interp.ingest(STREAM_INGRESS, 12, batch).unwrap();
        assert_eq!(raw_imm.get(TARGET_PRIMARY), opt_imm.get(TARGET_PRIMARY));

        let mut raw_flush = raw_interp.flush(20, false);
        let mut opt_flush = opt_interp.flush(20, false);
        for list in raw_flush.values_mut().chain(opt_flush.values_mut()) {
            list.sort_by(|a, b| a.context().name().cmp(b.context().name()));
        }
        assert_eq!(raw_flush.get(TARGET_PRIMARY), opt_flush.get(TARGET_PRIMARY));
    }

    #[test]
    fn folds_disabled_mirror_branch_and_prunes_dead_emit() {
        let spec = TestPlanSpec {
            include_mirror_branch: true,
            mirror_enabled: false,
            ..TestPlanSpec::default()
        };
        let validated = validate_plan(&build_test_plan(&spec)).unwrap();
        let (optimized, report) = optimize_plan(&validated);

        assert!(report.folded_drops.contains(&NodeId::from("mirror_filter")));
        assert!(report.eliminated_nodes.contains(&NodeId::from("mirror_out")));
        assert!(optimized.plan().node(&NodeId::from("mirror_out")).is_none());
        // Backward DCE also removes the dead Tee -> Drop edge and collapses the now-unary Tee.
        assert!(optimized.plan().node(&NodeId::from("fanout")).is_none());
    }

    #[test]
    fn eliminates_semantically_noop_histogram_suffix_filter() {
        use saluki_transform_kernels::filterlist::MetricNameFilter;

        let spec = TestPlanSpec {
            metric_filter: MetricNameFilter {
                values: vec!["blocked.metric".to_string()],
                match_prefix: false,
                prefix_rules: vec![],
            },
            ..TestPlanSpec::default()
        };
        let validated = validate_plan(&build_test_plan(&spec)).unwrap();
        let (optimized, report) = optimize_plan(&validated);

        assert!(report.eliminated_nodes.contains(&NodeId::from("hist_filter")));
        assert!(optimized.plan().node(&NodeId::from("hist_filter")).is_none());
    }

    #[test]
    fn flattens_adjacent_merges_and_pushes_down_disjoint_route_filter() {
        use saluki_core::data_model::tags::{SharedTagSet, Tag};

        let plan = crate::ir::MetricPlan::builder()
            .node("s1", Op::Source { stream: "a".into() })
            .node("s2", Op::Source { stream: "b".into() })
            .node("s3", Op::Source { stream: "c".into() })
            .node("m1", Op::Merge)
            .node("m2", Op::Merge)
            .node("ht", Op::EnrichHostTags { binding: "ht".into() })
            .node(
                "rf",
                Op::RouteFilter {
                    kind: RouteFilterKind::Allowlist {
                        names: vec!["keep".into()],
                        prefixes: vec![],
                    },
                },
            )
            .node(
                "out",
                Op::Emit {
                    target: "primary".into(),
                },
            )
            .edge("s1", "m1")
            .edge("s2", "m1")
            .edge("m1", "m2")
            .edge("s3", "m2")
            .edge("m2", "ht")
            .edge("ht", "rf")
            .edge("rf", "out")
            .build();

        let validated = validate_plan(&plan).unwrap();
        let (optimized, report) = optimize_plan(&validated);

        assert!(report.eliminated_nodes.contains(&NodeId::from("m1")));
        assert!(report.pushed_down_filters.contains(&NodeId::from("rf")));
        // `rf` now executes before `ht`.
        let topo = optimized.topo_order();
        let rf_pos = topo.iter().position(|id| id.as_str() == "rf").unwrap();
        let ht_pos = topo.iter().position(|id| id.as_str() == "ht").unwrap();
        assert!(rf_pos < ht_pos);

        // Differential check against raw interpreter.
        let bindings = RuntimeBindings::default().with_host_tags("ht", SharedTagSet::from_iter([Tag::from("az:a")]));
        let mut raw = ReferenceInterpreter::new(&validated, bindings.clone()).unwrap();
        let mut opt = ReferenceInterpreter::new(&optimized, bindings).unwrap();
        let batch = vec![Metric::gauge("keep", 1.0), Metric::gauge("drop", 2.0)];
        assert_eq!(
            raw.ingest("a", 10, batch.clone()).unwrap(),
            opt.ingest("a", 10, batch).unwrap()
        );
    }

    #[test]
    fn match_all_prefix_filter_preserves_unstorable_names_and_matches_interpreter() {
        use saluki_transform_kernels::filterlist::{MetricNameFilter, MetricPrefixRule};

        let plan = crate::ir::MetricPlan::builder()
            .node("src", Op::Source { stream: "in".into() })
            .node(
                "pf",
                Op::PrefixFilter {
                    metric_prefix: String::new(),
                    metric_prefix_blocklist: vec![],
                    filter: MetricNameFilter {
                        values: vec![],
                        match_prefix: false,
                        prefix_rules: vec![MetricPrefixRule {
                            prefix: String::new(),
                            except_exact: vec![],
                            except_prefix: vec![],
                        }],
                    },
                },
            )
            .node(
                "out",
                Op::Emit {
                    target: "primary".into(),
                },
            )
            .edge("src", "pf")
            .edge("pf", "out")
            .build();

        let validated = validate_plan(&plan).unwrap();
        let (optimized, report) = optimize_plan(&validated);
        // `Blocklist::matches_all()` only covers storable names; unstorable names like `"123"` pass through.
        assert!(!report.folded_drops.contains(&NodeId::from("pf")));

        let mut raw = ReferenceInterpreter::new(&validated, RuntimeBindings::default()).unwrap();
        let mut opt = ReferenceInterpreter::new(&optimized, RuntimeBindings::default()).unwrap();
        let batch = vec![
            Metric::gauge("normal.metric", 1.0),
            Metric::gauge("123", 2.0),
            Metric::gauge("", 3.0),
        ];
        assert_eq!(
            raw.ingest("in", 10, batch.clone()).unwrap(),
            opt.ingest("in", 10, batch).unwrap()
        );
    }
}
