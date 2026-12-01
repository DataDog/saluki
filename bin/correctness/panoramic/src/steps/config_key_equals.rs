//! `config_key_equals`: keys of a participant's configuration hold values.
//!
//! The step checks one key, with `key` and `value`, or many keys, with `keys`: a map from each key to its value. A key
//! is a path into the configuration, with its parts joined by `.`. Each attempt reads the configuration once, whatever
//! the number of keys, and the step passes when one answer holds every value.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use tokio::time::{sleep_until, timeout_at, Instant};

use super::{stopped, EXEC_SLACK, POLL};
use crate::core::case::Timeout;
use crate::core::handle::HandleError;
use crate::core::record::StepStatus;
use crate::core::step::{Need, Step, StepContext, StepFactory, StepFields, StepReport};

/// The operation that answers with the participant's configuration.
const CONFIG_DUMP: &str = "config_dump";

pub(super) struct ConfigKeyEqualsFactory;

impl StepFactory for ConfigKeyEqualsFactory {
    fn name(&self) -> &'static str {
        "config_key_equals"
    }

    fn build(&self, fields: &StepFields) -> Result<Box<dyn Step>, String> {
        Ok(Box::new(ConfigKeyEquals::new(fields.decode()?)?))
    }
}

/// Which view of the configuration to read.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum View {
    /// The configuration as read from its sources.
    Source,
    /// The configuration the software runs with, after it has changed.
    Runtime,
}

impl View {
    fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Runtime => "runtime",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    on: String,
    #[serde(default)]
    key: Option<String>,
    #[serde(default, deserialize_with = "present")]
    value: Option<Value>,
    #[serde(default)]
    keys: Option<BTreeMap<String, Value>>,
    view: View,
    timeout: Timeout,
}

/// Decodes a field that the case writes, so that `value: null` expects `null` and is not a missing field.
fn present<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// What `key`, with its parts joined by `.`, holds in `config`, or `None` if `config` does not have it.
fn lookup<'a>(config: &'a Value, key: &str) -> Option<&'a Value> {
    key.split('.').try_fold(config, |node, part| node.get(part))
}

/// What the last attempt that ended showed.
enum Last {
    /// The configuration that the participant answered with.
    Answer(Value),
    /// The software error of the attempt.
    Error(String),
}

/// Passes once every key of `keys` equals its value in one answer of `view` within `timeout`.
#[derive(Debug)]
struct ConfigKeyEquals {
    on: String,
    /// Each key and its value, sorted by key.
    keys: Vec<(String, Value)>,
    view: View,
    timeout: Timeout,
}

impl ConfigKeyEquals {
    /// Checks that the fields give one key and its value, or a map of keys.
    ///
    /// # Errors
    ///
    /// Returns an error if the fields give both forms or neither, give `key` or `value` without the other, or give a
    /// `keys` map that is empty.
    fn new(fields: Fields) -> Result<Self, String> {
        let Fields {
            on,
            key,
            value,
            keys,
            view,
            timeout,
        } = fields;
        let keys = match (key, value, keys) {
            (Some(key), Some(value), None) => vec![(key, value)],
            (None, None, Some(keys)) if keys.is_empty() => return Err("'keys' must name at least one key".to_string()),
            (None, None, Some(keys)) => keys.into_iter().collect(),
            (None, None, None) => {
                return Err("'key' and 'value' are required for one key, and 'keys' for many keys".to_string())
            }
            (_, _, Some(_)) => return Err("'keys' is not an option with 'key' or 'value'".to_string()),
            (Some(_), None, None) => return Err("'value' is required with 'key'".to_string()),
            (None, Some(_), None) => return Err("'key' is required with 'value'".to_string()),
        };
        Ok(Self {
            on,
            keys,
            view,
            timeout,
        })
    }

    /// The message of a pass.
    fn passed(&self) -> String {
        let view = self.view.as_str();
        match self.keys.as_slice() {
            [(key, value)] => format!(
                "Config key '{}' of '{}' ({} view) equals {}.",
                key, self.on, view, value
            ),
            keys => {
                let mut message = format!(
                    "{} config keys of '{}' ({} view) equal their values in one answer:",
                    keys.len(),
                    self.on,
                    view
                );
                for (key, value) in keys {
                    message.push_str(&format!("\n'{}' equals {}", key, value));
                }
                message
            }
        }
    }

    /// The message of a failure, which names each key that `last` does not show with its value.
    fn failed(&self, last: Option<&Last>) -> String {
        let view = self.view.as_str();
        let unequal: Vec<(&str, &Value, String)> = self
            .keys
            .iter()
            .filter_map(|(key, value)| {
                let held = match last {
                    None => "<no answer>".to_string(),
                    Some(Last::Error(message)) => message.clone(),
                    Some(Last::Answer(config)) => match lookup(config, key) {
                        Some(held) if held == value => return None,
                        Some(held) => held.to_string(),
                        None => "<missing>".to_string(),
                    },
                };
                Some((key.as_str(), value, held))
            })
            .collect();
        if let ([_], [(key, value, held)]) = (self.keys.as_slice(), unequal.as_slice()) {
            return format!(
                "Config key '{}' of '{}' ({} view) did not equal {} within {}: last {}",
                key, self.on, view, value, self.timeout.text, held
            );
        }
        let mut message = format!(
            "{} of {} config keys of '{}' ({} view) did not equal their values within {}:",
            unequal.len(),
            self.keys.len(),
            self.on,
            view,
            self.timeout.text
        );
        for (key, value, held) in unequal {
            message.push_str(&format!("\n'{}' did not equal {}: last {}", key, value, held));
        }
        message
    }
}

