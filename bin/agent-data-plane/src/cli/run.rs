use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use agent_data_plane_config::{
    defaults::DEFAULT_ENCODER_FLUSH_TIMEOUT,
    domains::{
        checks, logs, multi_region_failover,
        traces::{ApmFeature, Domain as TracesDomain},
    },
    shared::{LogsEndpoint, Secrets, SharedConfiguration},
    SalukiConfiguration,
};
use agent_data_plane_config_system::{ConfigurationSystem, LoadedConfiguration};
use argh::FromArgs;
use bytesize::ByteSize;
use datadog_agent_apm::{
    global_tags::trace_global_tags, sampling::TraceSamplingSubscription, semantics::SemanticRegistryProvider,
};
use datadog_agent_commons::{
    ipc::{client::RemoteAgentClient, config::RemoteAgentClientConfiguration},
    platform::PlatformSettings,
};
use datadog_agent_runtime::{
    env::RemoteAgentEnvironmentProvider,
    facade::{Initialized, RemoteAgent},
};
use futures::StreamExt as _;
use http::HeaderValue;
use saluki_app::bootstrap::BootstrapGuard;
use saluki_common::sync::live::Live;
use saluki_components::{
    config::{
        AgentEnv, AutoscalingFailoverConfiguration, ClusterAgentConfiguration, MetricsEndpointRoutingConfiguration,
    },
    destinations::{
        BlackholeConfiguration, DogStatsDClientTelemetryConfiguration, DogStatsDDebugLogConfiguration,
        DogStatsDStatisticsConfiguration,
    },
    encoders::{
        BufferedIncrementalConfiguration, DatadogApmStatsEncoderConfiguration, DatadogEventsConfiguration,
        DatadogLogsConfiguration, DatadogServiceChecksConfiguration, LogsFailoverFilter,
    },
    forwarders::{
        ClusterAgentForwarderConfiguration, DatadogForwarderConfiguration, DatadogLogsForwarderConfiguration,
        LogsFailoverDestination, RoutingTargetCatalog,
    },
    sources::{
        ChecksIPCConfiguration, DogStatsDCaptureAPIHandler, DogStatsDCaptureControl, DogStatsDConfiguration,
        DogStatsDListening, DogStatsDReplayAPIHandler, DogStatsDReplayControl, EnablePayloadsConfiguration,
        OriginEnrichmentConfiguration, OtlpConfiguration, OtlpRoute, OtlpRoutes,
    },
    transforms::{
        aggregate_context_snapshot_channel, AggregateConfiguration, AutoscalingFailoverGatewayConfiguration,
        ChainedConfiguration, DatadogTraceNormalizerConfiguration, DogStatsDMapperConfiguration,
        HistogramConfiguration, HostEnrichmentConfiguration, LogsProcessingRulesConfiguration, ServiceRates,
        TraceGlobalTagsConfiguration, TraceObfuscationConfiguration, TraceTruncationConfiguration,
    },
};
use saluki_core::{
    runtime::Supervisor,
    topology::{EdgeCondition, TopologyBlueprint},
};
use saluki_env::{
    features::{Feature, FeatureDetector},
    EnvironmentProvider as _, HostProvider as _,
};
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use saluki_io::net::ListenAddress;
use saluki_metric_plan::RuntimeBindings;
use saluki_transform_kernels::host_tags::filter_metric_host_tags;
use stringtheory::MetaString;
use tracing::{debug, error, info, warn};

use crate::{
    component_inputs::{
        additional_logs_destination, apm_source_configuration, apm_stats_configuration, container_tags_buffer,
        datadog_metrics_configuration, dogstatsd_mapper_profiles, effective_max_resource_len, forwarder_configuration,
        logs_compression, logs_failover_filter, logs_failover_state, logs_forwarder_configuration,
        logs_processing_rules, logs_tag_filters, metric_mirroring, metric_name_filter, mrf_configuration,
        obfuscation_configuration, origin_tag_cardinality, otlp_context_settings, otlp_debug_verbosity,
        otlp_logs_batch_settings, otlp_logs_settings, otlp_metrics_settings, otlp_receiver, otlp_traces_settings,
        ottl_error_mode, resolve_static_tags, tag_filter_entries, tag_value_allowlist, trace_configuration,
        trace_sampler_configuration, trace_tag_replacer_configuration, traces_forwarder_configuration, EcsEnvironment,
    },
    components::{
        apm_onboarding::ApmOnboardingConfiguration, dogstatsd_no_agg_split::DogStatsDNoAggSplitConfiguration,
        dogstatsd_post_aggregate_filter::DogStatsDPostAggregateFilterConfiguration,
        dogstatsd_prefix_filter::DogStatsDPrefixFilterConfiguration, host_tags::HostTagsConfiguration,
        liveness::LivenessConfiguration, metric_filter::MetricFilterConfiguration,
        offline_reporter::OfflineReporterConfiguration, ottl_filter_processor::OttlFilterConfiguration,
        ottl_transform_processor::OttlTransformConfiguration, tag_filterlist::TagFilterlistConfiguration,
    },
    config::{DataPlaneConfiguration, OtlpPlan},
    dogstatsd_contexts::DogStatsDContextDumpAPIHandler,
    internal::{
        create_control_plane_supervisor, logging::get_logging_translator, AdpLocalConfig, AgentDataPlane,
        DogStatsDAPIWorker,
    },
    metric_plan::{
        build_metric_region_configuration,
        lowering::{HOST_TAGS_BINDING, TARGET_AUTOSCALING_FAILOVER, TARGET_CLIENT_TELEMETRY, TARGET_MRF},
    },
    remote_config::{self, RemoteConfigSubscriptions},
};

/// Runs the data plane.
#[derive(FromArgs, Debug)]
#[argh(subcommand, name = "run")]
pub struct RunCommand {
    /// path to the PID file
    #[argh(option, short = 'p', long = "pidfile")]
    pub pid_file: Option<PathBuf>,
}

/// Entrypoint for the `run` commands.
pub async fn handle_run_command(
    started: Instant, local_config: LoadedConfiguration, bootstrap_guard: &mut BootstrapGuard,
    bootstrap_supervisor: Supervisor,
) -> Result<(), GenericError> {
    // Resolve the authoritative configuration: connected mode registers as a remote agent and waits for the Core
    // Agent's configuration, while standalone mode treats the local sources as authoritative.
    let agent = RemoteAgent::<AgentDataPlane>::new(AdpLocalConfig::new(local_config), get_logging_translator().clone())
        .with_start_time(started)
        .start(bootstrap_guard, bootstrap_supervisor)
        .await?;

    // Every pipeline decision below comes from this one configuration and check.
    let config = agent.config().system().config();
    let dp = DataPlaneConfiguration::from_configuration(&config);

    if !agent.is_standalone() && !dp.enabled() {
        info!("Agent Data Plane is not enabled. Exiting.");
        return Ok(());
    }

    let otlp_plan = OtlpPlan::resolve(&dp).await;

    agent
        .config()
        .system()
        .check_compatibility(&dp.active_pipelines(&otlp_plan))
        .error_context("Incompatible configuration detected.")?;

    // Set up all of the building blocks for building our topologies and launching internal processes.
    let mut agent = agent.initialize().await?;

    let rc_products = remote_config::enabled_products(&dp, &otlp_plan, &config.domains.remote_configuration);
    let rc_subscriptions = RemoteConfigSubscriptions::subscribe(rc_products, &mut agent)
        .await
        .error_context("Failed to set up Remote Configuration.")?;

    // Create the blueprint for our primary topology.
    let (blueprint, dogstatsd_api) = create_topology(&agent, &dp, &otlp_plan, rc_subscriptions).await?;

    // Create the control plane, and then run: the remote agent builds the rest of the supervisors, and runs memory
    // bounds validation to ensure that we can launch the topology with our configured memory limit, if any.
    let control_plane = create_control_plane_supervisor(&agent, dogstatsd_api, bootstrap_guard.logging().controller())
        .await
        .error_context("Failed to create internal supervisor.")?;
    agent.run(blueprint, control_plane).await
}

async fn create_topology(
    agent: &RemoteAgent<AgentDataPlane, Initialized>, dp: &DataPlaneConfiguration<'_>, otlp: &OtlpPlan,
    rc_subscriptions: RemoteConfigSubscriptions,
) -> Result<(TopologyBlueprint, Option<DogStatsDAPIWorker>), GenericError> {
    let config_system = agent.config().system();
    let config = config_system.config();
    let mut blueprint = TopologyBlueprint::new("primary", agent.component_registry());
    let stop_timeout = dp.stop_timeout();
    if stop_timeout.is_zero() {
        warn!(
            "`data_plane.stop_timeout` is 0, so ADP doesn't wait for its components to stop at shutdown. Telemetry that \
            isn't flushed yet, such as open aggregation windows and pending transactions, is lost at shutdown."
        );
    }
    blueprint.with_shutdown_timeout(stop_timeout);
    let shared = config.shared.clone();

    let RemoteConfigSubscriptions {
        trace_sampling,
        semantic_registry,
    } = rc_subscriptions;

    // Like the Agent, run without OTLP ingest rather than failing startup when no OTLP signal is enabled.
    if dp.otlp_enabled_without_signals() {
        error!(
            "OTLP ingest is enabled, but OTLP metrics, logs, and traces are all disabled. ADP won't start OTLP \
            ingest. Enable at least one of `otlp_config.metrics.enabled`, `otlp_config.traces.enabled` with \
            `apm_config.enabled` or `apm_config.error_tracking_standalone.enabled`, or `otlp_config.logs.enabled` \
            together with `logs_enabled`."
        );
    }

    if let Some(block) = otlp.blocked() {
        error!(reason = %block, "ADP won't start OTLP ingest.");
    }

    // If no data pipelines are enabled, then there's nothing for us to do.
    if !dp.data_pipelines_enabled(otlp) {
        return Err(generic_error!("No data pipelines are enabled. Exiting."));
    }

    let remote_agent_client_config = agent.client_configuration();
    let env_provider = agent.env_provider();
    let features = env_provider.features();

    // Create our baseline pipelines if necessary.
    //
    // We check if the "metrics", "events", or "service checks" pipeline is required, which represent the basic
    // components necessary to forward those signals to Datadog. This means that if any are enabled, we always create
    // the forwarder, but we additionally create signal-specific components connected to that forwarder depending on
    // which of the baseline pipelines are required. Logs have a forwarder of their own.
    //
    // Notably, we _don't_ need either of these if all we're doing is running the OTLP pipeline with every signal
    // proxied to the Agent, which is the only reason we're differentiating here. Connected mode is the exception:
    // liveness deliberately provisions metric and service-check output paths even for proxy-only topologies.
    let mut routing_targets = None;
    if dp.metrics_pipeline_required(otlp) || dp.events_pipeline_required() || dp.service_checks_pipeline_required(otlp)
    {
        // The forwarder and every metrics encoder that addresses its payloads to specific endpoints share one catalog,
        // so that both sides agree on what each routing target identifier means.
        let catalog = Arc::new(RoutingTargetCatalog::new(
            &shared.endpoints.primary_endpoint(),
            &shared.endpoints.additional_endpoints,
        )?);
        let dd_forwarder_config = DatadogForwarderConfiguration::new(
            forwarder_configuration(&shared),
            config_system.live(|config| &config.shared.endpoints.api_key),
            config_system.live(|config| &config.shared.endpoints.additional_endpoints),
            config_system.live(|config| &config.shared.secrets).map(Secrets::in_use),
        )
        .with_routing_targets(Arc::clone(&catalog));
        blueprint.add_forwarder("dd_out", dd_forwarder_config)?;
        routing_targets = Some(catalog);
    }

    // Traces and APM stats don't share `dd_out`, so routing them elsewhere never affects metrics, logs, or events.
    if dp.traces_forwarder_required(otlp) {
        let dd_traces_forwarder_config = DatadogForwarderConfiguration::new(
            traces_forwarder_configuration(&shared),
            config_system.live(|config| &config.shared.endpoints.api_key),
            config_system.live(|config| &config.shared.endpoints.traces.additional_endpoints),
            config_system.live(|config| &config.shared.secrets).map(Secrets::in_use),
        );
        blueprint.add_forwarder("dd_traces_out", dd_traces_forwarder_config)?;
    }

    if dp.metrics_pipeline_required(otlp) {
        let routing_targets =
            routing_targets.ok_or_else(|| generic_error!("The metrics pipeline requires the Datadog forwarder."))?;
        add_baseline_metrics_pipeline_to_blueprint(
            &mut blueprint,
            config_system,
            otlp,
            remote_agent_client_config,
            &shared,
            &routing_targets,
            env_provider,
        )
        .await?;
    }

    if dp.logs_pipeline_required(otlp) {
        // Logs don't share `dd_out`: the logs forwarder follows the Agent's rules for logs, and `logs_config` routes
        // logs, so the global `dd_url` and `additional_endpoints` never affect them.
        let dd_logs_forwarder_config = resolve_logs_forwarder(config_system, &config)?;
        // The encoder keeps a second batch only when there is a failover region to send it to.
        let failover_filter = dd_logs_forwarder_config
            .failover_destination
            .is_some()
            .then(|| live_logs_failover_filter(config_system));
        add_baseline_logs_pipeline_to_blueprint(
            &mut blueprint,
            &config.domains.logs,
            dd_logs_forwarder_config,
            failover_filter,
            env_provider,
        )
        .await?;
    }

    if dp.events_pipeline_required() {
        add_baseline_events_pipeline_to_blueprint(&mut blueprint, &shared)?;
    }

    if dp.service_checks_pipeline_required(otlp) {
        add_baseline_service_checks_pipeline_to_blueprint(&mut blueprint, &shared)?;
    }

    // The trace sampler publishes its rates by service, and the APM source's native intake sends them back to tracers.
    let service_rates = ServiceRates::default();

    if dp.traces_pipeline_required(otlp) {
        add_baseline_traces_pipeline_to_blueprint(
            &mut blueprint,
            config_system,
            env_provider,
            features,
            trace_sampling,
            semantic_registry.clone(),
            service_rates.clone(),
        )
        .await?;

        add_mrf_traces_pipeline_to_blueprint(
            &mut blueprint,
            config_system,
            &shared,
            &config.domains.multi_region_failover,
        )?;
    }

    let metrics_entry = metrics_entry_component(dp);

    // Connected topologies emit liveness through the metric and service-check baselines created above. Standalone
    // OTLP proxy mode must not construct liveness or output paths that it does not otherwise need.
    if !dp.standalone_mode() {
        let add_container_tags = config_system.config().shared.basic_telemetry.add_container_tags;
        add_liveness_source_to_blueprint(&mut blueprint, env_provider, add_container_tags, metrics_entry).await?;
    }

    // Now we move on to our actual data pipelines.
    if dp.checks_enabled() {
        add_checks_pipeline_to_blueprint(
            &mut blueprint,
            &config.domains.checks,
            logs_pipeline_input(&config.domains.logs),
            env_provider,
            metrics_entry,
        )
        .await?;
    }

    let dogstatsd_api = if dp.dogstatsd_enabled() {
        Some(add_dsd_pipeline_to_blueprint(&mut blueprint, config_system, env_provider, features).await?)
    } else {
        None
    };

    if otlp.enabled() {
        add_otlp_pipeline_to_blueprint(
            &mut blueprint,
            config_system,
            env_provider,
            features,
            semantic_registry.clone(),
            otlp,
        )
        .await?;
    }

    if dp.apm_enabled() {
        add_apm_pipeline_to_blueprint(
            &mut blueprint,
            config_system,
            env_provider,
            remote_agent_client_config,
            semantic_registry,
            service_rates,
            metrics_entry_component(dp),
        )
        .await?;
    }

    Ok((blueprint, dogstatsd_api))
}

