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
    /// A metric filterlist blocks the expected series.
    DroppedByFilterlist,
    /// A namespace prefix rewrites the expected series because its prefix is not in `metric_prefix_blocklist`.
    RenamedByNamespacePrefix {
        /// Prefix that would be prepended.
        prefix: String,
    },
    /// A routing filter drops the expected series.
    DroppedByRouteFilter,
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
                histogram_copy_to_distribution,
            } => {
                let kernel = PostAggregateFilterKernel::new(
                    filter,
                    histogram_aggregates,
                    histogram_percentiles,
                    *histogram_copy_to_distribution,
                );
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
            Op::Drop | Op::Emit { .. } => {}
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
                    histogram_copy_to_distribution: false,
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
}
