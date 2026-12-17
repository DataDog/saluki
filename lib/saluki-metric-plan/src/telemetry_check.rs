//! Static telemetry-contract analyzer for [`ValidatedPlan`].
//!
//! Walks a validated plan in topological order, executing the real `saluki-transform-kernels` filter and prefix
//! kernels on representative probe metrics so static warnings stay aligned with runtime execution.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use saluki_core::data_model::{
    event::metric::{context::Context, Metric},
    tags::TagSet,
};
use saluki_transform_kernels::{
    filterlist::{PostAggregateFilterKernel, PrefixFilterKernel},
    mapper::MapperKernel,
    routing_filter::MetricAllowlistKernel,
};

use crate::{
    ir::{Node, NodeId, Op, RouteFilterKind},
    validate::ValidatedPlan,
};

/// A set of representative metric series names expected to survive to an emit sink.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TelemetryContract {
    /// Human-readable contract name (for example, `"aggregator_telemetry"`).
    pub contract_name: String,

    /// Representative metric names that must not be dropped or renamed unexpectedly.
    pub expected_series: Vec<String>,

    /// Optional logical source stream name to scope this contract to. When `None`, probes are seeded at every source.
    pub source_stream: Option<String>,
}

impl TelemetryContract {
    /// Creates a new `TelemetryContract` evaluated across all source streams.
    pub fn new(contract_name: impl Into<String>, expected_series: Vec<String>) -> Self {
        Self {
            contract_name: contract_name.into(),
            expected_series,
            source_stream: None,
        }
    }

    /// Scopes this contract so its probes are only seeded at the named [`Op::Source`] stream.
    pub fn for_stream(mut self, stream: impl Into<String>) -> Self {
        self.source_stream = Some(stream.into());
        self
    }
}

/// Reason a static telemetry-contract check produced a warning.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TelemetryWarningKind {
    /// A metric mapper profile rewrites the expected series name.
    RenamedByMapper {
        /// Metric name produced by the mapper.
        new_name: String,
    },
    /// A metric filterlist blocks the expected series.
    DroppedByFilterlist,
    /// A namespace prefix rewrites the expected series because its prefix is not in `metric_prefix_blocklist`.
    RenamedByNamespacePrefix {
        /// Prefix that would be prepended.
        prefix: String,
    },
    /// A routing filter drops the expected series.
    DroppedByRouteFilter,
    /// A terminal `drop` node discards the expected series.
    DroppedByDropNode,
}

/// Warning emitted when a plan could disrupt an expected telemetry contract.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TelemetryWarning {
    /// Name of the violated contract.
    pub contract_name: String,
    /// Node in the plan that caused the warning.
    pub node_id: NodeId,
    /// Affected metric series name (as received by the node).
    pub series: String,
    /// Specific reason for the warning.
    pub kind: TelemetryWarningKind,
}

impl fmt::Display for TelemetryWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            TelemetryWarningKind::RenamedByMapper { new_name } => write!(
                f,
                "contract `{}`: node `{}` renames expected series `{}` to `{new_name}` via mapper",
                self.contract_name, self.node_id, self.series
            ),
            TelemetryWarningKind::DroppedByFilterlist => write!(
                f,
                "contract `{}`: node `{}` drops expected series `{}` via metric filterlist",
                self.contract_name, self.node_id, self.series
            ),
            TelemetryWarningKind::RenamedByNamespacePrefix { prefix } => write!(
                f,
                "contract `{}`: node `{}` prefixes expected series `{}` with `{prefix}`",
                self.contract_name, self.node_id, self.series
            ),
            TelemetryWarningKind::DroppedByRouteFilter => write!(
                f,
                "contract `{}`: node `{}` drops expected series `{}` via route filter",
                self.contract_name, self.node_id, self.series
            ),
            TelemetryWarningKind::DroppedByDropNode => write!(
                f,
                "contract `{}`: node `{}` drops expected series `{}` via drop node",
                self.contract_name, self.node_id, self.series
            ),
        }
    }
}