const NATIVE_METRICS_ENTRY: &str = "metrics_enrich";
const PROGRAMMABLE_METRICS_REGION: &str = "metrics_region";

const fn metrics_entry_component(dp: &DataPlaneConfiguration<'_>) -> &'static str {
    if dp.programmable_metrics_enabled() {
        PROGRAMMABLE_METRICS_REGION
    } else {
        NATIVE_METRICS_ENTRY
    }
}

async fn add_liveness_source_to_blueprint(
    blueprint: &mut TopologyBlueprint, env_provider: &RemoteAgentEnvironmentProvider, add_container_tags: bool,
    metrics_destination: &str,
) -> Result<(), GenericError> {
    let liveness_config = LivenessConfiguration::from_environment_provider(env_provider, add_container_tags).await?;

    blueprint
        .add_source("liveness_in", liveness_config)?
        .connect_components("liveness_in.metrics", metrics_destination)?
        .connect_components("liveness_in.service_checks", "dd_service_checks_encode")?;

    Ok(())
}

async fn add_checks_pipeline_to_blueprint(
    blueprint: &mut TopologyBlueprint, checks: &checks::Domain, logs_input: &str,
    env_provider: &RemoteAgentEnvironmentProvider, metrics_destination: &str,
) -> Result<(), GenericError> {
    let checks_ipc_endpoint = checks.ipc_endpoint.as_str();
    let grpc_endpoint = ListenAddress::try_from(checks_ipc_endpoint)
        .map_err(|error| generic_error!("Invalid checks IPC endpoint `{checks_ipc_endpoint}`: {error}"))?;
    let default_hostname = env_provider
        .host()
        .get_hostname()
        .await
        .error_context("Failed to get default hostname for Checks IPC source.")?;
    let checks_config = ChecksIPCConfiguration::new(grpc_endpoint, default_hostname, checks.max_message_size);

    blueprint
        .add_source("checks_ipc_in", checks_config)?
        .connect_components("checks_ipc_in.metrics", metrics_destination)?
        .connect_components("checks_ipc_in.logs", logs_input)?
        .connect_components("checks_ipc_in.events", "dd_events_encode")?
        .connect_components("checks_ipc_in.service_checks", "dd_service_checks_encode")?;

    Ok(())
}

async fn add_baseline_metrics_pipeline_to_blueprint(
    blueprint: &mut TopologyBlueprint, config_system: &ConfigurationSystem, otlp: &OtlpPlan,
    remote_agent_client_config: Option<&RemoteAgentClientConfiguration>, shared: &SharedConfiguration,
    routing_targets: &Arc<RoutingTargetCatalog>, env_provider: &RemoteAgentEnvironmentProvider,
) -> Result<(), GenericError> {
    let config = config_system.config();
    let dp = DataPlaneConfiguration::from_configuration(&config);

    if dp.programmable_metrics_enabled() {
        info!("Experimental programmable metrics engine enabled: running single fused metric region.");
        return add_programmable_metrics_pipeline_to_blueprint(
            blueprint,
            config_system,
            otlp,
            remote_agent_client_config,
            shared,
            routing_targets,
        )
        .await;
    }

    // Create the back half of the metrics processing pipeline.
    let host_enrichment_config = HostEnrichmentConfiguration::from_environment_provider(env_provider.clone());
    let mut metrics_enrich_config =
        ChainedConfiguration::default().with_transform_builder("host_enrichment", host_enrichment_config);

    if !dp.standalone_mode() {
        let client_config = remote_agent_client_config
            .ok_or_else(|| generic_error!("Remote Agent client configuration is required in connected mode."))?;
        let host_tags_config = HostTagsConfiguration::new(client_config.clone(), shared.tags.expected_tags_duration);
        if host_tags_config.enabled() {
            metrics_enrich_config = metrics_enrich_config.with_transform_builder("host_tags", host_tags_config);
        }
    }

    let endpoint_routing = MetricsEndpointRoutingConfiguration::new(
        &config.domains.metrics_endpoint_routing.metric_allowlists,
        &config.domains.metrics_endpoint_routing.metric_prefix_allowlists,
        &shared.endpoints.primary_endpoint(),
        &shared.endpoints.additional_endpoints,
    )?;
    blueprint.add_transform("metrics_enrich", metrics_enrich_config)?;

    add_metrics_output_pipelines_to_blueprint(blueprint, shared, routing_targets, &endpoint_routing)?;
    add_mrf_metrics_pipeline_to_blueprint(blueprint, config_system, shared, &config.domains.multi_region_failover)?;
    add_autoscaling_failover_metrics_pipeline_to_blueprint(blueprint, shared)?;

    Ok(())
}

/// Wires the single-region programmable metrics topology frame:
/// Sources -> `metrics_region` (one fused task) -> Encoders / Forwarders.
async fn add_programmable_metrics_pipeline_to_blueprint(
    blueprint: &mut TopologyBlueprint, config_system: &ConfigurationSystem, otlp: &OtlpPlan,
    remote_agent_client_config: Option<&RemoteAgentClientConfiguration>, shared: &SharedConfiguration,
    routing_targets: &Arc<RoutingTargetCatalog>,
) -> Result<(), GenericError> {
    let config = config_system.config();
    let dp = DataPlaneConfiguration::from_configuration(&config);

    let mut bindings = RuntimeBindings::default();
    if !dp.standalone_mode() && !shared.tags.expected_tags_duration.is_zero() {
        let client_config = remote_agent_client_config
            .ok_or_else(|| generic_error!("Remote Agent client configuration is required in connected mode."))?;
        let client = RemoteAgentClient::connect(client_config).await?;
        let host_tags_reply = client.get_host_tags().await?.into_inner();
        bindings = bindings.with_host_tags(HOST_TAGS_BINDING, filter_metric_host_tags(host_tags_reply.system));
    }

    let region_config = build_metric_region_configuration(&config, otlp, bindings)?;
    blueprint.add_transform(PROGRAMMABLE_METRICS_REGION, region_config)?;

    // Primary and endpoint-routed encoders connect directly to the region's outputs.
    let endpoint_routing = MetricsEndpointRoutingConfiguration::new(
        &config.domains.metrics_endpoint_routing.metric_allowlists,
        &config.domains.metrics_endpoint_routing.metric_prefix_allowlists,
        &shared.endpoints.primary_endpoint(),
        &shared.endpoints.additional_endpoints,
    )?;

    let mut dd_metrics_config = datadog_metrics_configuration(shared);
    if !endpoint_routing.selected_endpoints().is_empty() {
        dd_metrics_config = dd_metrics_config.with_routing(
            Arc::clone(routing_targets),
            endpoint_routing.unfiltered_targets(routing_targets),
        );
    }
    blueprint
        .add_encoder("dd_metrics_encode", dd_metrics_config)?
        .connect_components_in_order([PROGRAMMABLE_METRICS_REGION, "dd_metrics_encode", "dd_out"])?;

    for (index, policy) in endpoint_routing.policy_groups().iter().enumerate() {
        let region_output = format!("{PROGRAMMABLE_METRICS_REGION}.routing_{index}");
        let encoder_id = format!("metrics_routing_encode_{index}");
        let metrics_config = datadog_metrics_configuration(shared)
            .with_routing(Arc::clone(routing_targets), policy.targets(routing_targets));
        blueprint
            .add_encoder(encoder_id.as_str(), metrics_config)?
            .connect_components_in_order([region_output.as_str(), encoder_id.as_str(), "dd_out"])?;
    }

    // MRF encoder/forwarder branch (filtering runs inside `metrics_region`).
    let mrf_cfg = mrf_configuration(&config.domains.multi_region_failover);
    if let Some((mrf_dd_url, mrf_api_key)) = mrf_cfg.metrics_endpoint_override() {
        let mrf_metrics_config =
            datadog_metrics_configuration(shared).with_metrics_endpoint_override(mrf_dd_url.clone());
        let mrf_forwarder_config = DatadogForwarderConfiguration::for_endpoint_override(
            forwarder_configuration(shared),
            mrf_dd_url,
            mrf_api_key,
            config_system.live(|config| &config.domains.multi_region_failover.api_key),
            config_system.live(|config| &config.shared.secrets).map(Secrets::in_use),
        );
        let region_mrf_output = format!("{PROGRAMMABLE_METRICS_REGION}.{TARGET_MRF}");
        blueprint
            .add_encoder("mrf_metrics_encode", mrf_metrics_config)?
            .add_forwarder("mrf_dd_out", mrf_forwarder_config)?
            .connect_components_in_order([region_mrf_output.as_str(), "mrf_metrics_encode", "mrf_dd_out"])?;
    }

    // Autoscaling failover encoder/forwarder branch (filtering runs inside `metrics_region`).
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
    if af_cfg.is_branch_requested() {
        if let Some((ca_url, ca_token)) = ca_cfg.endpoint_and_token() {
            let af_metrics_config = datadog_metrics_configuration(shared).with_v2_series_only();
            let cluster_agent_forwarder_config =
                ClusterAgentForwarderConfiguration::new(forwarder_configuration(shared), ca_url, ca_token)
                    .error_context("Failed to configure Cluster Agent forwarder.")?;
            let region_af_output = format!("{PROGRAMMABLE_METRICS_REGION}.{TARGET_AUTOSCALING_FAILOVER}");
            blueprint
                .add_encoder("af_metrics_encode", af_metrics_config)?
                .add_forwarder("cluster_agent_out", cluster_agent_forwarder_config)?
                .connect_components_in_order([region_af_output.as_str(), "af_metrics_encode", "cluster_agent_out"])?;
        }
    }

    Ok(())
}

fn add_mrf_metrics_pipeline_to_blueprint(
    blueprint: &mut TopologyBlueprint, config_system: &ConfigurationSystem, shared: &SharedConfiguration,
    mrf: &multi_region_failover::Domain,
) -> Result<(), GenericError> {
    let mrf_config = mrf_configuration(mrf);

    let Some((mrf_dd_url, mrf_api_key)) = mrf_config.metrics_endpoint_override() else {
        if mrf_config.is_enabled() {
            warn!(
                "Multi-Region Failover is enabled, but multi_region_failover.api_key and one of \
                 multi_region_failover.dd_url or multi_region_failover.site are required for metrics forwarding. The \
                 MRF metrics branch will not be wired, and primary forwarding will continue. Restart ADP after \
                 configuring the static MRF endpoint settings."
            );
        }

        return Ok(());
    };

    // Only send metrics to the MRF branch while metric mirroring is active. When MRF is disabled at startup, the
    // connection can never be active, so the branch is never built.
    let mirroring_config = config_system.live(|config| &config.domains.multi_region_failover.metric_mirroring);
    let mrf_condition = if mrf_config.is_enabled() {
        live_condition(&mirroring_config, |mirroring| mirroring.enabled)
    } else {
        EdgeCondition::fixed(false)
    };
    let mrf_gateway_config =
        MetricFilterConfiguration::for_mrf(mrf_config.is_enabled(), mirroring_config.map(metric_mirroring));
    let mrf_metrics_config = datadog_metrics_configuration(shared).with_metrics_endpoint_override(mrf_dd_url.clone());

    let mrf_forwarder_config = DatadogForwarderConfiguration::for_endpoint_override(
        forwarder_configuration(shared),
        mrf_dd_url,
        mrf_api_key,
        config_system.live(|config| &config.domains.multi_region_failover.api_key),
        config_system.live(|config| &config.shared.secrets).map(Secrets::in_use),
    );

    blueprint
        .add_transform("mrf_metrics_gateway", mrf_gateway_config)?
        .add_encoder("mrf_metrics_encode", mrf_metrics_config)?
        .add_forwarder("mrf_dd_out", mrf_forwarder_config)?
        .connect_components_when("metrics_enrich", "mrf_metrics_gateway", mrf_condition)?
        .connect_components_in_order(["mrf_metrics_gateway", "mrf_metrics_encode", "mrf_dd_out"])?;

    Ok(())
}

// Build both sides of metric filtering together: the ordinary stream excludes selected endpoints, and each
// filtered stream targets only its policy's endpoints. This applies to both series and sketches.
fn add_metrics_output_pipelines_to_blueprint(
    blueprint: &mut TopologyBlueprint, shared: &SharedConfiguration, catalog: &Arc<RoutingTargetCatalog>,
    routing: &MetricsEndpointRoutingConfiguration,
) -> Result<(), GenericError> {
    let mut dd_metrics_config = datadog_metrics_configuration(shared);
    if !routing.selected_endpoints().is_empty() {
        dd_metrics_config = dd_metrics_config.with_routing(Arc::clone(catalog), routing.unfiltered_targets(catalog));
    }
    blueprint
        .add_encoder("dd_metrics_encode", dd_metrics_config)?
        .connect_components_in_order(["metrics_enrich", "dd_metrics_encode", "dd_out"])?;

    // Each policy group needs unique component IDs; indices keep endpoint names out of those IDs.
    for (index, policy) in routing.policy_groups().iter().enumerate() {
        let filter_id = format!("metrics_routing_filter_{index}");
        let encoder_id = format!("metrics_routing_encode_{index}");
        let filter_config = MetricFilterConfiguration::for_allowlist(
            policy.metric_allowlist.clone(),
            policy.metric_prefix_allowlist.clone(),
        );
        let metrics_config =
            datadog_metrics_configuration(shared).with_routing(Arc::clone(catalog), policy.targets(catalog));

        blueprint
            .add_transform(filter_id.as_str(), filter_config)?
            .add_encoder(encoder_id.as_str(), metrics_config)?
            .connect_components_in_order(["metrics_enrich", filter_id.as_str(), encoder_id.as_str(), "dd_out"])?;
    }

    Ok(())
}

fn add_autoscaling_failover_metrics_pipeline_to_blueprint(
    blueprint: &mut TopologyBlueprint, shared: &SharedConfiguration,
) -> Result<(), GenericError> {
    let af_config = AutoscalingFailoverConfiguration::new(
        shared.autoscaling_failover.enabled,
        shared.autoscaling_failover.metrics.clone(),
    );
    let cluster_agent = &shared.cluster_agent;
    let ca_config = ClusterAgentConfiguration {
        enabled: cluster_agent.enabled,
        url: cluster_agent.url.clone(),
        auth_token: cluster_agent.auth_token.clone(),
        kubernetes_service_name: cluster_agent.kubernetes_service_name.clone(),
    };

    let Some((ca_url, ca_token)) = ca_config.endpoint_and_token() else {
        if af_config.is_branch_requested() {
            warn!(
                "autoscaling.failover is enabled, but cluster_agent.enabled, cluster_agent.auth_token, and a resolvable \
                 Cluster Agent endpoint are required. Set cluster_agent.url or provide Kubernetes service env vars for \
                 cluster_agent.kubernetes_service_name. The autoscaling failover metrics branch will not be wired, and \
                 primary forwarding will continue."
            );
        }

        return Ok(());
    };

    if !af_config.is_branch_requested() {
        return Ok(());
    }

    let af_gateway_config = AutoscalingFailoverGatewayConfiguration::new(af_config);
    let af_metrics_config = datadog_metrics_configuration(shared).with_v2_series_only();
    let cluster_agent_forwarder_config =
        ClusterAgentForwarderConfiguration::new(forwarder_configuration(shared), ca_url, ca_token)
            .error_context("Failed to configure Cluster Agent forwarder.")?;

    blueprint
        .add_transform("af_metrics_gateway", af_gateway_config)?
        .add_encoder("af_metrics_encode", af_metrics_config)?
        .add_forwarder("cluster_agent_out", cluster_agent_forwarder_config)?
        .connect_components_in_order([
            "metrics_enrich",
            "af_metrics_gateway",
            "af_metrics_encode",
            "cluster_agent_out",
        ])?;

    Ok(())
}

/// The component that applies the logs processing rules.
const LOGS_PROCESS: &str = "logs_process";

/// The forwarder that sends logs to the logs intake.
const LOGS_OUT: &str = "dd_logs_out";

/// Returns the component that check and OTLP logs enter the logs pipeline through.
///
/// Logs go through `logs_process` only when there are processing rules that apply to them, so that they don't pay for
/// an extra component otherwise. Invalid rules select `logs_process` too, though building the logs pipeline fails on
/// them first.
fn logs_pipeline_input(logs: &logs::Domain) -> &'static str {
    match logs.validate_processing_rules() {
        Ok(rules) if logs_processing_rules(&rules).is_empty() => "dd_logs_encode",
        _ => LOGS_PROCESS,
    }
}