#[async_trait]
impl Step for ConfigKeyEquals {
    fn name(&self) -> &'static str {
        "config_key_equals"
    }

    fn needs(&self) -> Vec<Need> {
        vec![Need::Operation(self.on.clone(), CONFIG_DUMP.to_string())]
    }

    fn budget(&self) -> Duration {
        self.timeout.duration
    }

    async fn run(&self, cx: &StepContext<'_>) -> StepReport {
        let looked = async {
            let handle = cx.handle(&self.on)?;
            let mut last = None;
            let last = loop {
                if Instant::now() >= cx.deadline {
                    break last;
                }
                let started = Instant::now();
                // The dump may take the step's remaining time, so a slow dump during startup still answers. It gets
                // room past that time, so that the timeout here ends it and a dump that outlives the step is reported
                // by the step and not as a problem of the mechanism.
                let limit = cx.deadline.saturating_duration_since(started) + EXEC_SLACK;
                let dump = handle.op(CONFIG_DUMP, json!({ "view": self.view.as_str() }), limit);
                // An attempt that is cut short leaves `last` as it was.
                if let Ok(dumped) = timeout_at(cx.deadline, dump).await {
                    match dumped {
                        Ok(config) => {
                            if self.keys.iter().all(|(key, value)| lookup(&config, key) == Some(value)) {
                                return Ok(StepReport {
                                    status: StepStatus::Passed,
                                    message: self.passed(),
                                });
                            }
                            last = Some(Last::Answer(config));
                        }
                        Err(HandleError::Software(message)) => last = Some(Last::Error(message)),
                        Err(e) => return Err(e),
                    }
                }
                sleep_until((started + POLL).min(cx.deadline)).await;
            };
            Ok::<_, HandleError>(StepReport {
                status: StepStatus::Failed,
                message: self.failed(last.as_ref()),
            })
        };
        looked.await.unwrap_or_else(stopped)
    }
}

#[cfg(test)]
mod tests {
    use super::super::scripted::{observation, run, Scripted, CONFIG_FILE};
    use super::*;
    use crate::core::case;
    use crate::core::registry::Registry;

    /// `app`, whose `config_dump` answers with `config`.
    fn configured(config: &str) -> Scripted {
        Scripted {
            files: [(CONFIG_FILE, Ok(config.as_bytes().to_vec()))].into(),
            ..Scripted::default()
        }
    }

    async fn checked(fields: &str, app: &Scripted) -> StepReport {
        run(&ConfigKeyEqualsFactory, fields, app, &observation()).await
    }

    #[test]
    fn fields_give_one_key_with_its_value_or_a_map_of_keys() {
        let built =
            |fields: &str| ConfigKeyEqualsFactory.build(&StepFields::of(serde_saphyr::from_str(fields).unwrap()));
        let rejected = [
            (
                "{on: app, key: a, value: 1, keys: {b: 2}, view: runtime, timeout: 1s}",
                "'keys' is not an option with 'key' or 'value'",
            ),
            (
                "{on: app, value: 1, keys: {b: 2}, view: runtime, timeout: 1s}",
                "'keys' is not an option with 'key' or 'value'",
            ),
            (
                "{on: app, keys: {}, view: runtime, timeout: 1s}",
                "'keys' must name at least one key",
            ),
            (
                "{on: app, view: runtime, timeout: 1s}",
                "'key' and 'value' are required for one key, and 'keys' for many keys",
            ),
            (
                "{on: app, key: a, view: runtime, timeout: 1s}",
                "'value' is required with 'key'",
            ),
            (
                "{on: app, value: 1, view: runtime, timeout: 1s}",
                "'key' is required with 'value'",
            ),
            (
                "{on: app, key: a, values: 1, view: runtime, timeout: 1s}",
                "unknown field `values`",
            ),
        ];
        for (fields, error) in rejected {
            let rejected = built(fields).unwrap_err();
            assert!(rejected.contains(error), "'{}' is not in: {}", error, rejected);
        }
        assert!(built("{on: app, key: a, value: 1, view: runtime, timeout: 1s}").is_ok());
        assert!(built("{on: app, keys: {a: 1, b.c: [x]}, view: source, timeout: 1s}").is_ok());
    }

