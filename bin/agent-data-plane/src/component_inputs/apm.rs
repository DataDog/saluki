//! Inputs of the APM source.

use std::num::NonZeroUsize;
use std::sync::Arc;

use agent_data_plane_config::domains::traces;
use agent_data_plane_config::shared::Endpoints;
use agent_data_plane_config::SalukiConfiguration;
use datadog_agent_apm::semantics::SemanticRegistryProvider;
use datadog_agent_commons::ipc::config::RemoteAgentClientConfiguration;
use saluki_common::sync::live::Live;
use saluki_components::config::AgentEnv;
use saluki_components::sources::{
    ApmConfiguration, InfoCacheObfuscation, InfoConfiguration, InfoJsonObfuscation, InfoObfuscation, InfoReplaceRule,
    InfoTagFilter, InfoTagFilters, TraceIntakeConfiguration, TracerFlareConfiguration,
};
use saluki_components::transforms::{HistogramConfiguration, ServiceRates};
use saluki_env::WorkloadProvider;
use stringtheory::MetaString;

use super::{forwarder_configuration, trace_tag_replacer_configuration};
use crate::config::DataPlaneConfiguration;

/// The Datadog site when none is configured.
const DEFAULT_SITE: &str = "datadoghq.com";

/// Builds the source inputs with the effective listen host, the workload provider that finds a tracer's container, the
/// API key tracer flares are sent with, what `/info` reports, and the sampling rates the native intake sends back to
/// tracers.
///
/// The source serves the native trace intake only when [`DataPlaneConfiguration::native_trace_intake_enabled`] is
/// `true`. Without it, the source proxies the trace endpoints, so a trace payload never reaches a pipeline that doesn't
/// exist.
pub(crate) fn apm_source_configuration(
    config: &SalukiConfiguration, containerized: bool,
    workload_provider: Option<Arc<dyn WorkloadProvider + Send + Sync>>, api_key: Live<String>,
    agent_client: Option<RemoteAgentClientConfiguration>, semantic_registry: SemanticRegistryProvider,
    default_hostname: MetaString, service_rates: ServiceRates,
) -> ApmConfiguration {
    let apm = &config.domains.apm;
    let shared = &config.shared;
    let (bind_host, non_local_traffic) = apm.listen_host(&shared.bind_host, containerized);

    ApmConfiguration {
        receiver_socket: apm.receiver_socket.clone().unwrap_or_default(),
        proxy_destination: apm.proxy_destination.clone(),
        workload_provider,
        bind_host,
        non_local_traffic,
        receiver_port: apm.receiver_port,
        tracer_flare: TracerFlareConfiguration {
            site: shared.endpoints.site.value.clone(),
            api_key,
            forwarder: forwarder_configuration(shared),
        },
        info: info_configuration(config, containerized),
        agent_client,
        semantic_registry,
        validate_endpoint: validate_endpoint(&shared.endpoints),
        trace_intake: DataPlaneConfiguration::from_configuration(config)
            .native_trace_intake_enabled()
            .then(|| trace_intake_configuration(config, default_hostname, service_rates)),
    }
}

/// Builds the native trace intake settings, with the receiver limits resolved as the trace-agent resolves them.
fn trace_intake_configuration(
    config: &SalukiConfiguration, default_hostname: MetaString, service_rates: ServiceRates,
) -> TraceIntakeConfiguration {
    let apm = &config.domains.apm;
    let parallelism = std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN);
    // The trace-agent sends its receiver histograms through DogStatsD, which summarizes them with these settings.
    let histogram = &config.shared.metrics_encoding.histogram;
    let histogram = HistogramConfiguration::new(
        &histogram.aggregates,
        &histogram.percentiles,
        histogram.copy_to_distribution,
        histogram.copy_to_distribution_prefix.clone(),
    );
    TraceIntakeConfiguration {
        max_request_bytes: apm.max_payload_size,
        decoders: apm.effective_decoders(parallelism),
        decoder_timeout: apm.effective_decoder_timeout(),
        resolved_bytes_per_payload_byte: apm.resolved_bytes_per_payload_byte,
        receiver_timeout: apm.effective_receiver_timeout(),
        reject_with_too_many_requests: config
            .domains
            .traces
            .features
            .contains(&traces::ApmFeature::TooManyRequests),
        histogram,
        default_hostname,
        service_rates,
    }
}