/// Resolves the logs intakes, and returns the configuration of the forwarder that sends logs to them.
///
/// The API keys follow the live configuration. The rest of the routing is fixed when the topology is built.
fn resolve_logs_forwarder(
    config_system: &ConfigurationSystem, config: &SalukiConfiguration,
) -> Result<DatadogLogsForwarderConfiguration, GenericError> {
    let endpoints = &config.shared.endpoints;
    let logs = &config.domains.logs;
    let live_endpoints = || config_system.live(|config| &config.shared.endpoints);

    let primary = endpoints
        .logs_primary_endpoint()
        .error_context("Invalid logs intake endpoint.")?;
    log_logs_endpoint(&primary);

    let (additional, warnings) = endpoints
        .logs_additional_destinations(&primary)
        .error_context("Invalid logs intake endpoint for dual shipping.")?;
    for warning in &warnings {
        warn!(%warning, "Additional logs destination configuration problem.");
    }
    let additional = additional
        .into_iter()
        .map(|destination| {
            log_logs_endpoint(&destination.endpoint);
            let startup_api_key = endpoints.logs_destination_api_key(&destination.api_key).to_string();
            let api_key = destination.api_key.clone();
            let api_key =
                live_endpoints().map(move |endpoints| endpoints.logs_destination_api_key(&api_key).to_string());
            additional_logs_destination(&logs.sender, &destination, startup_api_key, api_key)
        })
        .collect();

    Ok(logs_forwarder_configuration(
        &config.shared,
        logs,
        &primary,
        live_endpoints().map(|endpoints| endpoints.logs_api_key().to_string()),
        additional,
        resolve_logs_failover(config_system, config),
        config_system.live(|config| &config.shared.secrets).map(Secrets::in_use),
    ))
}

/// Resolves the logs destination of the failover region, or returns `None` when logs can't fail over.
///
/// A failover region that can't be used logs a warning, and logs still go to the other destinations.
fn resolve_logs_failover(
    config_system: &ConfigurationSystem, config: &SalukiConfiguration,
) -> Option<LogsFailoverDestination> {
    let failover = &config.domains.multi_region_failover;
    if !failover.enabled {
        return None;
    }

    let endpoint = match config.shared.endpoints.logs_failover_endpoint(failover) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            warn!(%error, "Invalid logs intake endpoint for the failover region. Logs can't fail over.");
            return None;
        }
    };
    let (Some(endpoint), Some(api_key)) = (endpoint, &failover.api_key) else {
        warn!(
            required_keys =
                "multi_region_failover.api_key, and multi_region_failover.dd_url or multi_region_failover.site",
            "Logs can't fail over, because the failover region isn't fully configured. Logs still go to the other \
             destinations. Set the required keys, and restart ADP."
        );
        return None;
    };
    // The forwarder doesn't build with such a key. The error doesn't show the key.
    if let Err(error) = HeaderValue::from_str(api_key.trim()) {
        warn!(
            config_key = "multi_region_failover.api_key",
            %error,
            "Logs can't fail over, because the API key of the failover region can't go in an HTTP header. Correct the \
             key, and restart ADP."
        );
        return None;
    }

    let live_failover = || config_system.live(|config| &config.domains.multi_region_failover);
    let state = live_failover().map(logs_failover_state);
    // A fixed setting never turns the failover on, so don't hold memory for it.
    if state.is_fixed() && !failover.logs_failover.enabled {
        return None;
    }

    log_logs_endpoint(&endpoint);
    Some(LogsFailoverDestination {
        endpoint: endpoint.base_url(),
        startup_api_key: api_key.clone(),
        api_key: live_failover().map(|failover| failover.api_key.clone().unwrap_or_default()),
        state,
    })
}

/// Returns the live filter that selects the logs that can go to the failover region.
fn live_logs_failover_filter(config_system: &ConfigurationSystem) -> Live<LogsFailoverFilter> {
    config_system
        .live(|config| &config.domains.multi_region_failover.logs_failover)
        .map(logs_failover_filter)
}

/// Logs where an endpoint of the logs forwarder comes from, and the problems found while resolving it.
fn log_logs_endpoint(endpoint: &LogsEndpoint) {
    for warning in &endpoint.warnings {
        warn!(%warning, "Logs intake endpoint configuration conflict.");
    }
    debug!(endpoint = %endpoint.base_url(), source = endpoint.source, "Sending logs to a logs intake.");
}

async fn add_baseline_logs_pipeline_to_blueprint(
    blueprint: &mut TopologyBlueprint, logs: &logs::Domain, forwarder: DatadogLogsForwarderConfiguration,
    failover_filter: Option<Live<LogsFailoverFilter>>, env_provider: &RemoteAgentEnvironmentProvider,
) -> Result<(), GenericError> {
    // Like the Agent's logs agent, fail to start on invalid processing rules. Only the logs pipeline uses them, so the
    // other pipelines don't depend on them being valid.
    let processing_rules = logs_processing_rules(
        &logs
            .validate_processing_rules()
            .error_context("Invalid processing rules.")?,
    );

    // Create the back half of the logs processing pipeline.
    //
    // Like the Agent's logs processor, the encoder sends a log without a hostname with the Agent's hostname, and
    // leaves out the tags that the tag filters remove.
    let default_hostname = env_provider
        .host()
        .get_hostname()
        .await
        .error_context("Failed to get default hostname for logs.")?;

    // Like the Agent's logs batch strategy, the encoder fills and compresses its payloads with the logs batching and
    // compression settings. It sends a payload once it is full, and the logs it holds at every `logs_config.batch_wait`,
    // on a fixed ticker: https://github.com/DataDog/datadog-agent/blob/61eda211fab8eae5e985d054def338756d631c1f/comp/logs-library/sender/batch_strategy.go#L151
    let batcher = &logs.batcher;
    let mut dd_logs_config = DatadogLogsConfiguration::new(
        logs_compression(&logs.compression),
        batcher.max_size,
        batcher.max_content_size,
    )
    .with_default_hostname(default_hostname)
    .with_tag_filters(logs_tag_filters(logs));
    if let Some(filter) = failover_filter {
        dd_logs_config = dd_logs_config.with_failover(filter);
    }
    let dd_logs_config = BufferedIncrementalConfiguration::new(dd_logs_config, batcher.wait).with_periodic_flush();

    blueprint
        // Components.
        .add_encoder("dd_logs_encode", dd_logs_config)?
        .add_forwarder(LOGS_OUT, forwarder)?
        // Logs.
        .connect_components("dd_logs_encode", LOGS_OUT)?;

    if !processing_rules.is_empty() {
        let processing_rules = LogsProcessingRulesConfiguration::new(processing_rules);
        blueprint
            .add_transform(
                LOGS_PROCESS,
                ChainedConfiguration::default().with_transform_builder("processing_rules", processing_rules),
            )?
            .connect_components(LOGS_PROCESS, "dd_logs_encode")?;
    }

    Ok(())
}

