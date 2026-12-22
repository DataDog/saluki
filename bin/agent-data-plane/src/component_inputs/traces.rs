//! Inputs of the trace pipeline: the trace and stats components, obfuscation, and the OTTL processors.

use agent_data_plane_config::{
    domains::{apm, traces},
    shared::{HistogramEncoding, SharedConfiguration},
};
use datadog_agent_apm::{sampling::TraceSamplingSubscription, semantics::SemanticRegistryProvider};
use libdd_trace_obfuscation::{
    json::JsonObfuscator,
    obfuscation_config::{
        CreditCardConfig, HttpConfig, JsonObfuscatorConfig, MemcachedConfig, ObfuscationConfig, RedisConfig, SqlConfig,
        SqlObfuscationMode,
    },
};
use saluki_components::{
    config::{AgentEnv, ContainerTagsBuffer},
    encoders::{ApmMode, DatadogTraceConfiguration},
    transforms::{
        ApmStatsTransformConfiguration, ReplaceRule, ServiceRates, TraceSamplerConfiguration,
        TraceTagReplacerConfiguration,
    },
};
use stringtheory::MetaString;
use tracing::warn;

use crate::components::ottl::ErrorMode;

/// Builds the trace encoder settings, without a default hostname or workload provider.
///
/// `azure_app_services_extension` says whether the process runs in the Azure App Services extension, which is the only
/// place where the encoder writes function tags.
pub(crate) fn trace_configuration(
    traces: &traces::Domain, shared: &SharedConfiguration, agent_env: AgentEnv,
    remote_sampling: TraceSamplingSubscription, azure_app_services_extension: bool,
) -> DatadogTraceConfiguration {
    let compression = &shared.endpoints.compression;

    DatadogTraceConfiguration {
        compressor_kind: compression.compressor_kind.clone(),
        zstd_compressor_level: compression.effective_zstd_level(),
        flush_timeout: shared.metrics_encoding.flush_timeout,
        agent_env,
        target_traces_per_second: traces.target_traces_per_second,
        errors_per_second: traces.errors_per_second,
        rare_sampler_enabled: traces.enable_rare_sampler,
        remote_sampling,
        error_tracking_standalone: traces.error_tracking_standalone_enabled,
        otel_gateway: traces.otel_gateway_mode,
        apm_mode: traces.mode.map(|mode| match mode {
            traces::ApmMode::Edge => ApmMode::Edge,
        }),
        default_hostname: None,
        workload_provider: None,
        container_tags_buffer: None,
        function_tags: shared
            .tags
            .function_tags(azure_app_services_extension)
            .map(MetaString::from),
    }
}

/// Builds the trace sampler settings, without a default hostname.
pub(crate) fn trace_sampler_configuration(
    traces: &traces::Domain, agent_env: AgentEnv, remote_sampling: TraceSamplingSubscription,
    service_rates: ServiceRates,
) -> TraceSamplerConfiguration {
    TraceSamplerConfiguration {
        probabilistic_sampler_enabled: traces.probabilistic_sampler.enabled,
        probabilistic_hash_seed: traces.probabilistic_sampler.hash_seed,
        probabilistic_full_trace_id: traces
            .features
            .contains(&traces::ApmFeature::ProbabilisticSamplerFullTraceId),
        sampling_percentage: traces.probabilistic_sampler.sampling_percentage,
        error_sampling_enabled: traces.error_sampling_enabled,
        error_tracking_standalone: traces.error_tracking_standalone_enabled,
        errors_per_second: traces.errors_per_second,
        target_traces_per_second: traces.target_traces_per_second,
        extra_sample_rate: traces.extra_sample_rate,
        max_catalog_entries: traces.max_catalog_entries,
        agent_env,
        rare_sampler_enabled: traces.enable_rare_sampler,
        rare_sampler_tps: traces.rare_sampler.tps,
        rare_sampler_cooldown_secs: traces.rare_sampler.cooldown,
        rare_sampler_cardinality: traces.rare_sampler.cardinality,
        analyzed_spans_by_service: traces.analyzed_spans_by_service.clone(),
        analyzed_rate_by_service: traces.analyzed_rate_by_service.clone(),
        max_events_per_second: traces.max_events_per_second,
        remote_sampling,
        service_rates,
        default_hostname: None,
    }
}