/// Analyzes `validated` statically against `contracts` in topological order and returns warnings for any expected
/// series that could be dropped or renamed along reachable paths.
pub fn analyze_telemetry_contracts(
    validated: &ValidatedPlan, contracts: &[TelemetryContract],
) -> Vec<TelemetryWarning> {
    let plan = validated.plan();
    let nodes_by_id: BTreeMap<&NodeId, &Node> = plan.nodes.iter().map(|n| (&n.id, n)).collect();
    let mut outgoing: BTreeMap<&NodeId, Vec<&NodeId>> = BTreeMap::new();
    for edge in &plan.edges {
        outgoing.entry(&edge.from).or_default().push(&edge.to);
    }

    // Map from node ID -> set of `(contract_index, effective_series_name)` probes reaching that node.
    let mut incoming: BTreeMap<&NodeId, BTreeSet<(usize, String)>> = BTreeMap::new();
    let mut emitted: BTreeSet<(usize, String)> = BTreeSet::new();
    let mut pending_drop_warnings: Vec<(usize, String, TelemetryWarning)> = Vec::new();
    let mut warnings = Vec::new();

    for node_id in validated.topo_order() {
        let Some(node) = nodes_by_id.get(node_id).copied() else {
            continue;
        };

        let probes: BTreeSet<(usize, String)> = match &node.op {
            Op::Source { stream } => {
                let mut initial = BTreeSet::new();
                for (contract_idx, contract) in contracts.iter().enumerate() {
                    if contract.source_stream.as_deref().is_some_and(|s| s != stream) {
                        continue;
                    }
                    for series in &contract.expected_series {
                        initial.insert((contract_idx, series.clone()));
                    }
                }
                initial
            }
            _ => match incoming.remove(node_id) {
                Some(set) if !set.is_empty() => set,
                _ => continue,
            },
        };

        let mut surviving = BTreeSet::new();

        match &node.op {
            Op::Map { profiles } => {
                // Invalid profiles are treated as a pass-through here (mirroring `lower_native_pipeline`'s fallback
                // behavior); compilation errors are surfaced separately when compiling the engine.
                let kernel = MapperKernel::compile(profiles).unwrap_or_default();
                for (contract_idx, series) in probes {
                    let mut probe = Metric::gauge(Context::from_parts(series.clone(), TagSet::default()), 1.0);
                    let _ = kernel.apply(&mut probe);
                    let effective_name = probe.context().name().to_string();
                    if effective_name != series {
                        warnings.push(TelemetryWarning {
                            contract_name: contracts[contract_idx].contract_name.clone(),
                            node_id: node.id.clone(),
                            series,
                            kind: TelemetryWarningKind::RenamedByMapper {
                                new_name: effective_name.clone(),
                            },
                        });
                    }
                    surviving.insert((contract_idx, effective_name));
                }
            }
            Op::PrefixFilter {
                metric_prefix,
                metric_prefix_blocklist,
                filter,
            } => {
                let (prefix_only, _) = PrefixFilterKernel::from_filter(
                    metric_prefix.clone(),
                    metric_prefix_blocklist.clone(),
                    &saluki_transform_kernels::filterlist::MetricNameFilter::default(),
                );
                let (kernel, _) =
                    PrefixFilterKernel::from_filter(metric_prefix.clone(), metric_prefix_blocklist.clone(), filter);
                for (contract_idx, series) in probes {
                    let mut prefix_probe = Metric::gauge(Context::from_parts(series.clone(), TagSet::default()), 1.0);
                    let _ = prefix_only.apply(&mut prefix_probe);
                    let effective_name = prefix_probe.context().name().to_string();

                    if effective_name != series {
                        warnings.push(TelemetryWarning {
                            contract_name: contracts[contract_idx].contract_name.clone(),
                            node_id: node.id.clone(),
                            series: series.clone(),
                            kind: TelemetryWarningKind::RenamedByNamespacePrefix {
                                prefix: metric_prefix.clone(),
                            },
                        });
                    }

                    let mut probe = Metric::gauge(Context::from_parts(series, TagSet::default()), 1.0);
                    if !kernel.apply(&mut probe) {
                        warnings.push(TelemetryWarning {
                            contract_name: contracts[contract_idx].contract_name.clone(),
                            node_id: node.id.clone(),
                            series: effective_name,
                            kind: TelemetryWarningKind::DroppedByFilterlist,
                        });
                    } else {
                        surviving.insert((contract_idx, effective_name));
                    }
                }
            }
            Op::HistogramSuffixFilter {
                filter,
                histogram_aggregates,
                histogram_percentiles,
            } => {
                let kernel = PostAggregateFilterKernel::new(filter, histogram_aggregates, histogram_percentiles);
                for (contract_idx, series) in probes {
                    let probe = Metric::gauge(Context::from_parts(series.clone(), TagSet::default()), 1.0);
                    if !kernel.should_keep(&probe) {
                        warnings.push(TelemetryWarning {
                            contract_name: contracts[contract_idx].contract_name.clone(),
                            node_id: node.id.clone(),
                            series,
                            kind: TelemetryWarningKind::DroppedByFilterlist,
                        });
                    } else {
                        surviving.insert((contract_idx, series));
                    }
                }
            }
            Op::RouteFilter { kind } => {
                let kernel = match kind {
                    RouteFilterKind::Allowlist { names, prefixes } => {
                        Some(MetricAllowlistKernel::for_allowlist(names, prefixes))
                    }
                    RouteFilterKind::Mirroring { enabled, policy, .. } => {
                        enabled.then(|| MetricAllowlistKernel::for_mirroring(*enabled, policy))
                    }
                    RouteFilterKind::SeriesAllowlist { enabled, metrics } => {
                        enabled.then(|| MetricAllowlistKernel::for_series_allowlist(*enabled, metrics))
                    }
                };
                for (contract_idx, series) in probes {
                    let probe = Metric::gauge(Context::from_parts(series.clone(), TagSet::default()), 1.0);
                    let kept = kernel.as_ref().is_some_and(|k| k.should_forward(&probe));
                    if !kept {
                        if kernel.is_some() {
                            warnings.push(TelemetryWarning {
                                contract_name: contracts[contract_idx].contract_name.clone(),
                                node_id: node.id.clone(),
                                series,
                                kind: TelemetryWarningKind::DroppedByRouteFilter,
                            });
                        }
                    } else {
                        surviving.insert((contract_idx, series));
                    }
                }
            }
            Op::Drop => {
                for (contract_idx, series) in probes {
                    let warning = TelemetryWarning {
                        contract_name: contracts[contract_idx].contract_name.clone(),
                        node_id: node.id.clone(),
                        series: series.clone(),
                        kind: TelemetryWarningKind::DroppedByDropNode,
                    };
                    pending_drop_warnings.push((contract_idx, series, warning));
                }
            }
            Op::Emit { .. } => {
                emitted.extend(probes);
            }
            _ => {
                surviving = probes;
            }
        }

        if !surviving.is_empty() {
            if let Some(targets) = outgoing.get(node_id) {
                for &target in targets {
                    incoming.entry(target).or_default().extend(surviving.iter().cloned());
                }
            }
        }
    }

    for (contract_idx, series, warning) in pending_drop_warnings {
        if !emitted.contains(&(contract_idx, series)) {
            warnings.push(warning);
        }
    }

    warnings
}