fn add_baseline_events_pipeline_to_blueprint(
    blueprint: &mut TopologyBlueprint, shared: &SharedConfiguration,
) -> Result<(), GenericError> {
    let metrics_encoding = &shared.metrics_encoding;
    let compression = &shared.endpoints.compression;
    // TODO(#3001): pass `shared.metrics_encoding.flush_timeout`; the default preserves existing behavior.
    let dd_events_config = BufferedIncrementalConfiguration::new(
        DatadogEventsConfiguration {
            max_payload_size: metrics_encoding.max_payload_size,
            max_uncompressed_payload_size: metrics_encoding.max_uncompressed_payload_size,
            compressor_kind: compression.compressor_kind.clone(),
            zstd_level: compression.effective_zstd_level(),
            log_payloads: metrics_encoding.log_payloads,
        },
        DEFAULT_ENCODER_FLUSH_TIMEOUT,
    );

    blueprint
        .add_encoder("dd_events_encode", dd_events_config)?
        .connect_components("dd_events_encode", "dd_out")?;

    Ok(())
}

fn add_baseline_service_checks_pipeline_to_blueprint(
    blueprint: &mut TopologyBlueprint, shared: &SharedConfiguration,
) -> Result<(), GenericError> {
    let metrics_encoding = &shared.metrics_encoding;
    let compression = &shared.endpoints.compression;
    // TODO(#3001): pass `shared.metrics_encoding.flush_timeout`; the default preserves existing behavior.
    let dd_service_checks_config = BufferedIncrementalConfiguration::new(
        DatadogServiceChecksConfiguration {
            max_payload_size: metrics_encoding.max_payload_size,
            max_uncompressed_payload_size: metrics_encoding.max_uncompressed_payload_size,
            compressor_kind: compression.compressor_kind.clone(),
            zstd_level: compression.effective_zstd_level(),
            log_payloads: metrics_encoding.log_payloads,
        },
        DEFAULT_ENCODER_FLUSH_TIMEOUT,
    );

    blueprint
        .add_encoder("dd_service_checks_encode", dd_service_checks_config)?
        .connect_components("dd_service_checks_encode", "dd_out")?;

    Ok(())
}

async fn add_baseline_traces_pipeline_to_blueprint(
    blueprint: &mut TopologyBlueprint, config_system: &ConfigurationSystem,
    env_provider: &RemoteAgentEnvironmentProvider, features: &FeatureDetector,
    trace_sampling: Option<TraceSamplingSubscription>, semantic_registry: SemanticRegistryProvider,
    service_rates: ServiceRates,
) -> Result<(), GenericError> {
    let config = config_system.config();
    let agent_env = AgentEnv::resolve(
        config.domains.traces.apm_env.as_deref(),
        config.domains.traces.env.as_deref(),
        &config.shared.tags.tags,
        &config.shared.tags.extra_tags,
    );
    // The trace encoder and the stats transform look up container tags to fill in missing version data. Stats also
    // carry those tags as infra tags.
    let workload_provider = Arc::new(env_provider.workload().clone());
    // The trace sampler and the trace encoder follow the same remote sampling configuration.
    let trace_sampling = trace_sampling.unwrap_or_default();
    // The Azure App Services extension adds function tags to trace payloads, and makes the span-derived primary tags
    // apply.
    let azure_app_services_extension = features.is_feature_available(Feature::AzureAppServicesExtension);
    let mut dd_traces_config = trace_configuration(
        &config.domains.traces,
        &config.shared,
        agent_env.clone(),
        trace_sampling.clone(),
        azure_app_services_extension,
    )
    .with_environment_provider(env_provider.clone())
    .await?;
    dd_traces_config.workload_provider = Some(workload_provider.clone());
    // The trace encoder and the stats transform share one buffer, so they share its cap and its deny list.
    let container_tags_buffer = container_tags_buffer(
        &config.domains.traces,
        &config.domains.apm,
        datadog_agent_config::is_containerized(),
        features.is_feature_available(Feature::Kubernetes),
        config.shared.static_tags.eks_fargate,
    );
    dd_traces_config.container_tags_buffer = container_tags_buffer.clone();
    let mut trace_sampler_config =
        trace_sampler_configuration(&config.domains.traces, agent_env.clone(), trace_sampling, service_rates);
    // The sampler's telemetry carries the Agent's hostname, as the trace-agent's metrics do.
    trace_sampler_config.default_hostname = Some(
        env_provider
            .host()
            .get_hostname()
            .await
            .error_context("Failed to get default hostname for the trace sampler.")?
            .into(),
    );

    let global_tags = trace_global_tags();
    if global_tags.origin.is_some() || !global_tags.span_tags.is_empty() {
        // Span tag values have not passed through tag replacement, which can redact them.
        let span_tag_names: Vec<_> = global_tags.span_tags.iter().map(|(name, _)| *name).collect();
        info!(origin = ?global_tags.origin, ?span_tag_names, "Applying global trace tags.");
    }

    let trace_obfuscation_config = TraceObfuscationConfiguration::new(
        obfuscation_configuration(&config.domains.traces),
        config.domains.traces.obfuscation.sql.dbms.clone(),
    );
    let trace_truncation_config = TraceTruncationConfiguration {
        max_resource_len: effective_max_resource_len(&config.domains.traces),
    };
    let trace_tag_replacer_config = trace_tag_replacer_configuration(&config.domains.traces);

    // Both trace branches merge here. Global tags go first so they pass through the same sanitization as tracer tags.
    // Match the trace-agent's order: obfuscation, truncation, then replacement.
    let traces_process_config = ChainedConfiguration::default()
        .with_transform_builder(
            "trace_global_tags",
            TraceGlobalTagsConfiguration::new(global_tags.origin, global_tags.span_tags),
        )
        .with_transform_builder("trace_obfuscation", trace_obfuscation_config)
        .with_transform_builder("trace_truncation", trace_truncation_config)
        .with_transform_builder("trace_tag_replacer", trace_tag_replacer_config);
    let apm_onboarding_config =
        ChainedConfiguration::default().with_transform_builder("apm_onboarding", ApmOnboardingConfiguration);
    let mut apm_stats_transform_config = apm_stats_configuration(
        &config.domains.traces,
        agent_env.clone(),
        semantic_registry,
        azure_app_services_extension,
    )
    .with_environment_provider(env_provider.clone())
    .await?;
    apm_stats_transform_config.workload_provider = Some(workload_provider);
    apm_stats_transform_config.container_tags_buffer = container_tags_buffer;
    let dd_apm_stats_encoder = DatadogApmStatsEncoderConfiguration::new(agent_env)
        .with_environment_provider(env_provider.clone())
        .await?;

    blueprint
        .add_transform("traces_process", traces_process_config)?
        .add_transform("trace_sampler", trace_sampler_config)?
        .add_transform("apm_onboarding", apm_onboarding_config)?
        .add_transform("dd_apm_stats", apm_stats_transform_config)?
        .add_encoder("dd_stats_encode", dd_apm_stats_encoder)?
        .add_encoder("dd_traces_encode", dd_traces_config)?
        // Onboarding runs after sampling, so a service is only recorded as seen once one of its traces is kept.
        .connect_components_in_order(["traces_process", "trace_sampler", "apm_onboarding"])?
        .connect_components("apm_onboarding", ["dd_apm_stats", "dd_traces_encode"])?
        // The sampler reports its sampling telemetry as metric events through this dedicated
        // output, delivering the metrics through the metrics pipeline to the backend.
        .connect_components(
            "trace_sampler.metrics",
            metrics_entry_component(&DataPlaneConfiguration::from_configuration(&config)),
        )?
        .connect_components("dd_apm_stats", "dd_stats_encode")?
        .connect_components(["dd_traces_encode", "dd_stats_encode"], "dd_traces_out")?;

    Ok(())
}

/// Adds the forwarder that sends traces and APM stats to the Multi-Region Failover region.
///
/// Without a failover endpoint and API key at startup, the forwarder isn't added.
fn add_mrf_traces_pipeline_to_blueprint(
    blueprint: &mut TopologyBlueprint, config_system: &ConfigurationSystem, shared: &SharedConfiguration,
    mrf: &multi_region_failover::Domain,
) -> Result<(), GenericError> {
    let mrf_config = mrf_configuration(mrf);

    let Some((mrf_dd_url, mrf_api_key)) = mrf_config.traces_endpoint_override() else {
        if mrf_config.is_enabled() {
            warn!(
                "Multi-Region Failover is enabled, but multi_region_failover.api_key and one of \
                 multi_region_failover.dd_url or multi_region_failover.site are required for trace and APM stats \
                 forwarding. The MRF traces branch will not be wired, and primary forwarding will continue. Restart \
                 ADP after configuring the static MRF endpoint settings."
            );
        }

        return Ok(());
    };

    // The trace-agent sends to the failover URL as provided, with no derived intake host.
    let mrf_forwarder_config = DatadogForwarderConfiguration::for_exact_endpoint_override(
        traces_forwarder_configuration(shared),
        mrf_dd_url,
        mrf_api_key,
        config_system.live(|config| &config.domains.multi_region_failover.api_key),
        config_system.live(|config| &config.shared.secrets).map(Secrets::in_use),
    );

    blueprint.add_forwarder("mrf_traces_out", mrf_forwarder_config)?;
    connect_apm_encoders_to_mrf(blueprint, config_system)
}

/// Connects the trace and APM stats encoders to the Multi-Region Failover forwarder.
///
/// The encoders send to the failover region only while `multi_region_failover.failover_apm` is on, and follow each
/// change to it. The connections to the primary forwarder don't depend on it.
fn connect_apm_encoders_to_mrf(
    blueprint: &mut TopologyBlueprint, config_system: &ConfigurationSystem,
) -> Result<(), GenericError> {
    let apm_failover = config_system.live(|config| &config.domains.multi_region_failover.apm_failover);
    for encoder in ["dd_traces_encode", "dd_stats_encode"] {
        blueprint.connect_components_when(encoder, "mrf_traces_out", live_condition(&apm_failover, |on| *on))?;
    }

    Ok(())
}

/// Subdirectory of `run_path` that holds DogStatsD capture files when no capture path is configured.
const DOGSTATSD_CAPTURE_DIR: &str = "dsd_capture";

/// Resolves the directory that DogStatsD capture files are written to by default.
///
/// An unset capture path falls back to `run_path` plus `dsd_capture`. When neither is available, the source starts
/// without a default and a capture session must name its own path.
fn dogstatsd_capture_path(capture_path: &Path, run_path: &Option<PathBuf>) -> PathBuf {
    if capture_path.parent().is_some() {
        return capture_path.to_path_buf();
    }

    match run_path {
        Some(run_path) => run_path.join(DOGSTATSD_CAPTURE_DIR),
        None => {
            debug!(
                "`dogstatsd_capture_path` and `run_path` were empty. Default DogStatsD capture path is unavailable."
            );
            PathBuf::new()
        }
    }
}

/// Builds the DogStatsD source configuration from the typed model and the running environment.
///
/// The configuration carries the capture and replay control handles, which the caller clones to serve the capture
/// and replay APIs, and the listening signal, which the caller clones for the offline reporter.
fn dogstatsd_source_configuration(
    config: &SalukiConfiguration, env_provider: &RemoteAgentEnvironmentProvider, features: &FeatureDetector,
    default_hostname: MetaString,
) -> DogStatsDConfiguration {
    let dogstatsd = &config.domains.dogstatsd;
    let listeners = &dogstatsd.listeners;
    let contexts = &dogstatsd.contexts;
    let origin = &dogstatsd.origin;

    let mut additional_tags = dogstatsd.tags.clone();
    additional_tags.extend(resolve_static_tags(
        &config.shared.static_tags,
        &config.shared.tags,
        EcsEnvironment::from_features(features),
    ));

    let workload_provider = Arc::new(env_provider.workload().clone());

    DogStatsDConfiguration {
        default_hostname,
        buffer_size: listeners.buffer_size,
        buffer_count: listeners.buffer_count,
        buffer_count_max: listeners.buffer_count_max,
        workers_count: listeners.workers_count,
        port: listeners.port,
        socket_receive_buffer_size: listeners.so_rcvbuf,
        tcp_port: listeners.tcp_port,
        statsd_forward_host: listeners.forward_host.as_deref().map(MetaString::from),
        statsd_forward_port: listeners.forward_port,
        queue_size: listeners.queue_size,
        socket_path: listeners.socket.clone(),
        socket_stream_path: listeners.stream_socket.clone(),
        stream_log_too_big: listeners.stream_log_too_big,
        require_listener: listeners.require_listener,
        pipe_name: listeners.pipe_name.clone(),
        windows_pipe_security_descriptor: listeners.windows_pipe_security_descriptor.clone(),
        disable_verbose_logs: dogstatsd.debug_log.disable_verbose_logs,
        eol_required: listeners.eol_required.clone(),
        bind_host: config.shared.bind_host.value.clone(),
        non_local_traffic: listeners.non_local_traffic,
        autoscale_udp_listeners: listeners.autoscale_udp_listeners,
        allow_context_heap_allocations: contexts.allow_context_heap_allocs,
        no_aggregation_pipeline_support: dogstatsd.aggregation.no_aggregation_pipeline,
        context_string_interner_entry_count: contexts.string_interner_size,
        context_string_interner_size_bytes: contexts.string_interner_size_bytes.map(ByteSize::b),
        cached_contexts_limit: contexts.cached_contexts_limit,
        cached_tagsets_limit: contexts.cached_tagsets_limit,
        context_expiry_seconds: dogstatsd.aggregation.context_expiry_seconds,
        permissive_decoding: listeners.permissive_decoding,
        set_timing_unit: listeners.set_timing_unit,
        minimum_sample_rate: contexts.minimum_sample_rate,
        enable_payloads: EnablePayloadsConfiguration {
            series: dogstatsd.enable_payloads.series,
            sketches: dogstatsd.enable_payloads.sketches,
            events: dogstatsd.enable_payloads.events,
            service_checks: dogstatsd.enable_payloads.service_checks,
        },
        origin_enrichment: OriginEnrichmentConfiguration {
            origin_detection_uds: origin.detection,
            entity_id_precedence: origin.entity_id_precedence,
            tag_cardinality: origin_tag_cardinality(origin.tag_cardinality),
            origin_detection_unified: origin.unified,
            origin_detection_client: origin.detection_client,
            always_add_global_tags: config.shared.static_tags.eks_fargate,
        },
        origin_telemetry_enabled: dogstatsd.telemetry.origin_breakdown,
        workload_provider: Some(workload_provider.clone()),
        additional_tags,
        capture_control: DogStatsDCaptureControl::with_workload_provider(
            dogstatsd_capture_path(&listeners.capture_path, &config.shared.run_path),
            listeners.capture_depth,
            Some(workload_provider),
        ),
        replay_control: DogStatsDReplayControl::new(),
        listening: DogStatsDListening::new(),
    }
}

