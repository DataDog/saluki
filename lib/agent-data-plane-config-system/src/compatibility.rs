//! Compatibility checks against the merged configuration sources.
//!
//! The typed model is the Agent schema pruned to the keys ADP supports, so the unsupported keys this
//! check exists to catch are absent from it by construction. It reads the by-key view of the merged
//! sources instead, which holds every key any input supplied along with the provenance of each.

use std::collections::HashSet;
use std::sync::OnceLock;

use agent_data_plane_config::Provenance;
use datadog_agent_config::classifier::{ConfigClassifier, Pipeline, PipelineAffinity, Severity, SupportLevel};
use saluki_error::{generic_error, GenericError};
use tracing::{debug, error, trace, warn};

use crate::ConfigurationSystem;

/// Deprecated keys that ADP ignores, each with the key that replaces it.
///
/// The check names the replacement when it reports one of these keys. Each key here **MUST** have a
/// medium-severity entry in the schema overlay, so the check logs it at `warn` level.
///
/// The warning is advisory for the Datadog Agent's ADP pre-flight check. The pre-flight only counts a
/// `WARN` record as a `warnings_in_log` finding and reports it as telemetry and in the Agent log. It
/// does not stop or disable ADP. See
/// <https://github.com/DataDog/datadog-agent/blob/f5d9c9d8366523235e0bbdae240078afba9b4e5b/comp/dataplane/preflightmode/impl/preflightmode.go#L425-L430>.
const REPLACEMENTS: &[(&str, &str)] = &[("apm_config.disable_rare_sampler", "apm_config.enable_rare_sampler")];

/// Returns the key that replaces the deprecated `key`, if the check knows it.
fn replacement_for(key: &str) -> Option<&'static str> {
    REPLACEMENTS
        .iter()
        .find_map(|(deprecated, replacement)| (*deprecated == key).then_some(*replacement))
}

/// Returns the compatibility classifier, built once for the process.
pub(crate) fn classifier() -> &'static ConfigClassifier {
    static CLASSIFIER: OnceLock<ConfigClassifier> = OnceLock::new();
    CLASSIFIER.get_or_init(ConfigClassifier::new)
}

impl ConfigurationSystem {
    /// Checks settings that an input set explicitly and that affect active pipelines, logging the
    /// severity of each. A setting at its default value is skipped, unless the Agent's behavior
    /// depends on whether the key is set.
    ///
    /// # Errors
    ///
    /// Returns an error if high-severity incompatibilities exist. All keys are checked before
    /// returning, so the error includes the total count.
    pub fn check_compatibility(&self, active_pipelines: &HashSet<Pipeline>) -> Result<(), GenericError> {
        let mut high_severity_incompatibilities = 0u32;
        debug!("Analyzing configuration.");
        for (key, support_level) in self.compatibility_findings(active_pipelines) {
            match support_level {
                SupportLevel::Incompatible(Severity::Low) => {
                    debug!("Low-severity incompatible key detected. Proceeding.")
                }
                SupportLevel::Partial => {
                    warn!(%key, "Partially supported configuration key. See documentation for details. Proceeding.")
                }
                SupportLevel::Incompatible(Severity::Medium) => match replacement_for(&key) {
                    Some(replacement) => warn!(
                        %key,
                        replacement,
                        "Deprecated configuration key is ignored. Use the replacement key instead. Proceeding."
                    ),
                    None => warn!(%key, "Unsupported configuration key. Proceeding."),
                },
                SupportLevel::Incompatible(Severity::High) => {
                    error!(%key, "Unsupported configuration key is set to a value other than its default. ADP \
                    cannot run safely with this setting.");
                    high_severity_incompatibilities += 1;
                }
                SupportLevel::Ignored | SupportLevel::Unrecognized => {
                    trace!(%key, "Configuration key not-applicable. Silently ignoring.")
                }
            }
        }

        if high_severity_incompatibilities > 0 {
            return Err(generic_error!(
                "{high_severity_incompatibilities} incompatible configuration detected. ADP cannot start. Review error \
                logs for details."
            ));
        }

        Ok(())
    }

