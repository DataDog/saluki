//! Deterministic, end-to-end invariant tests for the lowered native metrics pipeline.
//!
//! These property tests lower randomized [`NativePipelineConfig`] values via [`lower_native_pipeline`] and execute the
//! resulting [`MetricPlan`] synchronously through [`FusedMetricEngine`] (and [`ReferenceInterpreter`] for differential
//! parity) using explicit virtual timestamps.
//!
//! When adding a new pipeline stage or cross-stage configuration flag, extend [`arb_pipeline_config`] and add an
//! invariant test here so feature interactions are exercised across configs, metric types, and flush schedules.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;

use proptest::prelude::*;
use saluki_core::data_model::{
    event::metric::{context::Context, Metric, MetricMetadata, MetricValues},
    tags::{SharedTagSet, Tag, TagSet},
};
use saluki_metric_plan::{validate_plan, FusedMetricEngine, ReferenceInterpreter, RuntimeBindings};
use saluki_transform_kernels::{
    filterlist::{compile_metric_filter, MetricNameFilter, MetricPrefixRule},
    mapper::{DogStatsDMapperProfile, DogStatsDMetricMapping},
    routing_filter::MetricMirroring,
    tag_filter::{FilterAction, MetricTagFilterEntry, MetricTagValueAllowlistEntry, TagValueMismatchAction},
};

use super::lowering::{
    lower_native_pipeline, NativePipelineConfig, RoutingPolicySpec, HOST_TAGS_BINDING, MRF_SIGNAL_BINDING,
    STREAM_DOGSTATSD, STREAM_OTLP, TARGET_AUTOSCALING_FAILOVER, TARGET_PRIMARY,
};

const TARGET_ROUTING_0: &str = "routing_0";

const METRIC_NAMES: &[&str] = &[
    "app.req",
    "app.req.avg",
    "app.req.count",
    "app.a.b",
    "app.mapped",
    "blocked",
    "secret.x",
    "secret.allow",
    "route.me",
    "mrf.allowed",
    "autoscale.cpu",
];

const TAG_POOL: &[&str] = &["env:prod", "env:dev", "drop_me:1", "region:us", "region:eu", "k:v"];

#[derive(Clone, Copy, Debug)]
enum InputKind {
    Counter,
    Gauge,
    Set,
    Histogram,
    Distribution,
}

#[derive(Clone, Debug)]
struct InputMetric {
    stream_otlp: bool,
    name_idx: usize,
    tags_mask: u8,
    kind: InputKind,
    val: i32,
}

#[derive(Clone, Debug)]
enum TimelineStep {
    Ingest { dt: u64, metric: InputMetric },
    Flush { dt: u64 },
    ReloadBindings { host_tags_active: bool, mrf_mode: u8 },
}

fn arb_input_kind(allow_histogram: bool) -> impl Strategy<Value = InputKind> {
    if allow_histogram {
        prop_oneof![
            Just(InputKind::Counter),
            Just(InputKind::Gauge),
            Just(InputKind::Set),
            Just(InputKind::Histogram),
            Just(InputKind::Distribution),
        ]
        .boxed()
    } else {
        prop_oneof![
            Just(InputKind::Counter),
            Just(InputKind::Gauge),
            Just(InputKind::Set),
            Just(InputKind::Distribution),
        ]
        .boxed()
    }
}

fn arb_input_metric(allow_histogram: bool) -> impl Strategy<Value = InputMetric> {
    (
        any::<bool>(),
        0usize..METRIC_NAMES.len(),
        0u8..64u8,
        arb_input_kind(allow_histogram),
        -100i32..=100i32,
    )
        .prop_map(|(stream_otlp, name_idx, tags_mask, kind, val)| InputMetric {
            stream_otlp,
            name_idx,
            tags_mask,
            kind,
            val,
        })
}