/// Returns the URL of `/api/v2/validate`, as the trace-agent resolves it: under an explicit `dd_url`, or under the
/// `api.` host of the site.
///
/// As in the trace-agent, the path is appended to `dd_url` as is, and `convert_dd_site_fqdn` doesn't apply.
fn validate_endpoint(endpoints: &Endpoints) -> String {
    let base = if endpoints.dd_url.is_explicit() && !endpoints.dd_url.value.is_empty() {
        endpoints.dd_url.value.clone()
    } else {
        let site = match endpoints.site.value.trim() {
            "" => DEFAULT_SITE,
            site => site,
        };
        format!("https://api.{site}")
    };
    format!("{base}/api/v2/validate")
}

/// Builds the trace-agent settings `/info` reports, as the trace-agent resolves them.
///
/// `remote_configuration.enabled` decides whether `/v0.7/config` is listed. Unlike the trace-agent, which disables
/// Remote Configuration on GovCloud sites unless it is set explicitly, this follows the setting as ADP does for its own
/// subscriptions.
fn info_configuration(config: &SalukiConfiguration, containerized: bool) -> InfoConfiguration {
    let apm = &config.domains.apm;
    let traces = &config.domains.traces;
    let default_env = AgentEnv::resolve(
        traces.apm_env.as_deref(),
        traces.env.as_deref(),
        &config.shared.tags.tags,
        &config.shared.tags.extra_tags,
    );

    InfoConfiguration {
        default_env: default_env.as_str().to_string(),
        target_traces_per_second: traces.target_traces_per_second,
        max_events_per_second: traces.max_events_per_second,
        receiver_port: apm.receiver_port,
        receiver_socket: apm.receiver_socket.clone().unwrap_or_default(),
        connection_limit: apm.connection_limit,
        receiver_timeout: apm.receiver_timeout,
        max_request_bytes: apm.max_payload_size,
        statsd_port: config.domains.dogstatsd.listeners.port,
        max_memory: apm.effective_max_memory(containerized),
        max_cpu: apm.effective_max_cpu(containerized),
        analyzed_spans_by_service: traces.analyzed_spans_by_service.clone(),
        features: traces
            .features
            .iter()
            .map(|feature| feature.as_str().to_string())
            .collect(),
        probabilistic_sampler_enabled: traces.probabilistic_sampler.enabled,
        compute_stats_by_span_kind: traces.compute_stats_by_span_kind,
        peer_tags_aggregation: traces.peer_tags_aggregation,
        custom_peer_tags: traces.peer_tags.clone(),
        telemetry_enabled: apm.telemetry_enabled,
        remote_configuration_enabled: config.domains.remote_configuration.enabled,
        obfuscation: info_obfuscation(&traces.obfuscation),
        replace_tags: info_replace_rules(traces),
        filter_tags: info_tag_filters(&traces.filter_tags),
        filter_tags_regex: info_tag_filters(&traces.filter_tags_regex),
        ignore_resources: traces.ignore_resources.clone(),
    }
}

/// Returns the tag replacement rules the trace tag replacer runs, which match the trace-agent's: the configured rules,
/// then, when stack traces are removed, a rule replacing each stack trace tag's whole value.
fn info_replace_rules(traces: &traces::Domain) -> Vec<InfoReplaceRule> {
    trace_tag_replacer_configuration(traces)
        .rules()
        .iter()
        .map(|rule| InfoReplaceRule {
            name: rule.name.clone(),
            pattern: rule.pattern.clone(),
            repl: rule.repl.clone(),
        })
        .collect()
}

