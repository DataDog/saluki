//! Logs domain. Carries the configuration of the logs pipeline that check and OTLP logs share.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::agent_decode::{field, field_key, list, map, string, string_list, unexpected, DecodeError, Decoder};
use crate::defaults::{
    DEFAULT_LOGS_BATCH_MAX_CONTENT_SIZE, DEFAULT_LOGS_BATCH_MAX_SIZE, DEFAULT_LOGS_BATCH_WAIT,
    DEFAULT_LOGS_GZIP_COMPRESSION_LEVEL, DEFAULT_LOGS_ZSTD_COMPRESSION_LEVEL,
};
use crate::shared::ForwarderHttpProtocol;
use crate::Error;

/// Resolved logs configuration.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Domain {
    /// Processing rules applied, in order, to every log: `logs_config.processing_rules`.
    ///
    /// Empty unless the logs agent is enabled, since the Agent only reads the rules then. The rules aren't
    /// validated: like the Agent, ADP validates them when it starts the logs pipeline. See
    /// [`Domain::validate_processing_rules`].
    pub processing_rules: ProcessingRules,

    /// Include and exclude filters on the tags of every log: `logs_config.tag_filters`, as configured.
    ///
    /// Null unless the logs agent is enabled, since the Agent only reads the filters then. Like the Agent, ADP decodes
    /// the value when it starts the logs pipeline. See [`Domain::validate_tag_filters`].
    pub tag_filters: Value,

    /// How ADP fills the payloads of the logs pipeline.
    pub batcher: Batcher,

    /// How ADP compresses the payloads of the logs pipeline.
    pub compression: Compression,

    /// How ADP sends logs payloads to the logs intake.
    pub sender: Sender,
}

/// How ADP fills the payloads of the logs pipeline, as the Agent's logs batch strategy does.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Batcher {
    /// Number of logs that one payload holds: `logs_config.batch_max_size`.
    ///
    /// A value of 0 or less reads as the default. Defaults to [`DEFAULT_LOGS_BATCH_MAX_SIZE`] (1000).
    pub max_size: usize,

    /// Size, in bytes, of the logs that one payload holds before compression: `logs_config.batch_max_content_size`.
    ///
    /// Like the Agent, ADP counts the encoded logs only, and drops a log that is larger than this on its own. A value of
    /// 0 or less reads as the default. Defaults to [`DEFAULT_LOGS_BATCH_MAX_CONTENT_SIZE`] (5,000,000 bytes).
    pub max_content_size: usize,

    /// Interval at which the logs pipeline sends the logs it holds: `logs_config.batch_wait`.
    ///
    /// A value outside 0.1 to 10 seconds reads as the default. Defaults to [`DEFAULT_LOGS_BATCH_WAIT`] (5 seconds).
    pub wait: Duration,
}

impl Default for Batcher {
    fn default() -> Self {
        Self {
            max_size: DEFAULT_LOGS_BATCH_MAX_SIZE,
            max_content_size: DEFAULT_LOGS_BATCH_MAX_CONTENT_SIZE,
            wait: DEFAULT_LOGS_BATCH_WAIT,
        }
    }
}

/// How ADP compresses the payloads of the logs pipeline.
///
/// Read [`Compression::effective`] for the compression that applies.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Compression {
    /// Whether ADP compresses logs payloads: `logs_config.use_compression`.
    ///
    /// Defaults to `true`.
    pub enabled: bool,

    /// Compression algorithm: `logs_config.compression_kind`.
    ///
    /// An unknown kind reads as [`CompressionKind::Zstd`]. When unset, defaults to [`CompressionKind::Gzip`] if
    /// `logs_config.additional_endpoints` has an entry, and to [`CompressionKind::Zstd`] otherwise.
    pub kind: CompressionKind,

    /// Gzip compression level, from 0 to 9: `logs_config.compression_level`.
    ///
    /// A level outside 0 to 9 is clamped to that range. Defaults to [`DEFAULT_LOGS_GZIP_COMPRESSION_LEVEL`] (6).
    pub gzip_level: i32,

    /// Zstd compression level: `logs_config.zstd_compression_level`.
    ///
    /// Defaults to [`DEFAULT_LOGS_ZSTD_COMPRESSION_LEVEL`] (1).
    pub zstd_level: i32,
}

impl Compression {
    /// Returns the compression that applies to logs payloads, with the level of its algorithm.
    pub fn effective(&self) -> EffectiveCompression {
        match (self.enabled, self.kind) {
            (false, _) => EffectiveCompression::None,
            (true, CompressionKind::Gzip) => EffectiveCompression::Gzip { level: self.gzip_level },
            (true, CompressionKind::Zstd) => EffectiveCompression::Zstd { level: self.zstd_level },
        }
    }
}

