//! The deprecated `apm_config.api_key`: which key it gives traces, and what ADP logs about it.
//!
//! The trace-agent still reads `apm_config.api_key`. When the key is set, the trace-agent sends traces and APM stats
//! with it instead of `api_key`. ADP applies the same override, with these differences:
//!
//! - ADP ignores a blank value and an unresolved secret handle, and warns. The trace-agent stops on a blank value, and
//!   ADP does not stop the whole process for a setting that only traces use.
//! - ADP applies a change at runtime at once. The trace-agent ignores it until it restarts. Every such change logs a
//!   warning, because the change decides which organization receives the traces.
//!
//! No message and no `Debug` form here shows a key.

use agent_data_plane_config::shared::RedactedApiKey;
use tracing::warn;

use crate::saluki_only::deserialize_optional_api_key;
use crate::source::SourceTree;

/// The setting this module reads.
const SETTING: &str = "apm_config.api_key";

/// What `apm_config.api_key` holds, after ADP decides whether it can use the value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TracesApiKeyOverride {
    /// The setting is absent or null.
    Unset,

    /// The setting is an empty or whitespace-only string. ADP ignores it.
    Blank,

    /// The setting is an `ENC[...]` secret handle that nothing resolved. ADP ignores it.
    SecretHandle,

    /// The setting holds a usable key.
    Set(RedactedApiKey),
}

impl TracesApiKeyOverride {
    /// Classifies the configured value of `apm_config.api_key`.
    pub(crate) fn read(configured: Option<&RedactedApiKey>) -> Self {
        match configured {
            None => Self::Unset,
            Some(api_key) if api_key.is_blank() => Self::Blank,
            Some(api_key) if api_key.is_secret_handle() => Self::SecretHandle,
            Some(api_key) => Self::Set(api_key.clone()),
        }
    }

    /// Classifies the value that the merged `sources` hold for `apm_config.api_key`.
    ///
    /// A value of the wrong type reads as unset. Deserialization has already rejected such a value by the time this
    /// reads accepted sources.
    pub(crate) fn read_from(sources: &SourceTree) -> Self {
        let configured = sources
            .value(SETTING)
            .and_then(|value| deserialize_optional_api_key(value.clone()).ok().flatten());
        Self::read(configured.as_ref())
    }

    /// Returns the key that replaces `api_key` for traces, if the setting holds a usable one.
    pub(crate) fn into_effective(self) -> Option<RedactedApiKey> {
        match self {
            Self::Set(api_key) => Some(api_key),
            Self::Unset | Self::Blank | Self::SecretHandle => None,
        }
    }

    fn effective(&self) -> Option<&str> {
        match self {
            Self::Set(api_key) => Some(api_key.as_str().trim()),
            Self::Unset | Self::Blank | Self::SecretHandle => None,
        }
    }

    /// Warns about what the setting holds when ADP starts.
    pub(crate) fn log_startup(&self) {
        match self {
            Self::Unset => {}
            Self::Set(_) => warn!(
                "`apm_config.api_key` is deprecated. Use `api_key` instead. While `apm_config.api_key` is set, ADP \
                 sends traces and APM stats with it, and a change to `api_key` doesn't reach them."
            ),
            Self::Blank | Self::SecretHandle => self.log_ignored(),
        }
    }

    /// Warns about each way that the setting changed since `previous`, and about a value that ADP ignores.
    ///
    /// Call it for each accepted configuration update. It logs nothing when the setting is the same.
    pub(crate) fn log_change(previous: &Self, current: &Self) {
        if previous != current {
            current.log_ignored();
        }

        match (previous.effective(), current.effective()) {
            (None, Some(_)) => warn!(
                "`apm_config.api_key` is now set. ADP now sends traces and APM stats with it instead of `api_key`, \
                 and applies the change at once. The trace-agent ignores this change until it restarts."
            ),
            (Some(previous), Some(current)) if previous != current => warn!(
                "`apm_config.api_key` changed. ADP now sends traces and APM stats with the new key, and applies the \
                 change at once. The trace-agent ignores this change until it restarts."
            ),
            (Some(_), None) => warn!(
                "`apm_config.api_key` is no longer set. ADP now sends traces and APM stats with `api_key`, and \
                 applies the change at once. The trace-agent keeps the old key until `api_key` changes."
            ),
            _ => {}
        }
    }

