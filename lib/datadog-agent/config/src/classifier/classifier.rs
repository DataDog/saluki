use std::collections::HashMap;

use serde_json::Value;

use super::{ClassifierEntry, DefaultValue, Pipeline, PipelineAffinity, Severity, SupportLevel, CLASSIFIER_ENTRIES};

/// Keys that the Datadog Agent reads but doesn't declare in its schema.
///
/// The overlay rejects a key that the vendored schema lacks, so the generated entries can't hold these keys. Each
/// entry here is written by hand.
static UNDECLARED_ENTRIES: &[ClassifierEntry] = &[ClassifierEntry {
    // The trace-agent still uses this Agent 5 key as the API key of the trace endpoint, instead of `api_key`. ADP
    // ignores it, so traces use `api_key`.
    yaml_path: "apm_config.api_key",
    support_level: SupportLevel::Incompatible(Severity::Medium),
    pipeline_affinity: PipelineAffinity::Pipelines(&[Pipeline::Traces]),
    default: DefaultValue::Missing,
    presence_matters: true,
}];

/// A key's support level, default-value comparison, and affected pipelines.
pub struct Classification {
    /// The level at which this config key is supported by Saluki.
    pub support_level: SupportLevel,
    /// Whether the value matches the schema default.
    pub is_default: bool,
    /// Whether the core Agent's behavior depends on whether the key is set, not only on its value.
    ///
    /// This is true when the overlay marks the key with `presence_matters`, and for every key without
    /// a schema default: such a key exists in the Agent's configuration only when something sets it,
    /// so its presence alone can change what the Agent does.
    pub presence_matters: bool,
    /// Which pipelines this key's incompatibility warning applies to.
    pub pipeline_affinity: PipelineAffinity,
}

/// Classifies keys that can warrant compatibility warnings and compares values with schema defaults.
///
/// Keys without a warning entry return `None`, including fully supported and excluded keys.
pub struct ConfigClassifier {
    lookup: HashMap<&'static str, &'static ClassifierEntry>,
}

impl ConfigClassifier {
    /// Builds a classifier from the generated compatibility-warning entries.
    pub fn new() -> Self {
        let mut lookup = HashMap::new();

        for entry in CLASSIFIER_ENTRIES.iter().chain(UNDECLARED_ENTRIES) {
            lookup.insert(entry.yaml_path, entry);
        }

        Self { lookup }
    }

    /// Returns `true` if `key` has a compatibility-warning entry.
    pub fn contains(&self, key: &str) -> bool {
        self.lookup.contains_key(key)
    }

    /// Classifies a key/value pair, returning `None` if the key has no compatibility-warning entry.
    pub fn classify(&self, key: &str, value: &Value) -> Option<Classification> {
        let entry = self.lookup.get(key)?;
        Some(Classification {
            support_level: entry.support_level,
            is_default: is_default_value(entry.default, value),
            presence_matters: entry.presence_matters || entry.default == DefaultValue::Missing,
            pipeline_affinity: entry.pipeline_affinity,
        })
    }
}

fn is_default_value(default: DefaultValue, value: &Value) -> bool {
    match default {
        DefaultValue::Json(default_str) => serde_json::from_str::<Value>(default_str)
            .map(|default_value| *value == default_value)
            .unwrap_or(false),

        // Duration defaults are canonicalized to nanoseconds at build time. The Agent transmits
        // durations as integer nanoseconds (and occasionally as a Go duration string), so normalize
        // the incoming value the same way before comparing.
        DefaultValue::DurationNanos(default_ns) => duration_value_as_nanos(value)
            .map(|value_ns| value_ns == default_ns)
            .unwrap_or(false),

        DefaultValue::Missing => match value {
            Value::Null => true,
            Value::String(s) => s.is_empty(),
            _ => false,
        },
    }
}

