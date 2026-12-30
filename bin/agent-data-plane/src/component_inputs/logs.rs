//! Inputs of the logs pipeline.

use agent_data_plane_config::{
    domains::{
        logs::{self, EffectiveCompression, ProcessingRule},
        multi_region_failover,
    },
    shared::{self, LogsEndpoint, SharedConfiguration},
};
use saluki_common::sync::live::Live;
use saluki_components::{
    encoders::{DatadogLogsConfiguration, LogsCompression, LogsFailoverFilter, LogsTagFilters},
    forwarders::{
        AdditionalLogsDestination, DatadogLogsForwarderConfiguration, ForwarderHttpProtocol, LogsBackoffConfiguration,
        LogsFailoverDestination, LogsFailoverState,
    },
    transforms::LogsProcessingRule,
};
use tracing::warn;

use super::forwarder_configuration;

/// Builds the configuration of the logs forwarder, which sends to `endpoint`, to `additional_destinations`, and to
/// `failover_destination`.
///
/// The TLS and proxy settings come from the shared forwarder settings, and everything else from the logs sender
/// settings.
pub(crate) fn logs_forwarder_configuration(
    shared: &SharedConfiguration, logs: &logs::Domain, endpoint: &LogsEndpoint, api_key: Live<String>,
    additional_destinations: Vec<AdditionalLogsDestination>, failover_destination: Option<LogsFailoverDestination>,
    secrets_in_use: Live<bool>,
) -> DatadogLogsForwarderConfiguration {
    let sender = &logs.sender;
    let backoff = &sender.backoff;
    DatadogLogsForwarderConfiguration {
        forwarder: forwarder_configuration(shared),
        endpoint: endpoint.base_url(),
        api_key,
        additional_destinations,
        failover_destination,
        secrets_in_use,
        max_concurrent_sends: sender.max_concurrent_sends,
        use_v2_api: sender.use_v2_api,
        request_timeout: sender.http_timeout,
        http_protocol: match sender.http_protocol {
            shared::ForwarderHttpProtocol::Auto => ForwarderHttpProtocol::Auto,
            shared::ForwarderHttpProtocol::Http1 => ForwarderHttpProtocol::Http1,
        },
        connection_reset_interval: sender.connection_reset_interval,
        backoff: LogsBackoffConfiguration {
            base: backoff.base,
            factor: backoff.factor,
            max: backoff.max,
            recovery_interval: backoff.recovery_interval,
            recovery_reset: backoff.recovery_reset,
        },
        max_payload_size: DatadogLogsConfiguration::max_payload_size(
            logs.batcher.max_size,
            logs.batcher.max_content_size,
        ),
    }
}

/// Builds a destination that gets a copy of the logs, next to the primary logs intake.
pub(crate) fn additional_logs_destination(
    sender: &logs::Sender, destination: &shared::AdditionalLogsDestination, startup_api_key: String,
    api_key: Live<String>,
) -> AdditionalLogsDestination {
    AdditionalLogsDestination {
        endpoint: destination.endpoint.base_url(),
        startup_api_key,
        api_key,
        is_reliable: destination.is_reliable,
        connection_reset_interval: destination
            .connection_reset_interval
            .unwrap_or(sender.connection_reset_interval),
    }
}

/// Builds the live state that decides whether logs go to the failover region.
pub(crate) fn logs_failover_state(failover: &multi_region_failover::Domain) -> LogsFailoverState {
    LogsFailoverState {
        enabled: failover.enabled,
        failover_logs: failover.logs_failover.enabled,
    }
}