impl Default for Compression {
    fn default() -> Self {
        Self {
            enabled: true,
            kind: CompressionKind::default(),
            gzip_level: DEFAULT_LOGS_GZIP_COMPRESSION_LEVEL,
            zstd_level: DEFAULT_LOGS_ZSTD_COMPRESSION_LEVEL,
        }
    }
}

/// Compression algorithm of logs payloads (`logs_config.compression_kind`).
///
/// Each variant serializes to the spelling [`FromStr`] reads, so a serialized kind round-trips.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum CompressionKind {
    /// Zstd.
    #[default]
    #[serde(rename = "zstd")]
    Zstd,

    /// Gzip.
    #[serde(rename = "gzip")]
    Gzip,
}

impl FromStr for CompressionKind {
    type Err = Error;

    /// Parses a kind. The spelling is case-sensitive, as the Agent compares the exact spelling.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "zstd" => Ok(Self::Zstd),
            "gzip" => Ok(Self::Gzip),
            _ => Err(Error::new_without_source(format!(
                "unknown compression kind `{value}`; expected `zstd` or `gzip`"
            ))),
        }
    }
}

/// The compression that applies to logs payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffectiveCompression {
    /// No compression.
    None,

    /// Gzip at the given level.
    Gzip {
        /// Compression level.
        level: i32,
    },

    /// Zstd at the given level.
    Zstd {
        /// Compression level.
        level: i32,
    },
}

/// How ADP sends logs payloads to the logs intake.
///
/// The logs forwarder isn't the shared forwarder, so none of these follow `forwarder.*`. The translation fills every
/// field from the configuration, so the defaults below are the ones of the configuration schema, not of [`Default`].
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Sender {
    /// Number of logs requests in flight at the same time (`logs_config.batch_max_concurrent_send`).
    ///
    /// The configuration holds `0` to mean the default, and the translation replaces it, so this is always the
    /// number of requests. Defaults to
    /// [`DEFAULT_LOGS_MAX_CONCURRENT_SENDS`][crate::defaults::DEFAULT_LOGS_MAX_CONCURRENT_SENDS] (10).
    pub max_concurrent_sends: usize,

    /// Whether payloads go to Version 2 of the logs intake API (`logs_config.use_v2_api`).
    ///
    /// Version 2 is the `/api/v2/logs` path with the `DD-PROTOCOL` and `DD-EVP-ORIGIN` headers. Version 1 is the
    /// `/v1/input` path without those headers. Defaults to `true`.
    pub use_v2_api: bool,

    /// Time limit of each logs request (`logs_config.http_timeout`). [`Duration::ZERO`] means no limit.
    ///
    /// Defaults to 10 seconds.
    pub http_timeout: Duration,

    /// HTTP protocol of the connections to the logs intake (`logs_config.http_protocol`).
    ///
    /// Defaults to [`ForwarderHttpProtocol::Auto`].
    pub http_protocol: ForwarderHttpProtocol,

    /// Age at which a connection to the logs intake closes (`logs_config.connection_reset_interval`).
    ///
    /// [`Duration::ZERO`] keeps connections open. Defaults to [`Duration::ZERO`].
    pub connection_reset_interval: Duration,

    /// Backoff between the attempts of a logs request.
    pub backoff: SenderBackoff,
}

/// Backoff settings of logs requests: the settings of the Agent's `ExpBackoffPolicy`.
///
/// The translation fills every field from the configuration, so the defaults below are the ones of the configuration
/// schema, not of [`Default`].
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SenderBackoff {
    /// Base of the exponential backoff (`logs_config.sender_backoff_base`).
    ///
    /// Defaults to 1 second.
    pub base: Duration,

    /// Jitter divisor: a backoff is between the computed backoff divided by this value and the computed backoff
    /// (`logs_config.sender_backoff_factor`).
    ///
    /// The translation reads a value below 2 as the default. Defaults to 2.
    pub factor: f64,

    /// Longest backoff (`logs_config.sender_backoff_max`).
    ///
    /// Defaults to 120 seconds.
    pub max: Duration,

    /// Number of errors that a successful request removes from the error count
    /// (`logs_config.sender_recovery_interval`).
    ///
    /// Defaults to 2.
    pub recovery_interval: u32,

    /// Whether a successful request resets the error count (`logs_config.sender_recovery_reset`).
    ///
    /// Defaults to `false`.
    pub recovery_reset: bool,
}

