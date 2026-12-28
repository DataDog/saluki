//! Lowers ADP's typed [`SalukiConfiguration`] into a [`MetricPlan`] and renders `explain` output.

pub mod lowering;

use std::{fmt::Write as _, sync::Arc};

use agent_data_plane_config::SalukiConfiguration;
use saluki_components::{
    config::{AutoscalingFailoverConfiguration, ClusterAgentConfiguration, MetricsEndpointRoutingConfiguration},
    sources::OtlpRoute,
    transforms::MetricRegionConfiguration,
};
use saluki_core::data_model::event::metric::{Metric, MetricOrigin};
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use saluki_metric_plan::{explain_plan, optimize_plan, validate_plan, MetricPlan, RuntimeBindings, TelemetryContract};
use saluki_transform_kernels::mapper::MapperKernel;
use tracing::warn;

use self::lowering::{
    lower_native_pipeline, NativePipelineConfig, RoutingPolicySpec, STREAM_CHECKS, STREAM_DOGSTATSD, STREAM_LIVENESS,
    STREAM_OTLP, STREAM_TRACE_NORMALIZER, STREAM_TRACE_SAMPLER,
};
use crate::{
    component_inputs::{
        dogstatsd_mapper_profiles, metric_mirroring, metric_name_filter, mrf_configuration, tag_filter_entries,
        tag_value_allowlist,
    },
    config::{DataPlaneConfiguration, OtlpPlan},
    telemetry_names::data_plane_telemetry_name,
};

/// Translates `config` and resolved `otlp` routes into a model-independent [`NativePipelineConfig`].
pub fn native_pipeline_config(
    config: &SalukiConfiguration, otlp: &OtlpPlan,
) -> Result<NativePipelineConfig, GenericError> {
    let dp = DataPlaneConfiguration::from_configuration(config);
    let shared = &config.shared;
    let dsd = &config.domains.dogstatsd;
    let aggregation = &dsd.aggregation;
    let histogram = &shared.metrics_encoding.histogram;

    let mut passthrough_streams = Vec::new();
    if !dp.standalone_mode() {
        passthrough_streams.push(STREAM_LIVENESS.to_string());
    }
    if dp.checks_enabled() {
        passthrough_streams.push(STREAM_CHECKS.to_string());
    }
    if matches!(otlp.routes().metrics, OtlpRoute::Internal) {
        passthrough_streams.push(STREAM_OTLP.to_string());
    }
    if dp.native_trace_intake_enabled() {
        passthrough_streams.push(STREAM_TRACE_NORMALIZER.to_string());
    }
    if dp.traces_pipeline_required(otlp) {
        passthrough_streams.push(STREAM_TRACE_SAMPLER.to_string());
    }

    let mapper_profiles = dogstatsd_mapper_profiles(&dsd.mapper);

    // Like the Datadog Agent and native `DogStatsDMapperConfiguration`, an invalid profile or mapping disables metric
    // mapping rather than failing ADP startup.
    let mapper_profiles = if !mapper_profiles.is_empty() {
        match MapperKernel::compile(&mapper_profiles) {
            Ok(_) => mapper_profiles,
            Err(e) => {
                warn!("Could not create metric mapper: {}", e);
                Vec::new()
            }
        }
    } else {
        mapper_profiles
    };

    let endpoint_routing = MetricsEndpointRoutingConfiguration::new(
        &config.domains.metrics_endpoint_routing.metric_allowlists,
        &config.domains.metrics_endpoint_routing.metric_prefix_allowlists,
        &shared.endpoints.primary_endpoint(),
        &shared.endpoints.additional_endpoints,
    )?;

    let routing_policies = endpoint_routing
        .policy_groups()
        .iter()
        .enumerate()
        .map(|(index, group)| RoutingPolicySpec {
            target: format!("routing_{index}"),
            metric_allowlist: group.metric_allowlist.clone(),
            metric_prefix_allowlist: group.metric_prefix_allowlist.clone(),
        })
        .collect();

    let mrf_cfg = mrf_configuration(&config.domains.multi_region_failover);
    let mrf_branch_configured = mrf_cfg.metrics_endpoint_override().is_some();

    let af_cfg = AutoscalingFailoverConfiguration::new(
        shared.autoscaling_failover.enabled,
        shared.autoscaling_failover.metrics.clone(),
    );
    let ca_cfg = ClusterAgentConfiguration {
        enabled: shared.cluster_agent.enabled,
        url: shared.cluster_agent.url.clone(),
        auth_token: shared.cluster_agent.auth_token.clone(),
        kubernetes_service_name: shared.cluster_agent.kubernetes_service_name.clone(),
    };
    let autoscaling_failover_enabled = af_cfg.is_branch_requested() && ca_cfg.endpoint_and_token().is_some();

    Ok(NativePipelineConfig {
        dogstatsd_enabled: dp.dogstatsd_enabled(),
        passthrough_streams,
        mapper_profiles,
        metric_prefix: dsd.prefix_filter.metric_namespace.clone(),
        metric_prefix_blocklist: dsd.prefix_filter.metric_namespace_blocklist.clone(),
        metric_filter: metric_name_filter(&dsd.metric_filter),
        no_aggregation_pipeline: aggregation.no_aggregation_pipeline,
        tag_filter_entries: tag_filter_entries(&dsd.tag_filterlist),
        tag_value_allowlists: tag_value_allowlist(&dsd.tag_value_allowlist),
        aggregate_window_duration_secs: aggregation.window_duration_seconds,
        aggregate_context_limit: aggregation.context_limit,
        aggregate_counter_expiry_secs: aggregation.counter_expiry_seconds.unwrap_or(0),
        aggregate_flush_open_windows: aggregation.flush_open_windows,
        histogram_aggregates: histogram.aggregates.clone(),
        histogram_percentiles: histogram.percentiles.clone(),
        histogram_copy_to_distribution: histogram.copy_to_distribution,
        histogram_copy_to_distribution_prefix: histogram.copy_to_distribution_prefix.clone(),
        client_telemetry_enabled: dp.dogstatsd_enabled(),
        host_tags_enabled: !dp.standalone_mode() && !shared.tags.expected_tags_duration.is_zero(),
        routing_policies,
        mrf_branch_configured,
        mrf_enabled: mrf_cfg.is_enabled(),
        mrf_mirroring: metric_mirroring(&config.domains.multi_region_failover.metric_mirroring),
        autoscaling_failover_enabled,
        autoscaling_failover_metrics: af_cfg.metrics().to_vec(),
    })
}

