//! The deprecated `apm_config.api_key`, which replaces `api_key` for traces and APM stats.
//!
//! ADP reads it once at startup from the local sources and ignores a change after that, as the trace-agent does: see
//! [`loadDeprecatedValues`](https://github.com/DataDog/datadog-agent/blob/f5d9c9d8366523235e0bbdae240078afba9b4e5b/comp/trace/config/impl/setup.go#L820-L823)
//! and [the skipped refresh](https://github.com/DataDog/datadog-agent/blob/f5d9c9d8366523235e0bbdae240078afba9b4e5b/comp/trace/config/impl/config.go#L108-L113).

use agent_data_plane_config::shared::RedactedApiKey;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use tracing::warn;

use crate::source::SourceTree;

/// The setting this module reads.
pub(crate) const SETTING: &str = "apm_config.api_key";

/// Deserializes the optional string setting. Another type is an error that never shows the value, which can be a key.
pub(crate) fn deserialize_optional_api_key<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<RedactedApiKey>, D::Error> {
    Option::<String>::deserialize(deserializer)
        .map(|api_key| api_key.map(RedactedApiKey::new))
        .map_err(|_| D::Error::custom("`apm_config.api_key` must be a string"))
}

/// What `apm_config.api_key` holds, and whether ADP can use it.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum TracesApiKey {
    Unset,
    Blank,
    /// An `ENC[...]` secret handle that nothing resolved, because ADP doesn't resolve secrets itself.
    SecretHandle,
    /// A usable key, trimmed.
    Usable(RedactedApiKey),
}

impl TracesApiKey {
    pub(crate) fn classify(configured: Option<&RedactedApiKey>) -> Self {
        match configured.map(|api_key| api_key.as_str().trim()) {
            None => Self::Unset,
            Some("") => Self::Blank,
            Some(api_key) if api_key.starts_with("ENC[") && api_key.ends_with(']') => Self::SecretHandle,
            Some(api_key) => Self::Usable(RedactedApiKey::new(api_key.to_string())),
        }
    }

    /// Returns the key that replaces `api_key` for traces, if the setting holds a usable one.
    pub(crate) fn into_override(self) -> Option<RedactedApiKey> {
        match self {
            Self::Usable(api_key) => Some(api_key),
            Self::Unset | Self::Blank | Self::SecretHandle => None,
        }
    }

    /// The warning to log at startup, if any. It never shows the key.
    fn warning(&self) -> Option<&'static str> {
        match self {
            Self::Unset => None,
            Self::Blank => Some("`apm_config.api_key` is blank, so ADP ignores it and uses `api_key` for traces."),
            Self::SecretHandle => Some(
                "`apm_config.api_key` holds an unresolved secret handle, so ADP ignores it and uses `api_key` for \
                 traces.",
            ),
            Self::Usable(_) => Some(
                "`apm_config.api_key` is deprecated. Use `api_key` instead. ADP sends traces and APM stats with it, \
                 and ignores a change after startup.",
            ),
        }
    }
}

/// Warns once about what the local sources `base` hold for `apm_config.api_key`.
pub(crate) fn warn_at_startup(base: &SourceTree) {
    let configured = base
        .value(SETTING)
        .and_then(|value| deserialize_optional_api_key(value.clone()).ok().flatten());
    if let Some(warning) = TracesApiKey::classify(configured.as_ref()).warning() {
        warn!("{warning}");
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;
    use crate::saluki_only::ApmConfig;

    fn apm_config(api_key: Value) -> Result<ApmConfig, serde_json::Error> {
        serde_json::from_value(json!({ "api_key": api_key }))
    }

    #[test]
    fn only_a_usable_key_is_an_override_and_it_is_trimmed() {
        for (configured, expected) in [
            (json!(null), None),
            (json!(""), None),
            (json!(" \t\n"), None),
            (json!("ENC[apm_key]"), None),
            (json!(" ENC[apm_key] "), None),
            (json!("apm-key"), Some("apm-key")),
            (json!("  apm-key\n"), Some("apm-key")),
            // Only a whole `ENC[...]` is a handle.
            (json!("ENC[apm_key"), Some("ENC[apm_key")),
        ] {
            let config = apm_config(configured.clone()).unwrap();

            let api_key = TracesApiKey::classify(config.api_key.as_ref()).into_override();

            let expected = expected.map(|api_key| RedactedApiKey::new(api_key.to_string()));
            assert_eq!(expected, api_key, "{configured}");
        }
    }

    #[test]
    fn a_value_that_is_not_a_string_is_an_error_that_does_not_show_it() {
        for value in [json!(123456789), json!(true), json!(["apm-secret-key"])] {
            let error = apm_config(value).unwrap_err();

            assert_eq!("`apm_config.api_key` must be a string", error.to_string());
        }
    }

    #[test]
    fn no_debug_form_and_no_startup_warning_shows_the_key() {
        let config = apm_config(json!("apm-secret-key")).unwrap();
        let usable = TracesApiKey::classify(config.api_key.as_ref());
        let others = [TracesApiKey::Unset, TracesApiKey::Blank, TracesApiKey::SecretHandle];

        let mut texts = vec![
            format!("{config:?}"),
            format!("{usable:?}"),
            usable.warning().unwrap().to_string(),
        ];
        texts.extend(others.iter().filter_map(|state| state.warning()).map(str::to_string));

        assert_eq!(5, texts.len());
        for text in texts {
            assert!(!text.contains("apm-secret"), "{text}");
        }
    }
}