    /// Returns each classified key that an input set explicitly and that affects an active pipeline,
    /// with its support level.
    ///
    /// A key set to its default value is left out, unless the Agent's behavior depends on whether the
    /// key is set.
    fn compatibility_findings(&self, active_pipelines: &HashSet<Pipeline>) -> Vec<(String, SupportLevel)> {
        let classifier = classifier();
        let mut findings = Vec::new();
        for (key, value, provenance) in self.sources().flattened_keys() {
            let Some(classification) = classifier.classify(&key, value) else {
                continue;
            };

            let pipeline_is_active = match &classification.pipeline_affinity {
                PipelineAffinity::Pipelines(affected) => affected.iter().any(|p| active_pipelines.contains(p)),
                PipelineAffinity::CrossCutting => true,
            };
            if !pipeline_is_active {
                continue;
            }

            // A producer publishes every key it knows about, the ones nobody configured included, so
            // only a key an input set explicitly says anything about what the operator asked for.
            if provenance == Provenance::Default {
                trace!(%key, "Configuration key is not set by any input.");
                continue;
            }

            // A key set explicitly to its schema default asks for the behavior ADP has when nobody
            // sets it. The comparison can miss a default written in another form, such as a duration
            // or a coerced scalar. A miss reports the key, so the check fails safe. A key whose
            // presence alone changes the Agent's behavior is reported at its default too.
            if classification.is_default && !classification.presence_matters {
                trace!(%key, "Configuration key is set to its default value.");
                continue;
            }

            findings.push((key, classification.support_level));
        }

        findings
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use datadog_agent_config::classifier::{Classification, Pipeline, PipelineAffinity, Severity, SupportLevel};
    use saluki_config::dynamic::{ConfigSetting, Provenance as StreamProvenance};
    use serde_json::{json, Value};

    use super::classifier;
    use crate::system::translate_strict;
    use crate::{source::SourceTree, ConfigurationSystem};

    /// Builds a system whose sources are a local configuration file, so every key present was set
    /// explicitly.
    fn system_with(file: Value) -> ConfigurationSystem {
        system_from(SourceTree::all_explicit(file))
    }

    /// Builds a system whose sources are the settings a configuration producer published, each
    /// carrying its own provenance.
    fn system_from_settings(settings: &[(&str, Value, StreamProvenance)]) -> ConfigurationSystem {
        let settings: Vec<_> = settings
            .iter()
            .map(|(key, value, provenance)| ConfigSetting::new(*key, value.clone(), *provenance))
            .collect();

        system_from(SourceTree::from_settings(&settings))
    }

    fn system_from(sources: SourceTree) -> ConfigurationSystem {
        let config = translate_strict(&sources).expect("sources translate");
        ConfigurationSystem::standalone(config, sources)
    }

    /// Classifies `key` as the compatibility check sees it among the merged sources.
    fn classification_of(system: &ConfigurationSystem, key: &str) -> Option<Classification> {
        system
            .sources()
            .flattened_keys()
            .into_iter()
            .find(|(flattened, _, _)| flattened == key)
            .and_then(|(flattened, value, _)| classifier().classify(&flattened, value))
    }

    fn pipelines(active: &[Pipeline]) -> HashSet<Pipeline> {
        active.iter().copied().collect()
    }

    fn otlp_tls_settings(cert_pem: &str, key_pem: &str) -> Value {
        json!({
            "otlp_config": {
                "receiver": {
                    "protocols": {
                        "http": {
                            "tls": { "cert_pem": cert_pem, "key_pem": key_pem }
                        }
                    }
                }
            }
        })
    }

    #[test]
    fn high_severity_keys_fail_the_check_and_are_all_counted() {
        let system = system_with(otlp_tls_settings("/etc/adp/cert.pem", "/etc/adp/key.pem"));

        let error = system
            .check_compatibility(&pipelines(&[Pipeline::Otlp]))
            .expect_err("a high-severity incompatible key should fail the check");

        assert!(error.to_string().contains("2 incompatible configuration detected"));
    }

    #[test]
    fn a_high_severity_key_nobody_set_is_skipped() {
        // The Agent publishes every key it knows about, so a key it reports at its own default is a
        // key nobody configured, whatever value it holds.
        let system = system_from_settings(&[
            (
                "otlp_config.receiver.protocols.http.tls.cert_pem",
                json!("/etc/adp/cert.pem"),
                StreamProvenance::Default,
            ),
            (
                "otlp_config.receiver.protocols.http.tls.key_pem",
                json!("/etc/adp/key.pem"),
                StreamProvenance::Default,
            ),
        ]);

        system
            .check_compatibility(&pipelines(&[Pipeline::Otlp]))
            .expect("a key nobody set is not an incompatibility");
    }

    #[test]
    fn an_unsupported_key_set_to_its_default_value_is_skipped() {
        // A key written at its schema default asks for the behavior ADP has when nobody sets it, so
        // it isn't an incompatibility. No high-severity key has a schema default, so this test uses a
        // cross-cutting medium-severity key.
        let system = system_with(json!({ "forwarder_low_prio_buffer_size": 100 }));

        system
            .check_compatibility(&pipelines(&[]))
            .expect("a key set to its default value is not an incompatibility");
        assert!(system.compatibility_findings(&pipelines(&[])).is_empty());
    }

    #[test]
    fn a_key_whose_presence_matters_is_reported_at_its_default_value() {
        // Any value under `tls`, an empty one included, makes the Agent's OTLP receiver configure TLS.
        let no_schema_default = system_with(otlp_tls_settings("", ""));
        let error = no_schema_default
            .check_compatibility(&pipelines(&[Pipeline::Otlp]))
            .expect_err("a key without a schema default is checked whatever its value");
        assert!(error.to_string().contains("2 incompatible configuration detected"));

        // The trace-agent logs a deprecation warning whenever `disable_rare_sampler` is set, whatever its value.
        let marked = system_with(json!({ "apm_config": { "disable_rare_sampler": false } }));
        assert_eq!(
            marked.compatibility_findings(&pipelines(&[Pipeline::Traces])),
            vec![(
                "apm_config.disable_rare_sampler".to_string(),
                SupportLevel::Incompatible(Severity::Medium)
            )]
        );
    }

    #[test]
    fn a_warning_key_set_to_its_default_value_is_skipped() {
        let system = system_with(json!({
            "min_tls_version": "tlsv1.2",
            "dogstatsd_telemetry_enabled_listener_id": false,
        }));

        assert!(system
            .compatibility_findings(&pipelines(&[Pipeline::DogStatsD]))
            .is_empty());
    }

    #[test]
    fn a_warning_key_set_to_a_non_default_value_is_reported() {
        let system = system_with(json!({
            "min_tls_version": "tlsv1.3",
            "dogstatsd_telemetry_enabled_listener_id": true,
        }));

        let mut findings = system.compatibility_findings(&pipelines(&[Pipeline::DogStatsD]));
        findings.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            findings,
            vec![
                (
                    "dogstatsd_telemetry_enabled_listener_id".to_string(),
                    SupportLevel::Incompatible(Severity::Medium)
                ),
                ("min_tls_version".to_string(), SupportLevel::Partial),
            ]
        );
    }