/// Returns the directory of the offline reporter's heartbeat file and the heartbeat interval, if the reporter runs.
///
/// The reporter runs when `telemetry.offlinereporter.enabled` is set, with a non-zero heartbeat interval and a
/// `run_path`. Otherwise, this logs why the reporter doesn't run when it is enabled.
fn offline_reporter_settings(config: &SalukiConfiguration) -> Option<(&Path, Duration)> {
    let reporter = &config.domains.dogstatsd.telemetry.offline_reporter;
    if !reporter.enabled {
        return None;
    }

    if reporter.heartbeat_interval.is_zero() {
        warn!(
            "`telemetry.offlinereporter.heartbeat_interval` must be greater than zero. The DogStatsD offline reporter \
             is disabled."
        );
        return None;
    }

    let Some(run_path) = config.shared.run_path.as_deref() else {
        warn!("`run_path` isn't set, so ADP can't write a heartbeat file. The DogStatsD offline reporter is disabled.");
        return None;
    };

    Some((run_path, reporter.heartbeat_interval))
}

async fn add_dsd_pipeline_to_blueprint(
    blueprint: &mut TopologyBlueprint, config_system: &ConfigurationSystem,
    env_provider: &RemoteAgentEnvironmentProvider, features: &FeatureDetector,
) -> Result<DogStatsDAPIWorker, GenericError> {
    // We're creating the "front half" of the DogStatsD pipeline, which deals solely with accepting DogStatsD payloads,
    // and enriching/processing them in DSD-specific ways, relevant to how the Datadog Agent is expected to behave.
    //
    //                                                 ┌─────────────────────┐
    //                              metrics            │      DogStatsD      │
    //               ┌ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ │       (source)      │ ─ ─ ─ ─ ─ ─ ─ ┐
    //               │                 │               └─────────────────────┘               │
    //               │                 │                          │                          │
    //               │                 │                          │ service checks           │ events
    //               │                 ▼                          ▼                          ▼
    //               │      ┌─────────────────────┐    ┌─────────────────────┐    ┌─────────────────────┐
    //               │      │     DSD Enrich      │    │     DSD Service     │    │     DSD Events      │
    //               │      │ (chained transform) │    │    Checks (encoder) │    │      (encoder)      │
    //               │      │┌───────────────────┐│    └─────────────────────┘    └─────────────────────┘
    //               │      ││    DSD Mapper     ││               │                          │
    //               │      │└───────────────────┘│               │                          │
    //               │      └─────────────────────┘               │                          │
    //               │                 │                          │                          │
    //               │                 ▼                          │                          │
    //               │      ┌─────────────────────┐               │                          │
    //               │      │  DSD Prefix/Filter  │               │                          │
    //               │      │     (transform)     │               │                          │
    //               │      └─────────────────────┘               │                          │
    //               │                 │                          │                          │
    //               │                 │        ┌ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┐           │
    //               │                 └ ─ ─ ─▶ │        Metrics Pipeline       │           │
    //               │                          │  (aggregate, enrich, encode)  │           │
    //               │                          └ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘           │
    //               │                                       │                               │
    //               ▼                                       ▼                               ▼
    //    ┌─────────────────────┐    ┌ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┐
    //    │      DSD Stats      │    │                           Forwarder                             │
    //    │    (destination)    │    │                       (Datadog Platform)                        │
    //    └─────────────────────┘    └ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘

    let default_hostname = env_provider
        .host()
        .get_hostname()
        .await
        .error_context("Failed to get default hostname for DogStatsD source.")?;
    let typed = config_system.config();
    let default_hostname = MetaString::from(default_hostname);
    let dsd_config = dogstatsd_source_configuration(&typed, env_provider, features, default_hostname.clone());
    let offline_reporter_config = offline_reporter_settings(&typed).map(|(run_path, heartbeat_interval)| {
        OfflineReporterConfiguration::new(
            default_hostname,
            run_path,
            heartbeat_interval,
            dsd_config.listening.clone(),
        )
    });
    let prefix_filter = &typed.domains.dogstatsd.prefix_filter;
    let dsd_prefix_filter_configuration = DogStatsDPrefixFilterConfiguration::new(
        prefix_filter.metric_namespace.clone(),
        prefix_filter.metric_namespace_blocklist.clone(),
        config_system
            .live(|config| &config.domains.dogstatsd.metric_filter)
            .map(metric_name_filter),
    );
    let mapper = &typed.domains.dogstatsd.mapper;
    let mapper_profiles = dogstatsd_mapper_profiles(mapper);
    let dsd_mapper_config =
        DogStatsDMapperConfiguration::new(mapper.string_interner_size_bytes, mapper.cache_size, mapper_profiles);
    let dsd_enrich_config =
        ChainedConfiguration::default().with_transform_builder("dogstatsd_mapper", dsd_mapper_config);
    let dsd_tag_filterlist_config = TagFilterlistConfiguration::new(
        config_system
            .live(|config| &config.domains.dogstatsd.tag_filterlist)
            .map(|entries| tag_filter_entries(entries)),
        &tag_value_allowlist(&typed.domains.dogstatsd.tag_value_allowlist),
        typed.domains.dogstatsd.aggregation.aggregator_tag_filter_cache_capacity,
    );
    let aggregation = &typed.domains.dogstatsd.aggregation;
    let histogram = &typed.shared.metrics_encoding.histogram;
    let dsd_hist_config = HistogramConfiguration::new(
        &histogram.aggregates,
        &histogram.percentiles,
        histogram.copy_to_distribution,
        histogram.copy_to_distribution_prefix.clone(),
    );
    let (dsd_context_snapshot_handle, dsd_context_snapshot_receiver) = aggregate_context_snapshot_channel();
    let dsd_agg_config = AggregateConfiguration {
        window_duration_seconds: aggregation.window_duration_seconds,
        primary_flush_interval: aggregation.flush_interval,
        context_limit: aggregation.context_limit,
        flush_open_windows: aggregation.flush_open_windows,
        counter_expiry_seconds: aggregation.counter_expiry_seconds,
        hist_config: dsd_hist_config,
        origin_telemetry_enabled: typed.domains.dogstatsd.telemetry.origin_breakdown,
        context_snapshot_receiver: dsd_context_snapshot_receiver,
    };
    let dsd_no_agg_split_config = DogStatsDNoAggSplitConfiguration::new(aggregation.passthrough_idle_flush_timeout);
    let dsd_post_agg_filter_config = DogStatsDPostAggregateFilterConfiguration::new(
        config_system
            .live(|config| &config.domains.dogstatsd.metric_filter)
            .map(metric_name_filter),
        &histogram.aggregates,
        &histogram.percentiles,
    );
    let events_enrich_config = ChainedConfiguration::default().with_transform_builder(
        "host_enrichment",
        HostEnrichmentConfiguration::from_environment_provider(env_provider.clone()),
    );
    let service_checks_enrich_config = ChainedConfiguration::default().with_transform_builder(
        "host_enrichment",
        HostEnrichmentConfiguration::from_environment_provider(env_provider.clone()),
    );

    // Resolve the platform default log path when unset.
    let debug_log = &typed.domains.dogstatsd.debug_log;
    let debug_log_file = debug_log
        .log_file
        .clone()
        .unwrap_or_else(PlatformSettings::get_default_dogstatsd_log_file_path);
    if debug_log_file.to_str().is_none() {
        return Err(generic_error!(
            "dogstatsd_log_file must be valid UTF-8, got '{}'",
            debug_log_file.display()
        ));
    }

    let dsd_debug_log_config = DogStatsDDebugLogConfiguration {
        metrics_stats_enabled: config_system.live(|config| &config.domains.dogstatsd.debug_log.metrics_stats_enable),
        log_file: debug_log_file,
        log_file_max_size: debug_log.log_file_max_size,
        log_file_max_rolls: debug_log.log_file_max_rolls,
    };
    let dsd_stats_config = DogStatsDStatisticsConfiguration::new();

    let stats_api_handler = dsd_stats_config.api_handler();
    let dsd_stats_collection_active = dsd_stats_config.collection_active();
    let capture_api_handler = DogStatsDCaptureAPIHandler::new(dsd_config.capture_control.clone());
    let replay_api_handler = DogStatsDReplayAPIHandler::new(dsd_config.replay_control.clone());
    let context_dump_api_handler = DogStatsDContextDumpAPIHandler::new(
        vec![dsd_context_snapshot_handle],
        typed.shared.run_path.clone().unwrap_or_default(),
    );

    let dp = DataPlaneConfiguration::from_configuration(&typed);

    blueprint
        // Components.
        .add_source("dsd_in", dsd_config)?
        .add_transform("events_enrich", events_enrich_config)?
        .add_transform("service_checks_enrich", service_checks_enrich_config)?
        .add_destination("dsd_stats_out", dsd_stats_config)?
        .add_destination("dsd_client_telemetry_out", DogStatsDClientTelemetryConfiguration)?
        // Events.
        .connect_components_in_order(["dsd_in.events", "events_enrich", "dd_events_encode"])?
        // Service checks.
        .connect_components_in_order([
            "dsd_in.service_checks",
            "service_checks_enrich",
            "dd_service_checks_encode",
        ])?
        // DogStatsD Stats. Metrics are only used while a statistics collection is in progress, so only send them then.
        .connect_components_when(
            "dsd_in.metrics",
            "dsd_stats_out",
            EdgeCondition::from_watch(dsd_stats_collection_active),
        )?;

    if dp.programmable_metrics_enabled() {
        let client_telemetry_out = format!("{PROGRAMMABLE_METRICS_REGION}.{TARGET_CLIENT_TELEMETRY}");
        blueprint
            .connect_components("dsd_in.metrics", PROGRAMMABLE_METRICS_REGION)?
            .connect_components(client_telemetry_out.as_str(), "dsd_client_telemetry_out")?;
    } else {
        blueprint
            .add_transform("dsd_prefix_filter", dsd_prefix_filter_configuration)?
            .add_transform("dsd_enrich", dsd_enrich_config)?
            .add_transform("dsd_tag_filterlist", dsd_tag_filterlist_config)?
            .add_transform("dsd_agg", dsd_agg_config)?
            .add_transform("dsd_post_agg_filter", dsd_post_agg_filter_config)?
            // Post-aggregation client telemetry for RAR/COAT.
            .connect_components("dsd_post_agg_filter", "dsd_client_telemetry_out")?;

        // Metrics.
        //
        // `dsd_no_agg_split` only earns a place in the pipeline when the no-aggregation pipeline is enabled. With it
        // disabled, every metric is aggregated, so the split would have nothing to route out of the aggregation path
        // and would sit in the hottest part of the process as a pure forwarder.
        if aggregation.no_aggregation_pipeline {
            blueprint
                .add_transform("dsd_no_agg_split", dsd_no_agg_split_config)?
                .connect_components_in_order([
                    "dsd_in.metrics",
                    "dsd_enrich",
                    "dsd_prefix_filter",
                    "dsd_no_agg_split",
                    "dsd_tag_filterlist",
                    "dsd_agg",
                    "dsd_post_agg_filter",
                    "metrics_enrich",
                ])?
                // Timestamped metrics skip tag filtering and aggregation, rejoining the pipeline after the aggregate
                // transform.
                .connect_components("dsd_no_agg_split.passthrough", "dsd_post_agg_filter")?;
        } else {
            blueprint.connect_components_in_order([
                "dsd_in.metrics",
                "dsd_enrich",
                "dsd_prefix_filter",
                "dsd_tag_filterlist",
                "dsd_agg",
                "dsd_post_agg_filter",
                "metrics_enrich",
            ])?;
        }
    }

    // DogStatsD debug log. Metrics are only used while metrics stats logging is enabled, so only send them then. When
    // debug logging is disabled entirely, the connection can never be active, so the destination is never built.
    let debug_log_condition = if debug_log.logging_enabled {
        live_condition(&dsd_debug_log_config.metrics_stats_enabled, |enabled| *enabled)
    } else {
        EdgeCondition::fixed(false)
    };
    blueprint
        .add_destination("dsd_debug_log_out", dsd_debug_log_config)?
        .connect_components_when("dsd_in.metrics", "dsd_debug_log_out", debug_log_condition)?;

    // The offline duration is ADP's own telemetry, like liveness, so it skips the DogStatsD-specific processing and
    // aggregation, and joins the metrics pipeline where DogStatsD metrics leave it.
    if let Some(offline_reporter_config) = offline_reporter_config {
        blueprint
            .add_source("dsd_offline_reporter_in", offline_reporter_config)?
            .connect_components("dsd_offline_reporter_in", "metrics_enrich")?;
    }

    Ok(DogStatsDAPIWorker {
        stats_api_handler,
        capture_api_handler,
        replay_api_handler,
        context_dump_api_handler,
    })
}