/// Lowers `config` and resolved `otlp` routes into a complete, standalone [`MetricPlan`].
pub fn lower_from_saluki_config(config: &SalukiConfiguration, otlp: &OtlpPlan) -> Result<MetricPlan, GenericError> {
    let native = native_pipeline_config(config, otlp)?;
    Ok(lower_native_pipeline(&native))
}

/// Liveness metric emitted by ADP's liveness source into the metrics topology. Checked by `explain-metric-plan`
/// (scoped to the `liveness` stream) to warn if a downstream route filter would accidentally drop it.
fn default_internal_telemetry() -> TelemetryContract {
    TelemetryContract::new(
        "liveness_telemetry",
        vec![data_plane_telemetry_name!("running").to_string()],
    )
    .for_stream(STREAM_LIVENESS)
}

/// Renders either the human-readable `explain` report or pretty-printed JSON for the lowered metric plan.
///
/// By default (`raw == false`), static dead-node optimization is applied before rendering so the output shows the
/// plan after dead-node optimization, along with an `Optimization:` summary of pruned nodes. Pass `raw == true` to
/// inspect the pre-optimization lowered plan.
pub fn render_plan_explanation(
    config: &SalukiConfiguration, otlp: &OtlpPlan, as_json: bool, raw: bool,
) -> Result<String, GenericError> {
    let raw_plan = lower_from_saluki_config(config, otlp)?;
    let (plan, opt_report) = if raw {
        (raw_plan, None)
    } else {
        match validate_plan(&raw_plan) {
            Ok(validated) => {
                let (opt, report) = optimize_plan(&validated);
                (opt.into_plan(), Some(report))
            }
            Err(_) => (raw_plan, None),
        }
    };
    if as_json {
        plan.to_json_pretty()
            .error_context("Failed to serialize lowered metric plan as JSON.")
    } else {
        let mut rendered = explain_plan(&plan, &[default_internal_telemetry()]);
        if let Some(report) = opt_report {
            let _ = writeln!(rendered, "\nOptimization:");
            if report.eliminated_nodes.is_empty() && report.folded_drops.is_empty() {
                let _ = writeln!(rendered, "  no nodes eliminated or folded");
            } else {
                if !report.eliminated_nodes.is_empty() {
                    let names: Vec<&str> = report.eliminated_nodes.iter().map(|n| n.as_str()).collect();
                    let _ = writeln!(rendered, "  eliminated ({}): {}", names.len(), names.join(", "));
                }
                if !report.folded_drops.is_empty() {
                    let names: Vec<&str> = report.folded_drops.iter().map(|n| n.as_str()).collect();
                    let _ = writeln!(rendered, "  folded to drop ({}): {}", names.len(), names.join(", "));
                }
            }
        }
        Ok(rendered)
    }
}