    #[test]
    fn a_default_value_the_comparison_misses_is_still_reported() {
        // The default comparison does not coerce a string to a boolean, or a float to integer
        // nanoseconds. A value it can't match is reported, so a miss fails safe.
        let coerced_scalar = system_with(json!({ "dogstatsd_telemetry_enabled_listener_id": "false" }));
        assert_eq!(
            coerced_scalar.compatibility_findings(&pipelines(&[Pipeline::DogStatsD])),
            vec![(
                "dogstatsd_telemetry_enabled_listener_id".to_string(),
                SupportLevel::Incompatible(Severity::Medium)
            )]
        );

        let duration = system_with(json!({ "dogstatsd_packet_buffer_flush_timeout": 100_000_000.0 }));
        assert_eq!(
            duration.compatibility_findings(&pipelines(&[Pipeline::DogStatsD])),
            vec![(
                "dogstatsd_packet_buffer_flush_timeout".to_string(),
                SupportLevel::Incompatible(Severity::Low)
            )]
        );
    }

    #[test]
    fn a_high_severity_key_affecting_no_active_pipeline_is_skipped() {
        let system = system_with(otlp_tls_settings("/etc/adp/cert.pem", "/etc/adp/key.pem"));

        system
            .check_compatibility(&pipelines(&[Pipeline::DogStatsD]))
            .expect("an inactive pipeline's keys are not incompatibilities");
    }

    #[test]
    fn lower_severity_keys_pass_and_cross_cutting_keys_ignore_active_pipelines() {
        let system = system_with(json!({ "dogstatsd_pipeline_count": 4, "min_tls_version": "tlsv1.3" }));
        system
            .check_compatibility(&pipelines(&[Pipeline::DogStatsD]))
            .expect("only high-severity incompatibilities fail the check");

        // No high-severity key is cross-cutting, so this part uses a medium-severity key.
        let cross_cutting = system_with(json!({ "forwarder_low_prio_buffer_size": 200 }));
        assert_eq!(
            cross_cutting.compatibility_findings(&pipelines(&[])),
            vec![(
                "forwarder_low_prio_buffer_size".to_string(),
                SupportLevel::Incompatible(Severity::Medium)
            )],
            "a cross-cutting key is reported with no pipeline active"
        );
    }