/// Builds the live filter that selects the logs that can go to the failover region.
///
/// Like the Agent's [`isFailoverActive`][active], this follows only `multi_region_failover.failover_logs`. The forwarder
/// also checks `multi_region_failover.enabled`, as the Agent's sender does.
///
/// [active]: https://github.com/DataDog/datadog-agent/blob/30c1a0d7743c448dd1657f28e0c1782732c76f07/comp/logs-library/processor/processor.go#L144
pub(crate) fn logs_failover_filter(failover: &multi_region_failover::LogsFailover) -> LogsFailoverFilter {
    LogsFailoverFilter {
        active: failover.enabled,
        service_allowlist: failover.service_allowlist.iter().cloned().collect(),
    }
}

/// Builds the validated logs processing rules that apply to check and OTLP logs, in their configured order.
///
/// The other rule types are left out, since they don't apply to these logs in the Agent either. `exclude_truncated`
/// applies to truncated logs and `remap_source` to structured logs, and neither kind reaches this pipeline.
/// `multi_line` applies to the aggregation of log lines, which happens before the processing rules.
pub(crate) fn logs_processing_rules(rules: &[ProcessingRule]) -> Vec<LogsProcessingRule> {
    rules
        .iter()
        .filter_map(|rule| match rule.clone() {
            ProcessingRule::ExcludeAtMatch { name, pattern } => {
                Some(LogsProcessingRule::ExcludeAtMatch { name, pattern })
            }
            ProcessingRule::IncludeAtMatch { name, pattern } => {
                Some(LogsProcessingRule::IncludeAtMatch { name, pattern })
            }
            ProcessingRule::MaskSequences {
                name,
                pattern,
                replace_placeholder,
            } => Some(LogsProcessingRule::MaskSequences {
                name,
                pattern,
                replace_placeholder,
            }),
            ProcessingRule::ExcludeTruncated { .. }
            | ProcessingRule::RemapSource { .. }
            | ProcessingRule::MultiLine { .. } => None,
        })
        .collect()
}

/// Returns the compression of logs payloads.
pub(crate) fn logs_compression(compression: &logs::Compression) -> LogsCompression {
    match compression.effective() {
        EffectiveCompression::None => LogsCompression::None,
        EffectiveCompression::Gzip { level } => LogsCompression::Gzip { level },
        EffectiveCompression::Zstd { level } => LogsCompression::Zstd { level },
    }
}