#[cfg(test)]
mod tests {
    use saluki_transform_kernels::filterlist::MetricNameFilter;

    use super::*;
    use crate::{ir::MetricPlan, validate::validate_plan};

    #[test]
    fn warns_when_filterlist_or_prefix_impacts_contract_series() {
        let plan = MetricPlan::builder()
            .node(
                "src",
                Op::Source {
                    stream: "ingress".to_string(),
                },
            )
            .node(
                "pf",
                Op::PrefixFilter {
                    metric_prefix: "acme".to_string(),
                    metric_prefix_blocklist: vec!["service.health.".to_string()],
                    filter: MetricNameFilter {
                        values: vec!["acme.aggregator.".to_string()],
                        match_prefix: true,
                        prefix_rules: vec![],
                    },
                },
            )
            .node(
                "out",
                Op::Emit {
                    target: "primary".to_string(),
                },
            )
            .edge("src", "pf")
            .edge("pf", "out")
            .build();

        let validated = validate_plan(&plan).expect("plan should be valid");
        let contract = TelemetryContract::new(
            "internal_telemetry",
            vec!["service.health.up".to_string(), "aggregator.processed".to_string()],
        );
        let warnings = analyze_telemetry_contracts(&validated, &[contract]);

        assert!(warnings.iter().any(|w| {
            w.series == "aggregator.processed"
                && matches!(w.kind, TelemetryWarningKind::RenamedByNamespacePrefix { .. })
        }));
        assert!(warnings.iter().any(|w| {
            w.series == "acme.aggregator.processed" && w.kind == TelemetryWarningKind::DroppedByFilterlist
        }));
        assert!(!warnings.iter().any(|w| w.series == "service.health.up"));
    }