/// Lowers and validates `config` and resolved `otlp` routes into a boot-time [`MetricRegionConfiguration`] hosting
/// the single fused region, alongside the lowered [`MetricPlan`] (for reuse as a fallback during live reloads).
pub fn build_metric_region_configuration(
    config: &SalukiConfiguration, otlp: &OtlpPlan, bindings: RuntimeBindings,
) -> Result<(MetricRegionConfiguration, MetricPlan), GenericError> {
    let native = native_pipeline_config(config, otlp)?;
    let plan = lower_native_pipeline(&native);
    let validated = validate_plan(&plan).map_err(|errors| {
        let messages: Vec<String> = errors.into_iter().map(|e| e.to_string()).collect();
        generic_error!(
            "Failed to validate lowered programmable metrics plan: {}",
            messages.join("; ")
        )
    })?;

    let default_stream = if native.dogstatsd_enabled {
        STREAM_DOGSTATSD.to_string()
    } else {
        native
            .passthrough_streams
            .first()
            .cloned()
            .unwrap_or_else(|| "empty".to_string())
    };

    let mut region = MetricRegionConfiguration::new(
        validated,
        default_stream,
        config.domains.dogstatsd.aggregation.flush_interval,
    )
    .with_bindings(bindings);

    // When both DogStatsD and passthrough sources (OTLP, checks, liveness, trace normalizer/sampler) feed the single
    // fused region (Saluki's `Transform` currently exposes a single input consumer), route DogStatsD-ingested metrics
    // (which emit `MetricOrigin::OriginMetadata`, covering both `dogstatsd()` and `jmx_check(...)`) into the
    // aggregation branch and all other metrics (`None` or `MetricOrigin::SourceType`) into the passthrough branch.
    if native.dogstatsd_enabled && !native.passthrough_streams.is_empty() {
        let passthrough_stream: &'static str = match native.passthrough_streams[0].as_str() {
            STREAM_LIVENESS => STREAM_LIVENESS,
            STREAM_CHECKS => STREAM_CHECKS,
            STREAM_OTLP => STREAM_OTLP,
            STREAM_TRACE_NORMALIZER => STREAM_TRACE_NORMALIZER,
            STREAM_TRACE_SAMPLER => STREAM_TRACE_SAMPLER,
            _ => STREAM_DOGSTATSD,
        };
        region = region.with_stream_classifier(Arc::new(move |metric: &Metric| {
            if matches!(metric.metadata().origin(), Some(MetricOrigin::OriginMetadata { .. })) {
                STREAM_DOGSTATSD
            } else {
                passthrough_stream
            }
        }));
    }

    Ok((region, plan))
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, num::NonZeroUsize, time::Duration};

    use agent_data_plane_config::domains::dogstatsd::{
        FilterAction as ConfigFilterAction, MapperProfile, MetricMapping, MetricPrefixRule as ConfigMetricPrefixRule,
        MetricTagFilterEntry as ConfigTagFilterEntry, MetricTagValueAllowlistEntry as ConfigTagValueAllowlistEntry,
        TagValueMismatchAction as ConfigTagValueMismatchAction,
    };
    use saluki_common::sync::live::Live;
    use saluki_components::transforms::{
        aggregate_context_snapshot_channel, AggregateConfiguration, DogStatsDMapperConfiguration,
        HistogramConfiguration,
    };
    use saluki_core::{
        components::{
            test_util::{Output, TestComponentDriver},
            transforms::SynchronousTransformBuilder as _,
            BuildContext,
        },
        data_model::event::{
            metric::{context::Context, Metric, MetricValues},
            Event,
        },
        topology::EventsBuffer,
    };
    use saluki_metric_plan::{validate_plan, ReferenceInterpreter, RuntimeBindings};

    use super::{
        lowering::{HOST_TAGS_BINDING, MRF_SIGNAL_BINDING, STREAM_DOGSTATSD, TARGET_PRIMARY},
        *,
    };
    use crate::components::{
        dogstatsd_no_agg_split::DogStatsDNoAggSplitConfiguration,
        dogstatsd_post_aggregate_filter::DogStatsDPostAggregateFilterConfiguration,
        dogstatsd_prefix_filter::DogStatsDPrefixFilterConfiguration, tag_filterlist::TagFilterlistConfiguration,
    };

    /// Runs a batch of metrics through the native DogStatsD transform components (`dsd_mapper` -> `dsd_prefix_filter`
    /// -> optional `dsd_no_agg_split` -> `dsd_tag_filterlist` -> `dsd_agg` -> `dsd_post_agg_filter`) and collects
    /// emitted metrics after flushing.
    async fn run_native_dogstatsd_chain(config: &SalukiConfiguration, input: Vec<Metric>) -> Vec<CanonicalMetric> {
        let dsd = &config.domains.dogstatsd;
        let histogram = &config.shared.metrics_encoding.histogram;

        // 1. Mapper (synchronous transform).
        let mapper_profiles = dogstatsd_mapper_profiles(&dsd.mapper);
        let mapper_cfg =
            DogStatsDMapperConfiguration::new(NonZeroUsize::new(64 * 1024).unwrap(), 1024, mapper_profiles);
        let mut mapper = mapper_cfg
            .build(BuildContext::test_transform("dsd_mapper"))
            .await
            .expect("mapper build");

        let mut buf = EventsBuffer::default();
        for m in input {
            assert!(buf.try_push(Event::Metric(m)).is_none());
        }
        mapper.transform_buffer(&mut buf);

        // 2. Prefix + listener filter.
        let prefix_cfg = DogStatsDPrefixFilterConfiguration::new(
            dsd.prefix_filter.metric_namespace.clone(),
            dsd.prefix_filter.metric_namespace_blocklist.clone(),
            Live::new_fixed(metric_name_filter(&dsd.metric_filter)),
        );
        let (control, mut outputs) = TestComponentDriver::options()
            .with_component_id("dsd_prefix_filter")
            .transform(prefix_cfg)
            .await
            .expect("prefix driver");
        control.send(buf).await;
        control.shutdown().await.expect("prefix shutdown");
        let after_prefix = collect_all_metrics(outputs.default_output()).await;

        // 3. Optional no-agg split.
        let (to_agg, passthrough) = if dsd.aggregation.no_aggregation_pipeline {
            let split_cfg = DogStatsDNoAggSplitConfiguration::new(Duration::from_millis(50));
            let (control, mut outputs) = TestComponentDriver::options()
                .with_component_id("dsd_no_agg_split")
                .transform(split_cfg)
                .await
                .expect("split driver");
            control.send(buffer_from_metrics(after_prefix)).await;
            control.shutdown().await.expect("split shutdown");
            let agg_metrics = collect_all_metrics(outputs.default_output()).await;
            let pass_metrics = collect_all_metrics(outputs.named_output("passthrough")).await;
            (agg_metrics, pass_metrics)
        } else {
            (after_prefix, Vec::new())
        };

        // 4. Tag filterlist.
        let tag_cfg = TagFilterlistConfiguration::new(
            Live::new_fixed(tag_filter_entries(&dsd.tag_filterlist)),
            &tag_value_allowlist(&dsd.tag_value_allowlist),
            1024,
        );
        let (control, mut outputs) = TestComponentDriver::options()
            .with_component_id("dsd_tag_filterlist")
            .transform(tag_cfg)
            .await
            .expect("tag driver");
        control.send(buffer_from_metrics(to_agg)).await;
        control.shutdown().await.expect("tag shutdown");
        let after_tags = collect_all_metrics(outputs.default_output()).await;

        // 5. Aggregate (flush open windows on shutdown so all samples emit deterministically).
        let (_snap_handle, snap_rx) = aggregate_context_snapshot_channel();
        let agg_cfg = AggregateConfiguration {
            window_duration_seconds: dsd.aggregation.window_duration_seconds,
            primary_flush_interval: Duration::from_secs(60),
            context_limit: dsd.aggregation.context_limit,
            flush_open_windows: true,
            counter_expiry_seconds: None,
            hist_config: HistogramConfiguration::new(
                &histogram.aggregates,
                &histogram.percentiles,
                histogram.copy_to_distribution,
                histogram.copy_to_distribution_prefix.clone(),
            ),
            origin_telemetry_enabled: false,
            context_snapshot_receiver: snap_rx,
        };
        let (control, mut outputs) = TestComponentDriver::options()
            .with_component_id("dsd_agg")
            .transform(agg_cfg)
            .await
            .expect("agg driver");
        control.send(buffer_from_metrics(after_tags)).await;
        control.shutdown().await.expect("agg shutdown");
        let mut after_agg = collect_all_metrics(outputs.default_output()).await;
        after_agg.extend(passthrough);

        // 6. Post-aggregate filter.
        let post_cfg = DogStatsDPostAggregateFilterConfiguration::new(
            Live::new_fixed(metric_name_filter(&dsd.metric_filter)),
            &histogram.aggregates,
            &histogram.percentiles,
        );
        let (control, mut outputs) = TestComponentDriver::options()
            .with_component_id("dsd_post_agg_filter")
            .transform(post_cfg)
            .await
            .expect("post driver");
        control.send(buffer_from_metrics(after_agg)).await;
        control.shutdown().await.expect("post shutdown");
        let final_metrics = collect_all_metrics(outputs.default_output()).await;

        canonicalize_metrics(final_metrics)
    }

    fn buffer_from_metrics(metrics: Vec<Metric>) -> EventsBuffer {
        let mut buf = EventsBuffer::default();
        for metric in metrics {
            assert!(buf.try_push(Event::Metric(metric)).is_none());
        }
        buf
    }

    async fn collect_all_metrics(output: &mut Output<EventsBuffer>) -> Vec<Metric> {
        output
            .collect_events()
            .await
            .into_iter()
            .filter_map(Event::try_into_metric)
            .collect()
    }

    #[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
    struct CanonicalMetric {
        name: String,
        host: Option<String>,
        tags: Vec<String>,
        unit: String,
        origin: Option<String>,
        values: String,
    }

    fn canonicalize_metrics(metrics: Vec<Metric>) -> Vec<CanonicalMetric> {
        let mut rows: Vec<CanonicalMetric> = metrics
            .into_iter()
            .map(|m| {
                let name = m.context().name().to_string();
                let host = m.context().host().map(ToString::to_string);
                let mut tags: Vec<String> = m.context().tags().into_iter().map(str::to_owned).collect();
                tags.sort();
                let unit = m.metadata().unit.to_string();
                let origin = m.metadata().origin().map(ToString::to_string);
                // Compare exact numeric values and intervals, ignoring wall-clock bucket timestamps that differ
                // between separate async runs.
                let values = match m.values() {
                    MetricValues::Counter(pts) => {
                        let vals: Vec<u64> = pts.into_iter().map(|(_, v)| v.to_bits()).collect();
                        format!("counter({vals:?})")
                    }
                    MetricValues::Rate(pts, interval) => {
                        let vals: Vec<u64> = pts.into_iter().map(|(_, v)| v.to_bits()).collect();
                        format!("rate({vals:?},{}s)", interval.as_secs())
                    }
                    MetricValues::Gauge(pts) => {
                        let vals: Vec<u64> = pts.into_iter().map(|(_, v)| v.to_bits()).collect();
                        format!("gauge({vals:?})")
                    }
                    MetricValues::Set(pts) => {
                        let vals: Vec<u64> = pts.into_iter().map(|(_, v)| v.to_bits()).collect();
                        format!("set({vals:?})")
                    }
                    MetricValues::Histogram(pts) => {
                        let counts: Vec<usize> = pts.into_iter().map(|(_, h)| h.samples().len()).collect();
                        format!("histogram({counts:?})")
                    }
                    MetricValues::Distribution(pts) => {
                        let summaries: Vec<(u64, u64, u64, u64)> = pts
                            .into_iter()
                            .map(|(_, s)| {
                                (
                                    s.count(),
                                    s.min().unwrap_or(0.0).to_bits(),
                                    s.max().unwrap_or(0.0).to_bits(),
                                    s.sum().unwrap_or(0.0).to_bits(),
                                )
                            })
                            .collect();
                        format!("distribution({summaries:?})")
                    }
                };
                CanonicalMetric {
                    name,
                    host,
                    tags,
                    unit,
                    origin,
                    values,
                }
            })
            .collect();
        rows.sort();
        rows
    }

    async fn assert_three_way_parity(config: &SalukiConfiguration, input: Vec<Metric>) {
        // 1. Native 6-transform DogStatsD chain.
        let native_out = run_native_dogstatsd_chain(config, input.clone()).await;

        // 2. Lowered plan on deterministic `ReferenceInterpreter`.
        let dp = DataPlaneConfiguration::from_configuration(config);
        let otlp = OtlpPlan::without_loop_check(&dp);
        let plan = lower_from_saluki_config(config, &otlp).expect("lowering should succeed");
        let validated = validate_plan(&plan).expect("lowered plan must validate");
        let mut interp = ReferenceInterpreter::new(&validated, RuntimeBindings::default()).expect("interpreter init");

        let mut plan_metrics = Vec::new();
        let immediate = interp
            .ingest(STREAM_DOGSTATSD, 1_700_000_012, input.clone())
            .expect("ingest should succeed");
        if let Some(m) = immediate.get(TARGET_PRIMARY) {
            plan_metrics.extend(m.iter().cloned());
        }
        let flushed = interp.flush(1_700_000_012, true);
        if let Some(m) = flushed.get(TARGET_PRIMARY) {
            plan_metrics.extend(m.iter().cloned());
        }
        let plan_out = canonicalize_metrics(plan_metrics);

        assert_eq!(
            plan_out, native_out,
            "lowered MetricPlan on ReferenceInterpreter must match native DogStatsD transform chain (values + metadata)"
        );

        // 3. Single-task `MetricRegionTransform` hosting compiled `FusedMetricEngine`.
        let mut standalone_config = config.clone();
        standalone_config.control.standalone_mode = true;
        let standalone_dp = DataPlaneConfiguration::from_configuration(&standalone_config);
        let standalone_otlp = OtlpPlan::without_loop_check(&standalone_dp);
        let (region_cfg, _) =
            build_metric_region_configuration(&standalone_config, &standalone_otlp, RuntimeBindings::default())
                .expect("metric region config");
        let (control, mut outputs) = TestComponentDriver::options()
            .with_component_id("metrics_region")
            .transform(region_cfg)
            .await
            .expect("region driver");
        control.send(buffer_from_metrics(input)).await;
        control.shutdown().await.expect("region shutdown");
        let region_metrics = collect_all_metrics(outputs.default_output()).await;
        let region_out = canonicalize_metrics(region_metrics);

        assert_eq!(
            region_out, native_out,
            "single-region MetricRegionTransform must match native DogStatsD transform chain (values + metadata)"
        );
    }

    /// Differential test: lowered `SalukiConfiguration` executed on `ReferenceInterpreter` and `MetricRegionTransform`
    /// matches the native DogStatsD transform chain across mapper, namespace prefix, filterlist (with histogram
    /// exception), timestamp split, tag filterlist, tag value allowlist, aggregation, and post-aggregate filtering.
    #[tokio::test]
    async fn differential_lowered_plan_matches_native_dogstatsd_chain() {
        let mut config = SalukiConfiguration::default();
        config.control.dogstatsd = true;
        config.domains.dogstatsd.prefix_filter.metric_namespace = "acme".to_string();
        config.domains.dogstatsd.prefix_filter.metric_namespace_blocklist = vec!["datadog.".to_string()];
        config.domains.dogstatsd.mapper.profiles = vec![MapperProfile {
            name: "jobs".to_string(),
            prefix: "raw.job.".to_string(),
            mappings: vec![MetricMapping {
                metric_match: "raw.job.*.count".to_string(),
                match_type: "wildcard".to_string(),
                name: "mapped.job.count".to_string(),
                tags: HashMap::from([("job".to_string(), "$1".to_string())]),
            }],
        }];
        config.domains.dogstatsd.metric_filter.values = vec!["acme.blocked".to_string()];
        config.domains.dogstatsd.metric_filter.prefix_rules = vec![ConfigMetricPrefixRule {
            prefix: "acme.hist.".to_string(),
            except_exact: vec!["acme.hist.latency.avg".to_string()],
            except_prefix: vec![],
        }];
        config.domains.dogstatsd.tag_filterlist = vec![ConfigTagFilterEntry {
            metric_name: "acme.mapped.job.count".to_string(),
            action: ConfigFilterAction::Exclude,
            tags: vec!["drop_tag".to_string()],
        }];
        config.domains.dogstatsd.tag_value_allowlist = vec![ConfigTagValueAllowlistEntry {
            metric_prefix: "acme.mapped.".to_string(),
            tag_name: "job".to_string(),
            values: vec!["billing".to_string()],
            on_miss: ConfigTagValueMismatchAction::Replace,
            replacement: "other".to_string(),
        }];
        config.domains.dogstatsd.aggregation.no_aggregation_pipeline = true;
        config.domains.dogstatsd.aggregation.flush_open_windows = true;
        config.domains.dogstatsd.aggregation.counter_expiry_seconds = None;
        config.shared.metrics_encoding.histogram.aggregates = vec!["avg".to_string(), "max".to_string()];
        config.shared.metrics_encoding.histogram.percentiles = vec![];

        let input = vec![
            // Mapped + prefixed + tag-filtered + value-allowlisted counter.
            Metric::counter(
                Context::from_static_parts("raw.job.billing.count", &["drop_tag:1", "env:prod"]),
                2.0,
            ),
            Metric::counter(
                Context::from_static_parts("raw.job.unknown.count", &["drop_tag:2", "env:prod"]),
                4.0,
            ),
            // Blocked by metric filterlist after prefixing.
            Metric::gauge("blocked", 1.0),
            // Exempted from namespace prefixing.
            Metric::gauge("datadog.example.running", 1.0),
            // Histogram with descendant exception: only `acme.hist.latency.avg` survives post-aggregate filtering.
            Metric::histogram("hist.latency", [10.0, 20.0]),
            // Timestamped counter bypasses tag filter & aggregation and becomes a rate.
            Metric::counter(
                Context::from_static_parts("ts.events", &["env:prod"]),
                (1_700_000_000, 5.0),
            ),
        ];

        assert_three_way_parity(&config, input).await;
    }

    #[tokio::test]
    async fn differential_matrix_covers_no_agg_disabled_histogram_copy_and_invalid_mapper() {
        // Case 1: `no_aggregation_pipeline` disabled + `copy_to_distribution` + percentiles + unit clearing on `.count`.
        let mut config = SalukiConfiguration::default();
        config.control.dogstatsd = true;
        config.domains.dogstatsd.aggregation.no_aggregation_pipeline = false;
        config.domains.dogstatsd.aggregation.flush_open_windows = true;
        config.domains.dogstatsd.aggregation.counter_expiry_seconds = None;
        config.shared.metrics_encoding.histogram.aggregates =
            vec!["count".to_string(), "avg".to_string(), "max".to_string()];
        config.shared.metrics_encoding.histogram.percentiles = vec!["0.95".to_string()];
        config.shared.metrics_encoding.histogram.copy_to_distribution = true;
        config.shared.metrics_encoding.histogram.copy_to_distribution_prefix = "dist.".to_string();

        let hist_with_unit = Metric::from_parts(
            Context::from_static_parts("req.duration", &["env:prod"]),
            MetricValues::histogram([5.0, 15.0, 25.0]),
            saluki_core::data_model::event::metric::MetricMetadata::default()
                .with_unit(stringtheory::MetaString::from_static("millisecond")),
        );
        let input = vec![
            hist_with_unit,
            Metric::counter(Context::from_static_parts("req.count", &["env:prod"]), 3.0),
            Metric::counter(Context::from_static_parts("req.count", &["env:prod"]), 7.0),
            Metric::set("unique.users", "alice"),
            Metric::set("unique.users", "bob"),
        ];
        assert_three_way_parity(&config, input).await;

        // Case 2: Invalid mapper profile degrades gracefully to pass-through (matching Datadog Agent / native ADP).
        let mut invalid_mapper_cfg = SalukiConfiguration::default();
        invalid_mapper_cfg.control.dogstatsd = true;
        invalid_mapper_cfg.domains.dogstatsd.aggregation.flush_open_windows = true;
        invalid_mapper_cfg.domains.dogstatsd.aggregation.counter_expiry_seconds = None;
        invalid_mapper_cfg.domains.dogstatsd.mapper.profiles = vec![MapperProfile {
            name: "bad".to_string(),
            prefix: "x.".to_string(),
            mappings: vec![MetricMapping {
                metric_match: "x.**.y".to_string(),
                match_type: "wildcard".to_string(),
                name: "x.y".to_string(),
                tags: HashMap::new(),
            }],
        }];
        assert_three_way_parity(&invalid_mapper_cfg, vec![Metric::gauge("x.a.b.y", 42.0)]).await;
    }

    #[tokio::test]
    async fn mixed_region_routes_jmx_dogstatsd_to_aggregation_and_otlp_to_passthrough() {
        let mut config = SalukiConfiguration::default();
        config.control.dogstatsd = true;
        config.control.otlp = true;
        config.control.standalone_mode = true;
        config.domains.otlp.receiver.metrics_enabled = true;
        config.domains.otlp.receiver.grpc.endpoint = "127.0.0.1:4317".to_string();
        config.domains.dogstatsd.prefix_filter.metric_namespace = "dsd".to_string();
        config.domains.dogstatsd.aggregation.flush_open_windows = true;
        config.domains.dogstatsd.aggregation.counter_expiry_seconds = None;

        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);
        let (region_cfg, _) =
            build_metric_region_configuration(&config, &otlp, RuntimeBindings::default()).expect("mixed region config");
        let (control, mut outputs) = TestComponentDriver::options()
            .with_component_id("mixed_region")
            .transform(region_cfg)
            .await
            .expect("region driver");

        let jmx_counter = Metric::from_parts(
            Context::from_static_name("jvm.gc"),
            MetricValues::counter(5.0),
            saluki_core::data_model::event::metric::MetricMetadata::default()
                .with_origin(Some(MetricOrigin::jmx_check("cassandra"))),
        );
        let otlp_counter = Metric::from_parts(
            Context::from_static_name("otel.requests"),
            MetricValues::counter(9.0),
            saluki_core::data_model::event::metric::MetricMetadata::default(),
        );

        control.send(buffer_from_metrics(vec![jmx_counter, otlp_counter])).await;
        control.shutdown().await.expect("shutdown");

        let emitted = collect_all_metrics(outputs.default_output()).await;
        assert_eq!(emitted.len(), 2);

        // JMX-over-DogStatsD metric went through DogStatsD prefixing & aggregation (counter -> rate).
        let jmx = emitted
            .iter()
            .find(|m| m.context().name() == "dsd.jvm.gc")
            .expect("JMX metric must receive DogStatsD prefix and aggregation");
        assert!(matches!(jmx.values(), MetricValues::Rate(_, _)));

        // OTLP metric bypassed DogStatsD prefixing and aggregation (remains a counter with original name).
        let otlp = emitted
            .iter()
            .find(|m| m.context().name() == "otel.requests")
            .expect("OTLP metric must stay unprefixed");
        assert!(matches!(otlp.values(), MetricValues::Counter(_)));
    }

    #[test]
    fn explain_renders_default_saluki_configuration() {
        let mut config = SalukiConfiguration::default();
        config.control.dogstatsd = true;
        let dp = DataPlaneConfiguration::from_configuration(&config);
        let otlp = OtlpPlan::without_loop_check(&dp);
        let rendered = render_plan_explanation(&config, &otlp, false, false).expect("explain should succeed");
        assert!(rendered.contains("Optimization:"));
        assert!(rendered.contains("eliminated"));

        let raw_rendered = render_plan_explanation(&config, &otlp, false, true).expect("raw explain should succeed");
        assert!(raw_rendered.contains("dsd_mapper"));
        assert!(!raw_rendered.contains("Optimization:"));
        assert!(rendered.contains("Status: VALID"));
        assert!(rendered.contains("dsd_agg"));

        let json = render_plan_explanation(&config, &otlp, true, false).expect("json explain should succeed");
        let parsed = MetricPlan::from_json(&json).expect("json roundtrip");
        assert!(validate_plan(&parsed).is_ok());

        // Verify lowered plan wires expected runtime bindings when host tags are enabled.
        config.shared.tags.expected_tags_duration = Duration::from_secs(60);
        let with_host_tags =
            render_plan_explanation(&config, &otlp, false, false).expect("explain with host tags should succeed");
        assert!(with_host_tags.contains(&format!("binding={HOST_TAGS_BINDING}")));
        let _ = MRF_SIGNAL_BINDING;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn differential_rar_telemetry_matches_native_dogstatsd_chain() {
        use std::{
            collections::BTreeMap,
            sync::{
                atomic::{AtomicU64, Ordering},
                Mutex,
            },
        };

        use saluki_core::{
            data_model::tags::TagSet,
            observability::metrics::{AggregatedMetricsProcessor, MetricsSnapshot, Processor as _, TelemetryProcessor},
        };

        use crate::state::metrics::get_datadog_agent_remappings;

        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        enum Kind {
            Counter,
            Gauge,
        }

        type RecordedEntry = (Kind, String, Vec<String>, Arc<AtomicU64>);

        #[derive(Default)]
        struct CapturingRecorder {
            entries: Mutex<Vec<RecordedEntry>>,
        }

        struct AtomicCounter(Arc<AtomicU64>);
        impl metrics::CounterFn for AtomicCounter {
            fn increment(&self, value: u64) {
                self.0.fetch_add(value, Ordering::Relaxed);
            }
            fn absolute(&self, value: u64) {
                self.0.store(value, Ordering::Relaxed);
            }
        }

        struct AtomicGauge(Arc<AtomicU64>);
        impl metrics::GaugeFn for AtomicGauge {
            fn increment(&self, value: f64) {
                let prev = f64::from_bits(self.0.load(Ordering::Relaxed));
                self.0.store((prev + value).to_bits(), Ordering::Relaxed);
            }
            fn decrement(&self, value: f64) {
                let prev = f64::from_bits(self.0.load(Ordering::Relaxed));
                self.0.store((prev - value).to_bits(), Ordering::Relaxed);
            }
            fn set(&self, value: f64) {
                self.0.store(value.to_bits(), Ordering::Relaxed);
            }
        }

        impl CapturingRecorder {
            fn register(&self, kind: Kind, key: &metrics::Key) -> Arc<AtomicU64> {
                let name = format!("data_plane.{}", key.name());
                let mut labels: Vec<String> = key.labels().map(|l| format!("{}:{}", l.key(), l.value())).collect();
                labels.sort();
                let mut entries = self.entries.lock().unwrap();
                if let Some((_, _, _, val)) = entries
                    .iter()
                    .find(|(k, n, l, _)| *k == kind && *n == name && *l == labels)
                {
                    return Arc::clone(val);
                }
                let val = Arc::new(AtomicU64::new(0));
                entries.push((kind, name, labels, Arc::clone(&val)));
                val
            }

            fn render_rar(&self) -> BTreeMap<String, f64> {
                let entries = self.entries.lock().unwrap();
                let mut events = Vec::new();
                for (kind, name, labels, raw) in entries.iter() {
                    let mut tags = TagSet::default();
                    for label in labels {
                        tags.insert_tag(label.as_str());
                    }
                    let ctx = Context::from_parts(name.clone(), tags);
                    let metric = match kind {
                        Kind::Counter => Metric::counter(ctx, raw.load(Ordering::Relaxed) as f64),
                        Kind::Gauge => Metric::gauge(ctx, f64::from_bits(raw.load(Ordering::Relaxed))),
                    };
                    events.push(Event::Metric(metric));
                }

                let processor = AggregatedMetricsProcessor;
                let state = processor.build_initial_state();
                processor.process(
                    MetricsSnapshot {
                        upserts: events,
                        evictions: Vec::new(),
                    },
                    &state,
                );
                let prom = TelemetryProcessor::new()
                    .with_remapper_rules(get_datadog_agent_remappings())
                    .process(&state);

                let mut series = BTreeMap::new();
                for line in prom.lines() {
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    if let Some((key, val_str)) = line.rsplit_once(' ') {
                        if let Ok(val) = val_str.parse::<f64>() {
                            series.insert(key.to_string(), val);
                        }
                    }
                }
                series
            }
        }

        impl metrics::Recorder for CapturingRecorder {
            fn describe_counter(&self, _: metrics::KeyName, _: Option<metrics::Unit>, _: metrics::SharedString) {}
            fn describe_gauge(&self, _: metrics::KeyName, _: Option<metrics::Unit>, _: metrics::SharedString) {}
            fn describe_histogram(&self, _: metrics::KeyName, _: Option<metrics::Unit>, _: metrics::SharedString) {}
            fn register_counter(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Counter {
                metrics::Counter::from_arc(Arc::new(AtomicCounter(self.register(Kind::Counter, key))))
            }
            fn register_gauge(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
                metrics::Gauge::from_arc(Arc::new(AtomicGauge(self.register(Kind::Gauge, key))))
            }
            fn register_histogram(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Histogram {
                metrics::Histogram::noop()
            }
        }

        // Build a full-featured DogStatsD config exercising prefix filterlist, timestamp split, tag filterlist,
        // aggregation, and post-aggregate histogram suffix filtering.
        let mut config = SalukiConfiguration::default();
        config.control.dogstatsd = true;
        config.control.standalone_mode = true;
        config.domains.dogstatsd.prefix_filter.metric_namespace = "acme".to_string();
        config.domains.dogstatsd.metric_filter.values =
            vec!["acme.blocked".to_string(), "acme.hist.latency.max".to_string()];
        config.domains.dogstatsd.tag_filterlist = vec![ConfigTagFilterEntry {
            metric_name: "acme.hits".to_string(),
            action: ConfigFilterAction::Exclude,
            tags: vec!["drop_me".to_string()],
        }];
        config.domains.dogstatsd.aggregation.no_aggregation_pipeline = true;
        config.domains.dogstatsd.aggregation.flush_open_windows = true;
        config.domains.dogstatsd.aggregation.counter_expiry_seconds = None;
        config.shared.metrics_encoding.histogram.aggregates = vec!["avg".to_string(), "max".to_string()];
        config.shared.metrics_encoding.histogram.percentiles = vec![];

        let input = vec![
            Metric::counter(Context::from_static_parts("hits", &["drop_me:1", "env:prod"]), 1.0),
            Metric::counter(Context::from_static_parts("hits", &["drop_me:1", "env:prod"]), 2.0),
            Metric::gauge("blocked", 1.0),
            Metric::histogram("hist.latency", [10.0, 20.0]),
            Metric::distribution("dist.latency", [5.0, 15.0]),
            Metric::gauge("ts.passthrough", (1_700_000_005, 7.0)),
        ];

        // 1. Run native multi-transform DogStatsD chain under `native_recorder`.
        let native_recorder = CapturingRecorder::default();
        {
            let _guard = metrics::set_default_local_recorder(&native_recorder);
            let _ = run_native_dogstatsd_chain(&config, input.clone()).await;
        }
        let native_rar = native_recorder.render_rar();

        // 2. Run `MetricRegionTransform` under `region_recorder`.
        let region_recorder = CapturingRecorder::default();
        {
            let _guard = metrics::set_default_local_recorder(&region_recorder);
            let dp = DataPlaneConfiguration::from_configuration(&config);
            let otlp = OtlpPlan::without_loop_check(&dp);
            let (region_cfg, _) =
                build_metric_region_configuration(&config, &otlp, RuntimeBindings::default()).expect("region config");
            let (control, mut outputs) = TestComponentDriver::options()
                .with_component_id("metrics_region")
                .transform(region_cfg)
                .await
                .expect("region should build");
            control.send(buffer_from_metrics(input)).await;
            control.shutdown().await.expect("region shutdown");
            let _ = outputs.default_output().collect_events().await;
        }
        let region_rar = region_recorder.render_rar();

        // 3. Compare every RAR-remapped series produced by the native DogStatsD transform chain against the fused region.
        assert!(!native_rar.is_empty(), "native chain must emit RAR telemetry");
        let mut missing = Vec::new();
        let mut mismatched = Vec::new();
        for (series, native_val) in &native_rar {
            match region_rar.get(series) {
                None => missing.push(format!("{series} = {native_val}")),
                Some(region_val) => {
                    // Wall-clock flush duration is nondeterministic; assert presence & non-negativity only.
                    if series.starts_with("aggregator__flush_time") {
                        assert!(*region_val >= 0.0, "{series} must be non-negative");
                    } else if (region_val - native_val).abs() > 1e-9 {
                        mismatched.push(format!("{series}: native={native_val}, region={region_val}"));
                    }
                }
            }
        }
        assert!(
            missing.is_empty() && mismatched.is_empty(),
            "RAR telemetry contract drift!\nMissing from region:\n  {}\nValue mismatches:\n  {}\nAll native RAR:\n  {:#?}\nAll region RAR:\n  {:#?}",
            missing.join("\n  "),
            mismatched.join("\n  "),
            native_rar,
            region_rar,
        );
    }
}