/// Builds the filters on the tags of check and OTLP logs, as the Agent's `configureTagFilters` does
/// (`comp/logs/agent/impl/agent_core_init.go`).
///
/// Like the Agent, this never fails, and logs a warning for each problem. A value that doesn't decode gives filters
/// that remove no tags. A pattern that isn't valid is left out.
pub(crate) fn logs_tag_filters(logs: &logs::Domain) -> LogsTagFilters {
    let patterns = match logs.validate_tag_filters() {
        Ok(patterns) => patterns,
        Err(error) => {
            warn!(%error, "Invalid `logs_config.tag_filters` setting. Filtering no log tags.");
            return LogsTagFilters::default();
        }
    };
    let (filters, report) = LogsTagFilters::compile(&patterns.include, &patterns.exclude);
    for warning in &report.warnings {
        warn!(%warning, "Log tag filter pattern targets a field that stays in the log.");
    }
    for rejected in &report.rejected {
        warn!(
            pattern = %rejected.pattern,
            reason = %rejected.reason,
            "Skipping invalid log tag filter pattern."
        );
    }
    filters
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use agent_data_plane_config::domains::logs::{Batcher, SenderBackoff, SourceMatch};

    use super::*;

    #[test]
    fn logs_forwarder_configuration_copies_every_logs_setting() {
        let sender = logs::Sender {
            max_concurrent_sends: 3,
            use_v2_api: false,
            http_timeout: Duration::from_secs(7),
            http_protocol: shared::ForwarderHttpProtocol::Http1,
            connection_reset_interval: Duration::from_secs(11),
            backoff: SenderBackoff {
                base: Duration::from_millis(1500),
                factor: 3.0,
                max: Duration::from_secs(90),
                recovery_interval: 4,
                recovery_reset: true,
            },
        };
        let logs = logs::Domain {
            sender,
            batcher: Batcher {
                max_size: 10,
                max_content_size: 1000,
                ..Batcher::default()
            },
            ..logs::Domain::default()
        };
        let endpoint = LogsEndpoint {
            use_ssl: false,
            authority: "logs.example.com:8080".to_string(),
            path_prefix: "/prefix".to_string(),
            source: "logs_config.logs_dd_url",
            warnings: Vec::new(),
        };

        let config = logs_forwarder_configuration(
            &SharedConfiguration::default(),
            &logs,
            &endpoint,
            Live::new_fixed("logs-key".to_string()),
            vec![AdditionalLogsDestination {
                endpoint: "https://extra.example.com".to_string(),
                startup_api_key: "extra-key".to_string(),
                api_key: Live::new_fixed("extra-key".to_string()),
                is_reliable: true,
                connection_reset_interval: Duration::ZERO,
            }],
            Some(LogsFailoverDestination {
                endpoint: "https://mrf.example.com".to_string(),
                startup_api_key: "mrf-key".to_string(),
                api_key: Live::new_fixed("mrf-key".to_string()),
                state: Live::new_fixed(LogsFailoverState::default()),
            }),
            Live::new_fixed(true),
        );

        assert_eq!("http://logs.example.com:8080/prefix", config.endpoint);
        assert_eq!("logs-key", config.api_key.as_str());
        assert_eq!(1, config.additional_destinations.len());
        assert_eq!("https://extra.example.com", config.additional_destinations[0].endpoint);
        assert_eq!(
            Some("https://mrf.example.com".to_string()),
            config.failover_destination.map(|destination| destination.endpoint)
        );
        assert!(*config.secrets_in_use);
        assert_eq!(3, config.max_concurrent_sends);
        assert!(!config.use_v2_api);
        assert_eq!(Duration::from_secs(7), config.request_timeout);
        assert_eq!(ForwarderHttpProtocol::Http1, config.http_protocol);
        assert_eq!(Duration::from_secs(11), config.connection_reset_interval);
        assert_eq!(
            LogsBackoffConfiguration {
                base: Duration::from_millis(1500),
                factor: 3.0,
                max: Duration::from_secs(90),
                recovery_interval: 4,
                recovery_reset: true,
            },
            config.backoff
        );
        // The content size, plus a comma between each pair of logs and the brackets around them.
        assert_eq!(1011, config.max_payload_size);
    }

    #[test]
    fn additional_logs_destination_copies_every_setting() {
        let sender = logs::Sender {
            connection_reset_interval: Duration::from_secs(11),
            ..Default::default()
        };
        // (reliable, interval of the destination, expected interval)
        for (is_reliable, interval, expected) in [
            (true, Some(Duration::from_secs(5)), Duration::from_secs(5)),
            (false, None, Duration::from_secs(11)),
        ] {
            let destination = shared::AdditionalLogsDestination {
                endpoint: LogsEndpoint {
                    use_ssl: false,
                    authority: "extra.example.com:8080".to_string(),
                    path_prefix: "/prefix".to_string(),
                    source: "logs_config.additional_endpoints",
                    warnings: Vec::new(),
                },
                api_key: shared::LogsApiKey::Primary,
                is_reliable,
                connection_reset_interval: interval,
            };

            let config = additional_logs_destination(
                &sender,
                &destination,
                "startup-key".to_string(),
                Live::new_fixed("extra-key".to_string()),
            );

            assert_eq!("http://extra.example.com:8080/prefix", config.endpoint);
            assert_eq!("startup-key", config.startup_api_key);
            assert_eq!("extra-key", config.api_key.as_str());
            assert_eq!(is_reliable, config.is_reliable);
            assert_eq!(expected, config.connection_reset_interval);
        }
    }

    #[test]
    fn logs_failover_settings_come_from_the_failover_domain() {
        let failover = |enabled, failover_logs| multi_region_failover::Domain {
            enabled,
            logs_failover: multi_region_failover::LogsFailover {
                enabled: failover_logs,
                service_allowlist: vec!["web".to_string(), "db".to_string()],
            },
            ..Default::default()
        };

        assert_eq!(
            LogsFailoverState {
                enabled: true,
                failover_logs: false,
            },
            logs_failover_state(&failover(true, false))
        );
        assert_eq!(
            LogsFailoverState {
                enabled: false,
                failover_logs: true,
            },
            logs_failover_state(&failover(false, true))
        );
        assert_eq!(
            LogsFailoverFilter {
                active: true,
                service_allowlist: ["web".to_string(), "db".to_string()].into_iter().collect(),
            },
            logs_failover_filter(&failover(false, true).logs_failover)
        );
    }

    #[test]
    fn logs_processing_rules_copies_the_rules_that_apply_in_order() {
        let validated = vec![
            ProcessingRule::ExcludeAtMatch {
                name: "exclude-name".into(),
                pattern: "exclude-pattern".into(),
            },
            ProcessingRule::ExcludeTruncated {
                name: "truncated-name".into(),
            },
            ProcessingRule::IncludeAtMatch {
                name: "include-name".into(),
                pattern: "include-pattern".into(),
            },
            ProcessingRule::MaskSequences {
                name: "mask-name".into(),
                pattern: "mask-pattern".into(),
                replace_placeholder: "mask-placeholder".into(),
            },
            ProcessingRule::RemapSource {
                name: "remap-name".into(),
                matching: vec![SourceMatch {
                    attribute: "remap-attribute".into(),
                    value: "remap-value".into(),
                    new_source: "remap-source".into(),
                }],
            },
            ProcessingRule::MultiLine {
                name: "multi-line-name".into(),
                pattern: "multi-line-pattern".into(),
            },
        ];

        let rules = logs_processing_rules(&validated);

        assert_eq!(
            rules,
            vec![
                LogsProcessingRule::ExcludeAtMatch {
                    name: "exclude-name".into(),
                    pattern: "exclude-pattern".into(),
                },
                LogsProcessingRule::IncludeAtMatch {
                    name: "include-name".into(),
                    pattern: "include-pattern".into(),
                },
                LogsProcessingRule::MaskSequences {
                    name: "mask-name".into(),
                    pattern: "mask-pattern".into(),
                    replace_placeholder: "mask-placeholder".into(),
                },
            ]
        );
    }

    #[test]
    fn logs_tag_filters_compile_the_valid_patterns() {
        let domain = logs::Domain {
            tag_filters: serde_json::json!({ "include": ["env:prod"], "exclude": ["env:*", "no-colon"] }),
            ..Default::default()
        };

        let filters = logs_tag_filters(&domain);

        assert!(filters.retains("env:prod"));
        assert!(!filters.retains("env:dev"));
    }

    #[test]
    fn logs_tag_filters_that_do_not_decode_remove_no_tags() {
        let domain = logs::Domain {
            tag_filters: serde_json::json!({ "exclude": ["env:*"], "bogus": 1 }),
            ..Default::default()
        };

        let filters = logs_tag_filters(&domain);

        assert!(filters.is_empty());
        assert!(filters.retains("env:dev"));
    }

    #[test]
    fn logs_compression_uses_the_level_of_the_effective_kind() {
        let compression = |enabled, kind| logs::Compression {
            enabled,
            kind,
            gzip_level: 4,
            zstd_level: 7,
        };

        assert_eq!(
            logs_compression(&compression(true, logs::CompressionKind::Gzip)),
            LogsCompression::Gzip { level: 4 }
        );
        assert_eq!(
            logs_compression(&compression(true, logs::CompressionKind::Zstd)),
            LogsCompression::Zstd { level: 7 }
        );
        assert_eq!(
            logs_compression(&compression(false, logs::CompressionKind::Zstd)),
            LogsCompression::None
        );
    }
}