/// Builds the APM stats transform settings, without a default hostname or workload provider.
///
/// `azure_app_services_extension` says whether the process runs in the Azure App Services extension. With
/// `serverless.enabled`, it makes `apm_config.span_derived_primary_tags` apply.
pub(crate) fn apm_stats_configuration(
    traces: &traces::Domain, agent_env: AgentEnv, semantic_registry: SemanticRegistryProvider,
    azure_app_services_extension: bool,
) -> ApmStatsTransformConfiguration {
    ApmStatsTransformConfiguration {
        compute_stats_by_span_kind: traces.compute_stats_by_span_kind,
        bucket_duration: traces.stats_bucket_duration,
        peer_tags_aggregation: traces.peer_tags_aggregation,
        peer_tags: traces.peer_tags.iter().cloned().map(MetaString::from).collect(),
        span_derived_primary_tags: traces
            .effective_span_derived_primary_tags(azure_app_services_extension)
            .iter()
            .cloned()
            .map(MetaString::from)
            .collect(),
        agent_env,
        default_hostname: None,
        workload_provider: None,
        container_tags_buffer: None,
        semantic_registry,
        disable_cid_stats: traces.features.contains(&traces::ApmFeature::DisableCidStats),
        disable_process_stats: traces.features.contains(&traces::ApmFeature::DisableProcessStats),
    }
}

/// Builds the buffer that holds traces and stats until their container has tags.
///
/// Returns `None`, which selects the resolver that never waits, unless `apm_config.enable_container_tags_buffer` is set
/// and the process runs in Kubernetes. EKS Fargate counts as Kubernetes. Pending items use 10% of the trace-agent memory
/// limit, or 7 MB without a limit.
pub(crate) fn container_tags_buffer(
    traces: &traces::Domain, apm: &apm::Domain, containerized: bool, kubernetes: bool, eks_fargate: bool,
) -> Option<ContainerTagsBuffer> {
    (traces.enable_container_tags_buffer && (kubernetes || eks_fargate))
        .then(|| ContainerTagsBuffer::from_memory_limit(apm.effective_max_memory(containerized)))
}

/// Builds the trace tag replacer settings: the configured `replace_tags` rules, then the stack trace rules when
/// `apm_config.obfuscation.remove_stack_traces` is set.
pub(crate) fn trace_tag_replacer_configuration(traces: &traces::Domain) -> TraceTagReplacerConfiguration {
    let rules = traces
        .replace_tags
        .iter()
        .map(|rule| ReplaceRule {
            name: rule.name.clone(),
            pattern: rule.pattern.clone(),
            repl: rule.repl.clone(),
        })
        .collect();
    TraceTagReplacerConfiguration::new(rules, traces.obfuscation.remove_stack_traces)
}

/// Returns the span resource limit: 15,000 bytes with the `big_resource` feature, as in the trace-agent's
/// `comp/trace/config` setup, and `max_resource_len` otherwise.
pub(crate) fn effective_max_resource_len(traces: &traces::Domain) -> usize {
    if traces.features.contains(&traces::ApmFeature::BigResource) {
        15_000
    } else {
        traces.max_resource_len
    }
}