fn arb_timeline(allow_histogram: bool) -> impl Strategy<Value = Vec<TimelineStep>> {
    let step = prop_oneof![
        6 => (0u64..=12, arb_input_metric(allow_histogram)).prop_map(|(dt, metric)| TimelineStep::Ingest { dt, metric }),
        2 => (0u64..=12).prop_map(|dt| TimelineStep::Flush { dt }),
        1 => (any::<bool>(), 0u8..=2).prop_map(|(host_tags_active, mrf_mode)| TimelineStep::ReloadBindings {
            host_tags_active,
            mrf_mode,
        }),
    ];
    prop::collection::vec(step, 2..=18)
}

#[derive(Clone, Debug)]
struct FilterKnobs {
    enable_mapper: bool,
    enable_prefix: bool,
    enable_prefix_blocklist: bool,
    enable_metric_filter: bool,
    no_aggregation_pipeline: bool,
    enable_tag_filter: bool,
    enable_tag_value_allowlist: bool,
}

#[derive(Clone, Debug)]
struct AggregateAndRoutingKnobs {
    window_secs: u64,
    counter_expiry_secs: u64,
    flush_open_windows: bool,
    histogram_copy_to_distribution: bool,
    histogram_copy_prefix: bool,
    otlp_passthrough: bool,
    host_tags_enabled: bool,
    routing_enabled: bool,
    mrf_enabled: bool,
    autoscaling_enabled: bool,
}

fn build_config(filters: FilterKnobs, routing: AggregateAndRoutingKnobs) -> NativePipelineConfig {
    let mut cfg = NativePipelineConfig::default();

    if filters.enable_mapper {
        cfg.mapper_profiles = vec![DogStatsDMapperProfile {
            name: "p1".to_string(),
            prefix: "app.".to_string(),
            mappings: vec![DogStatsDMetricMapping {
                metric_match: "app.*.*".to_string(),
                name: "app.mapped".to_string(),
                tags: [("part".to_string(), "$1".to_string())].into_iter().collect(),
                ..Default::default()
            }],
        }];
    }

    if filters.enable_prefix {
        cfg.metric_prefix = "pfx.".to_string();
        if filters.enable_prefix_blocklist {
            cfg.metric_prefix_blocklist = vec!["app.".to_string(), "route.".to_string()];
        }
    }

    if filters.enable_metric_filter {
        cfg.metric_filter = MetricNameFilter {
            values: vec![
                "blocked".to_string(),
                "pfx.blocked".to_string(),
                "dist.blocked".to_string(),
                "dist.pfx.blocked".to_string(),
            ],
            match_prefix: false,
            prefix_rules: vec![MetricPrefixRule {
                prefix: "secret.".to_string(),
                except_prefix: Vec::new(),
                except_exact: vec!["secret.allow".to_string()],
            }],
        };
    }

    cfg.no_aggregation_pipeline = filters.no_aggregation_pipeline;

    if filters.enable_tag_filter {
        cfg.tag_filter_entries = vec![MetricTagFilterEntry {
            metric_name: "app.req".to_string(),
            action: FilterAction::Exclude,
            tags: vec!["drop_me".to_string()],
        }];
    }

    if filters.enable_tag_value_allowlist {
        cfg.tag_value_allowlists = vec![MetricTagValueAllowlistEntry {
            metric_prefix: "app.req".to_string(),
            tag_name: "region".to_string(),
            values: vec!["us".to_string()],
            on_miss: TagValueMismatchAction::Replace,
            replacement: "other".to_string(),
        }];
    }

    cfg.aggregate_window_duration_secs = NonZeroU64::new(routing.window_secs).expect("window_secs is non-zero");
    cfg.aggregate_counter_expiry_secs = routing.counter_expiry_secs;
    cfg.aggregate_flush_open_windows = routing.flush_open_windows;
    cfg.histogram_copy_to_distribution = routing.histogram_copy_to_distribution;
    if routing.histogram_copy_prefix {
        cfg.histogram_copy_to_distribution_prefix = "dist.".to_string();
    }

    if routing.otlp_passthrough {
        cfg.passthrough_streams = vec![STREAM_OTLP.to_string()];
    }

    cfg.host_tags_enabled = routing.host_tags_enabled;

    if routing.routing_enabled {
        cfg.routing_policies = vec![RoutingPolicySpec {
            target: TARGET_ROUTING_0.to_string(),
            metric_allowlist: vec!["route.me".to_string()],
            metric_prefix_allowlist: vec!["app.".to_string()],
        }];
    }

    if routing.mrf_enabled {
        cfg.mrf_branch_configured = true;
        cfg.mrf_enabled = true;
        cfg.mrf_mirroring = MetricMirroring {
            enabled: true,
            allowlist: vec!["mrf.allowed".to_string()],
        };
    }

    if routing.autoscaling_enabled {
        cfg.autoscaling_failover_enabled = true;
        cfg.autoscaling_failover_metrics = vec!["autoscale.cpu".to_string()];
    }

    cfg
}