impl Domain {
    /// Decodes and validates the processing rules as the Agent's `GlobalProcessingRules` does
    /// (`comp/logs/agent/config/config.go`), and returns them in order.
    ///
    /// A JSON string is decoded first. Then the rules are validated in order, as the Agent's `ValidateProcessingRules`
    /// does (`comp/logs/agent/config/processing_rules.go`), and the error is the Agent's message for the first problem
    /// found. The patterns aren't compiled here: the component that applies the rules compiles them.
    ///
    /// # Errors
    ///
    /// Returns an error if a JSON string isn't a JSON array of rules or has a field of the wrong type, a rule has no
    /// name, no type or an unknown type, no pattern where its type needs one, or a `remap_source` rule has no matching
    /// entries or an entry with an empty field.
    pub fn validate_processing_rules(&self) -> Result<Vec<ProcessingRule>, InvalidProcessingRules> {
        let decoded;
        let entries = match &self.processing_rules {
            ProcessingRules::Entries(entries) => entries,
            // Like the Agent, read an empty string as no rules.
            ProcessingRules::Json(json) if json.is_empty() => return Ok(Vec::new()),
            ProcessingRules::Json(json) => {
                let invalid = |error: &dyn fmt::Display| InvalidProcessingRules(format!("invalid JSON: {error}"));
                let rules = match serde_json::from_str::<Value>(json).map_err(|error| invalid(&error))? {
                    // Like `encoding/json`, read `null` as no rules.
                    Value::Null => Vec::new(),
                    Value::Array(rules) => rules,
                    other => return Err(invalid(&unexpected("rules", "a list", &other))),
                };
                decoded = rules
                    .iter()
                    .enumerate()
                    .map(|(index, rule)| {
                        ProcessingRuleEntry::decode(rule, Decoder::Json)
                            .map_err(|error| invalid(&format_args!("processing rule {index}: {error}")))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                &decoded
            }
        };
        entries.iter().map(ProcessingRuleEntry::validate).collect()
    }

    /// Decodes the tag filters as the Agent's `GlobalTagFilters` does (`comp/logs/agent/config/config.go`).
    ///
    /// The Agent decodes the value with `structure.UnmarshalKey`, with weakly typed input and an error for an unknown
    /// field. A string that holds a JSON object reads as that object. Another string is decoded with `encoding/json`,
    /// so that only `null` and the empty string are valid, and mean no filters. The patterns aren't checked here:
    /// the component that applies the filters compiles them.
    ///
    /// # Errors
    ///
    /// Returns an error if the value isn't a map or a string that holds one, has a field other than `include` and
    /// `exclude`, or has a pattern that doesn't convert to a string. Like the Agent, ADP then filters no tags.
    pub fn validate_tag_filters(&self) -> Result<TagFilterPatterns, InvalidTagFilters> {
        let decoded;
        let value = match &self.tag_filters {
            Value::String(json) if json.is_empty() => return Ok(TagFilterPatterns::default()),
            Value::String(json) => match serde_json::from_str::<Value>(json) {
                Ok(object @ Value::Object(_)) => {
                    decoded = object;
                    &decoded
                }
                Ok(Value::Null) => return Ok(TagFilterPatterns::default()),
                Ok(other) => {
                    let go_type = match other {
                        Value::Bool(_) => "bool",
                        Value::Number(_) => "number",
                        Value::String(_) => "string",
                        _ => "array",
                    };
                    return Err(InvalidTagFilters(format!(
                        "json: cannot unmarshal {go_type} into Go value of type config.TagFilters"
                    )));
                }
                Err(error) => return Err(InvalidTagFilters(format!("invalid JSON: {error}"))),
            },
            other => other,
        };

        let entry = match value {
            Value::Null => return Ok(TagFilterPatterns::default()),
            other => map("tag_filters", other)?,
        };
        // Like `mapstructure` with `ErrorUnused`, reject every key that sets no field. This includes a second spelling
        // of `include` or `exclude` in another case.
        let used = [field_key(entry, "include"), field_key(entry, "exclude")];
        let mut unknown = entry
            .keys()
            .map(String::as_str)
            .filter(|key| !used.contains(&Some(*key)))
            .collect::<Vec<_>>();
        if !unknown.is_empty() {
            unknown.sort_unstable();
            return Err(InvalidTagFilters(format!(
                "`tag_filters` has invalid keys: {}",
                unknown.join(", ")
            )));
        }
        Ok(TagFilterPatterns {
            include: string_list("include", field(entry, "include"))?,
            exclude: string_list("exclude", field(entry, "exclude"))?,
        })
    }
}

/// Decoded tag filter patterns, in their configured order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagFilterPatterns {
    /// Patterns of the tags to keep even when an exclude pattern matches them.
    pub include: Vec<String>,
    /// Patterns of the tags to remove.
    pub exclude: Vec<String>,
}

/// Reports why the tag filters are invalid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidTagFilters(String);

impl fmt::Display for InvalidTagFilters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidTagFilters {}

impl From<DecodeError> for InvalidTagFilters {
    fn from(error: DecodeError) -> Self {
        Self(error.to_string())
    }
}

/// Logs processing rules as configured.
///
/// Serializes as the configured value: a list of rules, or the JSON string.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ProcessingRules {
    /// Rules configured as a sequence.
    Entries(Vec<ProcessingRuleEntry>),