    #[test]
    fn a_case_that_names_a_key_twice_does_not_load() {
        let suite = tempfile::tempdir().unwrap();
        let dir = suite.path().join("twice");
        std::fs::create_dir(&dir).unwrap();
        let config = r#"
timeout: 1m
subject_os: [linux]
participants:
  app:
    subject: true
    image: alpine:3.20
procedure:
  - step: config_key_equals
    on: app
    view: runtime
    keys:
      a: 1
      a: 2
    timeout: 1s
"#;
        std::fs::write(dir.join(case::CASE_FILE), config).unwrap();
        let errors = case::load(&dir, &Registry::default()).err().unwrap();
        let messages: Vec<String> = errors.iter().map(ToString::to_string).collect();
        assert!(
            messages
                .iter()
                .any(|message| message.contains("duplicate mapping key: a")),
            "{:?}",
            messages
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_key_that_differs_fails_with_the_last_value() {
        let fields = "{on: app, key: a.b, value: true, view: runtime, timeout: 1s}";
        let report = checked(fields, &configured(r#"{"a": {"b": false}}"#)).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert_eq!(
            report.message,
            "Config key 'a.b' of 'app' (runtime view) did not equal true within 1s: last false"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_null_value_expects_null_and_not_a_missing_key() {
        let fields = "{on: app, key: a, value: null, view: runtime, timeout: 1s}";
        let report = checked(fields, &configured(r#"{"a": null}"#)).await;
        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);
        assert_eq!(report.message, "Config key 'a' of 'app' (runtime view) equals null.");

        let report = checked(fields, &configured("{}")).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(report.message.ends_with("last <missing>"), "{}", report.message);
    }

    #[tokio::test(start_paused = true)]
    async fn keys_that_all_hold_their_values_pass_and_list_each_key() {
        let fields = "{on: app, keys: {a.b: true, count: 7, text: x, list: [1, {m: 2}]}, view: source, timeout: 1s}";
        let config = r#"{"a": {"b": true, "c": 0}, "count": 7, "text": "x", "list": [1, {"m": 2}], "other": 1}"#;
        let report = checked(fields, &configured(config)).await;
        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);
        assert_eq!(
            report.message,
            "4 config keys of 'app' (source view) equal their values in one answer:\n'a.b' equals true\n'count' equals \
             7\n'list' equals [1,{\"m\":2}]\n'text' equals \"x\""
        );
    }

    #[tokio::test(start_paused = true)]
    async fn keys_match_as_one_key_does() {
        // A key matches a whole value with its type: an integer does not equal a float or a string, and a key that
        // names a part of a value does not match it.
        let config = r#"{"count": 7, "rate": 7.5, "text": "7", "map": {"k": 1}, "other": true}"#;
        let matches = [
            ("count", "7", true),
            ("count", "7.0", false),
            ("count", "'7'", false),
            ("rate", "7.5", true),
            ("text", "'7'", true),
            ("text", "7", false),
            ("map", "{k: 1}", true),
            ("map.k", "1", true),
            ("map", "1", false),
            ("map.k.x", "1", false),
        ];
        for (key, value, passes) in matches {
            let single = format!(
                "{{on: app, key: {}, value: {}, view: runtime, timeout: 1s}}",
                key, value
            );
            let many = format!(
                "{{on: app, keys: {{{}: {}, other: true}}, view: runtime, timeout: 1s}}",
                key, value
            );
            for fields in [single, many] {
                let report = checked(&fields, &configured(config)).await;
                let expected = if passes { StepStatus::Passed } else { StepStatus::Failed };
                assert_eq!(report.status, expected, "{}: {}", fields, report.message);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn keys_that_differ_fail_with_each_key_and_its_last_value() {
        let fields = "{on: app, keys: {a.b: true, count: 7, text: x, gone: 1}, view: runtime, timeout: 1s}";
        let report = checked(fields, &configured(r#"{"a": {"b": false}, "count": 7, "text": "y"}"#)).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert_eq!(
            report.message,
            "3 of 4 config keys of 'app' (runtime view) did not equal their values within 1s:\n'a.b' did not equal \
             true: last false\n'gone' did not equal 1: last <missing>\n'text' did not equal \"x\": last \"y\""
        );
    }

    #[tokio::test(start_paused = true)]
    async fn keys_fail_with_the_last_error_when_the_answer_is_not_a_configuration() {
        let fields = "{on: app, keys: {a: 1, b: 2}, view: runtime, timeout: 1s}";
        let report = checked(fields, &configured("not json")).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        let error = serde_json::from_str::<Value>("not json").unwrap_err();
        assert_eq!(
            report.message,
            format!(
                "2 of 2 config keys of 'app' (runtime view) did not equal their values within 1s:\n'a' did not equal 1: \
                 last {}\n'b' did not equal 2: last {}",
                error, error
            )
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_harness_error_errors_the_step() {
        let fields = "{on: app, keys: {a: 1, b: 2}, view: runtime, timeout: 1s}";
        let app = Scripted {
            files: [(CONFIG_FILE, Err(HandleError::Harness("no route".to_string())))].into(),
            ..Scripted::default()
        };
        let report = checked(fields, &app).await;
        assert_eq!(report.status, StepStatus::Errored, "{}", report.message);
        assert_eq!(report.message, "no route");
    }
}