async fn add_apm_pipeline_to_blueprint(
    blueprint: &mut TopologyBlueprint, config_system: &ConfigurationSystem,
    env_provider: &RemoteAgentEnvironmentProvider, agent_client: Option<&RemoteAgentClientConfiguration>,
    semantic_registry: SemanticRegistryProvider, service_rates: ServiceRates, metrics_destination: &str,
) -> Result<(), GenericError> {
    let config = config_system.config();
    let default_hostname: MetaString = env_provider
        .host()
        .get_hostname()
        .await
        .error_context("Failed to get default hostname for APM source.")?
        .into();
    // In standalone mode there is no workload provider, so the provider finds nothing and the source forwards requests
    // without a container ID
    let workload = Arc::new(env_provider.workload().clone());
    let dd_traces_in = apm_source_configuration(
        &config,
        datadog_agent_config::is_containerized(),
        Some(workload),
        config_system.live(|config| &config.shared.endpoints.api_key),
        agent_client.cloned(),
        semantic_registry,
        default_hostname.clone(),
        service_rates,
    );
    blueprint.add_source("dd_traces_in", dd_traces_in)?;

    if DataPlaneConfiguration::from_configuration(&config).native_trace_intake_enabled() {
        // Datadog traces are normalized, then join the shared trace pipeline that OTLP traces also feed.
        let traces = &config.domains.traces;
        if traces.features.contains(&ApmFeature::DisableConvertTraces) {
            // The trace-agent decodes into its legacy span model with this feature. ADP only has the v1 model, which
            // the trace-agent uses by default.
            warn!(
                "`apm_config.features` contains `disable-convert-traces`, which ADP ignores: ADP processes the traces \
                 it receives as the trace-agent does without this feature."
            );
        }
        let dd_traces_normalize_config = DatadogTraceNormalizerConfiguration::new()
            .with_component2name(traces.features.contains(&ApmFeature::Component2Name))
            .with_default_hostname(default_hostname);
        blueprint
            .add_transform("dd_traces_normalize", dd_traces_normalize_config)?
            .connect_components_in_order(["dd_traces_in.traces", "dd_traces_normalize", "traces_process"])?
            // The normalizer and the intake report their telemetry as metric events, as the sampler does.
            .connect_components(
                ["dd_traces_in.metrics", "dd_traces_normalize.metrics"],
                metrics_destination,
            )?;
    } else {
        // Without native intake the source proxies trace payloads and emits nothing on its traces output. A topology
        // can't hold an unconnected output, and the trace pipeline may not exist, so the output goes to a blackhole.
        blueprint
            .add_destination("dd_traces_in_blackhole", BlackholeConfiguration)?
            .connect_components("dd_traces_in.traces", "dd_traces_in_blackhole")?;
    }
    Ok(())
}

/// Builds the transforms that only OTLP traces go through before they join the shared trace pipeline at
/// `traces_process`.
fn otlp_traces_enrich_configuration(traces: &TracesDomain) -> ChainedConfiguration {
    let ottl_filter = &traces.ottl_filter;
    let ottl_filter_config = OttlFilterConfiguration::new(
        ottl_error_mode(ottl_filter.error_mode),
        ottl_filter.span_conditions.clone(),
    );

    let ottl_transform = &traces.ottl_transform;
    let ottl_transform_config = OttlTransformConfiguration::new(
        ottl_error_mode(ottl_transform.error_mode),
        ottl_transform.trace_statements.clone(),
    );

    ChainedConfiguration::default()
        .with_transform_builder("ottl_filter", ottl_filter_config)
        .with_transform_builder("ottl_transform", ottl_transform_config)
}

async fn add_otlp_pipeline_to_blueprint(
    blueprint: &mut TopologyBlueprint, config_system: &ConfigurationSystem,
    env_provider: &RemoteAgentEnvironmentProvider, features: &FeatureDetector,
    semantic_registry: SemanticRegistryProvider, otlp_plan: &OtlpPlan,
) -> Result<(), GenericError> {
    let config = config_system.config();
    let otlp = &config.domains.otlp;
    let routes = otlp_plan.routes();
    let proxy_destinations = if routes.any_proxied() {
        info!(
            metrics = ?routes.metrics,
            logs = ?routes.logs,
            traces = ?routes.traces,
            agent_receiver_grpc_endpoint = %otlp.proxy.grpc_endpoint,
            agent_receiver_http_endpoint = %otlp.proxy.http_endpoint,
            "Starting OTLP ingest. Proxied signals go to the Agent's OTLP receiver for the protocol they arrive on."
        );
        otlp_plan.proxy_destinations().cloned()
    } else {
        info!(metrics = ?routes.metrics, logs = ?routes.logs, traces = ?routes.traces, "Starting OTLP ingest.");
        None
    };
    let default_hostname = env_provider
        .host()
        .get_hostname()
        .await
        .error_context("Failed to get default hostname for OTLP source.")?;
    let static_tags = resolve_static_tags(
        &config.shared.static_tags,
        &config.shared.tags,
        EcsEnvironment::from_features(features),
    );
    let agent_env = AgentEnv::resolve(
        config.domains.traces.apm_env.as_deref(),
        config.domains.traces.env.as_deref(),
        &config.shared.tags.tags,
        &config.shared.tags.extra_tags,
    );
    let otlp_config = OtlpConfiguration {
        default_hostname: default_hostname.into(),
        receiver: otlp_receiver(&otlp.receiver),
        routes,
        proxy_destinations,
        metrics: otlp_metrics_settings(&otlp.metrics),
        logs: otlp_logs_settings(&otlp.logs),
        logs_batch: otlp_logs_batch_settings(&otlp.logs),
        traces: otlp_traces_settings(&otlp.traces, &config.domains.traces.features, agent_env),
        contexts: otlp_context_settings(&otlp.contexts),
        debug_verbosity: otlp_debug_verbosity(&otlp.debug),
        max_resource_len: config.domains.traces.max_resource_len,
        semantic_registry,
        workload_provider: Arc::new(env_provider.workload().clone()),
    }
    .with_static_metric_tags(static_tags);

    blueprint.add_source("otlp_in", otlp_config)?;
    if routes.traces == OtlpRoute::Internal {
        // OTLP traces go through OTTL processing, then join the shared trace pipeline: obfuscation, sampling, stats,
        // encoding, forwarding.
        blueprint
            .add_transform(
                OTLP_TRACES_ENRICH,
                otlp_traces_enrich_configuration(&config.domains.traces),
            )?
            .connect_components(OTLP_TRACES_ENRICH, "traces_process")?;
    }

    let dp = DataPlaneConfiguration::from_configuration(&config);
    let metrics_entry = metrics_entry_component(&dp);
    let edges = otlp_source_edges(routes, logs_pipeline_input(&config.domains.logs));
    if edges.iter().any(|(_, to)| *to == OTLP_BLACKHOLE) {
        blueprint.add_destination(OTLP_BLACKHOLE, BlackholeConfiguration)?;
    }
    for (from, to) in edges {
        let to = if from == "otlp_in.metrics" && to == "metrics_enrich" {
            metrics_entry
        } else {
            to
        };
        blueprint.connect_components(from, to)?;
    }
    Ok(())
}

/// Destination that drops what the OTLP source sends it.
const OTLP_BLACKHOLE: &str = "otlp_out_blackhole";

/// Transform that applies OTTL processing to OTLP traces before they join the shared trace pipeline.
const OTLP_TRACES_ENRICH: &str = "otlp_traces_enrich";

/// Returns the topology edges, as `(output, component)` pairs, that connect the OTLP source for `routes`.
///
/// Each internal signal goes to its pipeline, which the pipeline predicates build for the same routes. OTLP metrics go
/// directly to the enrichment stage of the metrics pipeline, skipping aggregation, to avoid transforming counters into
/// rates. OTLP logs go to `logs_input`, the component that logs enter the logs pipeline through. When no signal is
/// internal, the source has no output path of its own, but a topology can't hold a component with no connections, so
/// it connects to [`OTLP_BLACKHOLE`].
fn otlp_source_edges(routes: OtlpRoutes, logs_input: &'static str) -> Vec<(&'static str, &'static str)> {
    let edges = [
        (routes.metrics, "otlp_in.metrics", "metrics_enrich"),
        (routes.logs, "otlp_in.logs", logs_input),
        (routes.traces, "otlp_in.traces", OTLP_TRACES_ENRICH),
    ]
    .into_iter()
    .filter(|(route, _, _)| *route == OtlpRoute::Internal)
    .map(|(_, from, to)| (from, to))
    .collect::<Vec<_>>();

    if edges.is_empty() {
        vec![("otlp_in.metrics", OTLP_BLACKHOLE)]
    } else {
        edges
    }
}