    /// Rules configured as a JSON-encoded string, such as `'[{"type": "exclude_at_match", ...}]'`.
    ///
    /// Like the Agent, ADP doesn't decode the string until it validates the rules.
    Json(String),
}

impl Default for ProcessingRules {
    fn default() -> Self {
        Self::Entries(Vec::new())
    }
}

/// A logs processing rule as configured, before validation.
///
/// Every field is empty when the configuration doesn't set it, or sets it to null.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ProcessingRuleEntry {
    /// Type of the rule, such as `exclude_at_match`.
    #[serde(rename = "type")]
    pub rule_type: String,
    /// Name of the rule.
    pub name: String,
    /// Regular expression of the rule.
    pub pattern: String,
    /// Replacement for each match of a `mask_sequences` rule.
    pub replace_placeholder: String,
    /// Attribute values that a `remap_source` rule matches.
    pub matching: Vec<SourceMatch>,
}

impl ProcessingRuleEntry {
    /// Decodes one rule of a sequence as the Agent's `structure.UnmarshalKey` does: with `mapstructure`, and weakly
    /// typed input.
    ///
    /// # Errors
    ///
    /// Returns an error if the rule isn't a map, or a field holds a value that doesn't convert: a list or a map where a
    /// string is expected, or a `matching` entry that isn't a map.
    pub fn from_sequence_value(value: &Value) -> Result<Self, InvalidProcessingRules> {
        Self::decode(value, Decoder::Mapstructure)
    }

    fn decode(value: &Value, decoder: Decoder) -> Result<Self, InvalidProcessingRules> {
        let entry = map("rule", value)?;
        Ok(Self {
            // The Agent's `Type`, `Name`, and `Pattern` fields have no tag, so the exact keys are capitalized.
            rule_type: string("type", field(entry, "Type"), decoder)?,
            name: string("name", field(entry, "Name"), decoder)?,
            pattern: string("pattern", field(entry, "Pattern"), decoder)?,
            replace_placeholder: string("replace_placeholder", field(entry, "replace_placeholder"), decoder)?,
            matching: list("matching", field(entry, "matching"), decoder)?
                .into_iter()
                .enumerate()
                .map(|(index, value)| SourceMatch::decode(&format!("matching[{index}]"), value, decoder))
                .collect::<Result<_, _>>()?,
        })
    }

    fn validate(&self) -> Result<ProcessingRule, InvalidProcessingRules> {
        let invalid = |message: String| Err(InvalidProcessingRules(message));
        let Self {
            rule_type,
            name,
            pattern,
            replace_placeholder,
            matching,
        } = self.clone();

        if name.is_empty() {
            return invalid("all processing rules must have a name".to_string());
        }
        if matches!(
            rule_type.as_str(),
            "exclude_at_match" | "include_at_match" | "mask_sequences" | "multi_line"
        ) && pattern.is_empty()
        {
            return invalid(format!("no pattern provided for processing rule: {name}"));
        }
        Ok(match rule_type.as_str() {
            "exclude_at_match" => ProcessingRule::ExcludeAtMatch { name, pattern },
            "include_at_match" => ProcessingRule::IncludeAtMatch { name, pattern },
            "mask_sequences" => ProcessingRule::MaskSequences {
                name,
                pattern,
                replace_placeholder,
            },
            "multi_line" => ProcessingRule::MultiLine { name, pattern },
            "exclude_truncated" => ProcessingRule::ExcludeTruncated { name },
            "remap_source" => {
                if matching.is_empty() {
                    return invalid(format!("no matching entries provided for processing rule: {name}"));
                }
                for (index, entry) in matching.iter().enumerate() {
                    for (field, value) in [
                        ("attribute", &entry.attribute),
                        ("value", &entry.value),
                        ("new_source", &entry.new_source),
                    ] {
                        if value.is_empty() {
                            return invalid(format!("match {index} has empty {field} in processing rule: {name}"));
                        }
                    }
                }
                ProcessingRule::RemapSource { name, matching }
            }
            "" => return invalid(format!("type must be set for processing rule `{name}`")),
            other => return invalid(format!("type {other} is not supported for processing rule `{name}`")),
        })
    }
}

