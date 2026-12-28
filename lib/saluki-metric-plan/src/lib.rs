//! Programmable metric pipeline intermediate representation (IR), static validation, and telemetry analysis.
//!
//! A [`MetricPlan`] is a whole-program directed acyclic graph over a small set of composable metric operators.
//! Policy settings are written as literals inside the plan; only runtime host facts and live operational signals
//! remain bindings.

#![deny(warnings)]
#![deny(missing_docs)]

pub mod effects;
pub mod engine;
pub mod explain;
pub mod generations;
pub mod interpreter;
pub mod ir;
pub mod optimize;
pub mod telemetry;
pub mod telemetry_check;
pub mod validate;

pub use self::effects::{operator_spec, EffectFlags, OperatorSpec, PortArity};
pub use self::engine::FusedMetricEngine;
pub use self::explain::explain_plan;
pub use self::generations::{
    compute_shared_cut_boundary, diff_plans, AdmissionStamp, GenerationId, GenerationManager, InstallOutcome, PlanDiff,
};
pub use self::interpreter::{ReferenceInterpreter, RuntimeBindings};
pub use self::ir::{Edge, MetricPlan, MetricPlanBuilder, Node, NodeId, Op, RouteFilterKind};
pub use self::optimize::{optimize_plan, OptimizationReport};
pub use self::telemetry::{OperatorTelemetry, RegionTelemetryDelta};
pub use self::telemetry_check::{analyze_telemetry_contracts, TelemetryContract, TelemetryWarning};
pub use self::validate::{validate_plan, ValidatedPlan, ValidationError};

#[cfg(test)]
pub(crate) mod test_plans {
    use std::num::NonZeroU64;

    use saluki_transform_kernels::{
        filterlist::MetricNameFilter,
        histogram::HistogramConfiguration,
        routing_filter::MetricMirroring,
        tag_filter::{MetricTagFilterEntry, MetricTagValueAllowlistEntry},
    };

    use crate::ir::{MetricPlan, Op, RouteFilterKind, SPLIT_TIMESTAMPED_PORT, SPLIT_UNTIMESTAMPED_PORT};

    pub(crate) const STREAM_INGRESS: &str = "ingress";
    pub(crate) const STREAM_PASSTHROUGH: &str = "passthrough";
    pub(crate) const TARGET_PRIMARY: &str = "primary";
    pub(crate) const TARGET_MIRROR: &str = "mirror";
    pub(crate) const HOST_TAGS_BINDING: &str = "host_tags";
    pub(crate) const MIRROR_SIGNAL_BINDING: &str = "mirror_signal";

    pub(crate) struct TestPlanSpec {
        pub include_passthrough: bool,
        pub metric_prefix: String,
        pub metric_prefix_blocklist: Vec<String>,
        pub metric_filter: MetricNameFilter,
        pub split_timestamps: bool,
        pub tag_filter_entries: Vec<MetricTagFilterEntry>,
        pub tag_value_allowlists: Vec<MetricTagValueAllowlistEntry>,
        pub window_secs: u64,
        pub counter_expiry_secs: u64,
        pub host_tags_enabled: bool,
        pub routing_allowlist: Option<(String, Vec<String>)>,
        pub include_mirror_branch: bool,
        pub mirror_enabled: bool,
    }

    impl Default for TestPlanSpec {
        fn default() -> Self {
            Self {
                include_passthrough: false,
                metric_prefix: String::new(),
                metric_prefix_blocklist: Vec::new(),
                metric_filter: MetricNameFilter::default(),
                split_timestamps: true,
                tag_filter_entries: Vec::new(),
                tag_value_allowlists: Vec::new(),
                window_secs: 10,
                counter_expiry_secs: 0,
                host_tags_enabled: false,
                routing_allowlist: None,
                include_mirror_branch: false,
                mirror_enabled: false,
            }
        }
    }