/// Builds a connection condition from a live configuration value.
///
/// A value that never changes becomes a fixed condition, which the topology resolves when it's built.
fn live_condition<T>(live: &Live<T>, predicate: impl Fn(&T) -> bool + Send + 'static) -> EdgeCondition
where
    T: Clone + PartialEq + Send + 'static,
{
    let initial = predicate(live);
    if live.is_fixed() {
        return EdgeCondition::fixed(initial);
    }

    let updates = live.clone().into_stream().map(move |value| predicate(&value));
    EdgeCondition::dynamic(initial, updates)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use agent_data_plane_config_system::EnvPrecedence;
    use datadog_agent_runtime::agent_stream::config_event_to_update;
    use datadog_protos::agent::{
        config_event, ConfigEvent, ConfigSetting, ConfigSnapshot, ConfigUpdate as AgentConfigUpdate,
    };
    use http::{Request, StatusCode};
    use http_body_util::{BodyExt as _, Empty};
    use hyper::body::Bytes;
    use prost_types::value::Kind;
    use saluki_api::{response::Response, APIHandler as _};
    use saluki_components::transforms::{
        aggregate_context_snapshot_channel_for_test, AggregateContextSnapshotEntry, AggregateMetricType,
    };
    use saluki_config::dynamic::ConfigUpdate;
    use saluki_core::data_model::event::metric::context::Context;
    use tokio::{sync::mpsc, time::timeout};
    use tower::ServiceExt as _;

    use super::*;
    use crate::dogstatsd_contexts::DogStatsDContextDumpAPIHandler;

    const CONTEXT_DUMP_FILENAME: &str = "dogstatsd_contexts.json.zstd";
    const CONTEXT_DUMP_ROUTE: &str = crate::dogstatsd_contexts::CONTEXT_DUMP_ROUTE;

    #[test]
    fn offline_reporter_runs_only_when_enabled_with_an_interval_and_a_run_path() {
        let run_path = Some("/opt/datadog-agent/run");
        let five = Duration::from_secs(5);
        let cases = [
            (true, five, run_path, Some((Path::new("/opt/datadog-agent/run"), five))),
            (false, five, run_path, None),
            (true, Duration::ZERO, run_path, None),
            (true, five, None, None),
        ];

        for (enabled, interval, run_path, expected) in cases {
            let mut config = SalukiConfiguration::default();
            let reporter = &mut config.domains.dogstatsd.telemetry.offline_reporter;
            reporter.enabled = enabled;
            reporter.heartbeat_interval = interval;
            config.shared.run_path = run_path.map(PathBuf::from);

            let case = format!("enabled {enabled}, interval {interval:?}, run_path {run_path:?}");
            assert_eq!(offline_reporter_settings(&config), expected, "{case}");
        }
    }

    #[test]
    fn dogstatsd_capture_path_falls_back_to_run_path() {
        let run_path = PathBuf::from("/my/little/run_path");

        assert_eq!(
            super::dogstatsd_capture_path(Path::new(""), &Some(run_path.clone())),
            run_path.join("dsd_capture")
        );
    }

    #[test]
    fn dogstatsd_capture_path_keeps_an_explicit_path() {
        let capture_path = PathBuf::from("/custom/path/to/capture");

        assert_eq!(
            super::dogstatsd_capture_path(&capture_path, &Some(PathBuf::from("/my/little/run_path"))),
            capture_path
        );
    }

    #[test]
    fn dogstatsd_capture_path_is_empty_without_a_run_path() {
        assert_eq!(super::dogstatsd_capture_path(Path::new(""), &None), PathBuf::new());
    }

    #[tokio::test]
    async fn context_dump_handler_uses_supplied_run_path_and_owner() {
        let run_directory = tempfile::tempdir().expect("run directory should be created");
        let (snapshot_handle, mut snapshot_responder) = aggregate_context_snapshot_channel_for_test();

        let handler = DogStatsDContextDumpAPIHandler::new(vec![snapshot_handle], run_directory.path());
        let owner = tokio::spawn(async move {
            snapshot_responder
                .respond(vec![snapshot_entry("from.supplied.aggregate")])
                .await
        });

        let response = send(&handler, context_dump_post()).await;

        assert_eq!(response.status(), StatusCode::OK);
        let artifact_path = run_directory.path().join(CONTEXT_DUMP_FILENAME);
        assert_eq!(
            response_body(response).await,
            serde_json::to_string(&artifact_path).unwrap()
        );
        assert!(artifact_path.is_file());
        owner.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn context_dump_handler_keeps_empty_run_path_empty_until_publication() {
        let cwd_artifact = std::env::current_dir().unwrap().join(CONTEXT_DUMP_FILENAME);
        assert!(!cwd_artifact.exists(), "test requires no pre-existing cwd artifact");

        for run_path in [None, Some(Path::new(""))] {
            let run_path = run_path.map(Path::to_path_buf).unwrap_or_default();
            let (snapshot_handle, mut snapshot_responder) = aggregate_context_snapshot_channel_for_test();
            let handler = DogStatsDContextDumpAPIHandler::new(vec![snapshot_handle], run_path);
            let owner = tokio::spawn(async move { snapshot_responder.respond(Vec::new()).await });

            let response = send(&handler, context_dump_post()).await;

            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert!(!cwd_artifact.exists());
            owner.await.unwrap().unwrap();
        }
    }

    fn context_dump_post() -> Request<Empty<Bytes>> {
        Request::builder()
            .method("POST")
            .uri(CONTEXT_DUMP_ROUTE)
            .body(Empty::new())
            .unwrap()
    }

    async fn send(handler: &DogStatsDContextDumpAPIHandler, request: Request<Empty<Bytes>>) -> Response {
        handler
            .generate_routes()
            .with_state(handler.generate_initial_state())
            .oneshot(request)
            .await
            .unwrap()
    }

    async fn response_body(response: Response) -> String {
        String::from_utf8(response.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
    }

    fn snapshot_entry(name: &'static str) -> AggregateContextSnapshotEntry {
        AggregateContextSnapshotEntry::for_test(Context::from_static_name(name), AggregateMetricType::Gauge)
    }

    #[test]
    fn otlp_source_edges_follow_the_routes() {
        use OtlpRoute::{Disabled, Internal, Proxied};

        let routes = |metrics, logs, traces| OtlpRoutes { metrics, logs, traces };
        let cases = [
            (
                "internal only",
                OtlpRoutes::ALL_INTERNAL,
                vec![
                    ("otlp_in.metrics", "metrics_enrich"),
                    ("otlp_in.logs", "dd_logs_encode"),
                    ("otlp_in.traces", OTLP_TRACES_ENRICH),
                ],
            ),
            (
                "mixed",
                routes(Proxied, Disabled, Internal),
                vec![("otlp_in.traces", OTLP_TRACES_ENRICH)],
            ),
            (
                "metrics and logs internal",
                routes(Internal, Internal, Proxied),
                vec![
                    ("otlp_in.metrics", "metrics_enrich"),
                    ("otlp_in.logs", "dd_logs_encode"),
                ],
            ),
            (
                "all proxied",
                routes(Proxied, Proxied, Proxied),
                vec![("otlp_in.metrics", OTLP_BLACKHOLE)],
            ),
            (
                "proxied and disabled",
                routes(Proxied, Disabled, Proxied),
                vec![("otlp_in.metrics", OTLP_BLACKHOLE)],
            ),
        ];

        for (name, routes, expected) in cases {
            assert_eq!(otlp_source_edges(routes, "dd_logs_encode"), expected, "{name}");
        }
    }

    #[tokio::test]
    async fn otlp_source_edges_target_components_that_the_topology_builds() {
        use OtlpRoute::{Disabled, Internal, Proxied};

        let all = [Disabled, Internal, Proxied];
        for (metrics, logs, traces) in all.into_iter().flat_map(|m| {
            all.into_iter()
                .flat_map(move |l| all.into_iter().map(move |t| (m, l, t)))
        }) {
            for standalone_mode in [false, true] {
                let mut config = SalukiConfiguration::default();
                config.control.otlp = true;
                config.control.standalone_mode = standalone_mode;
                config.domains.otlp.receiver.grpc.endpoint = "localhost:4317".to_string();
                config.domains.otlp.proxy.grpc_endpoint = "127.0.0.1:4319".to_string();
                config.domains.otlp.receiver.metrics_enabled = metrics != Disabled;
                config.domains.otlp.receiver.logs_enabled = logs != Disabled;
                config.control.logs_enabled = logs != Disabled;
                config.domains.otlp.traces.enabled = traces != Disabled;
                config.domains.otlp.proxy.metrics_enabled = metrics == Proxied;
                config.domains.otlp.proxy.logs_enabled = logs == Proxied;
                config.domains.otlp.proxy.traces_enabled = traces == Proxied;
                let dp = DataPlaneConfiguration::from_configuration(&config);
                let otlp = OtlpPlan::resolve(&dp).await;

                let routes = OtlpRoutes { metrics, logs, traces };
                let row = format!("{routes:?}, standalone {standalone_mode}");
                assert_eq!(otlp.routes(), routes, "{row}");
                // Without a served signal, the topology doesn't add the OTLP source.
                if !otlp.enabled() {
                    continue;
                }

                for (_, component) in otlp_source_edges(routes, logs_pipeline_input(&config.domains.logs)) {
                    let built = match component {
                        "metrics_enrich" => dp.metrics_pipeline_required(&otlp),
                        "dd_logs_encode" | LOGS_PROCESS => dp.logs_pipeline_required(&otlp),
                        OTLP_TRACES_ENRICH => dp.traces_pipeline_required(&otlp),
                        // The OTLP pipeline adds the blackhole itself.
                        OTLP_BLACKHOLE => true,
                        _ => false,
                    };
                    assert!(built, "{row}: `{component}` isn't built");
                }
            }
        }
    }

    /// A configuration system that follows the settings that the test streams as the core Agent.
    struct AgentStream {
        _config_dir: tempfile::TempDir,
        agent_tx: mpsc::Sender<ConfigUpdate>,
        config_system: ConfigurationSystem,
    }

    impl AgentStream {
        /// Starts the system with the lines of `local` in the configuration file, and `initial` in the first snapshot.
        async fn start(local: &str, initial: Vec<ConfigSetting>) -> Self {
            let (config_dir, loaded) = load_configuration(local).await;
            let (agent_tx, agent_rx) = mpsc::channel(8);
            let snapshot = ConfigEvent {
                event: Some(config_event::Event::Snapshot(ConfigSnapshot {
                    settings: initial,
                    ..Default::default()
                })),
            };
            agent_tx
                .send(config_event_to_update(snapshot).expect("a snapshot carries an update"))
                .await
                .expect("the configuration stream should be open");
            let (config_system, updates) = loaded
                .run(agent_rx)
                .await
                .expect("connected config system should start");
            tokio::spawn(updates.run());

            Self {
                _config_dir: config_dir,
                agent_tx,
                config_system,
            }
        }

        /// Streams an update of `setting`, as the core Agent sends it.
        async fn publish(&self, setting: ConfigSetting) {
            let event = ConfigEvent {
                event: Some(config_event::Event::Update(AgentConfigUpdate {
                    setting: Some(setting),
                    ..Default::default()
                })),
            };
            self.agent_tx
                .send(config_event_to_update(event).expect("an update carries a setting"))
                .await
                .expect("the configuration stream should be open");
        }
    }

    /// Loads a configuration file with an API key and the lines of `local`.
    async fn load_configuration(local: &str) -> (tempfile::TempDir, LoadedConfiguration) {
        let config_dir = tempfile::tempdir().expect("config directory should be created");
        let path = config_dir.path().join("datadog.yaml");
        std::fs::write(&path, format!("api_key: primary-api-key\n{local}")).expect("config should be written");
        let loaded = LoadedConfiguration::load(&path, EnvPrecedence::Disabled)
            .await
            .expect("config should load");
        (config_dir, loaded)
    }

    mod logs_failover {
        use prost_types::ListValue;

        use super::*;

        const REGION: &str = "multi_region_failover:\n  enabled: true\n  api_key: failover-api-key\n  \
                              dd_url: https://failover.example.com\n";

        fn setting(key: &str, value: Kind) -> ConfigSetting {
            ConfigSetting {
                source: "remote-config".to_string(),
                key: format!("multi_region_failover.{key}"),
                value: Some(prost_types::Value { kind: Some(value) }),
                unset_source: String::new(),
            }
        }

        /// The forwarder gets the state, and the encoder gets the filter. Both have to follow each streamed change.
        #[tokio::test]
        async fn streamed_settings_reach_the_forwarder_and_the_encoder() {
            let stream = AgentStream::start(REGION, vec![setting("failover_logs", Kind::BoolValue(false))]).await;
            let config = stream.config_system.config();
            let mut destination =
                resolve_logs_failover(&stream.config_system, &config).expect("logs should be able to fail over");
            let mut filter = live_logs_failover_filter(&stream.config_system);
            assert_eq!("https://failover.example.com", destination.endpoint);
            assert!(destination.state.enabled && !destination.state.failover_logs);
            assert!(!filter.active);

            stream.publish(setting("failover_logs", Kind::BoolValue(true))).await;
            assert!(changed(&mut destination.state).await.failover_logs);
            let current = changed(&mut filter).await;
            assert!(current.active && current.service_allowlist.is_empty());

            let web = prost_types::Value {
                kind: Some(Kind::StringValue("web".to_string())),
            };
            let allowlist = Kind::ListValue(ListValue { values: vec![web] });
            stream.publish(setting("logs_service_allowlist", allowlist)).await;
            let current = changed(&mut filter).await;
            assert!(current.active && current.service_allowlist.len() == 1);
            assert!(current.service_allowlist.contains("web"));

            stream.publish(setting("failover_logs", Kind::BoolValue(false))).await;
            assert!(!changed(&mut destination.state).await.failover_logs);
            assert!(!changed(&mut filter).await.active);
        }

        /// The core Agent can stream a change after ADP takes the configuration that it starts with.
        #[tokio::test]
        async fn a_change_during_startup_leaves_the_keys_that_the_destinations_start_with() {
            let endpoints =
                "logs_config:\n  additional_endpoints:\n    - {host: extra.example.com, api_key: extra-key}\n";
            let stream = AgentStream::start(&format!("{REGION}{endpoints}"), Vec::new()).await;
            let config = stream.config_system.config();
            let mut live_key = stream
                .config_system
                .live(|config| &config.domains.multi_region_failover.api_key);
            let mut live_endpoints = stream
                .config_system
                .live(|config| &config.shared.endpoints.logs.additional_endpoints);

            let unusable = Kind::StringValue("two\nlines".to_string());
            stream.publish(setting("api_key", unusable)).await;
            changed(&mut live_key).await;
            let no_endpoints = ConfigSetting {
                key: "logs_config.additional_endpoints".to_string(),
                ..setting("", Kind::ListValue(ListValue { values: Vec::new() }))
            };
            stream.publish(no_endpoints).await;
            changed(&mut live_endpoints).await;

            let forwarder = resolve_logs_forwarder(&stream.config_system, &config).expect("logs should have an intake");
            let failover = forwarder
                .failover_destination
                .expect("logs should be able to fail over");
            assert_eq!("failover-api-key", failover.startup_api_key);
            assert_eq!("two\nlines", failover.api_key.as_str());
            assert_eq!("extra-key", forwarder.additional_destinations[0].startup_api_key);
            assert_eq!("", forwarder.additional_destinations[0].api_key.as_str());
        }

        #[tokio::test]
        async fn a_failover_region_that_cant_be_used_gets_no_destination() {
            for region in [
                "enabled: false, api_key: key, dd_url: 'https://failover.example.com'",
                "enabled: true, dd_url: 'https://failover.example.com'",
                "enabled: true, api_key: key",
                "enabled: true, api_key: key, dd_url: 'https://failover .example.com'",
                "enabled: true, api_key: key, dd_url: 'https://{region}.example.com'",
                r#"enabled: true, api_key: "two\nlines", dd_url: 'https://failover.example.com'"#,
            ] {
                let local = format!("multi_region_failover: {{failover_logs: true, {region}}}\n");
                let stream = AgentStream::start(&local, Vec::new()).await;
                let config = stream.config_system.config();

                let forwarder = resolve_logs_forwarder(&stream.config_system, &config)
                    .unwrap_or_else(|error| panic!("{region}: logs should still have a primary intake: {error}"));

                assert!(forwarder.failover_destination.is_none(), "{region}");
            }
        }

        #[tokio::test]
        async fn a_standalone_configuration_needs_failover_logs_at_startup() {
            for failover_logs in [false, true] {
                let (_config_dir, loaded) =
                    load_configuration(&format!("{REGION}  failover_logs: {failover_logs}\n")).await;
                let config_system = loaded
                    .standalone()
                    .await
                    .expect("standalone config system should start");

                let destination = resolve_logs_failover(&config_system, &config_system.config());

                assert_eq!(failover_logs, destination.is_some());
            }
        }

        async fn changed<T: Clone + PartialEq + Send + Sync + 'static>(live: &mut Live<T>) -> T {
            timeout(Duration::from_secs(5), live.changed())
                .await
                .expect("the streamed change should arrive")
        }
    }

    /// Tests that the trace and APM stats connections to the failover region follow the `failover_apm` values that
    /// the core Agent streams.
    ///
    /// The tests run the production connections in a topology of stand-in components, because no integration case
    /// can change `failover_apm` on a running core Agent. The harness has no Remote Config backend, and
    /// `agent config set` rejects the value of a Multi-Region Failover key, because the value reaches the setting as a
    /// string.
    // TODO: move these tests to an integration case when `agent config set` accepts a Multi-Region Failover boolean.
    mod apm_failover {
        use std::sync::Mutex;

        use async_trait::async_trait;
        use saluki_common::buf::FrozenChunkedBytesBuffer;
        use saluki_core::{
            accounting::{ComponentRegistry, MemoryBounds, MemoryBoundsBuilder, MemoryLimiter},
            components::{
                forwarders::{Forwarder, ForwarderBuilder, ForwarderContext},
                relays::{Relay, RelayBuilder, RelayContext},
                BuildContext,
            },
            data_model::payload::{HttpPayload, Payload, PayloadMetadata, PayloadType},
            health::HealthRegistry,
            runtime::{state::ResourceRegistry, test_util::TestSupervisor},
            topology::OutputDefinition,
        };
        use tokio::sync::oneshot;

        use super::*;

        const WAIT: Duration = Duration::from_secs(5);

        #[tokio::test]
        async fn remote_config_starts_and_stops_mirroring_over_core_defaults() {
            let mut topology = GatedTopology::start("", setting(false, "default", "")).await;
            topology.expect_mirroring("start", false).await;
            topology.publish(true, "remote-config", "").await;
            topology.expect_mirroring("rc-on", true).await;
            topology.publish(false, "remote-config", "").await;
            topology.expect_mirroring("rc-off", false).await;
            topology.publish(true, "remote-config", "").await;
            topology.expect_mirroring("rc-on-again", true).await;
            topology.publish(false, "default", "remote-config").await;
            topology.expect_mirroring("withdrawn", false).await;
        }

        #[tokio::test]
        async fn a_withdrawal_restores_the_core_file_value() {
            let mut topology = GatedTopology::start("", setting(true, "file", "")).await;
            topology.expect_mirroring("start", true).await;
            topology.publish(false, "remote-config", "").await;
            topology.expect_mirroring("rc-off", false).await;
            topology.publish(true, "file", "remote-config").await;
            topology.expect_mirroring("withdrawn", true).await;
        }

        #[tokio::test]
        async fn a_withdrawal_to_a_core_default_restores_the_local_value() {
            let local = "multi_region_failover:\n  failover_apm: true\n";
            let mut topology = GatedTopology::start(local, setting(false, "default", "")).await;
            topology.expect_mirroring("start", true).await;
            // The core Agent changes from `false` to `true` here, so that the next `false` is a change that it streams.
            topology.publish(true, "remote-config", "").await;
            topology.expect_mirroring("rc-on", true).await;
            topology.publish(false, "remote-config", "").await;
            topology.expect_mirroring("rc-off", false).await;
            topology.publish(false, "default", "remote-config").await;
            topology.expect_mirroring("withdrawn", true).await;
        }

        /// Builds the wire setting of `multi_region_failover.failover_apm` that the core Agent streams.
        fn setting(value: bool, source: &str, unset_source: &str) -> ConfigSetting {
            ConfigSetting {
                source: source.to_string(),
                key: "multi_region_failover.failover_apm".to_string(),
                value: Some(prost_types::Value {
                    kind: Some(Kind::BoolValue(value)),
                }),
                unset_source: unset_source.to_string(),
            }
        }

        /// A running topology that connects stand-ins for the trace and stats encoders to recording forwarders, with
        /// the production connections to the failover forwarder.
        ///
        /// A fence relay sends to the failover forwarder unconditionally. A payload that the encoders dispatch before
        /// a fence reaches the failover forwarder before that fence, if it's sent there at all.
        struct GatedTopology {
            stream: AgentStream,
            traces: RelayHandle,
            stats: RelayHandle,
            fence: RelayHandle,
            primary: Recorder,
            mrf: Recorder,
            _supervisor: TestSupervisor,
        }

        impl GatedTopology {
            async fn start(local: &str, initial: ConfigSetting) -> Self {
                let stream = AgentStream::start(local, vec![initial]).await;

                let (traces, traces_relay) = RelayHandle::new();
                let (stats, stats_relay) = RelayHandle::new();
                let (fence, fence_relay) = RelayHandle::new();
                let (primary, primary_forwarder) = Recorder::new();
                let (mrf, mrf_forwarder) = Recorder::new();

                let registry = ComponentRegistry::default();
                let mut blueprint = TopologyBlueprint::new("apm_failover", &registry);
                blueprint
                    .add_relay("dd_traces_encode", traces_relay)
                    .unwrap()
                    .add_relay("dd_stats_encode", stats_relay)
                    .unwrap()
                    .add_relay("mrf_fence", fence_relay)
                    .unwrap()
                    .add_forwarder("dd_traces_out", primary_forwarder)
                    .unwrap()
                    .add_forwarder("mrf_traces_out", mrf_forwarder)
                    .unwrap()
                    .connect_components(["dd_traces_encode", "dd_stats_encode"], "dd_traces_out")
                    .unwrap()
                    .connect_components("mrf_fence", "mrf_traces_out")
                    .unwrap();
                connect_apm_encoders_to_mrf(&mut blueprint, &stream.config_system).unwrap();
                blueprint
                    .with_health_registry(HealthRegistry::new())
                    .with_memory_limiter(MemoryLimiter::noop())
                    .with_resource_registry(ResourceRegistry::new())
                    .with_ambient_worker_pool();
                let supervisor = TestSupervisor::start_with("apm-failover", |supervisor| {
                    supervisor.add_worker(blueprint);
                })
                .await;

                Self {
                    stream,
                    traces,
                    stats,
                    fence,
                    primary,
                    mrf,
                    _supervisor: supervisor,
                }
            }

            /// Streams an update of `multi_region_failover.failover_apm`, as the core Agent sends it.
            async fn publish(&self, value: bool, source: &str, unset_source: &str) {
                self.stream.publish(setting(value, source, unset_source)).await;
            }

            /// Waits until a new trace and stats payload reach the failover forwarder only if `mirrored`, and checks
            /// that each of them reaches the primary forwarder.
            async fn expect_mirroring(&mut self, phase: &str, mirrored: bool) {
                // The topology applies each change asynchronously, so probe until it shows.
                for probe in 0..1000 {
                    let marker = format!("{phase}/{probe}");
                    let paths = [format!("/{marker}/traces"), format!("/{marker}/stats")];
                    self.traces.dispatch(&paths[0]).await;
                    self.stats.dispatch(&paths[1]).await;
                    let fence = format!("/{marker}/fence");
                    self.fence.dispatch(&fence).await;
                    self.mrf.wait_for(&fence).await;
                    for path in &paths {
                        self.primary.wait_for(path).await;
                    }
                    if paths.iter().all(|path| self.mrf.has(path) == mirrored) {
                        return;
                    }
                }
                panic!("{phase}: mirroring never became {mirrored}");
            }
        }

        /// A path for a [`ControlledRelay`] to dispatch a payload to, and the sender of its acknowledgement.
        type Dispatch = (String, oneshot::Sender<()>);

        /// The test side of a [`ControlledRelay`].
        struct RelayHandle(mpsc::Sender<Dispatch>);

        impl RelayHandle {
            fn new() -> (Self, ControlledRelayBuilder) {
                let (tx, rx) = mpsc::channel(1);
                let builder = ControlledRelayBuilder {
                    payloads: Mutex::new(Some(rx)),
                    outputs: vec![OutputDefinition::default_output(PayloadType::Http)],
                };
                (Self(tx), builder)
            }

            /// Dispatches an HTTP payload to `path`, and waits until the relay has sent it to each active connection.
            async fn dispatch(&self, path: &str) {
                let (ack_tx, ack_rx) = oneshot::channel();
                self.0
                    .send((path.to_string(), ack_tx))
                    .await
                    .expect("the relay should run");
                timeout(WAIT, ack_rx)
                    .await
                    .expect("the relay should dispatch in time")
                    .expect("the relay should dispatch");
            }
        }

        /// Dispatches an HTTP payload for each path it gets, and acknowledges each dispatch.
        struct ControlledRelay {
            payloads: mpsc::Receiver<Dispatch>,
        }

        #[async_trait]
        impl Relay for ControlledRelay {
            async fn run(mut self: Box<Self>, mut context: RelayContext) -> Result<(), GenericError> {
                let shutdown = context.take_shutdown_handle();
                tokio::pin!(shutdown);
                loop {
                    tokio::select! {
                        _ = &mut shutdown => return Ok(()),
                        Some((path, ack)) = self.payloads.recv() => {
                            let request = http::Request::post(path)
                                .body(FrozenChunkedBytesBuffer::from(Bytes::new()))
                                .expect("the request should build");
                            let payload = HttpPayload::new(PayloadMetadata::from_event_count(1), request);
                            context.dispatcher().dispatch(Payload::Http(payload)).await?;
                            let _ = ack.send(());
                        }
                    }
                }
            }
        }

        struct ControlledRelayBuilder {
            payloads: Mutex<Option<mpsc::Receiver<Dispatch>>>,
            outputs: Vec<OutputDefinition<PayloadType>>,
        }

        #[async_trait]
        impl RelayBuilder for ControlledRelayBuilder {
            fn outputs(&self) -> &[OutputDefinition<PayloadType>] {
                &self.outputs
            }

            async fn build(&self, _context: BuildContext) -> Result<Box<dyn Relay + Send>, GenericError> {
                let payloads = self
                    .payloads
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| generic_error!("the relay is already built"))?;
                Ok(Box::new(ControlledRelay { payloads }))
            }
        }

        impl MemoryBounds for ControlledRelayBuilder {
            fn specify_bounds(&self, _builder: &mut MemoryBoundsBuilder) {}
        }

        /// The paths of the payloads that a [`RecordingForwarder`] received, in order.
        struct Recorder {
            paths: mpsc::UnboundedReceiver<String>,
            received: Vec<String>,
        }

        impl Recorder {
            fn new() -> (Self, RecordingForwarderBuilder) {
                let (tx, rx) = mpsc::unbounded_channel();
                let recorder = Self {
                    paths: rx,
                    received: Vec::new(),
                };
                (recorder, RecordingForwarderBuilder { paths: tx })
            }

            async fn wait_for(&mut self, path: &str) {
                timeout(WAIT, async {
                    while !self.has(path) {
                        let received = self.paths.recv().await.expect("the forwarder should run");
                        self.received.push(received);
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{path} never arrived; received {:?}", self.received));
            }

            /// Returns `true` if `path` is among the paths that [`wait_for`](Self::wait_for) has read.
            fn has(&self, path: &str) -> bool {
                self.received.iter().any(|received| received == path)
            }
        }

        /// Records the path of each payload that it receives.
        struct RecordingForwarder {
            paths: mpsc::UnboundedSender<String>,
        }

        #[async_trait]
        impl Forwarder for RecordingForwarder {
            async fn run(self: Box<Self>, mut context: ForwarderContext) -> Result<(), GenericError> {
                while let Some(payload) = context.payloads().next().await {
                    if let Some(payload) = payload.try_into_http_payload() {
                        let (_, request) = payload.into_parts();
                        let _ = self.paths.send(request.uri().path().to_string());
                    }
                }
                Ok(())
            }
        }

        struct RecordingForwarderBuilder {
            paths: mpsc::UnboundedSender<String>,
        }

        #[async_trait]
        impl ForwarderBuilder for RecordingForwarderBuilder {
            fn input_payload_type(&self) -> PayloadType {
                PayloadType::Http
            }

            async fn build(&self, _context: BuildContext) -> Result<Box<dyn Forwarder + Send>, GenericError> {
                Ok(Box::new(RecordingForwarder {
                    paths: self.paths.clone(),
                }))
            }
        }

        impl MemoryBounds for RecordingForwarderBuilder {
            fn specify_bounds(&self, _builder: &mut MemoryBoundsBuilder) {}
        }
    }
}