/// A validated logs processing rule.
#[derive(Clone, Debug, PartialEq)]
pub enum ProcessingRule {
    /// Drops logs that match `pattern`.
    ExcludeAtMatch {
        /// Name of the rule.
        name: String,
        /// Regular expression matched against the content of each log.
        pattern: String,
    },

    /// Drops logs that don't match `pattern`.
    IncludeAtMatch {
        /// Name of the rule.
        name: String,
        /// Regular expression matched against the content of each log.
        pattern: String,
    },

    /// Replaces each match of `pattern` with `replace_placeholder`.
    MaskSequences {
        /// Name of the rule.
        name: String,
        /// Regular expression matched against the content of each log.
        pattern: String,
        /// Replacement for each match, where `$1` and `${name}` refer to capture groups.
        replace_placeholder: String,
    },

    /// Drops truncated logs.
    ExcludeTruncated {
        /// Name of the rule.
        name: String,
    },

    /// Changes the source of structured logs whose attribute has a given value.
    RemapSource {
        /// Name of the rule.
        name: String,
        /// Attribute values to match, and the source each one maps to.
        matching: Vec<SourceMatch>,
    },

    /// Aggregates multi-line logs.
    MultiLine {
        /// Name of the rule.
        name: String,
        /// Regular expression matching the start of a log.
        pattern: String,
    },
}

/// An attribute value that a `remap_source` rule maps to a new source.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SourceMatch {
    /// Path of the attribute.
    pub attribute: String,
    /// Value the attribute must have.
    pub value: String,
    /// Source given to a log that matches.
    pub new_source: String,
}

impl SourceMatch {
    fn decode(path: &str, value: &Value, decoder: Decoder) -> Result<Self, InvalidProcessingRules> {
        let entry = map(path, value)?;
        Ok(Self {
            attribute: string(&format!("{path}.attribute"), field(entry, "attribute"), decoder)?,
            value: string(&format!("{path}.value"), field(entry, "value"), decoder)?,
            new_source: string(&format!("{path}.new_source"), field(entry, "new_source"), decoder)?,
        })
    }
}

/// Reports why the logs processing rules are invalid, with the Agent's message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidProcessingRules(String);