    #[test]
    fn histogram_suffix_filter_uses_kernel_histogram_suffix_restrictions() {
        let plan = MetricPlan::builder()
            .node(
                "src",
                Op::Source {
                    stream: "ingress".to_string(),
                },
            )
            .node(
                "hist_filter",
                Op::HistogramSuffixFilter {
                    filter: MetricNameFilter {
                        values: vec!["aggregator.processed".to_string(), "aggregator.latency.avg".to_string()],
                        match_prefix: false,
                        prefix_rules: vec![],
                    },
                    histogram_aggregates: vec!["avg".to_string()],
                    histogram_percentiles: vec![],
                },
            )
            .node(
                "out",
                Op::Emit {
                    target: "primary".to_string(),
                },
            )
            .edge("src", "hist_filter")
            .edge("hist_filter", "out")
            .build();

        let validated = validate_plan(&plan).expect("plan should be valid");
        let contract = TelemetryContract::new(
            "internal_telemetry",
            vec!["aggregator.processed".to_string(), "aggregator.latency.avg".to_string()],
        );
        let warnings = analyze_telemetry_contracts(&validated, &[contract]);

        // Exact entry without histogram suffix is ignored by `PostAggregateFilterKernel`, so no false warning.
        assert!(!warnings.iter().any(|w| w.series == "aggregator.processed"));
        // Exact entry matching configured histogram suffix `.avg` is genuinely dropped.
        assert!(warnings
            .iter()
            .any(|w| { w.series == "aggregator.latency.avg" && w.kind == TelemetryWarningKind::DroppedByFilterlist }));
    }

    #[test]
    fn warns_on_mapper_rename_and_drop_node() {
        use saluki_transform_kernels::mapper::{DogStatsDMapperProfile, DogStatsDMetricMapping};

        let plan = MetricPlan::builder()
            .node(
                "src",
                Op::Source {
                    stream: "ingress".to_string(),
                },
            )
            .node(
                "map",
                Op::Map {
                    profiles: vec![DogStatsDMapperProfile {
                        name: "catchall".to_string(),
                        prefix: "*".to_string(),
                        mappings: vec![DogStatsDMetricMapping {
                            metric_match: "datadog.agent.*".to_string(),
                            match_type: "wildcard".to_string(),
                            name: "remapped.$1".to_string(),
                            tags: Default::default(),
                        }],
                    }],
                },
            )
            .node("drop", Op::Drop)
            .edge("src", "map")
            .edge("map", "drop")
            .build();

        let validated = validate_plan(&plan).expect("plan should be valid");
        let contract = TelemetryContract::new("internal", vec!["datadog.agent.running".to_string()]);
        let warnings = analyze_telemetry_contracts(&validated, &[contract]);

        assert!(warnings.iter().any(|w| {
            w.series == "datadog.agent.running"
                && w.kind
                    == TelemetryWarningKind::RenamedByMapper {
                        new_name: "remapped.running".to_string(),
                    }
        }));
        assert!(warnings
            .iter()
            .any(|w| { w.series == "remapped.running" && w.kind == TelemetryWarningKind::DroppedByDropNode }));
    }

    #[test]
    fn does_not_warn_on_folded_disabled_mirror_branch_behind_tee() {
        use saluki_transform_kernels::routing_filter::MetricMirroring;

        use crate::{ir::MetricPlanBuilder, optimize::optimize_plan};

        let plan = MetricPlanBuilder::default()
            .node(
                "liveness_in",
                Op::Source {
                    stream: "liveness".to_string(),
                },
            )
            .node("fanout", Op::Tee)
            .node(
                "primary_out",
                Op::Emit {
                    target: "primary".to_string(),
                },
            )
            .node(
                "mrf_filter",
                Op::RouteFilter {
                    kind: RouteFilterKind::Mirroring {
                        enabled: false,
                        policy: MetricMirroring::default(),
                        signal_binding: Some("mrf_mirroring".to_string()),
                    },
                },
            )
            .node(
                "mrf_out",
                Op::Emit {
                    target: "mrf".to_string(),
                },
            )
            .edge("liveness_in", "fanout")
            .edge("fanout", "primary_out")
            .edge("fanout", "mrf_filter")
            .edge("mrf_filter", "mrf_out")
            .build();

        let validated = validate_plan(&plan).unwrap();
        let (optimized, _) = optimize_plan(&validated);
        assert!(optimized.plan().nodes.iter().any(|n| matches!(n.op, Op::Drop)));

        let contract =
            TelemetryContract::new("liveness", vec!["datadog.agent.running".to_string()]).for_stream("liveness");
        let warnings = analyze_telemetry_contracts(&optimized, &[contract]);
        assert!(
            warnings.is_empty(),
            "folded disabled mirroring branch behind Tee must not warn when series reaches primary_out: {warnings:?}"
        );
    }