/// Builds the obfuscation configuration from the resolved trace settings.
///
/// The SQL options come from the `apm_config.obfuscation.sql` settings and from the beta feature flags in
/// `apm_config.features`. When no SQL obfuscation mode is configured, the `sqllexer` feature selects `obfuscate_only`.
///
/// Tag replacement rules are left out: the tag replacer transform owns them.
pub(crate) fn obfuscation_configuration(traces: &traces::Domain) -> ObfuscationConfig {
    let obfuscation = &traces.obfuscation;
    let has_feature = |feature: traces::ApmFeature| traces.features.contains(&feature);

    let sql = SqlConfig {
        replace_digits: obfuscation.sql.replace_digits
            || has_feature(traces::ApmFeature::QuantizeSqlTables)
            || has_feature(traces::ApmFeature::ReplaceSqlDigits),
        keep_sql_alias: obfuscation.sql.keep_sql_alias || has_feature(traces::ApmFeature::KeepSqlAlias),
        dollar_quoted_func: obfuscation.sql.dollar_quoted_func || has_feature(traces::ApmFeature::DollarQuotedFunc),
        obfuscation_mode: sql_obfuscation_mode(
            obfuscation.sql_obfuscation_mode,
            has_feature(traces::ApmFeature::Sqllexer),
        ),
        ..SqlConfig::default()
    };

    if obfuscation.sql.table_names {
        warn!(
            config_key = "apm_config.obfuscation.sql.table_names",
            "Ignoring the setting: SQL table names are not collected, so the `sql.tables` tag is not set."
        );
    }
    if has_feature(traces::ApmFeature::TableNames) {
        warn!(
            config_key = "apm_config.features",
            "Ignoring the `table_names` feature: SQL table names are not collected, so the `sql.tables` tag is not set."
        );
    }

    let json = |query: &traces::JsonQueryObfuscation| {
        JsonObfuscator::new(JsonObfuscatorConfig {
            enabled: query.enabled,
            keep_keys: query.keep_values.iter().cloned().collect(),
            transform_keys: query.obfuscate_sql_values.iter().cloned().collect(),
        })
    };

    ObfuscationConfig {
        tag_replace_rules: Vec::new(),
        http: HttpConfig {
            remove_query_string: obfuscation.http.remove_query_string,
            remove_path_digits: obfuscation.http.remove_paths_with_digits,
        },
        memcached: MemcachedConfig {
            enabled: obfuscation.memcached.enabled,
            keep_command: obfuscation.memcached.keep_command,
        },
        redis: RedisConfig {
            enabled: obfuscation.redis.enabled,
            remove_all_args: obfuscation.redis.remove_all_args,
        },
        valkey: RedisConfig {
            enabled: obfuscation.valkey.enabled,
            remove_all_args: obfuscation.valkey.remove_all_args,
        },
        credit_cards: CreditCardConfig {
            enabled: obfuscation.credit_cards.enabled,
            luhn: obfuscation.credit_cards.luhn,
            keep_values: obfuscation.credit_cards.keep_values.iter().cloned().collect(),
        },
        sql,
        elasticsearch: json(&obfuscation.elasticsearch),
        opensearch: json(&obfuscation.opensearch),
        mongodb: json(&obfuscation.mongodb),
    }
}

/// Selects the SQL obfuscation mode: the configured one, else `obfuscate_only` when the `sqllexer` feature is on.
fn sql_obfuscation_mode(configured: traces::SqlObfuscationMode, sqllexer: bool) -> SqlObfuscationMode {
    #[allow(deprecated)]
    match configured {
        traces::SqlObfuscationMode::ObfuscateOnly => SqlObfuscationMode::ObfuscateOnly,
        traces::SqlObfuscationMode::NormalizeOnly => SqlObfuscationMode::NormalizeOnly,
        traces::SqlObfuscationMode::ObfuscateAndNormalize => SqlObfuscationMode::ObfuscateAndNormalize,
        traces::SqlObfuscationMode::Default if sqllexer => SqlObfuscationMode::ObfuscateOnly,
        traces::SqlObfuscationMode::Default | traces::SqlObfuscationMode::Legacy => SqlObfuscationMode::Unspecified,
    }
}