impl fmt::Display for InvalidProcessingRules {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidProcessingRules {}

impl From<DecodeError> for InvalidProcessingRules {
    fn from(error: DecodeError) -> Self {
        Self(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(rule_type: &str, name: &str, pattern: &str) -> ProcessingRuleEntry {
        ProcessingRuleEntry {
            rule_type: rule_type.to_string(),
            name: name.to_string(),
            pattern: pattern.to_string(),
            ..Default::default()
        }
    }

    fn source_match(attribute: &str, value: &str, new_source: &str) -> SourceMatch {
        SourceMatch {
            attribute: attribute.to_string(),
            value: value.to_string(),
            new_source: new_source.to_string(),
        }
    }

    #[test]
    fn valid_rules_keep_their_order_and_fields() {
        let domain = Domain {
            processing_rules: ProcessingRules::Entries(vec![
                entry("exclude_at_match", "exclude", "^debug"),
                entry("include_at_match", "include", "keep"),
                ProcessingRuleEntry {
                    replace_placeholder: "${1}x".to_string(),
                    ..entry("mask_sequences", "mask", "(id=)[0-9]+")
                },
                entry("exclude_truncated", "truncated", ""),
                ProcessingRuleEntry {
                    matching: vec![source_match("vendor", "acme", "acme_logs")],
                    ..entry("remap_source", "remap", "")
                },
                entry("multi_line", "multi_line", "[0-9]{4}-"),
            ]),
            ..Default::default()
        };

        assert_eq!(
            domain.validate_processing_rules(),
            Ok(vec![
                ProcessingRule::ExcludeAtMatch {
                    name: "exclude".into(),
                    pattern: "^debug".into(),
                },
                ProcessingRule::IncludeAtMatch {
                    name: "include".into(),
                    pattern: "keep".into(),
                },
                ProcessingRule::MaskSequences {
                    name: "mask".into(),
                    pattern: "(id=)[0-9]+".into(),
                    replace_placeholder: "${1}x".into(),
                },
                ProcessingRule::ExcludeTruncated {
                    name: "truncated".into(),
                },
                ProcessingRule::RemapSource {
                    name: "remap".into(),
                    matching: vec![source_match("vendor", "acme", "acme_logs")],
                },
                ProcessingRule::MultiLine {
                    name: "multi_line".into(),
                    pattern: "[0-9]{4}-".into(),
                },
            ])
        );
    }

    #[test]
    fn invalid_rules_fail_with_the_agents_message() {
        // The messages are those of the Agent's `ValidateProcessingRules`.
        let remap = |matching| ProcessingRuleEntry {
            matching,
            ..entry("remap_source", "remap", "")
        };
        let cases = [
            (
                entry("exclude_at_match", "", "a"),
                "all processing rules must have a name",
            ),
            (
                entry("", "untyped", "a"),
                "type must be set for processing rule `untyped`",
            ),
            (
                entry("drop_everything", "unknown", ""),
                "type drop_everything is not supported for processing rule `unknown`",
            ),
            (
                entry("include_at_match", "no_pattern", ""),
                "no pattern provided for processing rule: no_pattern",
            ),
            (
                entry("multi_line", "no_pattern", ""),
                "no pattern provided for processing rule: no_pattern",
            ),
            (remap(vec![]), "no matching entries provided for processing rule: remap"),
            (
                remap(vec![source_match("", "v", "s")]),
                "match 0 has empty attribute in processing rule: remap",
            ),
            (
                remap(vec![source_match("a", "", "s")]),
                "match 0 has empty value in processing rule: remap",
            ),
            (
                remap(vec![source_match("a", "v", "s"), source_match("a", "v", "")]),
                "match 1 has empty new_source in processing rule: remap",
            ),
        ];

        for (rule, expected) in cases {
            // A valid rule before the invalid one doesn't change the result.
            let domain = Domain {
                processing_rules: ProcessingRules::Entries(vec![entry("exclude_truncated", "valid", ""), rule.clone()]),
                ..Default::default()
            };
            assert_eq!(
                domain.validate_processing_rules().map_err(|error| error.to_string()),
                Err(expected.to_string()),
                "{rule:?}"
            );
        }
    }

    #[test]
    fn the_first_invalid_rule_is_reported() {
        let domain = Domain {
            processing_rules: ProcessingRules::Entries(vec![
                entry("exclude_at_match", "first", ""),
                entry("", "second", ""),
            ]),
            ..Default::default()
        };
        assert_eq!(
            domain.validate_processing_rules().map_err(|error| error.to_string()),
            Err("no pattern provided for processing rule: first".to_string())
        );
    }

    #[test]
    fn a_json_string_is_decoded_and_validated() {
        let json = |rules: &str| Domain {
            processing_rules: ProcessingRules::Json(rules.to_string()),
            ..Default::default()
        };

        assert_eq!(
            json(r#"[{"type": "exclude_at_match", "name": "exclude", "pattern": "^debug", "matching": null}]"#)
                .validate_processing_rules(),
            Ok(vec![ProcessingRule::ExcludeAtMatch {
                name: "exclude".into(),
                pattern: "^debug".into(),
            }])
        );
        assert_eq!(
            json(r#"[{"type": "exclude_at_match", "name": "no_pattern"}]"#)
                .validate_processing_rules()
                .map_err(|error| error.to_string()),
            Err("no pattern provided for processing rule: no_pattern".to_string())
        );
    }

    #[test]
    fn field_names_match_ignoring_case() {
        let rules = r#"[{
            "TYPE": "remap_source",
            "Name": "remap",
            "Unknown": 7,
            "Matching": [{"Attribute": "vendor", "VALUE": "acme", "New_Source": "acme_logs"}]
        }]"#;
        let domain = Domain {
            processing_rules: ProcessingRules::Json(rules.to_string()),
            ..Default::default()
        };
        assert_eq!(
            domain.validate_processing_rules(),
            Ok(vec![ProcessingRule::RemapSource {
                name: "remap".into(),
                matching: vec![source_match("vendor", "acme", "acme_logs")],
            }])
        );
    }

    #[test]
    fn the_exact_field_name_wins_over_other_spellings() {
        // The Agent's `Name` field has no tag, so `Name` is its exact name. `replace_placeholder` is tagged.
        let rule = serde_json::json!({
            "name": "other",
            "Name": "exact",
            "NAME": "other",
            "replace_placeholder": "exact",
            "Replace_Placeholder": "other",
        });
        let entry = ProcessingRuleEntry::from_sequence_value(&rule).unwrap();
        assert_eq!(
            (entry.name.as_str(), entry.replace_placeholder.as_str()),
            ("exact", "exact")
        );
    }

    #[test]
    fn a_sequence_decodes_every_field_with_mapstructure() {
        // Every field, and a single `matching` entry, is read with weakly typed input.
        let rule = serde_json::json!({
            "type": 1,
            "name": 2,
            "pattern": 3,
            "replace_placeholder": 4,
            "matching": { "attribute": 5, "value": 6, "new_source": 7 },
        });
        assert_eq!(
            ProcessingRuleEntry::from_sequence_value(&rule),
            Ok(ProcessingRuleEntry {
                rule_type: "1".into(),
                name: "2".into(),
                pattern: "3".into(),
                replace_placeholder: "4".into(),
                matching: vec![source_match("5", "6", "7")],
            })
        );
    }

    #[test]
    fn a_sequence_value_that_does_not_convert_is_invalid() {
        for (rule, expected) in [
            (serde_json::json!("rule"), "`rule` expected a map, got a string"),
            (
                serde_json::json!({ "name": ["a"] }),
                "`name` expected a string, got a list",
            ),
            (
                serde_json::json!({ "matching": "a,b" }),
                "`matching[0]` expected a map, got a string",
            ),
            (
                serde_json::json!({ "matching": [{ "value": ["a"] }] }),
                "`matching[0].value` expected a string, got a list",
            ),
        ] {
            assert_eq!(
                ProcessingRuleEntry::from_sequence_value(&rule).map_err(|error| error.to_string()),
                Err(expected.to_string()),
                "{rule}"
            );
        }
    }

    #[test]
    fn a_json_string_does_not_convert_values() {
        // Like `encoding/json`.
        for (rules, expected) in [
            (
                r#"[{"name": 7}]"#,
                "invalid JSON: processing rule 0: `name` expected a string, got a number",
            ),
            (
                r#"[{"name": "x"}, {"name": "y", "matching": {"attribute": "a"}}]"#,
                "invalid JSON: processing rule 1: `matching` expected a list, got a map",
            ),
            (r#"{"name": "x"}"#, "invalid JSON: `rules` expected a list, got a map"),
        ] {
            let domain = Domain {
                processing_rules: ProcessingRules::Json(rules.to_string()),
                ..Default::default()
            };
            assert_eq!(
                domain.validate_processing_rules().map_err(|error| error.to_string()),
                Err(expected.to_string()),
                "{rules}"
            );
        }

        let domain = Domain {
            processing_rules: ProcessingRules::Json("null".to_string()),
            ..Default::default()
        };
        assert_eq!(domain.validate_processing_rules(), Ok(vec![]));
    }

    #[test]
    fn an_empty_string_is_no_rules() {
        let domain = Domain {
            processing_rules: ProcessingRules::Json(String::new()),
            ..Default::default()
        };
        assert_eq!(domain.validate_processing_rules(), Ok(vec![]));
    }

    #[test]
    fn a_string_that_is_not_a_json_array_of_rules_is_invalid() {
        for rules in [
            "- type: exclude_at_match\n  name: drop_app_debug_info\n  pattern: DEBUG",
            r#"{"type": "exclude_at_match", "name": "x", "pattern": "a"}"#,
            r#"[{"type": "exclude_at_match", "name": 7, "pattern": "a"}]"#,
        ] {
            let domain = Domain {
                processing_rules: ProcessingRules::Json(rules.to_string()),
                ..Default::default()
            };
            let error = domain.validate_processing_rules().expect_err(rules).to_string();
            assert!(error.starts_with("invalid JSON: "), "{rules:?}: {error}");
        }
    }

    #[test]
    fn rules_serialize_as_configured() {
        let entries = ProcessingRules::Entries(vec![entry("exclude_at_match", "exclude", "^debug")]);
        assert_eq!(
            serde_json::to_value(&entries).unwrap(),
            serde_json::json!([{
                "type": "exclude_at_match",
                "name": "exclude",
                "pattern": "^debug",
                "replace_placeholder": "",
                "matching": [],
            }])
        );

        let json = ProcessingRules::Json("- type: exclude_at_match".to_string());
        assert_eq!(
            serde_json::to_value(&json).unwrap(),
            serde_json::json!("- type: exclude_at_match")
        );
    }

    #[test]
    fn patterns_are_not_compiled() {
        let domain = Domain {
            processing_rules: ProcessingRules::Entries(vec![entry("mask_sequences", "unclosed", "(")]),
            ..Default::default()
        };
        assert!(domain.validate_processing_rules().is_ok());
    }

    fn tag_filters(value: Value) -> Result<TagFilterPatterns, String> {
        Domain {
            tag_filters: value,
            ..Default::default()
        }
        .validate_tag_filters()
        .map_err(|error| error.to_string())
    }

    fn patterns(include: &[&str], exclude: &[&str]) -> Result<TagFilterPatterns, String> {
        Ok(TagFilterPatterns {
            include: include.iter().map(|s| s.to_string()).collect(),
            exclude: exclude.iter().map(|s| s.to_string()).collect(),
        })
    }

    #[test]
    fn tag_filters_decode_from_a_map() {
        use serde_json::json;

        assert_eq!(
            tag_filters(json!({ "include": ["a:b"], "exclude": ["c:*", "d:e"] })),
            patterns(&["a:b"], &["c:*", "d:e"])
        );
        // Like `mapstructure`, field names match ignoring case.
        assert_eq!(
            tag_filters(json!({ "Include": ["a:b"], "EXCLUDE": ["c:d"] })),
            patterns(&["a:b"], &["c:d"])
        );
    }

    #[test]
    fn tag_filters_decode_weakly_typed_patterns() {
        use serde_json::json;

        // A string is split at commas, and scalars convert to strings, as the Agent does.
        assert_eq!(
            tag_filters(json!({ "include": "a:b,c:d", "exclude": [null, 5, 1.5, true, false, "e"] })),
            patterns(&["a:b", "c:d"], &["", "5", "1.5", "1", "0", "e"])
        );
    }

    #[test]
    fn tag_filters_without_a_value_are_empty() {
        use serde_json::json;

        for value in [
            json!(null),
            json!({}),
            json!(""),
            json!("null"),
            json!({ "include": null }),
        ] {
            assert_eq!(tag_filters(value.clone()), patterns(&[], &[]), "{value}");
        }
    }

    #[test]
    fn tag_filters_decode_a_string_that_holds_a_json_object_as_a_map() {
        use serde_json::json;

        assert_eq!(
            tag_filters(json!(r#"{"include": "a:b,c:d", "exclude": [5]}"#)),
            patterns(&["a:b", "c:d"], &["5"])
        );
        assert_eq!(
            tag_filters(json!(r#"{"exclude": ["a:b"], "bogus": 1}"#)),
            Err("`tag_filters` has invalid keys: bogus".to_string())
        );
    }

    #[test]
    fn tag_filters_reject_another_string() {
        use serde_json::json;

        for (value, error) in [
            (
                r#"["a:b"]"#,
                "json: cannot unmarshal array into Go value of type config.TagFilters",
            ),
            (
                r#""a:b""#,
                "json: cannot unmarshal string into Go value of type config.TagFilters",
            ),
            (
                "5",
                "json: cannot unmarshal number into Go value of type config.TagFilters",
            ),
            (
                "true",
                "json: cannot unmarshal bool into Go value of type config.TagFilters",
            ),
        ] {
            assert_eq!(tag_filters(json!(value)), Err(error.to_string()), "{value}");
        }
        let error = tag_filters(json!("not json")).unwrap_err();
        assert!(error.starts_with("invalid JSON: "), "{error}");
    }

    #[test]
    fn tag_filters_reject_structural_errors() {
        use serde_json::json;

        for (value, error) in [
            (json!(["a:b"]), "`tag_filters` expected a map, got a list"),
            (json!(5), "`tag_filters` expected a map, got a number"),
            (
                json!({ "exclude": ["a:b"], "zeta": 1, "bogus": 2 }),
                "`tag_filters` has invalid keys: bogus, zeta",
            ),
            (
                json!({ "exclude": ["a:*"], "Exclude": [] }),
                "`tag_filters` has invalid keys: Exclude",
            ),
            (
                json!({ "INCLUDE": ["a:b"], "Include": [] }),
                "`tag_filters` has invalid keys: Include",
            ),
            (
                json!({ "include": { "a": "b" } }),
                "`include[0]` expected a string, got a map",
            ),
            (
                json!({ "exclude": [["a:b"]] }),
                "`exclude[0]` expected a string, got a list",
            ),
        ] {
            assert_eq!(tag_filters(value.clone()), Err(error.to_string()), "{value}");
        }
    }
}
