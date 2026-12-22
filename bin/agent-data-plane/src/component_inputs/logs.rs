//! Inputs of the logs pipeline.

use agent_data_plane_config::domains::logs::{self, EffectiveCompression, ProcessingRule};
use saluki_components::{
    encoders::{LogsCompression, LogsTagFilters},
    transforms::LogsProcessingRule,
};
use tracing::warn;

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
    use agent_data_plane_config::domains::logs::SourceMatch;

    use super::*;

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