    mod proptest_soundness {
        use proptest::prelude::*;
        use saluki_transform_kernels::mapper::{DogStatsDMapperProfile, DogStatsDMetricMapping};

        use super::*;
        use crate::{engine::FusedMetricEngine, interpreter::RuntimeBindings};

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(128))]

            /// Soundness: if `analyze_telemetry_contracts` reports zero warnings for a series on a single-output plan,
            /// executing a gauge probe through `FusedMetricEngine` must emit that series with the same name.
            #[test]
            fn property_test_no_false_negatives_against_fused_engine(
                use_map in any::<bool>(),
                metric_prefix in prop_oneof![Just(""), Just("ns.")],
                block_in_filter in any::<bool>(),
                allowlist_enabled in any::<bool>(),
                use_drop in any::<bool>(),
            ) {
                let series = "datadog.agent.running";
                let profiles = if use_map {
                    vec![DogStatsDMapperProfile {
                        name: "catchall".to_string(),
                        prefix: "*".to_string(),
                        mappings: vec![DogStatsDMetricMapping {
                            metric_match: "datadog.agent.*".to_string(),
                            match_type: "wildcard".to_string(),
                            name: "remapped.$1".to_string(),
                            tags: Default::default(),
                        }],
                    }]
                } else {
                    vec![]
                };

                let filter = if block_in_filter {
                    MetricNameFilter {
                        values: vec!["remapped.running".to_string(), "ns.remapped.running".to_string()],
                        match_prefix: false,
                        prefix_rules: vec![],
                    }
                } else {
                    MetricNameFilter::default()
                };

                let mut b = MetricPlan::builder()
                    .node("src", Op::Source { stream: "ingress".to_string() })
                    .node("map", Op::Map { profiles })
                    .node(
                        "pf",
                        Op::PrefixFilter {
                            metric_prefix: metric_prefix.to_string(),
                            metric_prefix_blocklist: vec!["datadog.".to_string()],
                            filter,
                        },
                    )
                    .edge("src", "map")
                    .edge("map", "pf");

                if use_drop {
                    b = b.node("drop", Op::Drop).edge("pf", "drop");
                } else if allowlist_enabled {
                    b = b
                        .node(
                            "rf",
                            Op::RouteFilter {
                                kind: RouteFilterKind::Allowlist {
                                    names: vec![series.to_string()],
                                    prefixes: vec![],
                                },
                            },
                        )
                        .node("out", Op::Emit { target: "primary".to_string() })
                        .edge("pf", "rf")
                        .edge("rf", "out");
                } else {
                    b = b
                        .node("out", Op::Emit { target: "primary".to_string() })
                        .edge("pf", "out");
                }

                let validated = validate_plan(&b.build()).unwrap();
                let contract = TelemetryContract::new("test", vec![series.to_string()]);
                let warnings = analyze_telemetry_contracts(&validated, &[contract]);

                let mut engine = FusedMetricEngine::compile(&validated, RuntimeBindings::default()).unwrap();
                let s_idx = engine.stream_index("ingress").unwrap();
                let mut emitted = Vec::new();
                engine.ingest(s_idx, 1_700_000_005, vec![Metric::gauge(series, 1.0)], |_, m| emitted.push(m));
                engine.flush(1_700_000_020, true, |_, m| emitted.push(m));

                if warnings.is_empty() {
                    prop_assert!(
                        emitted.iter().any(|m| m.context().name() == series),
                        "telemetry_check reported 0 warnings for `{series}`, but runtime emitted {:?}",
                        emitted.iter().map(|m| m.context().name()).collect::<Vec<_>>()
                    );
                }
            }
        }
    }
}