/// Maps the configured OTTL error mode onto the processors' error mode.
pub(crate) fn ottl_error_mode(mode: traces::OttlErrorMode) -> ErrorMode {
    match mode {
        traces::OttlErrorMode::Ignore => ErrorMode::Ignore,
        traces::OttlErrorMode::Silent => ErrorMode::Silent,
        traces::OttlErrorMode::Propagate => ErrorMode::Propagate,
    }
}

/// Name prefix of the metrics that the trace components emit under the trace-agent's names.
const TRACE_METRIC_PREFIX: &str = "datadog.trace_agent.";

/// Returns the name prefixes of the trace metrics.
///
/// The APM source renames the distribution copies of its receiver histograms when `histogram_copy_to_distribution` is
/// on, as DogStatsD does: it puts `histogram_copy_to_distribution_prefix` in front of the name. Only the copies change
/// names. The statistics of a histogram, and every other trace metric, keep the plain prefix.
pub(crate) fn trace_metric_name_prefixes(histogram: &HistogramEncoding) -> Vec<String> {
    let mut prefixes = vec![TRACE_METRIC_PREFIX.to_string()];
    if histogram.copy_to_distribution && !histogram.copy_to_distribution_prefix.is_empty() {
        prefixes.push(format!(
            "{}{TRACE_METRIC_PREFIX}",
            histogram.copy_to_distribution_prefix
        ));
    }
    prefixes
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use agent_data_plane_config::{
        shared::{Compression, Endpoints, GlobalTags, MetricsEncoding},
        ConfigValue,
    };

    use super::*;

    fn agent_env() -> AgentEnv {
        AgentEnv::resolve(None, Some("prod"), &[], &[])
    }

    /// Returns a traces domain in which every value the adapters copy is distinct from its default and from the other
    /// values of its type.
    fn distinct_traces() -> traces::Domain {
        traces::Domain {
            compute_stats_by_span_kind: true,
            stats_bucket_duration: std::time::Duration::from_secs(7),
            peer_tags: vec!["peer.tag".to_string()],
            peer_tags_aggregation: false,
            span_derived_primary_tags: vec!["span.derived.tag".to_string()],
            serverless_enabled: false,
            error_sampling_enabled: false,
            error_tracking_standalone_enabled: true,
            errors_per_second: 1.5,
            target_traces_per_second: 2.5,
            extra_sample_rate: 3.5,
            analyzed_rate_by_service: HashMap::from([("rate-service".to_string(), 0.25)]),
            analyzed_spans_by_service: HashMap::from([(
                "span-service".to_string(),
                HashMap::from([("operation".to_string(), 0.75)]),
            )]),
            max_events_per_second: 4.5,
            max_catalog_entries: 11,
            features: vec![traces::ApmFeature::ProbabilisticSamplerFullTraceId],
            enable_rare_sampler: true,
            otel_gateway_mode: true,
            mode: Some(traces::ApmMode::Edge),
            rare_sampler: traces::RareSampler {
                cardinality: 12,
                cooldown: 5.5,
                tps: 6.5,
            },
            probabilistic_sampler: traces::ProbabilisticSampler {
                enabled: true,
                hash_seed: 13,
                sampling_percentage: 7.5,
            },
            ..Default::default()
        }
    }

    #[test]
    fn trace_configuration_comes_from_resolved_configuration() {
        let shared = SharedConfiguration {
            endpoints: Endpoints {
                compression: Compression {
                    compressor_kind: "gzip".to_string(),
                    adp_zstd_level: ConfigValue::explicit(5),
                    agent_zstd_level: ConfigValue::explicit(9),
                },
                ..Default::default()
            },
            metrics_encoding: MetricsEncoding {
                flush_timeout: std::time::Duration::from_millis(21),
                ..Default::default()
            },
            ..Default::default()
        };
        let config = trace_configuration(
            &distinct_traces(),
            &shared,
            agent_env(),
            TraceSamplingSubscription::default(),
            false,
        );

        assert_eq!("gzip", config.compressor_kind);
        // ADP's own level wins over the Agent's when both are explicit.
        assert_eq!(5, config.zstd_compressor_level);
        assert_eq!(std::time::Duration::from_millis(21), config.flush_timeout);
        assert_eq!("prod", config.agent_env.as_str());
        assert_eq!(2.5, config.target_traces_per_second);
        assert_eq!(1.5, config.errors_per_second);
        assert!(config.rare_sampler_enabled);
        assert!(config.error_tracking_standalone);
        assert!(config.otel_gateway);
        assert_eq!(Some(ApmMode::Edge), config.apm_mode);
        assert_eq!(None, config.default_hostname);
        assert!(config.workload_provider.is_none());
        assert!(config.container_tags_buffer.is_none());
        assert_eq!(None, config.function_tags);
    }

    #[test]
    fn the_container_tags_buffer_needs_the_setting_and_kubernetes() {
        let traces = |enabled| traces::Domain {
            enable_container_tags_buffer: enabled,
            ..Default::default()
        };
        let apm = apm::Domain {
            max_memory: ConfigValue::explicit(1e9),
            ..Default::default()
        };

        for (enabled, kubernetes, eks_fargate, expected) in [
            (true, true, false, true),
            (true, false, false, false),
            (true, false, true, true),
            (false, true, false, false),
            (false, false, true, false),
            (false, false, false, false),
        ] {
            let buffer = container_tags_buffer(&traces(enabled), &apm, false, kubernetes, eks_fargate);
            assert_eq!(
                expected,
                buffer.is_some(),
                "enabled: {enabled}, kubernetes: {kubernetes}, eks_fargate: {eks_fargate}"
            );
        }
    }

    #[test]
    fn the_container_tags_buffer_holds_a_tenth_of_the_memory_limit_or_7_mb() {
        let traces = traces::Domain {
            enable_container_tags_buffer: true,
            ..Default::default()
        };
        let cap = |apm: &apm::Domain, containerized| {
            container_tags_buffer(&traces, apm, containerized, true, false)
                .expect("the buffer should be on")
                .max_pending_bytes()
        };

        let explicit = apm::Domain {
            max_memory: ConfigValue::explicit(1e9),
            ..Default::default()
        };
        assert_eq!(100_000_000, cap(&explicit, false));
        assert_eq!(100_000_000, cap(&explicit, true));

        // The unset limit is 500 MB outside a container, and none in one.
        let defaulted = apm::Domain {
            max_memory: ConfigValue::defaulted(5e8),
            ..Default::default()
        };
        assert_eq!(50_000_000, cap(&defaulted, false));
        assert_eq!(7_000_000, cap(&defaulted, true));
    }

    #[test]
    fn trace_configuration_sets_function_tags_only_in_the_app_services_extension() {
        let shared = SharedConfiguration {
            tags: GlobalTags {
                tags: vec!["env:prod".to_string(), "team:apm".to_string()],
                extra_tags: vec!["site:a".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };

        let outside = trace_configuration(
            &distinct_traces(),
            &shared,
            agent_env(),
            TraceSamplingSubscription::default(),
            false,
        );
        assert_eq!(None, outside.function_tags);

        let inside = trace_configuration(
            &distinct_traces(),
            &shared,
            agent_env(),
            TraceSamplingSubscription::default(),
            true,
        );
        assert_eq!(Some(MetaString::from("env:prod,team:apm,site:a")), inside.function_tags);

        // Inside the extension with no configured tags, there are no function tags to write.
        let untagged = trace_configuration(
            &distinct_traces(),
            &SharedConfiguration::default(),
            agent_env(),
            TraceSamplingSubscription::default(),
            true,
        );
        assert_eq!(None, untagged.function_tags);
    }

    #[test]
    fn trace_sampler_configuration_comes_from_resolved_configuration() {
        let config = trace_sampler_configuration(
            &distinct_traces(),
            agent_env(),
            TraceSamplingSubscription::default(),
            ServiceRates::default(),
        );

        assert!(config.probabilistic_sampler_enabled);
        assert_eq!(13, config.probabilistic_hash_seed);
        assert!(config.probabilistic_full_trace_id);
        assert_eq!(7.5, config.sampling_percentage);
        assert!(!config.error_sampling_enabled);
        assert!(config.error_tracking_standalone);
        assert_eq!(1.5, config.errors_per_second);
        assert_eq!(2.5, config.target_traces_per_second);
        assert_eq!(3.5, config.extra_sample_rate);
        assert_eq!(11, config.max_catalog_entries);
        assert_eq!("prod", config.agent_env.as_str());
        assert!(config.rare_sampler_enabled);
        assert_eq!(6.5, config.rare_sampler_tps);
        assert_eq!(5.5, config.rare_sampler_cooldown_secs);
        assert_eq!(12, config.rare_sampler_cardinality);
        assert_eq!(
            HashMap::from([(
                "span-service".to_string(),
                HashMap::from([("operation".to_string(), 0.75)]),
            )]),
            config.analyzed_spans_by_service
        );
        assert_eq!(
            HashMap::from([("rate-service".to_string(), 0.25)]),
            config.analyzed_rate_by_service
        );
        assert_eq!(4.5, config.max_events_per_second);
    }

    #[test]
    fn only_the_full_trace_id_feature_enables_full_trace_id_sampling() {
        // Other flags are carried, not rejected, and enable nothing here.
        let traces = traces::Domain {
            features: vec![traces::ApmFeature::TableNames],
            ..Default::default()
        };
        let config = trace_sampler_configuration(
            &traces,
            agent_env(),
            TraceSamplingSubscription::default(),
            ServiceRates::default(),
        );

        assert!(!config.probabilistic_full_trace_id);
    }

    #[test]
    fn apm_stats_configuration_comes_from_resolved_configuration() {
        let config = apm_stats_configuration(
            &distinct_traces(),
            agent_env(),
            SemanticRegistryProvider::default(),
            true,
        );

        assert!(config.compute_stats_by_span_kind);
        assert_eq!(std::time::Duration::from_secs(7), config.bucket_duration);
        assert!(!config.peer_tags_aggregation);
        assert_eq!(vec![MetaString::from("peer.tag")], config.peer_tags);
        assert_eq!(
            vec![MetaString::from("span.derived.tag")],
            config.span_derived_primary_tags
        );
        assert_eq!("prod", config.agent_env.as_str());
        assert_eq!(None, config.default_hostname);
        assert!(config.workload_provider.is_none());
        assert!(config.container_tags_buffer.is_none());
    }

    #[test]
    fn apm_stats_configuration_turns_off_dimensions_with_the_disable_features() {
        let settings = |features: &[traces::ApmFeature]| {
            let traces = traces::Domain {
                features: features.to_vec(),
                ..Default::default()
            };
            let config = apm_stats_configuration(&traces, agent_env(), SemanticRegistryProvider::default(), false);
            (config.disable_cid_stats, config.disable_process_stats)
        };

        assert_eq!(settings(&[]), (false, false));
        assert_eq!(settings(&[traces::ApmFeature::TableNames]), (false, false));
        assert_eq!(settings(&[traces::ApmFeature::DisableCidStats]), (true, false));
        assert_eq!(settings(&[traces::ApmFeature::DisableProcessStats]), (false, true));
        assert_eq!(
            settings(&[
                traces::ApmFeature::DisableCidStats,
                traces::ApmFeature::DisableProcessStats
            ]),
            (true, true)
        );
    }

    #[test]
    fn apm_stats_configuration_applies_span_derived_primary_tags_only_in_a_serverless_context() {
        let tags = |serverless_enabled: bool, azure_app_services_extension: bool| {
            let traces = traces::Domain {
                span_derived_primary_tags: vec!["a.tag".to_string(), "b.tag".to_string()],
                serverless_enabled,
                ..Default::default()
            };
            apm_stats_configuration(
                &traces,
                agent_env(),
                SemanticRegistryProvider::default(),
                azure_app_services_extension,
            )
            .span_derived_primary_tags
        };

        assert!(tags(false, false).is_empty());
        for (serverless_enabled, azure_app_services_extension) in [(true, false), (false, true), (true, true)] {
            assert_eq!(
                vec![MetaString::from("a.tag"), MetaString::from("b.tag")],
                tags(serverless_enabled, azure_app_services_extension),
                "serverless: {serverless_enabled}, extension: {azure_app_services_extension}"
            );
        }
    }

    fn json_query(name: &str) -> traces::JsonQueryObfuscation {
        traces::JsonQueryObfuscation {
            enabled: true,
            keep_values: vec![format!("{name}.keep")],
            obfuscate_sql_values: vec![format!("{name}.sql")],
        }
    }

    fn domain_with(obfuscation: traces::Obfuscation, features: &[traces::ApmFeature]) -> traces::Domain {
        traces::Domain {
            obfuscation,
            features: features.to_vec(),
            ..Default::default()
        }
    }

    #[test]
    fn obfuscation_configuration_comes_from_resolved_configuration() {
        let obfuscation = traces::Obfuscation {
            credit_cards: traces::CreditCardObfuscation {
                enabled: true,
                keep_values: vec!["card.keep".to_string()],
                luhn: false,
            },
            elasticsearch: json_query("elasticsearch"),
            http: traces::HttpObfuscation {
                remove_paths_with_digits: true,
                remove_query_string: false,
            },
            memcached: traces::MemcachedObfuscation {
                enabled: false,
                keep_command: true,
            },
            mongodb: json_query("mongodb"),
            opensearch: json_query("opensearch"),
            redis: traces::CacheObfuscation {
                enabled: true,
                remove_all_args: false,
            },
            remove_stack_traces: true,
            valkey: traces::CacheObfuscation {
                enabled: false,
                remove_all_args: true,
            },
            sql: traces::SqlObfuscation {
                dbms: String::new(),
                dollar_quoted_func: true,
                keep_sql_alias: false,
                replace_digits: true,
                table_names: false,
            },
            sql_obfuscation_mode: traces::SqlObfuscationMode::NormalizeOnly,
            ..Default::default()
        };
        let config = obfuscation_configuration(&domain_with(obfuscation, &[]));

        assert!(config.credit_cards.enabled);
        assert!(config.credit_cards.keep_values.contains("card.keep"));
        assert!(!config.credit_cards.luhn);
        assert!(config.http.remove_path_digits);
        assert!(!config.http.remove_query_string);
        assert!(!config.memcached.enabled);
        assert!(config.memcached.keep_command);
        assert!(config.redis.enabled);
        assert!(!config.redis.remove_all_args);
        assert!(!config.valkey.enabled);
        assert!(config.valkey.remove_all_args);
        assert!(config.sql.dollar_quoted_func);
        assert!(!config.sql.keep_sql_alias);
        assert!(config.sql.replace_digits);
        assert_eq!(SqlObfuscationMode::NormalizeOnly, config.sql.obfuscation_mode);
        assert!(
            config.tag_replace_rules.is_empty(),
            "the tag replacer transform owns the rules"
        );
        for (name, json) in [
            ("mongodb", &config.mongodb),
            ("elasticsearch", &config.elasticsearch),
            ("opensearch", &config.opensearch),
        ] {
            assert!(json.config().enabled, "{name}");
            assert!(json.config().keep_keys.contains(&format!("{name}.keep")), "{name}");
            assert!(json.config().transform_keys.contains(&format!("{name}.sql")), "{name}");
        }
    }

    // The SQL options can come from feature flags as well as from the obfuscation settings.
    #[test]
    fn sql_options_follow_the_feature_flags() {
        let config = obfuscation_configuration(&domain_with(
            traces::Obfuscation::default(),
            &[
                traces::ApmFeature::QuantizeSqlTables,
                traces::ApmFeature::KeepSqlAlias,
                traces::ApmFeature::DollarQuotedFunc,
            ],
        ));
        assert!(config.sql.replace_digits);
        assert!(config.sql.keep_sql_alias);
        assert!(config.sql.dollar_quoted_func);

        let config = obfuscation_configuration(&domain_with(
            traces::Obfuscation::default(),
            &[traces::ApmFeature::ReplaceSqlDigits],
        ));
        assert!(config.sql.replace_digits, "either flag turns on digit replacement");
        assert!(!config.sql.keep_sql_alias);

        let config = obfuscation_configuration(&domain_with(traces::Obfuscation::default(), &[]));
        assert!(!config.sql.replace_digits);
        assert!(!config.sql.keep_sql_alias);
        assert!(!config.sql.dollar_quoted_func);
    }

    #[test]
    fn sql_obfuscation_mode_prefers_the_configured_mode_over_the_sqllexer_feature() {
        let mode = |configured, sqllexer| {
            let obfuscation = traces::Obfuscation {
                sql_obfuscation_mode: configured,
                ..Default::default()
            };
            let features: &[traces::ApmFeature] = if sqllexer { &[traces::ApmFeature::Sqllexer] } else { &[] };
            obfuscation_configuration(&domain_with(obfuscation, features))
                .sql
                .obfuscation_mode
        };

        assert_eq!(
            SqlObfuscationMode::ObfuscateOnly,
            mode(traces::SqlObfuscationMode::Default, true)
        );
        assert_eq!(
            SqlObfuscationMode::ObfuscateAndNormalize,
            mode(traces::SqlObfuscationMode::ObfuscateAndNormalize, true)
        );
        assert_eq!(
            SqlObfuscationMode::NormalizeOnly,
            mode(traces::SqlObfuscationMode::NormalizeOnly, false)
        );
        #[allow(deprecated)]
        let unspecified = SqlObfuscationMode::Unspecified;
        assert_eq!(unspecified, mode(traces::SqlObfuscationMode::Default, false));
        assert_eq!(unspecified, mode(traces::SqlObfuscationMode::Legacy, true));
        assert_eq!(unspecified, mode(traces::SqlObfuscationMode::Legacy, false));
    }

    #[test]
    fn ottl_error_mode_maps_every_variant() {
        for (configured, expected) in [
            (traces::OttlErrorMode::Ignore, ErrorMode::Ignore),
            (traces::OttlErrorMode::Silent, ErrorMode::Silent),
            (traces::OttlErrorMode::Propagate, ErrorMode::Propagate),
        ] {
            assert_eq!(expected, ottl_error_mode(configured), "{configured:?}");
        }
    }

    #[test]
    fn big_resource_raises_the_resource_limit() {
        let mut traces = traces::Domain {
            max_resource_len: 1234,
            ..Default::default()
        };
        assert_eq!(effective_max_resource_len(&traces), 1234);
        traces.features.push(traces::ApmFeature::BigResource);
        assert_eq!(effective_max_resource_len(&traces), 15_000);
    }

    #[test]
    fn trace_metric_name_prefixes_follow_the_histogram_copy_settings() {
        let cases = [
            ("copy off", false, "dist.", vec!["datadog.trace_agent."]),
            ("copy off without a prefix", false, "", vec!["datadog.trace_agent."]),
            ("copy on without a prefix", true, "", vec!["datadog.trace_agent."]),
            (
                "copy on with a prefix",
                true,
                "dist.",
                vec!["datadog.trace_agent.", "dist.datadog.trace_agent."],
            ),
        ];

        for (case, copy_to_distribution, prefix, expected) in cases {
            let histogram = HistogramEncoding {
                copy_to_distribution,
                copy_to_distribution_prefix: prefix.to_string(),
                ..HistogramEncoding::default()
            };

            assert_eq!(trace_metric_name_prefixes(&histogram), expected, "{case}");
        }
    }
}