prop_compose! {
    fn arb_filter_knobs()(
        enable_mapper in any::<bool>(),
        enable_prefix in any::<bool>(),
        enable_prefix_blocklist in any::<bool>(),
        enable_metric_filter in any::<bool>(),
        no_aggregation_pipeline in any::<bool>(),
        enable_tag_filter in any::<bool>(),
        enable_tag_value_allowlist in any::<bool>(),
    ) -> FilterKnobs {
        FilterKnobs {
            enable_mapper,
            enable_prefix,
            enable_prefix_blocklist,
            enable_metric_filter,
            no_aggregation_pipeline,
            enable_tag_filter,
            enable_tag_value_allowlist,
        }
    }
}

prop_compose! {
    fn arb_aggregate_and_routing_knobs()(
        window_secs in prop_oneof![Just(5u64), Just(10u64), Just(15u64)],
        counter_expiry_secs in prop_oneof![Just(0u64), Just(30u64)],
        flush_open_windows in any::<bool>(),
        histogram_copy_to_distribution in any::<bool>(),
        histogram_copy_prefix in any::<bool>(),
        otlp_passthrough in any::<bool>(),
        host_tags_enabled in any::<bool>(),
        routing_enabled in any::<bool>(),
        mrf_enabled in any::<bool>(),
        autoscaling_enabled in any::<bool>(),
    ) -> AggregateAndRoutingKnobs {
        AggregateAndRoutingKnobs {
            window_secs,
            counter_expiry_secs,
            flush_open_windows,
            histogram_copy_to_distribution,
            histogram_copy_prefix,
            otlp_passthrough,
            host_tags_enabled,
            routing_enabled,
            mrf_enabled,
            autoscaling_enabled,
        }
    }
}

fn arb_pipeline_config() -> impl Strategy<Value = NativePipelineConfig> {
    (arb_filter_knobs(), arb_aggregate_and_routing_knobs())
        .prop_map(|(filters, routing)| build_config(filters, routing))
}

fn build_untimestamped_metric(input: &InputMetric) -> Metric {
    let mut tags = TagSet::default();
    for (idx, tag) in TAG_POOL.iter().enumerate() {
        if (input.tags_mask & (1 << idx)) != 0 {
            tags.insert_tag(Tag::from(*tag));
        }
    }
    let ctx = Context::from_parts(METRIC_NAMES[input.name_idx], tags);
    let values = match input.kind {
        InputKind::Counter => MetricValues::counter(f64::from(input.val)),
        InputKind::Gauge => MetricValues::gauge(f64::from(input.val)),
        InputKind::Set => {
            let member = format!("v{}", input.val);
            MetricValues::set(member.as_str())
        }
        InputKind::Histogram => MetricValues::histogram(f64::from(input.val)),
        InputKind::Distribution => MetricValues::distribution(f64::from(input.val)),
    };
    Metric::from_parts(ctx, values, MetricMetadata::default())
}

fn make_bindings(host_tags_active: bool, mrf_mode: u8) -> RuntimeBindings {
    let mut bindings = RuntimeBindings::default();
    if host_tags_active {
        let mut tags = TagSet::default();
        tags.insert_tag(Tag::from("env:prod"));
        tags.insert_tag(Tag::from("host_tag:v1"));
        bindings = bindings.with_host_tags(HOST_TAGS_BINDING, SharedTagSet::from(tags));
    }
    let mirroring = match mrf_mode {
        0 => MetricMirroring {
            enabled: false,
            allowlist: Vec::new(),
        },
        1 => MetricMirroring {
            enabled: true,
            allowlist: Vec::new(),
        },
        _ => MetricMirroring {
            enabled: true,
            allowlist: vec!["mrf.allowed".to_string()],
        },
    };
    bindings.with_mirroring_signal(MRF_SIGNAL_BINDING, mirroring)
}