fn info_obfuscation(obfuscation: &traces::Obfuscation) -> InfoObfuscation {
    let json = |json: &traces::JsonQueryObfuscation| InfoJsonObfuscation {
        enabled: json.enabled,
        keep_values: json.keep_values.clone(),
    };
    let cache = |cache: &traces::CacheObfuscation| InfoCacheObfuscation {
        enabled: cache.enabled,
        remove_all_args: cache.remove_all_args,
    };
    InfoObfuscation {
        elasticsearch: json(&obfuscation.elasticsearch),
        opensearch: json(&obfuscation.opensearch),
        mongodb: json(&obfuscation.mongodb),
        sql_exec_plan: obfuscation.sql_exec_plan_enabled,
        sql_exec_plan_normalize: obfuscation.sql_exec_plan_normalize_enabled,
        sql_obfuscation_mode: obfuscation.sql_obfuscation_mode.as_str().to_string(),
        http_remove_query_string: obfuscation.http.remove_query_string,
        http_remove_paths_with_digits: obfuscation.http.remove_paths_with_digits,
        remove_stack_traces: obfuscation.remove_stack_traces,
        redis: cache(&obfuscation.redis),
        valkey: cache(&obfuscation.valkey),
        memcached_enabled: obfuscation.memcached.enabled,
        memcached_keep_command: obfuscation.memcached.keep_command,
        credit_cards_enabled: obfuscation.credit_cards.enabled,
        credit_cards_luhn: obfuscation.credit_cards.luhn,
        credit_cards_keep_values: obfuscation.credit_cards.keep_values.clone(),
    }
}