    #[test]
    fn heroku_dyno_is_a_low_severity_finding_that_does_not_stop_adp() {
        // `heroku_dyno` changes only the names of the Core Agent's own heartbeat and service check.
        // ADP sends its own, so the setting has no effect on ADP. The check logs it at `debug` level
        // only, and ADP starts.
        let from_file = system_with(json!({ "heroku_dyno": true }));
        let from_stream = system_from_settings(&[("heroku_dyno", json!(true), StreamProvenance::Explicit)]);

        for system in [from_file, from_stream] {
            assert_eq!(
                system.compatibility_findings(&pipelines(&[])),
                vec![("heroku_dyno".to_string(), SupportLevel::Incompatible(Severity::Low))]
            );

            let (result, events) = super::log_capture::capture(|| system.check_compatibility(&pipelines(&[])));
            result.expect("`heroku_dyno` does not stop ADP");
            assert!(
                events.iter().all(|event| event.level >= tracing::Level::DEBUG),
                "the check logs `heroku_dyno` at `debug` level or below"
            );
        }
    }

    #[test]
    fn an_unsupported_object_setting_is_classified_under_its_own_key() {
        // No model describes an unsupported setting. When its value is an object, the check must see it as the
        // setting it is, whether it comes from a file or from the configuration stream. No unsupported setting
        // has an object type now, so this test gives an object to a list setting.
        let key = "logs_config.additional_endpoints";
        let endpoints = json!({ "https://example.test": ["api-key"] });
        let from_file = system_with(json!({ "logs_config": { "additional_endpoints": endpoints } }));
        let from_stream = system_from_settings(&[(key, endpoints.clone(), StreamProvenance::Explicit)]);

        for system in [from_file, from_stream] {
            let classification = classification_of(&system, key).expect("the setting is classified under its own key");
            assert_eq!(
                classification.support_level,
                SupportLevel::Incompatible(Severity::Medium)
            );
            assert_eq!(
                classification.pipeline_affinity,
                PipelineAffinity::Pipelines(&[Pipeline::Logs])
            );
        }
    }

    #[test]
    fn a_deprecated_key_is_reported_with_its_replacement() {
        // The trace-agent warns when `apm_config.disable_rare_sampler` is configured, whatever its value.
        // `IsConfigured` is true for `false` too. See
        // https://github.com/DataDog/datadog-agent/blob/f5d9c9d8366523235e0bbdae240078afba9b4e5b/comp/trace/config/impl/setup.go#L835-L837
        for value in [true, false] {
            let system = system_with(json!({ "apm_config": { "disable_rare_sampler": value } }));
            let (result, events) =
                super::log_capture::capture(|| system.check_compatibility(&pipelines(&[Pipeline::Traces])));
            result.expect("a deprecated key does not stop ADP");

            let warnings: Vec<_> = events.iter().filter(|event| event.fields.contains_key("key")).collect();
            assert_eq!(warnings.len(), 1, "disable_rare_sampler: {value}");
            let warning = warnings[0];
            assert_eq!(warning.level, tracing::Level::WARN);
            assert_eq!(warning.fields["key"], "apm_config.disable_rare_sampler");
            assert_eq!(warning.fields["replacement"], "apm_config.enable_rare_sampler");
        }

        // The warning applies to the traces pipeline only.
        let system = system_with(json!({ "apm_config": { "disable_rare_sampler": true } }));
        assert!(system
            .compatibility_findings(&pipelines(&[Pipeline::DogStatsD]))
            .is_empty());
    }

    #[test]
    fn every_replacement_names_a_classified_key() {
        for (deprecated, replacement) in super::REPLACEMENTS {
            let classification = classifier()
                .classify(deprecated, &Value::Bool(true))
                .unwrap_or_else(|| panic!("{deprecated} has no classifier entry"));
            assert_eq!(
                classification.support_level,
                SupportLevel::Incompatible(Severity::Medium),
                "{deprecated} must be medium severity so the check logs it at `warn` level"
            );
            assert!(
                !classifier().contains(replacement),
                "{replacement} replaces {deprecated} but is itself unsupported"
            );
        }
    }

    #[test]
    fn keys_the_registry_does_not_know_are_ignored() {
        let system = system_with(json!({ "not_a_real_agent_setting": true, "dogstatsd_port": 9125 }));

        system
            .check_compatibility(&pipelines(&[Pipeline::DogStatsD]))
            .expect("unclassified keys are not incompatibilities");
    }