    pub(crate) fn build_test_plan(spec: &TestPlanSpec) -> MetricPlan {
        let mut b = MetricPlan::builder()
            .node(
                "src",
                Op::Source {
                    stream: STREAM_INGRESS.to_string(),
                },
            )
            .node("mapper", Op::Map { profiles: vec![] })
            .node(
                "prefix_filter",
                Op::PrefixFilter {
                    metric_prefix: spec.metric_prefix.clone(),
                    metric_prefix_blocklist: spec.metric_prefix_blocklist.clone(),
                    filter: spec.metric_filter.clone(),
                },
            )
            .node(
                "tag_filter",
                Op::TagFilter {
                    entries: spec.tag_filter_entries.clone(),
                    value_allowlists: spec.tag_value_allowlists.clone(),
                },
            )
            .node(
                "agg",
                Op::Aggregate {
                    window_duration_secs: NonZeroU64::new(spec.window_secs).unwrap(),
                    context_limit: 10_000,
                    counter_expiry_secs: spec.counter_expiry_secs,
                    flush_open_windows: true,
                    histogram: HistogramConfiguration::default(),
                },
            )
            .node(
                "hist_filter",
                Op::HistogramSuffixFilter {
                    filter: spec.metric_filter.clone(),
                    histogram_aggregates: vec![],
                    histogram_percentiles: vec![],
                },
            )
            .edge("src", "mapper")
            .edge("mapper", "prefix_filter");

        let mut merge_inputs: Vec<&str> = Vec::new();
        if spec.split_timestamps {
            b = b
                .node("split", Op::TimestampSplit)
                .edge("prefix_filter", "split")
                .edge_port("split", SPLIT_UNTIMESTAMPED_PORT, "tag_filter")
                .edge("tag_filter", "agg")
                .edge("agg", "hist_filter")
                .node("rejoin", Op::Merge)
                .edge("hist_filter", "rejoin")
                .edge_port("split", SPLIT_TIMESTAMPED_PORT, "rejoin");
            merge_inputs.push("rejoin");
        } else {
            b = b
                .edge("prefix_filter", "tag_filter")
                .edge("tag_filter", "agg")
                .edge("agg", "hist_filter");
            merge_inputs.push("hist_filter");
        }

        if spec.include_passthrough {
            b = b.node(
                "pt_src",
                Op::Source {
                    stream: STREAM_PASSTHROUGH.to_string(),
                },
            );
            merge_inputs.push("pt_src");
        }

        let mut tail = if merge_inputs.len() > 1 {
            b = b.node("all_merge", Op::Merge);
            for input in merge_inputs {
                b = b.edge(input, "all_merge");
            }
            "all_merge"
        } else {
            merge_inputs[0]
        };

        if spec.host_tags_enabled {
            b = b
                .node(
                    "host_tags",
                    Op::EnrichHostTags {
                        binding: HOST_TAGS_BINDING.to_string(),
                    },
                )
                .edge(tail, "host_tags");
            tail = "host_tags";
        }

        let has_extra_branches = spec.routing_allowlist.is_some() || spec.include_mirror_branch;
        if has_extra_branches {
            b = b
                .node("fanout", Op::Tee)
                .edge(tail, "fanout")
                .node(
                    "primary_out",
                    Op::Emit {
                        target: TARGET_PRIMARY.to_string(),
                    },
                )
                .edge("fanout", "primary_out");
            if let Some((target, names)) = &spec.routing_allowlist {
                b = b
                    .node(
                        "route_filter",
                        Op::RouteFilter {
                            kind: RouteFilterKind::Allowlist {
                                names: names.clone(),
                                prefixes: vec![],
                            },
                        },
                    )
                    .node("route_out", Op::Emit { target: target.clone() })
                    .edge("fanout", "route_filter")
                    .edge("route_filter", "route_out");
            }
            if spec.include_mirror_branch {
                b = b
                    .node(
                        "mirror_filter",
                        Op::RouteFilter {
                            kind: RouteFilterKind::Mirroring {
                                enabled: spec.mirror_enabled,
                                policy: MetricMirroring {
                                    enabled: false,
                                    allowlist: vec![],
                                },
                                signal_binding: Some(MIRROR_SIGNAL_BINDING.to_string()),
                            },
                        },
                    )
                    .node(
                        "mirror_out",
                        Op::Emit {
                            target: TARGET_MIRROR.to_string(),
                        },
                    )
                    .edge("fanout", "mirror_filter")
                    .edge("mirror_filter", "mirror_out");
            }
        } else {
            b = b
                .node(
                    "primary_out",
                    Op::Emit {
                        target: TARGET_PRIMARY.to_string(),
                    },
                )
                .edge(tail, "primary_out");
        }

        b.build()
    }
}