/// Normalizes a duration-typed config value to nanoseconds.
///
/// Accepts a JSON number already expressed in nanoseconds (the form the Datadog Agent sends over
/// the config stream) or a Go duration string (for example, `"10s"`). Returns `None` for any other
/// shape or an out-of-range/invalid value.
fn duration_value_as_nanos(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => go_duration::parse_duration(s).ok().map(|d| d.as_nanos() as u64),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classifier::{Pipeline, Severity};

    fn classifier() -> ConfigClassifier {
        ConfigClassifier::new()
    }

    #[test]
    fn an_undeclared_agent_key_is_classified_at_any_value() {
        let c = classifier();
        for value in [
            Value::String("another-key".into()),
            Value::String(String::new()),
            Value::Null,
        ] {
            let classification = c
                .classify("apm_config.api_key", &value)
                .expect("apm_config.api_key is classified");
            assert_eq!(
                classification.support_level,
                SupportLevel::Incompatible(Severity::Medium)
            );
            assert!(classification.presence_matters, "value: {value:?}");
            assert_eq!(
                classification.pipeline_affinity,
                PipelineAffinity::Pipelines(&[Pipeline::Traces])
            );
        }
    }

    #[test]
    fn full_support_keys_not_in_classifier() {
        // Full-support keys are not actionable at the call site; the classifier omits them.
        // The call site treats None identically to Full (silently continues).
        let c = classifier();
        assert!(c.classify("dogstatsd_port", &Value::Number(9999.into())).is_none());
        assert!(c.classify("log_payloads", &Value::Bool(true)).is_none());
    }

    #[test]
    fn presence_matters_for_overlay_marked_keys_and_keys_without_a_schema_default() {
        let c = classifier();
        // The overlay marks `logs_config.compression_kind`: the Agent falls back to gzip for
        // additional endpoints only when the key is not set.
        let marked = c
            .classify("logs_config.compression_kind", &Value::String("zstd".into()))
            .unwrap();
        assert!(marked.is_default);
        assert!(marked.presence_matters);

        // An OTLP receiver TLS key has no schema default; any value creates the `tls` section.
        let no_default = c
            .classify(
                "otlp_config.receiver.protocols.http.tls.cert_pem",
                &Value::String("".into()),
            )
            .unwrap();
        assert!(no_default.presence_matters);

        let unmarked = c.classify("heroku_dyno", &Value::Bool(false)).unwrap();
        assert!(!unmarked.presence_matters);
    }

    #[test]
    fn dogstatsd_metrics_stats_enable_is_not_classified() {
        // ADP writes the debug log and serves statistics either way, so neither value is a finding.
        let c = classifier();
        assert!(c
            .classify("dogstatsd_metrics_stats_enable", &Value::Bool(true))
            .is_none());
        assert!(c
            .classify("dogstatsd_metrics_stats_enable", &Value::Bool(false))
            .is_none());
    }

    #[test]
    fn partial_non_default() {
        let c = classifier();
        let result = c
            .classify("min_tls_version", &Value::String("non_default_value".into()))
            .unwrap();
        assert_eq!(result.support_level, SupportLevel::Partial);
    }

    #[test]
    fn incompatible_non_default() {
        let c = classifier();
        let result = c
            .classify("dogstatsd_stats_buffer", &Value::Number(999.into()))
            .unwrap();
        assert!(matches!(result.support_level, SupportLevel::Incompatible(_)));
        assert!(!result.is_default);
    }

    #[test]
    fn incompatible_default() {
        let c = classifier();
        // config_id has schema default "" (empty string)
        let result = c.classify("config_id", &Value::String("".into())).unwrap();
        assert!(matches!(result.support_level, SupportLevel::Incompatible(_)));
        assert!(result.is_default);
    }

    #[test]
    fn logs_affinity_keys_are_classified_with_the_logs_pipeline() {
        let c = classifier();
        let result = c.classify("logs_config.pipelines", &Value::Number(8.into())).unwrap();
        assert!(matches!(result.support_level, SupportLevel::Incompatible(_)));
        assert_eq!(result.pipeline_affinity, PipelineAffinity::Pipelines(&[Pipeline::Logs]));
    }

    #[test]
    fn partial_keys_without_warning_not_in_classifier() {
        // A partial key whose difference is only documented has no entry, like a fully supported key.
        let c = classifier();
        assert!(c
            .classify("additional_endpoints", &Value::Object(Default::default()))
            .is_none());
    }

    #[test]
    fn not_in_registry_returns_none() {
        let c = classifier();
        assert!(c.classify("totally_made_up_key", &Value::Bool(true)).is_none());
        assert!(c.classify("GUI_host", &Value::String("localhost".into())).is_none());
    }

    #[test]
    fn duration_default_null_is_not_default() {
        let c = classifier();
        // dogstatsd_packet_buffer_flush_timeout has a duration default (100ms); a null value can't be normalized.
        let result = c
            .classify("dogstatsd_packet_buffer_flush_timeout", &Value::Null)
            .unwrap();
        assert!(!result.is_default);
    }

    #[test]
    fn duration_default_non_duration_string_is_not_default() {
        let c = classifier();
        // Neither an empty string nor arbitrary text parses as a duration, so neither matches.
        assert!(
            !c.classify("dogstatsd_packet_buffer_flush_timeout", &Value::String("".into()))
                .unwrap()
                .is_default
        );
        assert!(
            !c.classify(
                "dogstatsd_packet_buffer_flush_timeout",
                &Value::String("something".into())
            )
            .unwrap()
            .is_default
        );
    }

    #[test]
    fn duration_default_matches_go_duration_string() {
        let c = classifier();
        // The default is also matched when supplied as a Go duration string rather than nanoseconds.
        let result = c
            .classify("dogstatsd_packet_buffer_flush_timeout", &Value::String("100ms".into()))
            .unwrap();
        assert!(result.is_default);
    }

    #[test]
    fn incompatible_severity_levels() {
        let c = classifier();
        let result = c.classify("dogstatsd_stats_buffer", &Value::Number(30.into())).unwrap();
        assert!(matches!(
            result.support_level,
            SupportLevel::Incompatible(Severity::Medium)
        ));
    }

    #[test]
    fn duration_default_as_nanoseconds_is_default() {
        let c = classifier();
        // The Agent transmits dogstatsd_packet_buffer_flush_timeout (schema default "100ms") as integer
        // nanoseconds. The classifier must recognize this as the default and not flag it as an override.
        let result = c
            .classify(
                "dogstatsd_packet_buffer_flush_timeout",
                &Value::Number(100_000_000i64.into()),
            )
            .unwrap();
        assert!(result.is_default);
    }

    #[test]
    fn duration_non_default_nanoseconds_is_not_default() {
        let c = classifier();
        // 5ms in nanoseconds is not the 100ms default.
        let result = c
            .classify(
                "dogstatsd_packet_buffer_flush_timeout",
                &Value::Number(5_000_000i64.into()),
            )
            .unwrap();
        assert!(!result.is_default);
    }

    #[test]
    fn is_default_value_by_variant() {
        // Json: structural equality against the decoded JSON literal.
        assert!(is_default_value(
            DefaultValue::Json("\"tlsv1.2\""),
            &Value::String("tlsv1.2".into())
        ));
        assert!(!is_default_value(
            DefaultValue::Json("\"tlsv1.2\""),
            &Value::String("tlsv1.3".into())
        ));
        assert!(is_default_value(DefaultValue::Json("1"), &Value::Number(1.into())));

        // DurationNanos: matches both the nanosecond number and the equivalent Go duration string.
        assert!(is_default_value(
            DefaultValue::DurationNanos(10_000_000_000),
            &Value::Number(10_000_000_000u64.into())
        ));
        assert!(is_default_value(
            DefaultValue::DurationNanos(10_000_000_000),
            &Value::String("10s".into())
        ));
        assert!(!is_default_value(
            DefaultValue::DurationNanos(10_000_000_000),
            &Value::Number(5_000_000_000u64.into())
        ));
        assert!(!is_default_value(
            DefaultValue::DurationNanos(10_000_000_000),
            &Value::String("nope".into())
        ));

        // Missing: only null or an empty string counts as "default".
        assert!(is_default_value(DefaultValue::Missing, &Value::Null));
        assert!(is_default_value(DefaultValue::Missing, &Value::String("".into())));
        assert!(!is_default_value(DefaultValue::Missing, &Value::String("x".into())));
    }
}