fn info_tag_filters(filters: &traces::TagFilters) -> InfoTagFilters {
    let rules = |rules: &[traces::TagFilter]| {
        rules
            .iter()
            .map(|rule| InfoTagFilter {
                key: rule.key.clone(),
                value: rule.value.clone(),
            })
            .collect()
    };
    InfoTagFilters {
        require: rules(&filters.require),
        reject: rules(&filters.reject),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use agent_data_plane_config::domains::traces::{ApmFeature, ReplaceRule, SqlObfuscationMode, TagFilter};
    use agent_data_plane_config::ConfigValue;
    use saluki_core::data_model::origin::{OriginTagCardinality, RawOrigin};
    use saluki_core::data_model::tags::SharedTagSet;
    use saluki_env::workload::origin::ResolvedOrigin;
    use saluki_env::workload::EntityId;

    use super::*;

    struct NoWorkload;

    impl WorkloadProvider for NoWorkload {
        fn get_tags_for_entity(&self, _: &EntityId, _: OriginTagCardinality) -> Option<SharedTagSet> {
            None
        }

        fn get_resolved_origin(&self, _: RawOrigin<'_>) -> Option<ResolvedOrigin> {
            None
        }
    }

    fn source_configuration(config: &SalukiConfiguration, containerized: bool) -> ApmConfiguration {
        apm_source_configuration(
            config,
            containerized,
            None,
            Live::new_fixed(String::new()),
            None,
            SemanticRegistryProvider::default(),
            MetaString::from_static("test-host"),
            ServiceRates::default(),
        )
    }

    #[test]
    fn apm_source_configuration_comes_from_resolved_configuration() {
        let mut config = SalukiConfiguration::default();
        config.domains.apm.receiver_port = 9126;
        config.domains.apm.receiver_socket = Some("/tmp/receiver.sock".to_string());
        config.domains.apm.proxy_destination = "unix:///tmp/destination.sock".to_string();
        config.domains.apm.non_local_traffic = ConfigValue::explicit(true);
        config.shared.bind_host = ConfigValue::explicit(Some("192.0.2.1".to_string()));
        config.shared.endpoints.site = ConfigValue::explicit("datadoghq.eu".to_string());
        let workload_provider: Arc<dyn WorkloadProvider + Send + Sync> = Arc::new(NoWorkload);
        let source = apm_source_configuration(
            &config,
            false,
            Some(workload_provider.clone()),
            Live::new_fixed("api-key".to_string()),
            None,
            SemanticRegistryProvider::default(),
            MetaString::from_static("test-host"),
            ServiceRates::default(),
        );

        assert_eq!(source.receiver_port, 9126);
        assert_eq!(source.receiver_socket, "/tmp/receiver.sock");
        assert_eq!(source.proxy_destination, "unix:///tmp/destination.sock");
        assert_eq!(source.bind_host.as_deref(), Some("192.0.2.1"));
        assert!(source.non_local_traffic);
        assert!(Arc::ptr_eq(
            source.workload_provider.as_ref().unwrap(),
            &workload_provider
        ));
        assert_eq!(source.tracer_flare.site, "datadoghq.eu");
        assert_eq!(source.tracer_flare.api_key.as_str(), "api-key");
        assert!(source.agent_client.is_none());
    }

    #[test]
    fn trace_intake_is_configured_only_with_native_trace_intake() {
        let mut config = SalukiConfiguration::default();
        assert!(source_configuration(&config, false).trace_intake.is_none());

        config.control.apm = true;
        config.domains.apm.native_trace_intake = true;
        config.domains.apm.max_payload_size = 1024;
        config.domains.apm.decoders = 3;
        config.domains.apm.decoder_timeout = 250;
        config.domains.apm.receiver_timeout = 7;
        config.domains.apm.resolved_bytes_per_payload_byte = 64;
        let intake = source_configuration(&config, false)
            .trace_intake
            .expect("intake should be set");
        assert_eq!(intake.max_request_bytes, 1024);
        assert_eq!(intake.decoders.get(), 3);
        assert_eq!(intake.decoder_timeout, std::time::Duration::from_millis(250));
        assert_eq!(intake.receiver_timeout, std::time::Duration::from_secs(7));
        assert_eq!(intake.resolved_bytes_per_payload_byte, 64);
        assert!(!intake.reject_with_too_many_requests);
        assert_eq!(intake.default_hostname, "test-host");

        config.domains.traces.features = vec![ApmFeature::TooManyRequests];
        let intake = source_configuration(&config, false).trace_intake.unwrap();
        assert!(intake.reject_with_too_many_requests);
    }

    #[test]
    fn trace_intake_needs_apm_or_error_tracking_standalone() {
        for (apm_enabled, error_tracking_standalone) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut config = SalukiConfiguration::default();
            config.control.apm = true;
            config.domains.apm.native_trace_intake = true;
            config.domains.traces.apm_enabled = apm_enabled;
            config.domains.traces.error_tracking_standalone_enabled = error_tracking_standalone;

            let source = source_configuration(&config, false);
            assert_eq!(
                source.trace_intake.is_some(),
                apm_enabled || error_tracking_standalone,
                "apm_config.enabled {apm_enabled}, error tracking standalone {error_tracking_standalone}"
            );
        }
    }

    #[test]
    fn apm_source_configuration_resolves_container_fallback_and_disabled_socket() {
        let mut config = SalukiConfiguration::default();
        config.shared.bind_host = ConfigValue::defaulted(Some("localhost".to_string()));
        for containerized in [false, true] {
            let source = source_configuration(&config, containerized);
            assert_eq!(source.non_local_traffic, containerized);
            assert_eq!(source.bind_host, None);
            assert!(source.receiver_socket.is_empty());
            assert!(source.workload_provider.is_none());
        }
    }

    #[test]
    fn info_configuration_comes_from_resolved_configuration() {
        let mut config = SalukiConfiguration::default();
        let apm = &mut config.domains.apm;
        apm.receiver_port = 9126;
        apm.receiver_socket = Some("/tmp/receiver.sock".to_string());
        apm.connection_limit = 11;
        apm.receiver_timeout = 12;
        apm.max_payload_size = 13;
        apm.max_memory = ConfigValue::explicit(14.0);
        apm.max_cpu_percent = ConfigValue::explicit(150.0);
        apm.telemetry_enabled = true;
        config.domains.dogstatsd.listeners.port = 9125;
        config.domains.remote_configuration.enabled = true;
        let traces = &mut config.domains.traces;
        traces.apm_env = Some("Staging".to_string());
        traces.target_traces_per_second = 15.0;
        traces.max_events_per_second = 16.0;
        traces.analyzed_spans_by_service =
            HashMap::from([("web".to_string(), HashMap::from([("request".to_string(), 0.5)]))]);
        traces.features = vec![ApmFeature::Sqllexer];
        traces.probabilistic_sampler.enabled = true;
        traces.compute_stats_by_span_kind = true;
        traces.peer_tags_aggregation = true;
        traces.peer_tags = vec!["custom.peer".to_string()];
        traces.replace_tags = vec![ReplaceRule {
            name: "*".to_string(),
            pattern: "secret".to_string(),
            repl: "?".to_string(),
        }];
        traces.filter_tags.require = vec![TagFilter {
            key: "env".to_string(),
            value: Some("prod".to_string()),
        }];
        traces.filter_tags_regex.reject = vec![TagFilter {
            key: "debug".to_string(),
            value: None,
        }];
        traces.ignore_resources = vec!["GET /ping".to_string()];
        let obfuscation = &mut traces.obfuscation;
        obfuscation.elasticsearch.enabled = true;
        obfuscation.elasticsearch.keep_values = vec!["es".to_string()];
        obfuscation.opensearch.keep_values = vec!["os".to_string()];
        obfuscation.mongodb.enabled = true;
        obfuscation.sql_exec_plan_enabled = true;
        obfuscation.sql_obfuscation_mode = SqlObfuscationMode::NormalizeOnly;
        obfuscation.http.remove_query_string = true;
        obfuscation.remove_stack_traces = true;
        obfuscation.valkey.remove_all_args = true;
        obfuscation.memcached.keep_command = true;
        obfuscation.credit_cards.luhn = true;
        obfuscation.credit_cards.keep_values = vec!["card".to_string()];

        let info = source_configuration(&config, false).info;

        // The environment is normalized as a tag value.
        assert_eq!(info.default_env, "staging");
        assert_eq!(info.target_traces_per_second, 15.0);
        assert_eq!(info.max_events_per_second, 16.0);
        assert_eq!(info.receiver_port, 9126);
        assert_eq!(info.receiver_socket, "/tmp/receiver.sock");
        assert_eq!(info.connection_limit, 11);
        assert_eq!(info.receiver_timeout, 12);
        assert_eq!(info.max_request_bytes, 13);
        assert_eq!(info.statsd_port, 9125);
        assert_eq!(info.max_memory, 14.0);
        assert_eq!(info.max_cpu, 1.5);
        assert_eq!(info.analyzed_spans_by_service["web"]["request"], 0.5);
        assert_eq!(info.features, ["sqllexer"]);
        assert!(info.probabilistic_sampler_enabled);
        assert!(info.compute_stats_by_span_kind);
        assert!(info.peer_tags_aggregation);
        assert_eq!(info.custom_peer_tags, ["custom.peer"]);
        assert!(info.telemetry_enabled);
        assert!(info.remote_configuration_enabled);
        // Removing stack traces appends a rule for each stack trace tag after the configured rules.
        assert_eq!(
            replace_rules(&info),
            [
                ("*", "secret", "?"),
                ("error.stack", "(?s).*", "?"),
                ("exception.stacktrace", "(?s).*", "?"),
            ]
        );
        assert_eq!(info.filter_tags.require[0].key, "env");
        assert_eq!(info.filter_tags.require[0].value.as_deref(), Some("prod"));
        assert!(info.filter_tags.reject.is_empty());
        assert!(info.filter_tags_regex.require.is_empty());
        assert_eq!(info.filter_tags_regex.reject[0].key, "debug");
        assert_eq!(info.ignore_resources, ["GET /ping"]);

        let obfuscation = &info.obfuscation;
        assert!(obfuscation.elasticsearch.enabled);
        assert_eq!(obfuscation.elasticsearch.keep_values, ["es"]);
        assert!(!obfuscation.opensearch.enabled);
        assert_eq!(obfuscation.opensearch.keep_values, ["os"]);
        assert!(obfuscation.mongodb.enabled);
        assert!(obfuscation.mongodb.keep_values.is_empty());
        assert!(obfuscation.sql_exec_plan);
        assert!(!obfuscation.sql_exec_plan_normalize);
        assert_eq!(obfuscation.sql_obfuscation_mode, "normalize_only");
        assert!(obfuscation.http_remove_query_string);
        assert!(!obfuscation.http_remove_paths_with_digits);
        assert!(obfuscation.remove_stack_traces);
        assert!(!obfuscation.redis.remove_all_args);
        assert!(obfuscation.valkey.remove_all_args);
        assert!(!obfuscation.memcached_enabled);
        assert!(obfuscation.memcached_keep_command);
        assert!(!obfuscation.credit_cards_enabled);
        assert!(obfuscation.credit_cards_luhn);
        assert_eq!(obfuscation.credit_cards_keep_values, ["card"]);
    }

    fn replace_rules(info: &InfoConfiguration) -> Vec<(&str, &str, &str)> {
        info.replace_tags
            .iter()
            .map(|rule| (rule.name.as_str(), rule.pattern.as_str(), rule.repl.as_str()))
            .collect()
    }

    #[test]
    fn info_configuration_reports_only_configured_replace_rules_when_stack_traces_are_kept() {
        let mut config = SalukiConfiguration::default();
        config.domains.traces.replace_tags = vec![ReplaceRule {
            name: "http.url".to_string(),
            pattern: "token/(.*)".to_string(),
            repl: "?".to_string(),
        }];

        let info = source_configuration(&config, false).info;
        assert_eq!(replace_rules(&info), [("http.url", "token/(.*)", "?")]);
    }

    #[test]
    fn info_configuration_disables_unset_resource_limits_in_a_container() {
        let mut config = SalukiConfiguration::default();
        config.domains.apm.max_memory = ConfigValue::defaulted(5e8);
        config.domains.apm.max_cpu_percent = ConfigValue::defaulted(50.0);

        let info = source_configuration(&config, false).info;
        assert_eq!((info.max_memory, info.max_cpu), (5e8, 0.5));
        let info = source_configuration(&config, true).info;
        assert_eq!((info.max_memory, info.max_cpu), (0.0, 0.0));
    }

    #[test]
    fn the_validate_endpoint_follows_dd_url_then_the_site() {
        let mut endpoints = Endpoints {
            site: ConfigValue::defaulted("datadoghq.com".to_string()),
            dd_url: ConfigValue::defaulted("https://app.datadoghq.com".to_string()),
            ..Default::default()
        };
        assert_eq!(
            validate_endpoint(&endpoints),
            "https://api.datadoghq.com/api/v2/validate"
        );

        endpoints.site = ConfigValue::explicit(" datadoghq.eu ".to_string());
        assert_eq!(
            validate_endpoint(&endpoints),
            "https://api.datadoghq.eu/api/v2/validate"
        );

        endpoints.site = ConfigValue::explicit(String::new());
        assert_eq!(
            validate_endpoint(&endpoints),
            "https://api.datadoghq.com/api/v2/validate"
        );

        endpoints.dd_url = ConfigValue::explicit("https://proxy.example.com/".to_string());
        assert_eq!(
            validate_endpoint(&endpoints),
            "https://proxy.example.com//api/v2/validate"
        );
    }

    #[test]
    fn info_configuration_reports_none_without_an_environment() {
        let info = source_configuration(&SalukiConfiguration::default(), false).info;
        assert_eq!(info.default_env, "none");
    }
}