fn extract_points(metric: &Metric) -> Vec<(u64, &'static str, bool)> {
    let mut out = Vec::new();
    match metric.values() {
        MetricValues::Counter(pts) => {
            for (ts, v) in pts {
                out.push((ts.map_or(0, NonZeroU64::get), "counter", !v.is_finite()));
            }
        }
        MetricValues::Rate(pts, _) => {
            for (ts, v) in pts {
                out.push((ts.map_or(0, NonZeroU64::get), "rate", !v.is_finite()));
            }
        }
        MetricValues::Gauge(pts) => {
            for (ts, v) in pts {
                out.push((ts.map_or(0, NonZeroU64::get), "gauge", !v.is_finite()));
            }
        }
        MetricValues::Set(pts) => {
            for (ts, v) in pts {
                out.push((ts.map_or(0, NonZeroU64::get), "set", !v.is_finite()));
            }
        }
        MetricValues::Histogram(pts) => {
            for (ts, _) in pts {
                out.push((ts.map_or(0, NonZeroU64::get), "histogram", false));
            }
        }
        MetricValues::Distribution(pts) => {
            for (ts, sketch) in pts {
                let non_finite = sketch.min().is_some_and(|x| !x.is_finite())
                    || sketch.max().is_some_and(|x| !x.is_finite())
                    || sketch.avg().is_some_and(|x| !x.is_finite());
                out.push((ts.map_or(0, NonZeroU64::get), "distribution", non_finite));
            }
        }
    }
    out
}

fn sorted_tags(metric: &Metric) -> Vec<String> {
    let mut tags: Vec<String> = metric.context().tags().into_iter().map(|t| t.to_string()).collect();
    tags.sort();
    tags
}

fn backend_tag_set(metric: &Metric) -> BTreeSet<String> {
    metric.context().tags().into_iter().map(|t| t.to_string()).collect()
}