    fn log_ignored(&self) {
        match self {
            Self::Blank => warn!(
                "`apm_config.api_key` is blank, so ADP ignores it. Traces and APM stats use `api_key`. Set \
                 `apm_config.api_key` to a key, or remove it."
            ),
            Self::SecretHandle => warn!(
                "`apm_config.api_key` holds an unresolved secret handle, so ADP ignores it. Traces and APM stats use \
                 `api_key`. ADP doesn't resolve secrets itself."
            ),
            Self::Unset | Self::Set(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tracing::Level;

    use super::*;
    use crate::log_capture::{capture, CapturedEvent};

    fn key(api_key: &str) -> TracesApiKeyOverride {
        TracesApiKeyOverride::Set(RedactedApiKey::new(api_key.to_string()))
    }

    fn read(configured: &str) -> TracesApiKeyOverride {
        TracesApiKeyOverride::read(Some(&RedactedApiKey::new(configured.to_string())))
    }

    fn logs_at_change(previous: &TracesApiKeyOverride, current: &TracesApiKeyOverride) -> Vec<CapturedEvent> {
        capture(|| TracesApiKeyOverride::log_change(previous, current)).1
    }

    #[test]
    fn the_setting_classifies_into_unset_blank_secret_handle_and_set() {
        assert_eq!(TracesApiKeyOverride::Unset, TracesApiKeyOverride::read(None));
        for blank in ["", "  ", "\t\n"] {
            assert_eq!(TracesApiKeyOverride::Blank, read(blank), "{blank:?}");
        }
        for handle in ["ENC[apm_key]", " ENC[apm_key] "] {
            assert_eq!(TracesApiKeyOverride::SecretHandle, read(handle), "{handle:?}");
        }
        // A value that only resembles a handle is a key.
        for plain in ["apm-key", "ENC[apm_key", "xENC[apm_key]"] {
            assert_eq!(key(plain), read(plain), "{plain:?}");
        }
    }

    #[test]
    fn only_a_usable_key_is_effective() {
        assert_eq!(
            Some(RedactedApiKey::new("apm-key".to_string())),
            key("apm-key").into_effective()
        );
        for ignored in [
            TracesApiKeyOverride::Unset,
            TracesApiKeyOverride::Blank,
            TracesApiKeyOverride::SecretHandle,
        ] {
            assert_eq!(None, ignored.into_effective());
        }
    }

    #[test]
    fn the_sources_value_reads_as_a_string_or_a_number_and_a_null_is_unset() {
        for (value, expected) in [
            (json!("apm-key"), key("apm-key")),
            (json!(123456), key("123456")),
            (json!(-7), key("-7")),
            (json!(1.5), key("1.5")),
            (json!(null), TracesApiKeyOverride::Unset),
            (json!(" "), TracesApiKeyOverride::Blank),
            (json!("ENC[apm_key]"), TracesApiKeyOverride::SecretHandle),
            // The deserializer rejects these before anything reads them, so they read as unset here.
            (json!(true), TracesApiKeyOverride::Unset),
            (json!(["apm-key"]), TracesApiKeyOverride::Unset),
        ] {
            let sources = SourceTree::all_explicit(json!({ "apm_config": { "api_key": value.clone() } }));

            assert_eq!(expected, TracesApiKeyOverride::read_from(&sources), "{value}");
        }
        assert_eq!(
            TracesApiKeyOverride::Unset,
            TracesApiKeyOverride::read_from(&SourceTree::all_explicit(json!({})))
        );
    }

    #[test]
    fn startup_warns_when_the_setting_is_set_blank_or_a_secret_handle_and_not_when_unset() {
        for (state, expected) in [
            (key("apm-key"), Some("`apm_config.api_key` is deprecated")),
            (TracesApiKeyOverride::Blank, Some("`apm_config.api_key` is blank")),
            (
                TracesApiKeyOverride::SecretHandle,
                Some("`apm_config.api_key` holds an unresolved secret handle"),
            ),
            (TracesApiKeyOverride::Unset, None),
        ] {
            let (_, events) = capture(|| state.log_startup());

            match expected {
                Some(expected) => {
                    assert_eq!(1, events.len(), "{state:?}");
                    assert_eq!(Level::WARN, events[0].level);
                    assert!(events[0].message().starts_with(expected), "{}", events[0].message());
                }
                None => assert!(events.is_empty(), "{state:?}"),
            }
        }
    }

    #[test]
    fn a_change_warns_once_for_each_transition_of_the_effective_key() {
        for (previous, current, expected) in [
            (
                TracesApiKeyOverride::Unset,
                key("apm-key"),
                "`apm_config.api_key` is now set",
            ),
            (key("apm-key"), key("other-key"), "`apm_config.api_key` changed"),
            (
                key("apm-key"),
                TracesApiKeyOverride::Unset,
                "`apm_config.api_key` is no longer set",
            ),
            // An ignored value leaves the setting unset, so a usable key after it is a new key.
            (
                TracesApiKeyOverride::Blank,
                key("apm-key"),
                "`apm_config.api_key` is now set",
            ),
            (
                key("apm-key"),
                TracesApiKeyOverride::SecretHandle,
                "`apm_config.api_key` is no longer set",
            ),
        ] {
            let events = logs_at_change(&previous, &current);

            let messages: Vec<_> = events.iter().map(CapturedEvent::message).collect();
            assert!(events.iter().all(|event| event.level == Level::WARN), "{messages:?}");
            assert!(
                messages.iter().any(|message| message.starts_with(expected)),
                "{previous:?} to {current:?}: {messages:?}"
            );
            // Each message states that ADP applies the change at once, unlike the trace-agent.
            assert!(
                messages.iter().any(|message| message.contains("at once")),
                "{messages:?}"
            );
        }
    }

    #[test]
    fn a_change_to_an_ignored_value_warns_about_the_value_once() {
        let events = logs_at_change(&TracesApiKeyOverride::Unset, &TracesApiKeyOverride::Blank);
        assert_eq!(1, events.len());
        assert!(events[0].message().starts_with("`apm_config.api_key` is blank"));

        let events = logs_at_change(&key("apm-key"), &TracesApiKeyOverride::SecretHandle);
        let messages: Vec<_> = events.iter().map(CapturedEvent::message).collect();
        assert_eq!(2, events.len(), "{messages:?}");
        assert!(messages[0].starts_with("`apm_config.api_key` holds an unresolved secret handle"));
        assert!(messages[1].starts_with("`apm_config.api_key` is no longer set"));

        // Ignoring one value for another is no transition of the effective key.
        let events = logs_at_change(&TracesApiKeyOverride::Blank, &TracesApiKeyOverride::SecretHandle);
        assert_eq!(1, events.len());
    }

    #[test]
    fn an_unchanged_setting_logs_nothing() {
        for state in [
            TracesApiKeyOverride::Unset,
            TracesApiKeyOverride::Blank,
            TracesApiKeyOverride::SecretHandle,
            key("apm-key"),
        ] {
            assert!(logs_at_change(&state, &state).is_empty(), "{state:?}");
        }
        // Whitespace around a key is not a change: the forwarder trims it.
        assert!(logs_at_change(&key("apm-key"), &key(" apm-key\n")).is_empty());
    }

    #[test]
    fn no_message_and_no_debug_form_shows_a_key() {
        let secret = "apm-secret-key-1234";
        let rotated = "apm-rotated-key-5678";
        let states = [
            TracesApiKeyOverride::Unset,
            key(secret),
            key(rotated),
            TracesApiKeyOverride::Blank,
            TracesApiKeyOverride::SecretHandle,
        ];

        let mut rendered = Vec::new();
        for previous in &states {
            for current in &states {
                rendered.extend(logs_at_change(previous, current).iter().map(CapturedEvent::rendered));
            }
            let (_, events) = capture(|| previous.log_startup());
            rendered.extend(events.iter().map(CapturedEvent::rendered));
            // A future message that formats the state still shows no key, because the key is redacted.
            rendered.push(format!("{previous:?}"));
            rendered.push(format!("{previous:#?}"));
        }

        assert!(rendered.len() > states.len());
        for text in &rendered {
            for fragment in [secret, rotated, "1234", "5678", "secret-key", "rotated-key"] {
                assert!(!text.contains(fragment), "{text}");
            }
        }
    }
}