    #[test]
    fn dogstatsd_stats_keys_do_not_log_a_warning() {
        let system = system_with(json!({
            "dogstatsd_stats_enable": true,
            "dogstatsd_stats_buffer": 30,
            "dogstatsd_stats_port": 5001,
        }));

        let mut findings = system.compatibility_findings(&pipelines(&[Pipeline::DogStatsD]));
        findings.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            findings,
            vec![
                (
                    "dogstatsd_stats_buffer".to_string(),
                    SupportLevel::Incompatible(Severity::Low)
                ),
                (
                    "dogstatsd_stats_enable".to_string(),
                    SupportLevel::Incompatible(Severity::Low)
                ),
                (
                    "dogstatsd_stats_port".to_string(),
                    SupportLevel::Incompatible(Severity::Low)
                ),
            ]
        );

        let (result, events) =
            super::log_capture::capture(|| system.check_compatibility(&pipelines(&[Pipeline::DogStatsD])));
        result.expect("low-severity keys do not stop ADP");
        assert!(
            events.iter().all(|event| event.level > tracing::Level::INFO),
            "low-severity keys are logged at debug level only"
        );
    }

    /// The Datadog Agent's ADP pre-flight check reads the compatibility findings from ADP's JSON log.
    /// It identifies them by the log target, and it reads the setting from the `key` field. See
    /// `comp/dataplane/preflightmode/impl/capture.go` in the Datadog Agent. If you change the target
    /// or the field name, you must update the pre-flight check too, and then update this test.
    #[test]
    fn findings_are_logged_with_the_target_and_key_field_the_agent_preflight_reads() {
        let system = system_with(json!({
            "min_tls_version": "tlsv1.3",
            "dogstatsd_telemetry_enabled_listener_id": true,
            "otlp_config": { "receiver": { "protocols": { "http": { "tls": { "min_version": "1.3" } } } } },
        }));

        let (result, events) = super::log_capture::capture(|| {
            system.check_compatibility(&pipelines(&[Pipeline::DogStatsD, Pipeline::Otlp]))
        });
        result.expect_err("the high-severity key stops ADP");

        let mut findings: Vec<_> = events
            .iter()
            .filter(|event| event.fields.contains_key("key"))
            .map(|event| (event.level, event.target.as_str(), event.fields["key"].as_str()))
            .collect();
        findings.sort();
        assert_eq!(
            findings,
            vec![
                (
                    tracing::Level::ERROR,
                    "agent_data_plane_config_system::compatibility",
                    "otlp_config.receiver.protocols.http.tls.min_version"
                ),
                (
                    tracing::Level::WARN,
                    "agent_data_plane_config_system::compatibility",
                    "dogstatsd_telemetry_enabled_listener_id"
                ),
                (
                    tracing::Level::WARN,
                    "agent_data_plane_config_system::compatibility",
                    "min_tls_version"
                ),
            ]
        );
    }
}

/// Captures the tracing events that a closure emits, with each event's target, level, and fields.
#[cfg(test)]
pub(crate) mod log_capture {
    use std::collections::HashMap;
    use std::fmt;
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing::{Event, Level, Subscriber};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

    /// One captured event. Each field value is its `Display` form, or its `Debug` form when the field
    /// has no `Display` form.
    pub(crate) struct CapturedEvent {
        pub(crate) target: String,
        pub(crate) level: Level,
        pub(crate) fields: HashMap<String, String>,
    }

    #[derive(Clone, Default)]
    struct CaptureLayer(Arc<Mutex<Vec<CapturedEvent>>>);

    impl<S: Subscriber> Layer<S> for CaptureLayer {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let mut fields = FieldValues::default();
            event.record(&mut fields);
            self.0.lock().unwrap().push(CapturedEvent {
                target: event.metadata().target().to_string(),
                level: *event.metadata().level(),
                fields: fields.0,
            });
        }
    }

    #[derive(Default)]
    struct FieldValues(HashMap<String, String>);

    impl Visit for FieldValues {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_string(), value.to_string());
        }

        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.0.insert(field.name().to_string(), format!("{value:?}"));
        }
    }

    /// Runs `f` with a subscriber that captures every event, and returns `f`'s result and the events.
    pub(crate) fn capture<T>(f: impl FnOnce() -> T) -> (T, Vec<CapturedEvent>) {
        let layer = CaptureLayer::default();
        let subscriber = tracing_subscriber::registry().with(layer.clone());
        let result = tracing::subscriber::with_default(subscriber, f);
        let events = std::mem::take(&mut *layer.0.lock().unwrap());
        (result, events)
    }
}