fn assert_multiset_eq(fused: &[(String, Metric)], interp: &[(String, Metric)]) -> Result<(), String> {
    if fused.len() != interp.len() {
        return Err(format!(
            "emitted metric count mismatch: fused={} vs interp={}",
            fused.len(),
            interp.len()
        ));
    }
    let mut used = vec![false; interp.len()];
    for (ft, fm) in fused {
        let ftags = sorted_tags(fm);
        let pos = interp.iter().enumerate().position(|(i, (it, im))| {
            !used[i]
                && ft == it
                && fm.context().name() == im.context().name()
                && ftags == sorted_tags(im)
                && fm.values() == im.values()
        });
        match pos {
            Some(i) => used[i] = true,
            None => {
                return Err(format!(
                    "fused metric on target {ft} ({}) missing from ReferenceInterpreter output",
                    fm.context().name()
                ));
            }
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// No metric entering through DogStatsD that matches `metric_filter` may ever be emitted to `primary`, regardless
    /// of metric type, mapper rewrites, prefixing, histogram suffix expansion, or `histogram_copy_to_distribution`.
    #[test]
    fn invariant_no_blocked_metric_is_ever_emitted(
        mut cfg in arb_pipeline_config(),
        steps in arb_timeline(true),
    ) {
        // Ensure DogStatsD-only inputs so passthrough OTLP streams (which intentionally bypass DogStatsD's
        // filterlist) are not conflated with the DogStatsD filterlist invariant.
        cfg.passthrough_streams.clear();
        let (blocklist, _) = compile_metric_filter(&cfg.metric_filter);

        let plan = lower_native_pipeline(&cfg);
        let validated = validate_plan(&plan).expect("lowered plan must validate");
        let bindings = make_bindings(cfg.host_tags_enabled, 2);
        let mut engine = FusedMetricEngine::compile(&validated, bindings).expect("fused engine must compile");

        let dsd_idx = engine.stream_index(STREAM_DOGSTATSD).expect("dogstatsd stream");
        let target_names: Vec<String> = engine.target_names().to_vec();
        let mut t = 1_000u64;

        let check_no_blocked = |emitted: &[(String, Metric)]| -> Result<(), TestCaseError> {
            for (target, metric) in emitted {
                if target != TARGET_PRIMARY {
                    continue;
                }
                let name = metric.context().name();
                prop_assert!(
                    !blocklist.contains(name),
                    "leaked blocked metric {name:?} ({:?}) past metric_filterlist",
                    metric.values()
                );
            }
            Ok(())
        };

        for step in &steps {
            let mut emitted: Vec<(String, Metric)> = Vec::new();
            match step {
                TimelineStep::Ingest { dt, metric } => {
                    t += dt;
                    engine.ingest(dsd_idx, t, [build_untimestamped_metric(metric)], |tid, out| {
                        emitted.push((target_names[tid].clone(), out));
                    });
                }
                TimelineStep::Flush { dt } => {
                    t += dt;
                    engine.flush(t, false, |tid, out| {
                        emitted.push((target_names[tid].clone(), out));
                    });
                }
                TimelineStep::ReloadBindings {
                    host_tags_active,
                    mrf_mode,
                } => {
                    engine.set_bindings(make_bindings(*host_tags_active && cfg.host_tags_enabled, *mrf_mode));
                }
            }
            check_no_blocked(&emitted)?;
        }

        let final_t = t + cfg.aggregate_window_duration_secs.get();
        let mut final_emitted: Vec<(String, Metric)> = Vec::new();
        engine.flush(final_t, true, |tid, out| {
            final_emitted.push((target_names[tid].clone(), out));
        });
        check_no_blocked(&final_emitted)?;
    }

    /// Core non-timestamped DogStatsD pipeline (`Mapper -> PrefixFilter -> [TimestampSplit] -> TagFilter -> Aggregate
    /// -> PostAggFilter`) must never emit two separate points to `primary` with the same
    /// `(metric_name, tag_set, timestamp)` (which would cause a backend last-write-wins overwrite).
    #[test]
    fn invariant_no_backend_lww_collisions_on_core_untimestamped_pipeline(
        mut cfg in arb_pipeline_config(),
        steps in arb_timeline(false),
    ) {
        cfg.host_tags_enabled = false;
        cfg.histogram_copy_to_distribution = false;
        cfg.passthrough_streams.clear();

        let plan = lower_native_pipeline(&cfg);
        let validated = validate_plan(&plan).expect("lowered plan must validate");
        let mut engine = FusedMetricEngine::compile(&validated, RuntimeBindings::default())
            .expect("fused engine must compile");
        let dsd_idx = engine.stream_index(STREAM_DOGSTATSD).expect("dogstatsd stream");
        let target_names: Vec<String> = engine.target_names().to_vec();

        let mut seen: BTreeMap<(String, BTreeSet<String>, u64), &'static str> = BTreeMap::new();
        let mut t = 1_000u64;

        for step in &steps {
            let mut emitted: Vec<(String, Metric)> = Vec::new();
            match step {
                TimelineStep::Ingest { dt, metric } => {
                    t += dt;
                    engine.ingest(dsd_idx, t, [build_untimestamped_metric(metric)], |tid, out| {
                        emitted.push((target_names[tid].clone(), out));
                    });
                }
                TimelineStep::Flush { dt } => {
                    t += dt;
                    engine.flush(t, false, |tid, out| {
                        emitted.push((target_names[tid].clone(), out));
                    });
                }
                TimelineStep::ReloadBindings { .. } => {}
            }

            for (target, metric) in emitted {
                if target != TARGET_PRIMARY {
                    continue;
                }
                let name = metric.context().name().to_string();
                let tags = backend_tag_set(&metric);
                for (pt_ts, kind, _) in extract_points(&metric) {
                    let key = (name.clone(), tags.clone(), pt_ts);
                    prop_assert!(
                        !seen.contains_key(&key),
                        "backend LWW collision on ({name:?}, {tags:?}, ts={pt_ts}): first={}, second={kind}",
                        seen.get(&key).copied().unwrap_or("unknown")
                    );
                    seen.insert(key, kind);
                }
            }
        }

        let final_t = t + cfg.aggregate_window_duration_secs.get();
        let mut final_emitted: Vec<(String, Metric)> = Vec::new();
        engine.flush(final_t, true, |tid, out| {
            final_emitted.push((target_names[tid].clone(), out));
        });
        for (target, metric) in final_emitted {
            if target != TARGET_PRIMARY {
                continue;
            }
            let name = metric.context().name().to_string();
            let tags = backend_tag_set(&metric);
            for (pt_ts, kind, _) in extract_points(&metric) {
                let key = (name.clone(), tags.clone(), pt_ts);
                prop_assert!(
                    !seen.contains_key(&key),
                    "backend LWW collision at shutdown on ({name:?}, {tags:?}, ts={pt_ts}): first={}, second={kind}",
                    seen.get(&key).copied().unwrap_or("unknown")
                );
                seen.insert(key, kind);
            }
        }
    }

    /// Finite non-timestamped inputs through the full native pipeline must never emit non-finite values, zero
    /// timestamps, or future timestamps beyond the flush cutoff, and routing/autoscaling targets must never emit
    /// metrics outside their configured allowlists.
    #[test]
    fn invariant_values_timestamps_and_routing_allowlists(
        cfg in arb_pipeline_config(),
        steps in arb_timeline(true),
    ) {
        let plan = lower_native_pipeline(&cfg);
        let validated = validate_plan(&plan).expect("lowered plan must validate");
        let bindings = make_bindings(cfg.host_tags_enabled, 2);
        let mut engine = FusedMetricEngine::compile(&validated, bindings).expect("fused engine must compile");

        let dsd_idx = engine.stream_index(STREAM_DOGSTATSD).expect("dogstatsd stream");
        let target_names: Vec<String> = engine.target_names().to_vec();
        let mut t = 1_000u64;

        let check_emitted = |emitted: &[(String, Metric)], cutoff: u64| -> Result<(), TestCaseError> {
            for (target, metric) in emitted {
                let name = metric.context().name();
                if target == TARGET_ROUTING_0 {
                    prop_assert!(
                        name == "route.me" || name.starts_with("app."),
                        "routing_0 emitted disallowed metric {name:?}"
                    );
                }
                if target == TARGET_AUTOSCALING_FAILOVER {
                    prop_assert_eq!(
                        name,
                        "autoscale.cpu",
                        "autoscaling_failover emitted disallowed metric"
                    );
                }
                for (pt_ts, kind, non_finite) in extract_points(metric) {
                    prop_assert!(!non_finite, "non-finite emitted value on {name:?} ({kind})");
                    prop_assert!(pt_ts > 0, "zero timestamp emitted on {name:?} ({kind})");
                    prop_assert!(
                        pt_ts <= cutoff,
                        "future timestamp {pt_ts} > cutoff {cutoff} on {name:?} ({kind})"
                    );
                }
            }
            Ok(())
        };

        for step in &steps {
            let mut emitted: Vec<(String, Metric)> = Vec::new();
            match step {
                TimelineStep::Ingest { dt, metric } => {
                    t += dt;
                    engine.ingest(dsd_idx, t, [build_untimestamped_metric(metric)], |tid, out| {
                        emitted.push((target_names[tid].clone(), out));
                    });
                }
                TimelineStep::Flush { dt } => {
                    t += dt;
                    engine.flush(t, false, |tid, out| {
                        emitted.push((target_names[tid].clone(), out));
                    });
                }
                TimelineStep::ReloadBindings {
                    host_tags_active,
                    mrf_mode,
                } => {
                    engine.set_bindings(make_bindings(*host_tags_active && cfg.host_tags_enabled, *mrf_mode));
                }
            }
            check_emitted(&emitted, t)?;
        }

        let final_t = t + cfg.aggregate_window_duration_secs.get();
        let mut final_emitted: Vec<(String, Metric)> = Vec::new();
        engine.flush(final_t, true, |tid, out| {
            final_emitted.push((target_names[tid].clone(), out));
        });
        check_emitted(&final_emitted, final_t)?;
    }

    /// `FusedMetricEngine` (which runs `optimize_plan`) must match `ReferenceInterpreter` (non-optimized) on every
    /// ingest, flush, and live `set_bindings` reload across randomized native pipeline configurations.
    #[test]
    fn invariant_fused_engine_matches_reference_interpreter(
        cfg in arb_pipeline_config(),
        steps in arb_timeline(true),
    ) {
        let plan = lower_native_pipeline(&cfg);
        let validated = validate_plan(&plan).expect("lowered plan must validate");
        let init_bindings = make_bindings(cfg.host_tags_enabled, 2);

        let mut fused = FusedMetricEngine::compile(&validated, init_bindings.clone()).expect("fused compile");
        let mut interp = ReferenceInterpreter::new(&validated, init_bindings).expect("interp compile");

        let dsd_idx = fused.stream_index(STREAM_DOGSTATSD).expect("dogstatsd stream");
        let otlp_idx = fused.stream_index(STREAM_OTLP);
        let target_names: Vec<String> = fused.target_names().to_vec();
        let mut t = 1_000u64;

        for step in &steps {
            match step {
                TimelineStep::ReloadBindings {
                    host_tags_active,
                    mrf_mode,
                } => {
                    let nb = make_bindings(*host_tags_active && cfg.host_tags_enabled, *mrf_mode);
                    fused.set_bindings(nb.clone());
                    interp.set_bindings(nb);
                }
                TimelineStep::Ingest { dt, metric } => {
                    t += dt;
                    let use_otlp = metric.stream_otlp && otlp_idx.is_some();
                    let (stream_name, stream_idx) = if use_otlp {
                        (STREAM_OTLP, otlp_idx.expect("checked Some"))
                    } else {
                        (STREAM_DOGSTATSD, dsd_idx)
                    };

                    let mut fused_out: Vec<(String, Metric)> = Vec::new();
                    fused.ingest(stream_idx, t, [build_untimestamped_metric(metric)], |tid, out| {
                        fused_out.push((target_names[tid].clone(), out));
                    });

                    let interp_out: Vec<(String, Metric)> = interp
                        .ingest(stream_name, t, vec![build_untimestamped_metric(metric)])
                        .expect("interp ingest")
                        .into_iter()
                        .flat_map(|(k, ms)| ms.into_iter().map(move |m| (k.clone(), m)))
                        .collect();

                    prop_assert!(
                        assert_multiset_eq(&fused_out, &interp_out).is_ok(),
                        "ingest parity mismatch: {:?}",
                        assert_multiset_eq(&fused_out, &interp_out)
                    );
                }
                TimelineStep::Flush { dt } => {
                    t += dt;
                    let mut fused_out: Vec<(String, Metric)> = Vec::new();
                    fused.flush(t, false, |tid, out| {
                        fused_out.push((target_names[tid].clone(), out));
                    });

                    let interp_out: Vec<(String, Metric)> = interp
                        .flush(t, false)
                        .into_iter()
                        .flat_map(|(k, ms)| ms.into_iter().map(move |m| (k.clone(), m)))
                        .collect();

                    prop_assert!(
                        assert_multiset_eq(&fused_out, &interp_out).is_ok(),
                        "flush parity mismatch: {:?}",
                        assert_multiset_eq(&fused_out, &interp_out)
                    );
                }
            }
        }

        let final_t = t + cfg.aggregate_window_duration_secs.get();
        let mut fused_out: Vec<(String, Metric)> = Vec::new();
        fused.flush(final_t, true, |tid, out| {
            fused_out.push((target_names[tid].clone(), out));
        });
        let interp_out: Vec<(String, Metric)> = interp
            .flush(final_t, true)
            .into_iter()
            .flat_map(|(k, ms)| ms.into_iter().map(move |m| (k.clone(), m)))
            .collect();

        prop_assert!(
            assert_multiset_eq(&fused_out, &interp_out).is_ok(),
            "shutdown flush parity mismatch: {:?}",
            assert_multiset_eq(&fused_out, &interp_out)
        );
    }
}
