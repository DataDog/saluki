//! The Datadog witness translator: [`DatadogTranslator`].
//!
//! [`DatadogTranslator`] implements [`DatadogConfigWitness`], so the generated `drive` calls each
//! `consume_<key>` exactly once with the corresponding value from `DatadogConfiguration`. Each
//! method converts the Datadog value (`i64`, `String`, `Vec<serde_json::Value>`, ...) into the
//! refined model type (`u16`, `Duration`, `PathBuf`, an enum, ...) and assigns it
//! to its `SalukiConfiguration` destination.
//!
//! Most keys assign a single field directly. The endpoint keys (`api_key`, `dd_url`, `site`,
//! `additional_endpoints`) are copied into the model without selecting a primary endpoint here.
//!
//! A key whose meaning depends on whether its value was set explicitly or set by default is typed
//! as a [`ConfigValue`] which preserves that provenance.
//!
//! Conversions that can fail (enum parsing, byte-size parsing, JSON structure parsing) record a
//! [`TranslateError`] via `record_error` and should leave the resolved value unchanged (last known
//! good). The error's reason is fixed text that says what the setting accepts. An underlying error can
//! repeat the value, so it goes in the cause, which is not logged. `drive` returns all recorded errors
//! as a [`TranslateErrors`]. The exception is a setting whose recovery the Agent itself defines rather
//! than leaving to a default: follow the Agent and warn, so the strict startup gate does not reject a
//! configuration the Agent runs with.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use agent_data_plane_config::defaults::{
    DEFAULT_LOGS_BATCH_MAX_CONTENT_SIZE, DEFAULT_LOGS_BATCH_MAX_SIZE, DEFAULT_LOGS_BATCH_WAIT,
    DEFAULT_LOGS_MAX_CONCURRENT_SENDS,
};
use agent_data_plane_config::domains::dogstatsd::{
    FilterAction, MapperProfile, MetricMapping, MetricPrefixRule, MetricTagFilterEntry, OriginTagCardinality,
};
use agent_data_plane_config::domains::logs::{CompressionKind, ProcessingRuleEntry, ProcessingRules};
use agent_data_plane_config::domains::otlp::{
    ContainerTagPromotion, CumulativeMonotonicMode, DebugVerbosity, GrpcTransport, HistogramMode,
    InitialCumulativeMonotonicValue, InvalidLogsBatch, LogsBatch, SummaryMode, DEFAULT_GRPC_KEEPALIVE_TIME,
    DEFAULT_GRPC_KEEPALIVE_TIMEOUT, DEFAULT_GRPC_MAX_RECV_MSG_SIZE_MIB,
};
use agent_data_plane_config::domains::traces::{ApmFeature, ApmMode, ReplaceRule, SqlObfuscationMode, TagFilter};
use agent_data_plane_config::shared::{EcsDeploymentMode, ForwarderHttpProtocol, V3SeriesMode};
use agent_data_plane_config::{ConfigValue, Provenance, SalukiConfiguration};
use bytesize::ByteSize;
use datadog_agent_config::{
    drive, env_decode::decode, leaves, parse_size_in_bytes, DatadogConfigWitness, DatadogConfiguration, EnvDecode,
    Leaf, TranslateError, TranslateErrors,
};
use tracing::warn;

use crate::source::SourceTree;

const DEFAULT_SKETCH_SHADOW_SAMPLE_RATE: f64 = 0.001;

/// Translates a [`DatadogConfiguration`] into a [`SalukiConfiguration`].
///
/// Construct with [`DatadogTranslator::new`] and call [`DatadogTranslator::translate`]: it drives
/// the witness over every supported Datadog key and returns the populated configuration with any
/// translation errors.
#[derive(Debug)]
pub(crate) struct DatadogTranslator<'a> {
    datadog: &'a DatadogConfiguration,
    sources: &'a SourceTree,
    config: SalukiConfiguration,
    errors: Vec<TranslateError>,
    // Deprecated `apm_config.max_traces_per_second` value, held until the drive completes so the
    // alias can be applied when `target_traces_per_second` was not set explicitly. Initialized to
    // the schema default, which the drive always overwrites.
    max_traces_per_second: f64,
    // `otlp_config.logs.batch` values, held until the drive completes so they can be checked together.
    otlp_logs_batch: RawLogsBatch,
}

/// `otlp_config.logs.batch` values as the Datadog configuration holds them.
#[derive(Debug, Default)]
struct RawLogsBatch {
    min_size: i64,
    max_size: i64,
    flush_timeout: String,
}

type Result<T> = std::result::Result<T, TranslateError>;

impl<'a> DatadogTranslator<'a> {
    /// Creates a translator that will read from `datadog`, taking provenance from the merged
    /// `sources` layer `datadog` was deserialized from.
    pub(crate) fn new(datadog: &'a DatadogConfiguration, sources: &'a SourceTree) -> Self {
        Self {
            datadog,
            sources,
            config: SalukiConfiguration::default(),
            errors: Vec::new(),
            max_traces_per_second: 10.0,
            otlp_logs_batch: RawLogsBatch::default(),
        }
    }

    /// Drives the witness over every supported Datadog key. Returns the fully populated config
    /// (invalid values defaulted) plus every translation error recorded, if any.
    pub(crate) fn translate(mut self) -> (SalukiConfiguration, Option<TranslateErrors>) {
        let datadog = self.datadog;
        let errors = drive(datadog, &mut self).err();

        // Apply values that need to be calculated from two or more inputs.
        self.apply_deprecated_max_tps_alias();
        self.detect_receiver_tls();
        self.resolve_v3_sketch_payload_limits();
        self.drop_regex_tag_filters_shadowed_by_exact_ones();
        self.warn_on_alternate_traces_intake_without_url();
        self.resolve_otlp_metrics_infra_attributes_as_tags();
        self.resolve_otlp_logs_batch();
        (self.config, errors)
    }

    // Resolve after the witness has supplied both generic limits and sketch overrides.
    fn resolve_v3_sketch_payload_limits(&mut self) {
        let metrics = &mut self.config.shared.metrics_encoding;
        let sketches = &mut metrics.v3_api.sketches;
        if sketches.max_compressed_payload_size == 0 {
            sketches.max_compressed_payload_size = metrics.max_payload_size;
        }
        if sketches.max_uncompressed_payload_size == 0 {
            sketches.max_uncompressed_payload_size = metrics.max_uncompressed_payload_size;
        }
        if sketches.max_points_per_payload == 0 {
            sketches.max_points_per_payload = usize::MAX;
        }
    }

    /// Applies the deprecated `max_traces_per_second` alias to the target rate.
    ///
    /// `target_traces_per_second` wins when an input set it explicitly; otherwise the deprecated
    /// value supplies the target. Both keys default to 10, so inputs setting neither are
    /// unaffected.
    fn apply_deprecated_max_tps_alias(&mut self) {
        if self.sources.provenance(&leaves::APM_CONFIG_TARGET_TRACES_PER_SECOND) == Provenance::Explicit {
            return;
        }
        self.config.domains.traces.target_traces_per_second = self.max_traces_per_second;
    }

    /// Records, for each OTLP receiver protocol, whether an input explicitly set any `tls` value.
    ///
    /// This reads the merged sources, not the typed TLS fields. Those fields omit some `tls` keys, and they
    /// hold an explicit empty value as the default.
    fn detect_receiver_tls(&mut self) {
        // ADP detects receiver TLS only from explicitly set `tls.<field>` leaves. This is intentionally
        // narrower than the Agent's `ValidateDataPlaneProxy`
        // (comp/otelcol/otlp/configcheck/configcheck_common.go). The Agent also rejects `tls:`, `tls: null`,
        // and `tls: {}`.
        //
        // Those shapes never reach ADP. Configuration arrives as leaves, and empty or null sections carry none.
        //
        // Missing them is safe. The Agent rejects those shapes, so its OTLP ingest and relocated listeners
        // don't start. An empty TLS section never configured TLS, so ADP downgrades nothing.
        let receiver = &mut self.config.domains.otlp.receiver;
        receiver.grpc.tls_configured = self
            .sources
            .has_explicit_under("otlp_config.receiver.protocols.grpc.tls");
        receiver.http.tls_configured = self
            .sources
            .has_explicit_under("otlp_config.receiver.protocols.http.tls");
    }

    /// Drops each `filter_tags_regex` rule whose key a `filter_tags` rule in the same list already has.
    ///
    /// The trace-agent skips those rules when it reads `filter_tags_regex`, so the exact rule wins.
    fn drop_regex_tag_filters_shadowed_by_exact_ones(&mut self) {
        let traces = &mut self.config.domains.traces;
        let (exact, regex) = (&traces.filter_tags, &mut traces.filter_tags_regex);
        regex
            .require
            .retain(|rule| !exact.require.iter().any(|exact| exact.key == rule.key));
        regex
            .reject
            .retain(|rule| !exact.reject.iter().any(|exact| exact.key == rule.key));
    }

    /// Warns when the alternate traces intake that takes effect has no URL.
    ///
    /// Only the first enabled intake takes effect, so a later one isn't mentioned. ADP then sends traces to the endpoint
    /// that applies without an alternate intake, which the warning names.
    fn warn_on_alternate_traces_intake_without_url(&self) {
        let endpoints = &self.config.shared.endpoints;
        let traces = &endpoints.traces;
        let enabled = [
            (
                &leaves::OBSERVABILITY_PIPELINES_WORKER_TRACES_ENABLED,
                &leaves::OBSERVABILITY_PIPELINES_WORKER_TRACES_URL,
                &traces.opw_intake,
            ),
            (
                &leaves::VECTOR_TRACES_ENABLED,
                &leaves::VECTOR_TRACES_URL,
                &traces.vector_intake,
            ),
        ]
        .into_iter()
        .find(|(_, _, intake)| intake.enabled);
        if let Some((enabled, url, _)) = enabled.filter(|(_, _, intake)| intake.url.is_empty()) {
            warn!(
                endpoint = endpoints.traces_primary_endpoint(),
                "`{}` is set but `{}` is empty: sending traces to the endpoint that applies without it.",
                enabled.key,
                url.key
            );
        }
    }

    /// Turns `otlp_config.metrics.infra_attributes.as_tags` off when `resource_attributes_as_tags` is on, with a warning.
    ///
    /// The Agent does the same in `comp/otelcol/otlp/config.go`: every resource attribute already becomes a tag, so a
    /// `datadog.container.tag.` copy of each custom tag would also arrive as a raw tag.
    fn resolve_otlp_metrics_infra_attributes_as_tags(&mut self) {
        let metrics = &mut self.config.domains.otlp.metrics;
        if metrics.infra_attributes_as_tags && metrics.resource_attributes_as_tags {
            warn!(
                "Both `{infra_attributes}` and `{resource_attributes}` are `true`. Ignoring `{infra_attributes}`.",
                infra_attributes = leaves::OTLP_CONFIG_METRICS_INFRA_ATTRIBUTES_AS_TAGS.key,
                resource_attributes = leaves::OTLP_CONFIG_METRICS_RESOURCE_ATTRIBUTES_AS_TAGS.key,
            );
            metrics.infra_attributes_as_tags = false;
        }
    }

    /// Checks `otlp_config.logs.batch` as the Agent's OTLP pipeline does when it starts.
    ///
    /// An invalid value doesn't fail the translation: the Agent then runs without its OTLP pipeline while OTLP logs are
    /// enabled, and ADP does the same with the reasons recorded here. The reasons follow the order and wording of the
    /// OpenTelemetry Collector's batch settings check, which the Agent runs.
    fn resolve_otlp_logs_batch(&mut self) {
        let RawLogsBatch {
            min_size,
            max_size,
            flush_timeout,
        } = std::mem::take(&mut self.otlp_logs_batch);

        // The Agent decodes the value as a Go duration, which can be negative. A negative duration then fails the
        // check below that the timeout is greater than zero.
        let flush_timeout = match go_duration::parse_duration_or_nanos(&flush_timeout) {
            Ok(duration) => duration,
            Err(go_duration::ParseDurationError::Negative) => Duration::ZERO,
            Err(error) => {
                self.config.domains.otlp.logs.batch = Err(InvalidLogsBatch {
                    reasons: vec![format!("`flush_timeout`: {error}")],
                });
                return;
            }
        };

        let mut reasons = Vec::new();
        if max_size > 0 && max_size < min_size {
            reasons.push(format!(
                "`max_size` ({max_size}) must be greater or equal to `min_size` ({min_size})"
            ));
        }
        if flush_timeout.is_zero() {
            reasons.push("flush_timeout value must be greater than 0".to_string());
        }
        if min_size < 0 {
            reasons.push("min_size value must be greater than or equal to 0".to_string());
        }
        if max_size < 0 {
            reasons.push("max_size value must be greater than or equal to 0".to_string());
        }

        self.config.domains.otlp.logs.batch = match (u64::try_from(min_size), u64::try_from(max_size)) {
            (Ok(min_size), Ok(max_size)) if reasons.is_empty() => Ok(LogsBatch {
                min_size,
                max_size,
                flush_timeout,
            }),
            _ => Err(InvalidLogsBatch { reasons }),
        };
    }

    /// Records a translation error encountered while consuming.
    fn record_error(&mut self, error: TranslateError) {
        self.errors.push(error);
    }

    /// Narrows a raw `i64` listen port to a `u16`, recording an error for a value outside that range.
    ///
    /// A port is not a quantity that can be clamped: the low end (`0`) means "do not listen" for the
    /// DogStatsD listeners, and the high end would silently move a listener to a port nobody
    /// configured.
    fn parse_port(&mut self, leaf: &'static Leaf, value: i64) -> Option<u16> {
        match u16::try_from(value) {
            Ok(port) => Some(port),
            Err(_) => {
                self.record_error(TranslateError::new_with_message(
                    leaf,
                    "port must be between 0 and 65535",
                ));
                None
            }
        }
    }

    fn parse_timeout_secs(&mut self, leaf: &'static Leaf, value: i64) -> Option<Duration> {
        match u64::try_from(value) {
            Ok(secs) => Some(Duration::from_secs(secs)),
            Err(_) => {
                self.record_error(TranslateError::new_with_message(leaf, "timeout must not be negative"));
                None
            }
        }
    }
}

/// Largest `apm_config.bucket_size_seconds` whose duration fits the trace-agent's `int64` of nanoseconds.
const MAX_STATS_BUCKET_SECS: u64 = (i64::MAX / 1_000_000_000) as u64;

/// Narrows a trace-agent count or duration for which `0` and negative values mean the same thing, such as no limit.
///
/// A negative value reads as `0`, with a warning, and a value above `u32::MAX` saturates.
fn non_positive_as_zero(leaf: &Leaf, value: i64) -> u32 {
    if value < 0 {
        warn!(config_key = leaf.key, "Negative value {value} reads as 0.");
        return 0;
    }
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Reads integer seconds as a duration, with a negative value read as zero.
fn non_negative_secs(value: i64) -> Duration {
    Duration::from_secs(u64::try_from(value).unwrap_or(0))
}

/// Reads float seconds as a duration when they are more than 0, and as `default` seconds with a warning otherwise.
///
/// A value that is too large for a duration reads as `default` too.
fn positive_secs(leaf: &Leaf, value: f64, default: f64) -> Duration {
    match Duration::try_from_secs_f64(value) {
        Ok(duration) if value > 0.0 => duration,
        _ => {
            warn!(
                config_key = leaf.key,
                value, default, "Value isn't greater than 0. Using the default."
            );
            Duration::from_secs_f64(default)
        }
    }
}

/// Reads `apm_config.bucket_size_seconds` as the duration of an APM stats bucket.
///
/// The Agent doesn't validate the value and crashes on `0`, a negative value, or one above [`MAX_STATS_BUCKET_SECS`]
/// ([`loadDeprecatedValues`]). ADP warns and uses the schema default for these values instead.
///
/// [`loadDeprecatedValues`]: https://github.com/DataDog/datadog-agent/blob/f5d9c9d8366523235e0bbdae240078afba9b4e5b/comp/trace/config/impl/setup.go#L824-L827
fn stats_bucket_duration(value: i64) -> Duration {
    match u64::try_from(value) {
        Ok(secs @ 1..=MAX_STATS_BUCKET_SECS) => Duration::from_secs(secs),
        _ => {
            let default = DatadogConfiguration::default().apm_config.bucket_size_seconds;
            warn!(
                config_key = leaves::APM_CONFIG_BUCKET_SIZE_SECONDS.key,
                value,
                max = MAX_STATS_BUCKET_SECS,
                default,
                "APM stats bucket size is out of range. Using the default bucket size."
            );
            Duration::from_secs(u64::try_from(default).unwrap_or_default())
        }
    }
}

/// Splits a `filter_tags` rule as the trace-agent does: at the first `:`, trimming both sides, and reading an empty
/// value as no value.
fn split_tag(tag: &str) -> TagFilter {
    let (key, value) = tag.split_once(':').unwrap_or((tag, ""));
    let value = value.trim();
    TagFilter {
        key: key.trim().to_string(),
        value: (!value.is_empty()).then(|| value.to_string()),
    }
}

/// Splits a `filter_tags_regex` rule as the trace-agent does: like [`split_tag`], except that an empty value after a
/// `:` is kept as an empty pattern.
fn split_tag_regex(tag: &str) -> TagFilter {
    let (key, value) = match tag.split_once(':') {
        Some((key, value)) => (key, Some(value.trim().to_string())),
        None => (tag, None),
    };
    TagFilter {
        key: key.trim().to_string(),
        value,
    }
}

/// Resolves the keepalive ping interval, applying the default for unset values.
///
/// A zero duration means "unset" and is replaced with the default of 2 hours. A nonzero value
/// below 1 second is clamped up to 1 second, matching grpc-go's minimum.
fn resolve_keepalive_time(value: Duration) -> Duration {
    if value == Duration::ZERO {
        DEFAULT_GRPC_KEEPALIVE_TIME
    } else if value < Duration::from_secs(1) {
        Duration::from_secs(1)
    } else {
        value
    }
}

/// Resolves the keepalive ping timeout, applying the default for unset values.
///
/// A zero duration means "unset" and is replaced with the default of 20 seconds.
fn resolve_keepalive_timeout(value: Duration) -> Duration {
    if value == Duration::ZERO {
        DEFAULT_GRPC_KEEPALIVE_TIMEOUT
    } else {
        value
    }
}

/// Parses a V3 series mode, warning and disabling V3 for a value the Agent cannot interpret.
///
/// The Agent's evaluator defines this setting's recovery rather than leaving it to a default: it warns
/// and routes series to the older intake. Recovering the same way keeps a typo from failing the strict
/// startup gate on a configuration the Agent runs with.
fn parse_v3_series_mode(leaf: &Leaf, value: &str) -> V3SeriesMode {
    value.parse().unwrap_or_else(|_| {
        warn!(
            config_key = leaf.key,
            value, "Invalid V3 series mode value. Expected true, false, or datadog_only; treating as false."
        );
        V3SeriesMode::Disabled
    })
}

/// Parses a byte-size setting that the Agent reads with `GetSizeInBytes`.
///
/// A value the Agent can parse yields the Agent's byte count. The Agent reads any other value as `0`,
/// which makes its log writer rotate on every write. ADP parses such a value with `bytesize` instead,
/// which reads spellings such as `10MiB` and `1.5MB` in its own units and rejects the rest.
// TODO: revisit the `bytesize` fallback once ADP decides how to treat values the Agent cannot cast
// (https://github.com/DataDog/saluki/issues/2755).
fn parse_byte_size(leaf: &'static Leaf, value: &str) -> Result<u64> {
    match parse_size_in_bytes(value) {
        Some(size) => Ok(size),
        None => value
            .parse::<ByteSize>()
            .map(|size| size.as_u64())
            .map_err(|cause| TranslateError::new_with_context(leaf, "expected a size, such as `10MB`", cause)),
    }
}

/// Returns `None` for an empty `s`; otherwise returns `Some(s)`.
/// Casts a raw value to a boolean: a boolean as is, a nonzero number as `true`, a null or empty string as `false`, and
/// the strings `1`, `t`, `T`, `TRUE`, `true` and `True` as `true` and `0`, `f`, `F`, `FALSE`, `false` and `False` as
/// `false`.
///
/// Returns `None` for any other string, and for a list or a map.
fn cast_to_bool(value: &serde_json::Value) -> Option<bool> {
    match value {
        serde_json::Value::Null => Some(false),
        serde_json::Value::Bool(value) => Some(*value),
        serde_json::Value::Number(number) => number.as_f64().map(|number| number != 0.0),
        serde_json::Value::String(value) => match value.as_str() {
            "" | "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
            "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
            _ => None,
        },
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => None,
    }
}

fn non_empty(s: String) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Returns `None` for an `s` that is empty or entirely whitespace; otherwise returns `Some(s)` with
/// the surrounding whitespace removed.
///
/// Use this for a setting whose consumer treats "absent" and "blank" alike. A value padded in a
/// configuration file or an environment variable means the same thing as one that was never set, so
/// normalizing here keeps the padding from reaching a consumer that would read it as meaningful: a
/// credential that is really blank, or a site that composes into an intake URL nothing can parse.
fn non_empty_trimmed(s: String) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Reads a value that must be greater than 0. A value of 0 or less selects the default, with a warning.
fn greater_than_zero_or_default(leaf: &Leaf, value: i64, default: usize) -> usize {
    match usize::try_from(value) {
        Ok(limit) if limit > 0 => limit,
        _ => {
            warn!(
                config_key = leaf.key,
                value, default, "Value isn't greater than 0. Using the default."
            );
            default
        }
    }
}

/// Reads `logs_config.processing_rules` as the Agent's `GlobalProcessingRules` does
/// (`comp/logs/agent/config/config.go`).
///
/// A sequence is decoded into entries here, as [`ProcessingRuleEntry::from_sequence_value`] describes, and only the
/// shape of each rule is checked. Like `mapstructure`, a single map is read as a sequence of that rule, and an empty
/// map as no rules. A string is kept as it is: like the Agent, ADP decodes and validates the rules when it starts the
/// logs pipeline, so that invalid rules don't affect the other pipelines.
fn parse_processing_rules(leaf: &'static Leaf, raw: serde_json::Value) -> Result<ProcessingRules> {
    use serde_json::Value;
    let rules = match raw {
        Value::Null => return Ok(ProcessingRules::default()),
        Value::String(json) => return Ok(ProcessingRules::Json(json)),
        Value::Array(rules) => rules,
        Value::Object(rule) if rule.is_empty() => Vec::new(),
        rule @ Value::Object(_) => vec![rule],
        _ => {
            return Err(TranslateError::new_with_message(
                leaf,
                "expected a sequence or a JSON string",
            ))
        }
    };
    rules
        .iter()
        .enumerate()
        .map(|(index, rule)| {
            ProcessingRuleEntry::from_sequence_value(rule).map_err(|error| {
                TranslateError::new_with_context(leaf, "expected a map with text in `type`, `name`, `pattern`, and `replace_placeholder`, and a list in `matching`", error).with_entry(index)
            })
        })
        .collect::<Result<_>>()
        .map(ProcessingRules::Entries)
}

/// Parses one `dogstatsd_mapper_profiles` object into a [`MapperProfile`].
///
/// The vendored Datadog schema declares `dogstatsd_mapper_profiles` (and `metric_tag_filterlist`)
/// as arrays of free-form objects, so the generated witness can only surface them as
/// `Vec<serde_json::Value>`. This parser imposes the typed model shape at the configuration
/// boundary via a local `#[derive(Deserialize)]` shim.
fn parse_mapper_profile(leaf: &'static Leaf, raw: serde_json::Value) -> Result<MapperProfile> {
    #[derive(serde::Deserialize)]
    struct RawMapping {
        #[serde(rename = "match")]
        metric_match: String,
        #[serde(default)]
        match_type: String,
        name: String,
        #[serde(default)]
        tags: HashMap<String, String>,
    }
    #[derive(serde::Deserialize)]
    struct RawProfile {
        name: String,
        prefix: String,
        #[serde(default)]
        mappings: Vec<RawMapping>,
    }

    let parsed: RawProfile = serde_json::from_value(raw).map_err(|error| {
        TranslateError::new_with_context(
            leaf,
            "expected a map with `name` and `prefix`, and optionally a list of `mappings`",
            error,
        )
    })?;
    Ok(MapperProfile {
        name: parsed.name,
        prefix: parsed.prefix,
        mappings: parsed
            .mappings
            .into_iter()
            .map(|m| MetricMapping {
                metric_match: m.metric_match,
                match_type: m.match_type,
                name: m.name,
                tags: m.tags,
            })
            .collect(),
    })
}

/// Parses one `metric_tag_filterlist` object into a [`MetricTagFilterEntry`].
///
/// Like `parse_mapper_profile`, this imposes the typed model shape on a free-form schema object via
/// a local `#[derive(Deserialize)]` shim.
fn parse_tag_filter_entry(leaf: &'static Leaf, raw: serde_json::Value) -> Result<MetricTagFilterEntry> {
    #[derive(serde::Deserialize)]
    struct RawEntry {
        metric_name: String,
        #[serde(default)]
        action: Option<String>,
        // The Agent decodes an entry with `mapstructure`, so an absent `tags` yields an empty list
        // and keeps the entry. Requiring it here would reject a configuration the Agent runs with.
        #[serde(default)]
        tags: Vec<String>,
    }

    let parsed: RawEntry = serde_json::from_value(raw).map_err(|error| {
        TranslateError::new_with_context(
            leaf,
            "expected a map with `metric_name`, and optionally `action` and a list of `tags`",
            error,
        )
    })?;
    let action = match parsed.action.as_deref() {
        Some("include") => FilterAction::Include,
        None | Some("") | Some("exclude") => FilterAction::Exclude,
        Some(other) => {
            warn!(
                action = %other,
                "`{}.*.action` should be either `include` or `exclude`; defaulting to `exclude`.", leaf.key
            );
            FilterAction::Exclude
        }
    };

    Ok(MetricTagFilterEntry {
        metric_name: parsed.metric_name,
        action,
        tags: parsed.tags,
    })
}

/// Decodes `metric_filterlist_prefix` as the Agent's `structure.UnmarshalKey` does: `mapstructure` with
/// weakly typed input.
///
/// Unknown fields are ignored, and a field name matches case-insensitively when no exact key exists. An
/// absent or null field keeps its zero value, so an entry without `prefix` matches every name. A scalar
/// becomes a string (`true` is `"1"`), and a list field also accepts a comma-separated string or a
/// single scalar.
///
/// # Errors
///
/// Returns an error for the first field holding a value `mapstructure` cannot convert: a list or a map
/// where a string is expected, or a non-empty map where a list is expected.
fn parse_metric_prefix_rules(entries: &[serde_json::Map<String, serde_json::Value>]) -> Result<Vec<MetricPrefixRule>> {
    use agent_data_plane_config::agent_decode::{field, string, string_list, DecodeError, Decoder};

    let leaf = &leaves::METRIC_FILTERLIST_PREFIX;
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let path = format!("{}[{index}]", leaf.key);
            let list = |name| string_list(&format!("{path}.{name}"), field(entry, name));
            let invalid = |reason: &'static str| {
                move |error: DecodeError| TranslateError::new_with_context(leaf, reason, error).with_entry(index)
            };
            Ok(MetricPrefixRule {
                prefix: string(&format!("{path}.prefix"), field(entry, "prefix"), Decoder::Mapstructure)
                    .map_err(invalid("`prefix` can't be read as a string"))?,
                except_prefix: list("except_prefix")
                    .map_err(invalid("`except_prefix` can't be read as a list of strings"))?,
                except_exact: list("except_exact")
                    .map_err(invalid("`except_exact` can't be read as a list of strings"))?,
            })
        })
        .collect()
}

/// The prefix rules ADP runs with for a `metric_filterlist_prefix` value.
///
/// Like the Agent, a field value that does not convert drops every rule instead of failing the
/// configuration: on a decode error the Agent logs it and discards the entries `mapstructure` did
/// decode. A value that is not a list of objects never reaches this: it fails to deserialize.
///
/// https://github.com/DataDog/datadog-agent/blob/a682da124ffbc9ec820c118e3b2daaadff97623c/comp/filterlist/impl/filterlist.go#L103-L108
pub(crate) fn metric_prefix_rules(entries: &[serde_json::Map<String, serde_json::Value>]) -> Vec<MetricPrefixRule> {
    parse_metric_prefix_rules(entries).unwrap_or_else(|error| {
        warn!(%error, "Failed to load `{}`; using no prefix rules.", leaves::METRIC_FILTERLIST_PREFIX.key);
        Vec::new()
    })
}

impl DatadogConfigWitness for DatadogTranslator<'_> {
    fn consume_additional_endpoints(&mut self, _leaf: &'static Leaf, value: HashMap<String, Vec<String>>) {
        self.config.shared.endpoints.additional_endpoints = value;
    }

    fn consume_agent_ipc_grpc_max_message_size(&mut self, leaf: &'static Leaf, value: i64) {
        match usize::try_from(value) {
            Ok(max_message_size) => self.config.control.ipc.grpc_max_message_size = max_message_size,
            Err(_) => self.record_error(TranslateError::new_with_message(
                leaf,
                "maximum message size must be greater than or equal to 0",
            )),
        }
    }

    fn consume_aggregator_stop_timeout(&mut self, leaf: &'static Leaf, value: i64) {
        // The schema explicitly says this value is denominated in seconds. We disambiguate here at
        // the earliest possible opportunity.
        match parse_seconds(leaf, value) {
            Ok(duration) => self.config.control.aggregator_stop_timeout = duration,
            Err(e) => self.record_error(e),
        }
    }

    fn consume_allow_arbitrary_tags(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.allow_arbitrary_tags = value;
    }

    fn consume_api_key(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.api_key = value;
    }

    fn consume_apm_config_additional_endpoints(&mut self, _leaf: &'static Leaf, value: HashMap<String, Vec<String>>) {
        self.config.shared.endpoints.traces.additional_endpoints = value;
    }

    fn consume_apm_config_analyzed_rate_by_service(&mut self, _leaf: &'static Leaf, value: HashMap<String, f64>) {
        self.config.domains.traces.analyzed_rate_by_service = value;
    }

    fn consume_apm_config_analyzed_spans(
        &mut self, leaf: &'static Leaf, value: serde_json::Map<String, serde_json::Value>,
    ) {
        // Malformed entries recover at translation: each bad key or rate is dropped with a
        // warning so one entry does not reject the whole configuration.
        let mut rates_by_service: HashMap<String, HashMap<String, f64>> = HashMap::with_capacity(value.len());
        for (key, rate) in value {
            let rate = match datadog_agent_config::cast_to_f64(&rate) {
                Ok(rate) => rate,
                Err(error) => {
                    warn!("invalid rate for `{}` key `{key}`: {error}; skipping", leaf.key);
                    continue;
                }
            };
            let mut parts = key.split('|');
            let (service, operation) = match (parts.next(), parts.next(), parts.next()) {
                (Some(service), Some(operation), None) => (service, operation),
                _ => {
                    warn!(
                        "`{}` key `{key}` is malformed; expected `service|operation`; skipping",
                        leaf.key
                    );
                    continue;
                }
            };
            rates_by_service
                .entry(service.to_owned())
                .or_default()
                .insert(operation.to_owned(), rate);
        }
        self.config.domains.traces.analyzed_spans_by_service = rates_by_service;
    }

    fn consume_apm_config_apm_dd_url(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.traces.apm_dd_url = value.trim().to_string();
    }

    fn consume_apm_config_apm_non_local_traffic(&mut self, leaf: &'static Leaf, value: bool) {
        let provenance = self.sources.provenance(leaf);
        self.config.domains.apm.non_local_traffic = ConfigValue::new(value, provenance);
    }

    fn consume_apm_config_connection_reset_interval(&mut self, leaf: &'static Leaf, value: i64) {
        self.config.shared.endpoints.traces.connection_reset_interval =
            Duration::from_secs(u64::from(non_positive_as_zero(leaf, value)));
    }

    fn consume_apm_config_bucket_size_seconds(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.domains.traces.stats_bucket_duration = stats_bucket_duration(value);
    }

    fn consume_apm_config_compute_stats_by_span_kind(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.compute_stats_by_span_kind = value;
    }

    fn consume_apm_config_connection_limit(&mut self, leaf: &'static Leaf, value: i64) {
        // The trace-agent reads the key only when it is set, so the schema default of 2000 never applies.
        self.config.domains.apm.connection_limit = if self.sources.provenance(leaf) == Provenance::Explicit {
            non_positive_as_zero(leaf, value)
        } else {
            0
        };
    }

    fn consume_apm_config_decoder_timeout(&mut self, leaf: &'static Leaf, value: i64) {
        self.config.domains.apm.decoder_timeout = non_positive_as_zero(leaf, value);
    }

    fn consume_apm_config_decoders(&mut self, leaf: &'static Leaf, value: i64) {
        // The trace-agent panics on a negative count, but only when it builds the receiver: a translation error here
        // would stop every pipeline, so a negative count reads as `0`, the automatic size, instead.
        self.config.domains.apm.decoders = non_positive_as_zero(leaf, value);
    }

    fn consume_apm_config_enable_container_tags_buffer(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.enable_container_tags_buffer = value;
    }

    fn consume_apm_config_enable_rare_sampler(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.enable_rare_sampler = value;
    }

    fn consume_apm_config_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.apm_enabled = value;
    }

    fn consume_apm_config_env(&mut self, leaf: &'static Leaf, value: String) {
        // The trace environment falls back to `env` only when this key is unset, so an explicit empty
        // value must stay distinguishable from the schema default.
        let configured = self.sources.provenance(leaf) == Provenance::Explicit;
        self.config.domains.traces.apm_env = configured.then_some(value);
    }

    fn consume_apm_config_error_tracking_standalone_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.error_tracking_standalone_enabled = value;
    }

    fn consume_apm_config_errors_per_second(&mut self, _leaf: &'static Leaf, value: f64) {
        self.config.domains.traces.errors_per_second = value;
    }

    fn consume_apm_config_extra_sample_rate(&mut self, leaf: &'static Leaf, value: f64) {
        // The schema default is 0, which would keep nothing from the adaptive samplers; the
        // effective default is 1.0. Only a value an input actually set passes through, so an
        // explicit 0 keeps its meaning.
        let extra_sample_rate = if self.sources.provenance(leaf) == Provenance::Explicit {
            value
        } else {
            1.0
        };
        self.config.domains.traces.extra_sample_rate = extra_sample_rate;
    }

    fn consume_apm_config_features(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.traces.features = value.iter().map(|feature| ApmFeature::from(feature.as_str())).collect();
    }

    fn consume_apm_config_filter_tags_reject(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.traces.filter_tags.reject = value.iter().map(|tag| split_tag(tag)).collect();
    }

    fn consume_apm_config_filter_tags_require(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.traces.filter_tags.require = value.iter().map(|tag| split_tag(tag)).collect();
    }

    fn consume_apm_config_filter_tags_regex_reject(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.traces.filter_tags_regex.reject = value.iter().map(|tag| split_tag_regex(tag)).collect();
    }

    fn consume_apm_config_filter_tags_regex_require(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.traces.filter_tags_regex.require = value.iter().map(|tag| split_tag_regex(tag)).collect();
    }

    fn consume_apm_config_ignore_resources(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.traces.ignore_resources = value;
    }

    fn consume_apm_config_max_catalog_entries(&mut self, leaf: &'static Leaf, value: i64) {
        match usize::try_from(value) {
            Ok(entries) => self.config.domains.traces.max_catalog_entries = entries,
            Err(error) => self.record_error(TranslateError::new_with_context(
                leaf,
                "max catalog entries must be greater than or equal to 0",
                error,
            )),
        }
    }

    fn consume_apm_config_max_cpu_percent(&mut self, leaf: &'static Leaf, value: f64) {
        let provenance = self.sources.provenance(leaf);
        self.config.domains.apm.max_cpu_percent = ConfigValue::new(value, provenance);
    }

    fn consume_apm_config_max_events_per_second(&mut self, _leaf: &'static Leaf, value: f64) {
        self.config.domains.traces.max_events_per_second = value;
    }

    fn consume_apm_config_max_memory(&mut self, leaf: &'static Leaf, value: f64) {
        let provenance = self.sources.provenance(leaf);
        self.config.domains.apm.max_memory = ConfigValue::new(value, provenance);
    }

    fn consume_apm_config_max_payload_size(&mut self, leaf: &'static Leaf, value: i64) {
        match u64::try_from(value) {
            Ok(bytes) => self.config.domains.apm.max_payload_size = bytes,
            Err(_) => self.record_error(TranslateError::new_with_message(leaf, "size must not be negative")),
        }
    }

    fn consume_apm_config_max_traces_per_second(&mut self, _leaf: &'static Leaf, value: f64) {
        // Applied to the target rate after the drive completes; see
        // `apply_deprecated_max_tps_alias`.
        self.max_traces_per_second = value;
    }

    fn consume_apm_config_mode(&mut self, leaf: &'static Leaf, value: serde_json::Value) {
        // An empty value is the schema default, which an unset key can't be told from. A value that isn't a string must
        // not fail the load, so the key is read as written and dropped here with the other unsupported values.
        let mode = match &value {
            serde_json::Value::String(mode) => ApmMode::parse(mode),
            _ => None,
        };
        // The warning leaves out the value: it can be any structure, and a misplaced section could hold secrets.
        if mode.is_none() && !matches!(value.as_str(), Some("")) && !value.is_null() {
            warn!(
                config_key = leaf.key,
                "Invalid value for `{}`. Expected `edge`; dropping the value.", leaf.key
            );
        }
        self.config.domains.traces.mode = mode;
    }

    fn consume_apm_config_obfuscation_credit_cards_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.credit_cards.enabled = value;
    }

    fn consume_apm_config_obfuscation_credit_cards_keep_values(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.traces.obfuscation.credit_cards.keep_values = value;
    }

    fn consume_apm_config_obfuscation_credit_cards_luhn(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.credit_cards.luhn = value;
    }

    fn consume_apm_config_obfuscation_elasticsearch_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.elasticsearch.enabled = value;
    }

    fn consume_apm_config_obfuscation_elasticsearch_keep_values(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.traces.obfuscation.elasticsearch.keep_values = value;
    }

    fn consume_apm_config_obfuscation_elasticsearch_obfuscate_sql_values(
        &mut self, _leaf: &'static Leaf, value: Vec<String>,
    ) {
        self.config
            .domains
            .traces
            .obfuscation
            .elasticsearch
            .obfuscate_sql_values = value;
    }

    fn consume_apm_config_obfuscation_http_remove_paths_with_digits(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.http.remove_paths_with_digits = value;
    }

    fn consume_apm_config_obfuscation_http_remove_query_string(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.http.remove_query_string = value;
    }

    fn consume_apm_config_obfuscation_memcached_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.memcached.enabled = value;
    }

    fn consume_apm_config_obfuscation_memcached_keep_command(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.memcached.keep_command = value;
    }

    fn consume_apm_config_obfuscation_mongodb_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.mongodb.enabled = value;
    }

    fn consume_apm_config_obfuscation_mongodb_keep_values(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.traces.obfuscation.mongodb.keep_values = value;
    }

    fn consume_apm_config_obfuscation_mongodb_obfuscate_sql_values(
        &mut self, _leaf: &'static Leaf, value: Vec<String>,
    ) {
        self.config.domains.traces.obfuscation.mongodb.obfuscate_sql_values = value;
    }

    fn consume_apm_config_obfuscation_opensearch_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.opensearch.enabled = value;
    }

    fn consume_apm_config_obfuscation_opensearch_keep_values(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.traces.obfuscation.opensearch.keep_values = value;
    }

    fn consume_apm_config_obfuscation_opensearch_obfuscate_sql_values(
        &mut self, _leaf: &'static Leaf, value: Vec<String>,
    ) {
        self.config.domains.traces.obfuscation.opensearch.obfuscate_sql_values = value;
    }

    fn consume_apm_config_obfuscation_redis_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.redis.enabled = value;
    }

    fn consume_apm_config_obfuscation_redis_remove_all_args(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.redis.remove_all_args = value;
    }

    fn consume_apm_config_obfuscation_remove_stack_traces(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.remove_stack_traces = value;
    }

    fn consume_apm_config_obfuscation_sql_exec_plan_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.sql_exec_plan_enabled = value;
    }

    fn consume_apm_config_obfuscation_sql_exec_plan_normalize_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.sql_exec_plan_normalize_enabled = value;
    }

    fn consume_apm_config_obfuscation_valkey_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.valkey.enabled = value;
    }

    fn consume_apm_config_obfuscation_valkey_remove_all_args(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.obfuscation.valkey.remove_all_args = value;
    }

    fn consume_apm_config_peer_tags(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.traces.peer_tags = value;
    }

    fn consume_apm_config_peer_tags_aggregation(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.peer_tags_aggregation = value;
    }

    fn consume_apm_config_probabilistic_sampler_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.probabilistic_sampler.enabled = value;
    }

    fn consume_apm_config_probabilistic_sampler_hash_seed(&mut self, leaf: &'static Leaf, value: i64) {
        match u32::try_from(value) {
            Ok(hash_seed) => self.config.domains.traces.probabilistic_sampler.hash_seed = hash_seed,
            Err(error) => self.record_error(TranslateError::new_with_context(
                leaf,
                "hash seed must be between 0 and 4294967295",
                error,
            )),
        }
    }

    fn consume_apm_config_probabilistic_sampler_sampling_percentage(&mut self, _leaf: &'static Leaf, value: f64) {
        self.config.domains.traces.probabilistic_sampler.sampling_percentage = value;
    }

    fn consume_apm_config_receiver_port(&mut self, leaf: &'static Leaf, value: i64) {
        if let Some(port) = self.parse_port(leaf, value) {
            self.config.domains.apm.receiver_port = port;
        }
    }

    fn consume_apm_config_receiver_socket(&mut self, _leaf: &'static Leaf, value: String) {
        // The schema's platform default is applied by the generated model; an explicit empty string disables the
        // socket.
        self.config.domains.apm.receiver_socket = non_empty(value);
    }

    fn consume_apm_config_receiver_timeout(&mut self, leaf: &'static Leaf, value: i64) {
        self.config.domains.apm.receiver_timeout = non_positive_as_zero(leaf, value);
    }

    fn consume_apm_config_replace_tags(&mut self, leaf: &'static Leaf, value: Vec<HashMap<String, String>>) {
        // The schema models each rule as a free string map; this gives it the typed
        // `name`/`pattern`/`repl` shape the replacer consumes.
        let rules: Vec<ReplaceRule> = value
            .into_iter()
            .map(|rule| ReplaceRule {
                name: rule.get("name").cloned().unwrap_or_default(),
                pattern: rule.get("pattern").cloned().unwrap_or_default(),
                repl: rule.get("repl").cloned().unwrap_or_default(),
            })
            .collect();

        // A rule lacking either field is invalid, which includes a null rule (read as an empty map). `repl`
        // may be empty: that deletes the matched text. The trace-agent defines this recovery rather than
        // failing: it logs the error, applies none of the rules, and keeps running. Recovering the same way
        // keeps a bad rule from failing the strict startup gate on a configuration the Agent runs with.
        for rule in &rules {
            let message = if rule.name.is_empty() {
                r#"all rules must have a "name" property (use "*" to target all)"#
            } else if rule.pattern.is_empty() {
                r#"all rules must have a "pattern""#
            } else {
                continue;
            };
            warn!(
                config_key = leaf.key,
                "Invalid replace rule: {message}. Ignoring all replace rules."
            );
            return;
        }

        self.config.domains.traces.replace_tags = rules;
    }

    fn consume_apm_config_span_derived_primary_tags(&mut self, _leaf: &'static Leaf, value: serde_json::Value) {
        // The trace-agent reads this setting as a string list only in a serverless context, so a value that isn't a
        // list of strings must not fail translation outside it. Like the Agent's string-slice cast, a string is a JSON
        // array of strings or else a list of its whitespace-separated words, and any other value is an empty list.
        let value = match value {
            serde_json::Value::String(tags) => decode(&tags, EnvDecode::StringList).unwrap_or_default(),
            value => value,
        };
        self.config.domains.traces.span_derived_primary_tags = match value {
            serde_json::Value::Array(items) => items
                .into_iter()
                .filter_map(|item| match item {
                    serde_json::Value::String(tag) => Some(tag),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
    }

    fn consume_apm_config_sql_obfuscation_mode(&mut self, leaf: &'static Leaf, value: String) {
        // The trace-agent defines the recovery: it warns and falls back to the default obfuscator.
        self.config.domains.traces.obfuscation.sql_obfuscation_mode = value.parse().unwrap_or_else(|error| {
            warn!(
                config_key = leaf.key,
                "{error}; falling back to the default obfuscator."
            );
            SqlObfuscationMode::Legacy
        });
    }

    fn consume_apm_config_target_traces_per_second(&mut self, _leaf: &'static Leaf, value: f64) {
        self.config.domains.traces.target_traces_per_second = value;
    }

    fn consume_apm_config_telemetry_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.apm.telemetry_enabled = value;
    }

    fn consume_apm_config_traces_send_to_main_endpoint(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.traces.skip_main_endpoint = !value;
    }

    fn consume_auth_token_file_path(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.control.ipc.auth_token_file_path = PathBuf::from(value);
    }

    fn consume_autoscaling_failover_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.autoscaling_failover.enabled = value;
    }

    fn consume_autoscaling_failover_metrics(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.shared.autoscaling_failover.metrics = value;
    }

    fn consume_basic_telemetry_add_container_tags(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.basic_telemetry.add_container_tags = value;
    }

    fn consume_bind_host(&mut self, leaf: &'static Leaf, value: String) {
        let provenance = self.sources.provenance(leaf);
        self.config.shared.bind_host = ConfigValue::new(non_empty(value), provenance);
    }

    fn consume_cluster_agent_auth_token(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.cluster_agent.auth_token = non_empty_trimmed(value);
    }

    fn consume_cluster_agent_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.cluster_agent.enabled = value;
    }

    fn consume_cluster_agent_kubernetes_service_name(&mut self, _leaf: &'static Leaf, value: String) {
        // An empty name is meaningful here: it turns Kubernetes service discovery off, so the value is trimmed but
        // kept rather than collapsed into the schema default.
        self.config.shared.cluster_agent.kubernetes_service_name = value.trim().to_string();
    }

    fn consume_cluster_agent_url(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.cluster_agent.url = non_empty_trimmed(value);
    }

    fn consume_cluster_name(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.static_tags.cluster_name = value;
    }

    fn consume_cmd_host(&mut self, _leaf: &'static Leaf, value: String) {
        // Like the Datadog Agent, an explicitly set `ipc_address` (the deprecated name for `cmd_host`) takes
        // precedence; `consume_ipc_address` writes the host in that case. Checking provenance on both sides, rather
        // than relying on the order the two keys are consumed in, keeps the result the same either way.
        if self.sources.provenance(&leaves::IPC_ADDRESS) != Provenance::Explicit {
            self.config.control.ipc.cmd_host = value;
        }
    }

    fn consume_cmd_port(&mut self, leaf: &'static Leaf, value: i64) {
        if let Some(port) = self.parse_port(leaf, value) {
            self.config.control.ipc.cmd_port = port;
        }
    }

    fn consume_container_cgroup_root(&mut self, leaf: &'static Leaf, value: String) {
        let provenance = self.sources.provenance(leaf);
        self.config.shared.environment.container_roots.cgroup_root = ConfigValue::new(PathBuf::from(value), provenance);
    }

    fn consume_container_proc_root(&mut self, leaf: &'static Leaf, value: String) {
        let provenance = self.sources.provenance(leaf);
        self.config.shared.environment.container_roots.proc_root = ConfigValue::new(PathBuf::from(value), provenance);
    }

    fn consume_cri_connection_timeout(&mut self, leaf: &'static Leaf, value: i64) {
        if let Some(timeout) = self.parse_timeout_secs(leaf, value) {
            self.config.shared.environment.containerd.connection_timeout = timeout;
        }
    }

    fn consume_cri_query_timeout(&mut self, leaf: &'static Leaf, value: i64) {
        if let Some(timeout) = self.parse_timeout_secs(leaf, value) {
            self.config.shared.environment.containerd.query_timeout = timeout;
        }
    }

    fn consume_cri_socket_path(&mut self, leaf: &'static Leaf, value: String) {
        let provenance = self.sources.provenance(leaf);
        self.config.shared.environment.containerd.socket_path = ConfigValue::new(PathBuf::from(value), provenance);
    }

    fn consume_data_plane_api_listen_address(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.control.api_listen_address = value;
    }

    fn consume_data_plane_dogstatsd_aggregator_tag_filter_cache_capacity(&mut self, leaf: &'static Leaf, value: i64) {
        match usize::try_from(value) {
            Ok(capacity) => {
                self.config
                    .domains
                    .dogstatsd
                    .aggregation
                    .aggregator_tag_filter_cache_capacity = capacity;
            }
            Err(_) => self.record_error(TranslateError::new_with_message(
                leaf,
                "tag filter cache capacity must be greater than or equal to 0",
            )),
        }
    }

    fn consume_data_plane_dogstatsd_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.control.dogstatsd = value;
    }

    fn consume_data_plane_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.control.enabled = value;
    }

    fn consume_data_plane_experimental_otlp_proxy_agent_receiver_grpc_endpoint(
        &mut self, _leaf: &'static Leaf, value: String,
    ) {
        self.config.domains.otlp.proxy.grpc_endpoint = value;
    }

    fn consume_data_plane_experimental_otlp_proxy_agent_receiver_http_endpoint(
        &mut self, _leaf: &'static Leaf, value: String,
    ) {
        self.config.domains.otlp.proxy.http_endpoint = value;
    }

    fn consume_data_plane_experimental_otlp_proxy_logs(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.otlp.proxy.logs_enabled = value;
    }

    fn consume_data_plane_experimental_otlp_proxy_metrics(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.otlp.proxy.metrics_enabled = value;
    }

    fn consume_data_plane_experimental_otlp_proxy_traces(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.otlp.proxy.traces_enabled = value;
    }

    fn consume_data_plane_forwarder_max_idle_connections_per_host(&mut self, leaf: &'static Leaf, value: i64) {
        if self.sources.provenance(leaf) == Provenance::Explicit {
            match usize::try_from(value) {
                Ok(value) => self.config.shared.endpoints.forwarder.max_idle_connections_per_host = Some(value),
                Err(error) => self.record_error(TranslateError::new_with_context(
                    leaf,
                    "max idle connections must be greater than or equal to 0",
                    error,
                )),
            }
        }
    }

    fn consume_data_plane_log_file(&mut self, leaf: &'static Leaf, value: String) {
        let provenance = self.sources.provenance(leaf);
        self.config.control.logging.file = ConfigValue::new(value, provenance);
    }

    fn consume_data_plane_otlp_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.control.otlp = value;
    }

    fn consume_data_plane_remote_agent_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.control.remote_agent_enabled = value;
    }

    fn consume_data_plane_secure_api_listen_address(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.control.secure_api_listen_address = value;
    }

    fn consume_data_plane_serializer_zstd_compressor_level(&mut self, leaf: &'static Leaf, value: i64) {
        let provenance = self.sources.provenance(leaf);
        match i32::try_from(value) {
            Ok(value) => {
                self.config.shared.endpoints.compression.adp_zstd_level = ConfigValue::new(value, provenance);
            }
            Err(error) => self.record_error(TranslateError::new_with_context(
                leaf,
                "compressor level must be between -2147483648 and 2147483647",
                error,
            )),
        }
    }

    fn consume_data_plane_stop_timeout(&mut self, leaf: &'static Leaf, value: i64) {
        if self.sources.provenance(leaf) == Provenance::Explicit {
            match parse_seconds(leaf, value) {
                Ok(duration) => self.config.control.stop_timeout = Some(duration),
                Err(error) => self.record_error(error),
            }
        }
    }

    fn consume_data_plane_use_new_config_stream_endpoint(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.control.use_new_config_stream_endpoint = value;
    }

    fn consume_dd_url(&mut self, leaf: &'static Leaf, value: String) {
        // The Agent may send its default URL even when the operator configured only `site`; retain
        // the value and use provenance to decide whether it overrides `site`. Callers that choose
        // an endpoint independently of the translated configuration can pass it to
        // `EndpointConfiguration::new` without going through this translator.
        let provenance = self.sources.provenance(leaf);
        self.config.shared.endpoints.dd_url = ConfigValue::new(value, provenance);
    }

    fn consume_disable_file_logging(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.control.logging.disable_file_logging = value;
    }

    fn consume_dogstatsd_buffer_size(&mut self, leaf: &'static Leaf, value: i64) {
        // A negative buffer size is invalid and must be rejected.
        match usize::try_from(value) {
            Ok(buffer_size) => self.config.domains.dogstatsd.listeners.buffer_size = buffer_size,
            Err(_) => self.record_error(TranslateError::new_with_message(
                leaf,
                "buffer size must be greater than or equal to 0",
            )),
        }
    }

    fn consume_dogstatsd_capture_depth(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.domains.dogstatsd.listeners.capture_depth = value.max(0) as usize;
    }

    fn consume_dogstatsd_capture_path(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.domains.dogstatsd.listeners.capture_path = PathBuf::from(value);
    }

    fn consume_dogstatsd_context_expiry_seconds(&mut self, leaf: &'static Leaf, value: i64) {
        // A negative expiry is invalid and must be rejected.
        match u64::try_from(value) {
            Ok(expiry_seconds) => self.config.domains.dogstatsd.aggregation.context_expiry_seconds = expiry_seconds,
            Err(_) => self.record_error(TranslateError::new_with_message(
                leaf,
                "context expiry seconds must be greater than or equal to 0",
            )),
        }
    }

    fn consume_dogstatsd_disable_verbose_logs(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.debug_log.disable_verbose_logs = value;
    }

    fn consume_dogstatsd_entity_id_precedence(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.origin.entity_id_precedence = value;
    }

    fn consume_dogstatsd_eol_required(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.dogstatsd.listeners.eol_required = value;
    }

    fn consume_dogstatsd_expiry_seconds(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.domains.dogstatsd.aggregation.counter_expiry_seconds = Some(value.max(0) as u64);
    }

    fn consume_dogstatsd_flush_incomplete_buckets(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.aggregation.flush_open_windows = value;
    }

    fn consume_dogstatsd_log_file(&mut self, leaf: &'static Leaf, value: String) {
        if self.sources.provenance(leaf) == Provenance::Explicit
            && !value.is_empty()
            && value != "${log_path}/dogstatsd_info/dogstatsd-stats.log"
        {
            self.config.domains.dogstatsd.debug_log.log_file = Some(PathBuf::from(value));
        }
    }

    fn consume_dogstatsd_log_file_max_rolls(&mut self, leaf: &'static Leaf, value: i64) {
        match usize::try_from(value) {
            Ok(max_rolls) => self.config.domains.dogstatsd.debug_log.log_file_max_rolls = max_rolls,
            Err(_) => self.record_error(TranslateError::new_with_message(
                leaf,
                "log file max rolls must be greater than or equal to 0",
            )),
        }
    }

    fn consume_dogstatsd_log_file_max_size(&mut self, leaf: &'static Leaf, value: String) {
        match parse_byte_size(leaf, &value) {
            Ok(size) => self.config.domains.dogstatsd.debug_log.log_file_max_size = size,
            Err(error) => self.record_error(error),
        }
    }

    fn consume_dogstatsd_logging_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.debug_log.logging_enabled = value;
    }

    fn consume_dogstatsd_mapper_cache_size(&mut self, leaf: &'static Leaf, value: i64) {
        match usize::try_from(value) {
            Ok(cache_size) => self.config.domains.dogstatsd.mapper.cache_size = cache_size,
            Err(_) => self.record_error(TranslateError::new_with_message(
                leaf,
                "mapper cache size must be greater than or equal to 0",
            )),
        }
    }

    fn consume_dogstatsd_mapper_profiles(&mut self, leaf: &'static Leaf, value: Vec<serde_json::Value>) {
        let mut profiles = Vec::with_capacity(value.len());
        for (index, raw) in value.into_iter().enumerate() {
            match parse_mapper_profile(leaf, raw) {
                Ok(profile) => profiles.push(profile),
                Err(error) => {
                    // Like the Datadog Agent, profiles that can't be parsed disable metric mapping, rather than
                    // failing the configuration: DogStatsD keeps running, with metrics passing through unmapped.
                    // https://github.com/DataDog/datadog-agent/blob/e02f16838240688a60db91d6b99cd8fbecbd9750/comp/dogstatsd/server/impl/server.go#L915-L924
                    warn!("Could not parse {}: {}", leaf.key, error.with_entry(index));
                    self.config.domains.dogstatsd.mapper.profiles = Vec::new();
                    return;
                }
            }
        }
        self.config.domains.dogstatsd.mapper.profiles = profiles;
    }

    fn consume_dogstatsd_metrics_stats_enable(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.debug_log.metrics_stats_enable = value;
    }

    fn consume_dogstatsd_no_aggregation_pipeline(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.aggregation.no_aggregation_pipeline = value;
    }

    fn consume_dogstatsd_non_local_traffic(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.listeners.non_local_traffic = value;
    }

    fn consume_dogstatsd_origin_detection(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.origin.detection = value;
    }

    fn consume_dogstatsd_origin_detection_client(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.origin.detection_client = value;
    }

    fn consume_dogstatsd_pipe_name(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.domains.dogstatsd.listeners.pipe_name = non_empty(value);
    }

    fn consume_dogstatsd_port(&mut self, leaf: &'static Leaf, value: i64) {
        if let Some(port) = self.parse_port(leaf, value) {
            self.config.domains.dogstatsd.listeners.port = port;
        }
    }

    fn consume_dogstatsd_queue_size(&mut self, leaf: &'static Leaf, value: i64) {
        match usize::try_from(value) {
            Ok(queue_size) => self.config.domains.dogstatsd.listeners.queue_size = queue_size,
            Err(_) => self.record_error(TranslateError::new_with_message(
                leaf,
                "queue size must be greater than or equal to 0",
            )),
        }
    }

    fn consume_dogstatsd_set_timing_unit(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.listeners.set_timing_unit = value;
    }

    fn consume_dogstatsd_so_rcvbuf(&mut self, leaf: &'static Leaf, value: i64) {
        // A negative receive buffer size is invalid and must be rejected.
        match usize::try_from(value) {
            Ok(so_rcvbuf) => self.config.domains.dogstatsd.listeners.so_rcvbuf = so_rcvbuf,
            Err(_) => self.record_error(TranslateError::new_with_message(
                leaf,
                "socket receive buffer size must be greater than or equal to 0",
            )),
        }
    }

    fn consume_dogstatsd_socket(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.domains.dogstatsd.listeners.socket = non_empty(value);
    }

    fn consume_dogstatsd_stream_log_too_big(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.listeners.stream_log_too_big = value;
    }

    fn consume_dogstatsd_require_listener(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.listeners.require_listener = value;
    }

    fn consume_dogstatsd_stream_socket(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.domains.dogstatsd.listeners.stream_socket = non_empty(value);
    }

    fn consume_dogstatsd_string_interner_size(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.domains.dogstatsd.contexts.string_interner_size = value.max(0) as u64;
    }

    fn consume_dogstatsd_tag_cardinality(&mut self, leaf: &'static Leaf, value: String) {
        // The Agent's tagger doesn't reject an unknown value. It logs a warning and uses `low`.
        self.config.domains.dogstatsd.origin.tag_cardinality = value.parse().unwrap_or_else(|error| {
            warn!(
                config_key = leaf.key,
                "Failed to parse dogstatsd tag cardinality, defaulting to low: {error}"
            );
            OriginTagCardinality::Low
        });
    }

    fn consume_dogstatsd_tags(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.dogstatsd.tags = value;
    }

    fn consume_dogstatsd_windows_pipe_security_descriptor(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.domains.dogstatsd.listeners.windows_pipe_security_descriptor = value;
    }

    fn consume_dogstatsd_workers_count(&mut self, leaf: &'static Leaf, value: i64) {
        match usize::try_from(value) {
            Ok(worker_count) => self.config.domains.dogstatsd.listeners.workers_count = worker_count,
            Err(_) => self.record_error(TranslateError::new_with_message(
                leaf,
                "worker count must be greater than or equal to 0",
            )),
        }
    }

    fn consume_ecs_deployment_mode(&mut self, leaf: &'static Leaf, value: String) {
        // The Agent doesn't reject an unknown value. It reads it as no sidecar, as it reads `auto`.
        self.config.shared.static_tags.ecs_deployment_mode = value.parse().unwrap_or_else(|error| {
            warn!(%error, "Invalid `{}`; using `auto`.", leaf.key);
            EcsDeploymentMode::Auto
        });
    }

    fn consume_enable_payloads_events(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.enable_payloads.events = value;
    }

    fn consume_enable_payloads_series(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.enable_payloads.series = value;
    }

    fn consume_enable_payloads_service_checks(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.enable_payloads.service_checks = value;
    }

    fn consume_enable_payloads_sketches(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.enable_payloads.sketches = value;
    }

    fn consume_env(&mut self, leaf: &'static Leaf, value: String) {
        // The trace environment falls back to the `env:` global tags only when this key is unset, so
        // an explicit empty value must stay distinguishable from the schema default.
        let configured = self.sources.provenance(leaf) == Provenance::Explicit;
        self.config.domains.traces.env = configured.then_some(value);
    }

    fn consume_eks_fargate(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.static_tags.eks_fargate = value;
    }

    fn consume_expected_tags_duration(&mut self, _leaf: &'static Leaf, value: Duration) {
        self.config.shared.tags.expected_tags_duration = value;
    }

    fn consume_experimental_metrics_endpoint_routing_metric_allowlist(
        &mut self, _leaf: &'static Leaf, value: HashMap<String, Vec<String>>,
    ) {
        self.config.domains.metrics_endpoint_routing.metric_allowlists = value;
    }

    fn consume_experimental_metrics_endpoint_routing_metric_prefix_allowlist(
        &mut self, _leaf: &'static Leaf, value: HashMap<String, Vec<String>>,
    ) {
        self.config.domains.metrics_endpoint_routing.metric_prefix_allowlists = value;
    }

    fn consume_extra_tags(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.shared.tags.extra_tags = value;
    }

    fn consume_forwarder_apikey_validation_interval(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.shared.endpoints.forwarder.apikey_validation_interval = value;
    }

    fn consume_forwarder_backoff_base(&mut self, leaf: &'static Leaf, value: f64) {
        // TODO(#2580): the minimum is a literal here; the schema should carry it, ideally as a
        // mechanical validation
        let value = if value <= 0.0 {
            let default = DatadogConfiguration::schema_defaults().forwarder_backoff_base;
            warn!("`{}` is not positive ({value}); using {default}.", leaf.key);
            default
        } else {
            value
        };

        match Duration::try_from_secs_f64(value) {
            Ok(_) => self.config.shared.endpoints.forwarder.backoff_base = value,
            Err(error) => self.record_error(TranslateError::new_with_context(
                leaf,
                "must be a number of seconds that fits in a duration",
                error,
            )),
        }
    }

    fn consume_forwarder_backoff_factor(&mut self, leaf: &'static Leaf, value: f64) {
        // TODO(#2580): the minimum is a literal here; the schema should carry it, ideally as a
        // mechanical validation
        if value < 2.0 {
            let default = DatadogConfiguration::schema_defaults().forwarder_backoff_factor;
            warn!("`{}` is less than 2 ({value}); using {default}.", leaf.key);
            self.config.shared.endpoints.forwarder.backoff_factor = default;
        } else {
            self.config.shared.endpoints.forwarder.backoff_factor = value;
        }
    }

    fn consume_forwarder_backoff_max(&mut self, leaf: &'static Leaf, value: f64) {
        // TODO(#2580): the minimum is a literal here; the schema should carry it, ideally as a
        // mechanical validation
        let value = if value <= 0.0 {
            let default = DatadogConfiguration::schema_defaults().forwarder_backoff_max;
            warn!("`{}` is not positive ({value}); using {default}.", leaf.key);
            default
        } else {
            value
        };

        if let Err(error) = Duration::try_from_secs_f64(value) {
            self.record_error(TranslateError::new_with_context(
                leaf,
                "must be a number of seconds that fits in a duration",
                error,
            ));
        } else if value < self.config.shared.endpoints.forwarder.backoff_base {
            self.record_error(TranslateError::new_with_message(
                leaf,
                "must be greater than or equal to `forwarder_backoff_base`",
            ));
        } else {
            self.config.shared.endpoints.forwarder.backoff_max = value;
        }
    }

    fn consume_forwarder_connection_reset_interval(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.shared.endpoints.forwarder.connection_reset_interval = value.max(0) as u64;
    }

    fn consume_forwarder_flush_to_disk_mem_ratio(&mut self, _leaf: &'static Leaf, value: f64) {
        self.config.shared.endpoints.forwarder.flush_to_disk_mem_ratio = value;
    }

    fn consume_forwarder_high_prio_buffer_size(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.shared.endpoints.forwarder.high_prio_buffer_size = value.max(0) as usize;
    }

    fn consume_forwarder_http_protocol(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.forwarder.http_protocol = match value.as_str() {
            "http1" => ForwarderHttpProtocol::Http1,
            _ => ForwarderHttpProtocol::Auto,
        };
    }

    fn consume_forwarder_max_concurrent_requests(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.shared.endpoints.forwarder.max_concurrent_requests = value.max(0) as usize;
    }

    fn consume_forwarder_num_workers(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.shared.endpoints.forwarder.num_workers = value.max(0) as usize;
    }

    fn consume_forwarder_outdated_file_in_days(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.shared.endpoints.forwarder.outdated_file_in_days = value.max(0) as u32;
    }

    fn consume_forwarder_recovery_interval(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.shared.endpoints.forwarder.recovery_interval = value.max(0) as u32;
    }

    fn consume_forwarder_recovery_reset(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.forwarder.recovery_reset = value;
    }

    fn consume_forwarder_retry_queue_capacity_time_interval_sec(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config
            .shared
            .endpoints
            .forwarder
            .retry_queue_capacity_time_interval_sec = value.max(0) as u64;
    }

    fn consume_forwarder_retry_queue_max_size(&mut self, leaf: &'static Leaf, value: i64) {
        // This deprecated key's schema default is `0`, which is also a value an operator can set, so
        // only provenance distinguishes the two.
        let provenance = self.sources.provenance(leaf);
        self.config.shared.endpoints.forwarder.retry_queue_max_size = ConfigValue::new(value.max(0) as u64, provenance);
    }

    fn consume_forwarder_retry_queue_payloads_max_size(&mut self, leaf: &'static Leaf, value: i64) {
        let provenance = self.sources.provenance(leaf);
        self.config.shared.endpoints.forwarder.retry_queue_payloads_max_size =
            ConfigValue::new(value.max(0) as u64, provenance);
    }

    fn consume_forwarder_stop_timeout(&mut self, leaf: &'static Leaf, value: i64) {
        // The schema explicitly says this value is denominated in seconds. We disambiguate here at
        // the earliest possible opportunity.
        match parse_seconds(leaf, value) {
            Ok(duration) => self.config.shared.endpoints.forwarder.stop_timeout = duration,
            Err(e) => self.record_error(e),
        }
    }

    fn consume_forwarder_stop_wait_for_inflight(&mut self, leaf: &'static Leaf, value: bool) {
        // Unless the key is set, ADP waits, as datadog-agent #59666 proposes for the Agent. Otherwise the shutdown
        // cancels a final flush that is already in flight.
        let explicit = self.sources.provenance(leaf) == Provenance::Explicit;
        self.config.shared.endpoints.forwarder.stop_wait_for_inflight = !explicit || value;
    }

    fn consume_forwarder_storage_max_disk_ratio(&mut self, _leaf: &'static Leaf, value: f64) {
        self.config.shared.endpoints.forwarder.storage_max_disk_ratio = value;
    }

    fn consume_forwarder_storage_max_size_in_bytes(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.shared.endpoints.forwarder.storage_max_size_in_bytes = value.max(0) as u64;
    }

    fn consume_forwarder_storage_path(&mut self, _leaf: &'static Leaf, value: String) {
        if !value.is_empty() && value != "${run_path}/transactions_to_retry" {
            self.config.shared.endpoints.forwarder.storage_path = PathBuf::from(value);
        }
    }

    fn consume_forwarder_timeout(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.shared.endpoints.forwarder.timeout = value.max(0) as u64;
    }

    fn consume_histogram_aggregates(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.shared.metrics_encoding.histogram.aggregates = value;
    }

    fn consume_histogram_copy_to_distribution(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.metrics_encoding.histogram.copy_to_distribution = value;
    }

    fn consume_histogram_copy_to_distribution_prefix(&mut self, _leaf: &'static Leaf, value: String) {
        self.config
            .shared
            .metrics_encoding
            .histogram
            .copy_to_distribution_prefix = value;
    }

    fn consume_histogram_percentiles(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.shared.metrics_encoding.histogram.percentiles = value;
    }

    fn consume_hostname(&mut self, leaf: &'static Leaf, value: String) {
        let provenance = self.sources.provenance(leaf);
        self.config.shared.environment.hostname = ConfigValue::new(value, provenance);
    }

    fn consume_ipc_address(&mut self, leaf: &'static Leaf, value: String) {
        // The deprecated `ipc_address` only takes precedence over `cmd_host` when it's explicitly set: the Core Agent
        // streams it at its default even when only `cmd_host` is configured. See `consume_cmd_host`.
        if self.sources.provenance(leaf) == Provenance::Explicit {
            // Matches the warning the Datadog Agent logs when it uses `ipc_address`.
            warn!("{} is deprecated, use {} instead", leaf.key, leaves::CMD_HOST.key);
            self.config.control.ipc.cmd_host = value;
        }
    }

    fn consume_ipc_cert_file_path(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.control.ipc.ipc_cert_file_path = PathBuf::from(value);
    }

    fn consume_kubernetes_kubelet_nodename(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.static_tags.kubernetes_kubelet_nodename = value;
    }

    fn consume_log_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        // Like the Datadog Agent, the deprecated `log_enabled` enables the logs agent alongside `logs_enabled`, so
        // either key being `true` is enough, whichever order they're read in.
        self.config.control.logs_enabled |= value;
    }

    fn consume_log_file_max_rolls(&mut self, leaf: &'static Leaf, value: i64) {
        match usize::try_from(value) {
            Ok(max_rolls) => self.config.control.logging.file_max_rolls = max_rolls,
            Err(_) => self.record_error(TranslateError::new_with_message(
                leaf,
                "log file max rolls must be greater than or equal to 0",
            )),
        }
    }

    fn consume_log_file_max_size(&mut self, leaf: &'static Leaf, value: String) {
        let provenance = self.sources.provenance(leaf);
        match parse_byte_size(leaf, &value) {
            Ok(size) => self.config.control.logging.file_max_size = ConfigValue::new(size, provenance),
            Err(error) => self.record_error(error),
        }
    }

    fn consume_log_format_json(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.control.logging.format_json = value;
    }

    fn consume_log_format_rfc3339(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.control.logging.format_rfc3339 = value;
    }

    fn consume_log_level(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.control.logging.level = value;
    }

    fn consume_log_payloads(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.metrics_encoding.log_payloads = value;
    }

    fn consume_log_to_console(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.control.logging.to_console = value;
    }

    fn consume_log_to_syslog(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.control.logging.to_syslog = value;
    }

    fn consume_logs_config_api_key(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.logs.api_key = value;
    }

    fn consume_logs_config_batch_max_concurrent_send(&mut self, leaf: &'static Leaf, value: i64) {
        // The Agent holds 0 in this key to mean `DefaultBatchMaxConcurrentSend`, and reads a negative value as 0 with a
        // warning.
        self.config.domains.logs.sender.max_concurrent_sends = match non_positive_as_zero(leaf, value) {
            0 => DEFAULT_LOGS_MAX_CONCURRENT_SENDS,
            sends => sends as usize,
        };
    }

    fn consume_logs_config_batch_max_content_size(&mut self, leaf: &'static Leaf, value: i64) {
        self.config.domains.logs.batcher.max_content_size =
            greater_than_zero_or_default(leaf, value, DEFAULT_LOGS_BATCH_MAX_CONTENT_SIZE);
    }

    fn consume_logs_config_batch_max_size(&mut self, leaf: &'static Leaf, value: i64) {
        self.config.domains.logs.batcher.max_size =
            greater_than_zero_or_default(leaf, value, DEFAULT_LOGS_BATCH_MAX_SIZE);
    }

    fn consume_logs_config_batch_wait(&mut self, leaf: &'static Leaf, value: f64) {
        // Like the Agent's `batchWait`, read a value outside 0.1 to 10 seconds as the default.
        self.config.domains.logs.batcher.wait = if (0.1..=10.0).contains(&value) {
            Duration::from_secs_f64(value)
        } else {
            warn!(
                config_key = leaf.key,
                value,
                default = DEFAULT_LOGS_BATCH_WAIT.as_secs_f64(),
                "Value is outside 0.1 to 10 seconds. Using the default."
            );
            DEFAULT_LOGS_BATCH_WAIT
        };
    }

    fn consume_logs_config_compression_kind(&mut self, leaf: &'static Leaf, value: String) {
        // Like the Agent's `compressionKind`, read an unknown kind as the default.
        self.config.domains.logs.compression.kind = value.parse().unwrap_or_else(|error| {
            warn!(config_key = leaf.key, %error, "Using the default of `zstd`.");
            CompressionKind::default()
        });
    }

    fn consume_logs_config_compression_level(&mut self, _leaf: &'static Leaf, value: i64) {
        // The Agent's gzip compressor reads a level under 0 as 0, and a level over 9 as 9.
        self.config.domains.logs.compression.gzip_level = value.clamp(0, 9) as i32;
    }

    fn consume_logs_config_connection_reset_interval(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.domains.logs.sender.connection_reset_interval = non_negative_secs(value);
    }

    fn consume_logs_config_dd_url(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.logs.dd_url = value;
    }

    fn consume_logs_config_dev_mode_no_ssl(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.logs.dev_mode_no_ssl = value;
    }

    fn consume_logs_config_http_protocol(&mut self, leaf: &'static Leaf, value: String) {
        self.config.domains.logs.sender.http_protocol = match value.as_str() {
            "http1" => ForwarderHttpProtocol::Http1,
            "auto" => ForwarderHttpProtocol::Auto,
            _ => {
                warn!(config_key = leaf.key, ?value, "Invalid HTTP protocol. Using `auto`.");
                ForwarderHttpProtocol::Auto
            }
        };
    }

    fn consume_logs_config_http_timeout(&mut self, _leaf: &'static Leaf, value: i64) {
        // Like Go's `http.Client`, a timeout of 0 or less means no timeout.
        self.config.domains.logs.sender.http_timeout = non_negative_secs(value);
    }

    fn consume_logs_config_logs_dd_url(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.logs.logs_dd_url = value;
    }

    fn consume_logs_config_logs_no_ssl(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.logs.logs_no_ssl = value;
    }

    fn consume_logs_config_sender_backoff_base(&mut self, leaf: &'static Leaf, value: f64) {
        let default = DatadogConfiguration::schema_defaults().logs_config.sender_backoff_base;
        self.config.domains.logs.sender.backoff.base = positive_secs(leaf, value, default);
    }

    fn consume_logs_config_sender_backoff_factor(&mut self, leaf: &'static Leaf, value: f64) {
        self.config.domains.logs.sender.backoff.factor = if value >= 2.0 {
            value
        } else {
            let default = DatadogConfiguration::schema_defaults()
                .logs_config
                .sender_backoff_factor;
            warn!(
                config_key = leaf.key,
                value, default, "Value is less than 2. Using the default."
            );
            default
        };
    }

    fn consume_logs_config_sender_backoff_max(&mut self, leaf: &'static Leaf, value: f64) {
        let default = DatadogConfiguration::schema_defaults().logs_config.sender_backoff_max;
        self.config.domains.logs.sender.backoff.max = positive_secs(leaf, value, default);
    }

    fn consume_logs_config_sender_recovery_interval(&mut self, leaf: &'static Leaf, value: i64) {
        self.config.domains.logs.sender.backoff.recovery_interval = if value > 0 {
            u32::try_from(value).unwrap_or(u32::MAX)
        } else {
            let default = DatadogConfiguration::schema_defaults()
                .logs_config
                .sender_recovery_interval;
            warn!(
                config_key = leaf.key,
                value, default, "Value isn't greater than 0. Using the default."
            );
            u32::try_from(default).unwrap_or(u32::MAX)
        };
    }

    fn consume_logs_config_sender_recovery_reset(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.logs.sender.backoff.recovery_reset = value;
    }

    fn consume_logs_config_use_compression(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.logs.compression.enabled = value;
    }

    fn consume_logs_config_use_v2_api(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.logs.sender.use_v2_api = value;
    }

    fn consume_logs_config_zstd_compression_level(&mut self, _leaf: &'static Leaf, value: i64) {
        // The zstd library clamps the level to the range it supports.
        self.config.domains.logs.compression.zstd_level = value.clamp(i32::MIN.into(), i32::MAX.into()) as i32;
    }

    fn consume_logs_config_processing_rules(&mut self, leaf: &'static Leaf, value: serde_json::Value) {
        // The Agent only reads the rules when its logs agent runs. `control.logs_enabled` may not be set yet, since
        // `logs_enabled` is consumed after this key, so read the keys that enable the logs agent directly.
        if !(self.datadog.logs_enabled || self.datadog.log_enabled) {
            return;
        }
        match parse_processing_rules(leaf, value) {
            Ok(rules) => self.config.domains.logs.processing_rules = rules,
            Err(error) => self.record_error(error),
        }
    }

    fn consume_logs_config_tag_filters(&mut self, _leaf: &'static Leaf, value: serde_json::Value) {
        // Like the processing rules, the Agent only reads the filters when its logs agent runs. ADP decodes them when it
        // starts the logs pipeline, so that a value that doesn't decode is logged rather than failing translation.
        if self.datadog.logs_enabled || self.datadog.log_enabled {
            self.config.domains.logs.tag_filters = value;
        }
    }

    fn consume_logs_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        // See `consume_log_enabled`.
        self.config.control.logs_enabled |= value;
    }

    fn consume_metric_filterlist(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.dogstatsd.metric_filter.values = value;
    }

    fn consume_metric_filterlist_match_prefix(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.metric_filter.match_prefix = value;
    }

    fn consume_metric_filterlist_prefix(
        &mut self, _leaf: &'static Leaf, value: Vec<serde_json::Map<String, serde_json::Value>>,
    ) {
        self.config.domains.dogstatsd.metric_filter.prefix_rules = metric_prefix_rules(&value);
    }

    fn consume_metric_tag_filterlist(&mut self, leaf: &'static Leaf, value: Vec<serde_json::Value>) {
        let mut entries = Vec::with_capacity(value.len());
        for (index, raw) in value.into_iter().enumerate() {
            match parse_tag_filter_entry(leaf, raw) {
                Ok(entry) => entries.push(entry),
                Err(error) => self.record_error(error.with_entry(index)),
            }
        }
        self.config.domains.dogstatsd.tag_filterlist = entries;
    }

    fn consume_min_tls_version(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.tls.min_tls_version = value;
    }

    fn consume_tls_handshake_timeout(&mut self, _leaf: &'static Leaf, value: Duration) {
        self.config.shared.endpoints.tls.handshake_timeout = value;
    }

    fn consume_multi_region_failover_api_key(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.domains.multi_region_failover.api_key = non_empty_trimmed(value);
    }

    fn consume_multi_region_failover_dd_url(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.domains.multi_region_failover.dd_url = non_empty_trimmed(value);
    }

    fn consume_multi_region_failover_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.multi_region_failover.enabled = value;
    }

    fn consume_multi_region_failover_failover_apm(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.multi_region_failover.apm_failover = value;
    }

    fn consume_multi_region_failover_failover_metrics(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.multi_region_failover.metric_mirroring.enabled = value;
    }

    fn consume_multi_region_failover_metric_allowlist(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.multi_region_failover.metric_mirroring.allowlist = value;
    }

    fn consume_multi_region_failover_site(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.domains.multi_region_failover.site = non_empty_trimmed(value);
    }

    fn consume_no_proxy_nonexact_match(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.proxy.no_proxy_nonexact_match = value;
    }

    fn consume_observability_pipelines_worker_metrics_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.opw_intake.enabled = value;
    }

    fn consume_observability_pipelines_worker_logs_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.logs.opw_intake.enabled = value;
    }

    fn consume_observability_pipelines_worker_logs_url(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.logs.opw_intake.url = value;
    }

    fn consume_observability_pipelines_worker_metrics_url(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.opw_intake.url = value;
    }

    fn consume_observability_pipelines_worker_metrics_use_v3_api_series(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.opw_intake.use_v3_series = value;
    }

    fn consume_observability_pipelines_worker_traces_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.traces.opw_intake.enabled = value;
    }

    fn consume_observability_pipelines_worker_traces_url(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.traces.opw_intake.url = value.trim().to_string();
    }

    fn consume_origin_detection_unified(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.origin.unified = value;
    }

    fn consume_otelcollector_gateway_mode(&mut self, leaf: &'static Leaf, value: serde_json::Value) {
        // A value that isn't a boolean must not stop ADP at startup, so the key is read as written and cast here: a
        // value that can't be cast to a boolean reads as `false`. The warning leaves out the value: it can be any
        // structure, and a misplaced section could hold secrets.
        let mode = cast_to_bool(&value).unwrap_or_else(|| {
            warn!(
                config_key = leaf.key,
                "Invalid value for `{}`. Expected a boolean; using `false`.", leaf.key
            );
            false
        });
        self.config.domains.traces.otel_gateway_mode = mode;
    }

    fn consume_otlp_config_debug_verbosity(&mut self, leaf: &'static Leaf, value: String) {
        // The schema default is `basic`, which would turn the output on for every user, so only a configured value
        // counts. A section declared without a `verbosity` is indistinguishable from an unset one, and stays off.
        if self.sources.provenance(leaf) != Provenance::Explicit {
            return;
        }

        // An unrecognized value leaves the output off and doesn't stop ADP from starting: this is an optional
        // diagnostic setting, and a translation error would fail the whole configuration.
        match value.parse::<DebugVerbosity>() {
            Ok(verbosity) => self.config.domains.otlp.debug.verbosity = verbosity,
            Err(error) => warn!(%error, "Invalid `{}`; OTLP debug output stays off.", leaf.key),
        }
    }

    fn consume_otlp_config_logs_batch_flush_timeout(&mut self, _leaf: &'static Leaf, value: String) {
        self.otlp_logs_batch.flush_timeout = value;
    }

    fn consume_otlp_config_logs_batch_max_size(&mut self, _leaf: &'static Leaf, value: i64) {
        self.otlp_logs_batch.max_size = value;
    }

    fn consume_otlp_config_logs_batch_min_size(&mut self, _leaf: &'static Leaf, value: i64) {
        self.otlp_logs_batch.min_size = value;
    }

    fn consume_otlp_config_logs_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.otlp.receiver.logs_enabled = value;
    }

    fn consume_otlp_config_logs_infra_attributes_tags_as_ddtags(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.otlp.logs.tags_as_ddtags = value;
    }

    fn consume_otlp_config_metrics_delta_ttl(&mut self, leaf: &'static Leaf, value: i64) {
        if value <= 0 {
            self.record_error(TranslateError::new_with_message(leaf, "time to live must be positive"));
            return;
        }
        match parse_seconds(leaf, value) {
            Ok(ttl) => self.config.domains.otlp.metrics.delta_ttl = ttl,
            Err(error) => self.record_error(error),
        }
    }

    fn consume_otlp_config_metrics_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.otlp.receiver.metrics_enabled = value;
    }

    fn consume_otlp_config_metrics_histograms_mode(&mut self, leaf: &'static Leaf, value: String) {
        match value.parse::<HistogramMode>() {
            Ok(mode) => self.config.domains.otlp.metrics.histogram_mode = mode,
            Err(error) => self.record_error(TranslateError::new_with_context(
                leaf,
                "expected `nobuckets`, `counters`, or `distributions`",
                error,
            )),
        }
    }

    fn consume_otlp_config_metrics_histograms_send_aggregation_metrics(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.otlp.metrics.send_histogram_aggregations = value;
    }

    fn consume_otlp_config_metrics_infra_attributes_as_tags(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.otlp.metrics.infra_attributes_as_tags = value;
    }

    fn consume_otlp_config_metrics_resource_attributes_as_tags(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.otlp.metrics.resource_attributes_as_tags = value;
    }

    fn consume_otlp_config_metrics_instrumentation_scope_metadata_as_tags(
        &mut self, _leaf: &'static Leaf, value: bool,
    ) {
        self.config.domains.otlp.metrics.instrumentation_scope_metadata_as_tags = value;
    }

    fn consume_otlp_config_metrics_sums_cumulative_monotonic_mode(&mut self, leaf: &'static Leaf, value: String) {
        match value.parse::<CumulativeMonotonicMode>() {
            Ok(mode) => self.config.domains.otlp.metrics.sums.cumulative_monotonic_mode = mode,
            Err(error) => self.record_error(TranslateError::new_with_context(
                leaf,
                "expected `to_delta` or `raw_value`",
                error,
            )),
        }
    }

    fn consume_otlp_config_metrics_sums_initial_cumulative_monotonic_value(
        &mut self, leaf: &'static Leaf, value: String,
    ) {
        match value.parse::<InitialCumulativeMonotonicValue>() {
            Ok(mode) => self.config.domains.otlp.metrics.sums.initial_cumulative_monotonic_value = mode,
            Err(error) => self.record_error(TranslateError::new_with_context(
                leaf,
                "expected `auto`, `drop`, or `keep`",
                error,
            )),
        }
    }

    fn consume_otlp_config_metrics_summaries_mode(&mut self, leaf: &'static Leaf, value: String) {
        match value.parse::<SummaryMode>() {
            Ok(mode) => self.config.domains.otlp.metrics.summaries.mode = mode,
            Err(error) => self.record_error(TranslateError::new_with_context(
                leaf,
                "expected `gauges` or `noquantiles`",
                error,
            )),
        }
    }

    fn consume_otlp_config_metrics_tag_cardinality(&mut self, leaf: &'static Leaf, value: String) {
        // The Agent's OTLP ingest never rejects this key: it uses `low` for a value it can't parse. Do the same, rather
        // than fail the whole configuration.
        self.config.domains.otlp.metrics.tag_cardinality = value.parse().unwrap_or_else(|error| {
            warn!(
                config_key = leaf.key,
                "Failed to parse OTLP metrics tag cardinality, defaulting to low: {error}"
            );
            OriginTagCardinality::Low
        });
    }

    fn consume_otlp_config_metrics_tags(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.domains.otlp.metrics.tags = value;
    }

    fn consume_otlp_config_receiver_protocols_grpc_endpoint(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.domains.otlp.receiver.grpc.endpoint = value;
    }

    fn consume_otlp_config_receiver_protocols_grpc_max_recv_msg_size_mib(&mut self, _leaf: &'static Leaf, value: i64) {
        // A configured `0` selects grpc-go's built-in limit; carry the effective value in the model.
        let mib = value.max(0) as u64;
        self.config.domains.otlp.receiver.grpc.max_recv_msg_size_mib = if mib == 0 {
            DEFAULT_GRPC_MAX_RECV_MSG_SIZE_MIB
        } else {
            mib
        };
    }

    fn consume_otlp_config_receiver_protocols_grpc_transport(&mut self, leaf: &'static Leaf, value: String) {
        match value.parse::<GrpcTransport>() {
            Ok(transport) => self.config.domains.otlp.receiver.grpc.transport = transport,
            Err(error) => self.record_error(TranslateError::new_with_context(
                leaf,
                "expected `tcp` or `unix`",
                error,
            )),
        }
    }

    fn consume_otlp_config_receiver_protocols_grpc_max_concurrent_streams(&mut self, leaf: &'static Leaf, value: i64) {
        match u32::try_from(value) {
            Ok(v) => self.config.domains.otlp.receiver.grpc.max_concurrent_streams = v,
            Err(_) => self.record_error(TranslateError::new_with_message(
                leaf,
                "max concurrent streams must be between 0 and 4294967295",
            )),
        }
    }

    fn consume_otlp_config_receiver_protocols_grpc_keepalive_server_parameters_max_connection_age(
        &mut self, _leaf: &'static Leaf, value: std::time::Duration,
    ) {
        self.config.domains.otlp.receiver.grpc.keepalive.max_connection_age = value;
    }

    fn consume_otlp_config_receiver_protocols_grpc_keepalive_server_parameters_max_connection_age_grace(
        &mut self, _leaf: &'static Leaf, value: std::time::Duration,
    ) {
        self.config
            .domains
            .otlp
            .receiver
            .grpc
            .keepalive
            .max_connection_age_grace = value;
    }

    fn consume_otlp_config_receiver_protocols_grpc_keepalive_server_parameters_time(
        &mut self, _leaf: &'static Leaf, value: std::time::Duration,
    ) {
        self.config.domains.otlp.receiver.grpc.keepalive.time = resolve_keepalive_time(value);
    }

    fn consume_otlp_config_receiver_protocols_grpc_keepalive_server_parameters_timeout(
        &mut self, _leaf: &'static Leaf, value: std::time::Duration,
    ) {
        self.config.domains.otlp.receiver.grpc.keepalive.timeout = resolve_keepalive_timeout(value);
    }

    fn consume_otlp_config_receiver_protocols_grpc_tls_ca_file(&mut self, _leaf: &'static Leaf, value: Option<String>) {
        self.config.domains.otlp.receiver.grpc.tls.ca_file = value.unwrap_or_default();
    }

    fn consume_otlp_config_receiver_protocols_grpc_tls_cert_file(
        &mut self, _leaf: &'static Leaf, value: Option<String>,
    ) {
        self.config.domains.otlp.receiver.grpc.tls.cert_file = value.unwrap_or_default();
    }

    fn consume_otlp_config_receiver_protocols_grpc_tls_key_file(
        &mut self, _leaf: &'static Leaf, value: Option<String>,
    ) {
        self.config.domains.otlp.receiver.grpc.tls.key_file = value.unwrap_or_default();
    }

    fn consume_otlp_config_receiver_protocols_http_endpoint(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.domains.otlp.receiver.http.endpoint = value;
    }

    fn consume_otlp_config_receiver_protocols_http_cors_allowed_headers(
        &mut self, _leaf: &'static Leaf, value: Vec<String>,
    ) {
        self.config.domains.otlp.receiver.http.cors.allowed_headers = value;
    }

    fn consume_otlp_config_receiver_protocols_http_cors_allowed_origins(
        &mut self, _leaf: &'static Leaf, value: Vec<String>,
    ) {
        self.config.domains.otlp.receiver.http.cors.allowed_origins = value;
    }

    fn consume_otlp_config_receiver_protocols_http_cors_exposed_headers(
        &mut self, _leaf: &'static Leaf, value: Vec<String>,
    ) {
        self.config.domains.otlp.receiver.http.cors.exposed_headers = value;
    }

    fn consume_otlp_config_receiver_protocols_http_cors_max_age(&mut self, leaf: &'static Leaf, value: Option<i64>) {
        if let Some(v) = value {
            match u64::try_from(v) {
                Ok(max_age) => self.config.domains.otlp.receiver.http.cors.max_age = max_age,
                Err(error) => self.record_error(TranslateError::new_with_context(
                    leaf,
                    "max age must be greater than or equal to 0",
                    error,
                )),
            }
        }
    }

    fn consume_otlp_config_receiver_protocols_http_max_request_body_size(&mut self, leaf: &'static Leaf, value: i64) {
        if value < 0 {
            self.record_error(TranslateError::new_with_message(
                leaf,
                "max request body size must be greater than or equal to 0",
            ));
        } else {
            self.config.domains.otlp.receiver.http.max_request_body_size = value as u64;
        }
    }

    fn consume_otlp_config_receiver_protocols_http_tls_ca_file(&mut self, _leaf: &'static Leaf, value: Option<String>) {
        self.config.domains.otlp.receiver.http.tls.ca_file = value.unwrap_or_default();
    }

    fn consume_otlp_config_receiver_protocols_http_tls_cert_file(
        &mut self, _leaf: &'static Leaf, value: Option<String>,
    ) {
        self.config.domains.otlp.receiver.http.tls.cert_file = value.unwrap_or_default();
    }

    fn consume_otlp_config_receiver_protocols_http_tls_key_file(
        &mut self, _leaf: &'static Leaf, value: Option<String>,
    ) {
        self.config.domains.otlp.receiver.http.tls.key_file = value.unwrap_or_default();
    }

    fn consume_otlp_config_traces_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.otlp.traces.enabled = value;
    }

    fn consume_otlp_config_traces_infra_attributes_container_tag_promotion(
        &mut self, leaf: &'static Leaf, value: String,
    ) {
        // The Agent leaves an empty value unset, and its processor then uses `off`:
        // https://github.com/DataDog/datadog-agent/blob/db8040201d3/comp/otelcol/otlp/map_provider.go#L42-L47
        let mode = if value.is_empty() { "off" } else { &value };
        match mode.parse::<ContainerTagPromotion>() {
            Ok(mode) => self.config.domains.otlp.traces.container_tag_promotion = mode,
            Err(error) => {
                self.record_error(TranslateError::new_with_context(
                    leaf,
                    "expected `off`, `duplicate`, or `rename`",
                    error,
                ));
            }
        }
    }

    fn consume_otlp_config_traces_infra_attributes_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.otlp.traces.infra_attributes_enabled = value;
    }

    fn consume_otlp_config_traces_internal_port(&mut self, leaf: &'static Leaf, value: i64) {
        match u16::try_from(value) {
            Ok(port) => self.config.domains.otlp.traces.internal_port = port,
            Err(error) => self.record_error(TranslateError::new_with_context(
                leaf,
                "port must be between 0 and 65535",
                error,
            )),
        }
    }

    fn consume_otlp_config_traces_probabilistic_sampler_sampling_percentage(
        &mut self, _leaf: &'static Leaf, value: f64,
    ) {
        self.config
            .domains
            .otlp
            .traces
            .probabilistic_sampler_sampling_percentage = value;
    }

    fn consume_otlp_config_traces_span_name_as_resource_name(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.otlp.traces.span_name_as_resource_name = value;
    }

    fn consume_otlp_config_traces_span_name_remappings(
        &mut self, _leaf: &'static Leaf, value: HashMap<String, String>,
    ) {
        self.config.domains.otlp.traces.span_name_remappings = value;
    }

    fn consume_provider_kind(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.static_tags.provider_kind = value;
    }

    fn consume_tags(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.shared.tags.tags = value;
    }

    fn consume_proxy_http(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.proxy.http = value;
    }

    fn consume_proxy_https(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.proxy.https = value;
    }

    fn consume_proxy_no_proxy(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.shared.endpoints.proxy.no_proxy = value;
    }

    fn consume_remote_configuration_apm_sampling_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.remote_configuration.apm_sampling_enabled = value;
    }

    fn consume_remote_configuration_apm_semantics_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.remote_configuration.apm_semantics_enabled = value;
    }

    fn consume_remote_configuration_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.remote_configuration.enabled = value;
    }

    fn consume_run_path(&mut self, leaf: &'static Leaf, value: String) {
        // In the vendored schema, run_path is defaulted to the placeholder ${run_path}. ADP treats the
        // placeholder as unset. The schema default is the placeholder whenever no input sets
        // `run_path`, which is normal, so only a placeholder that an input set explicitly is worth a
        // warning.
        if value == "${run_path}" {
            if self.sources.provenance(leaf) == Provenance::Explicit {
                warn!(
                    "`{}` contains the unresolved schema placeholder '${{run_path}}'. Treating it as unset.",
                    leaf.key
                );
            }
            self.config.shared.run_path = None;
        } else if value.is_empty() {
            self.config.shared.run_path = None;
        } else {
            self.config.shared.run_path = Some(PathBuf::from(value))
        }
    }

    fn consume_secret_backend_command(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.secrets.backend_command = non_empty_trimmed(value);
    }

    fn consume_secret_refresh_on_api_key_failure_interval(&mut self, leaf: &'static Leaf, value: i64) {
        // A negative interval is not an error the Core Agent reports, and it means the same thing as
        // no interval at all, so clamp rather than reporting an error.
        if value < 0 {
            warn!("`{}` is negative ({value}). Treating it as 0 (disabled).", leaf.key);
        }

        self.config.shared.secrets.refresh_on_api_key_failure_interval = value.max(0) as u64;
    }

    fn consume_serializer_compressor_kind(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.compression.compressor_kind = value;
    }

    fn consume_serializer_experimental_use_v3_api_compression_level(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.shared.metrics_encoding.v3_api.compression_level = value as i32;
    }

    fn consume_serializer_experimental_use_v3_api_sketches_beta_route(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.metrics_encoding.v3_api.sketches.beta_route = value;
    }

    fn consume_serializer_experimental_use_v3_api_sketches_shadow_sample_rate(
        &mut self, leaf: &'static Leaf, value: f64,
    ) {
        // Core defaults to disabled; ADP samples validation traffic unless an input sets the rate explicitly.
        self.config.shared.metrics_encoding.v3_api.sketches.shadow_sample_rate =
            if self.sources.provenance(leaf) == Provenance::Explicit {
                value
            } else {
                DEFAULT_SKETCH_SHADOW_SAMPLE_RATE
            };
    }

    fn consume_serializer_experimental_use_v3_api_sketches_shadow_sites(
        &mut self, _leaf: &'static Leaf, value: Vec<String>,
    ) {
        self.config.shared.metrics_encoding.v3_api.sketches.shadow_sites = value;
    }

    fn consume_serializer_experimental_use_v3_api_sketches_endpoints(
        &mut self, _leaf: &'static Leaf, value: Vec<String>,
    ) {
        self.config.shared.metrics_encoding.v3_api.sketches.endpoints = value;
    }

    fn consume_serializer_experimental_use_v3_api_sketches_max_compressed_payload_size(
        &mut self, _leaf: &'static Leaf, value: i64,
    ) {
        self.config
            .shared
            .metrics_encoding
            .v3_api
            .sketches
            .max_compressed_payload_size = value.max(0) as usize;
    }

    fn consume_serializer_experimental_use_v3_api_sketches_max_points_per_payload(
        &mut self, _leaf: &'static Leaf, value: i64,
    ) {
        self.config
            .shared
            .metrics_encoding
            .v3_api
            .sketches
            .max_points_per_payload = value.max(0) as usize;
    }

    fn consume_serializer_experimental_use_v3_api_sketches_max_uncompressed_payload_size(
        &mut self, _leaf: &'static Leaf, value: i64,
    ) {
        self.config
            .shared
            .metrics_encoding
            .v3_api
            .sketches
            .max_uncompressed_payload_size = value.max(0) as usize;
    }

    fn consume_serializer_max_payload_size(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.shared.metrics_encoding.max_payload_size = value.max(0) as usize;
    }

    fn consume_serializer_max_series_payload_size(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.shared.metrics_encoding.max_series_payload_size = value.max(0) as usize;
    }

    fn consume_serializer_max_series_points_per_payload(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.shared.metrics_encoding.max_series_points_per_payload = value.max(0) as usize;
    }

    fn consume_serializer_max_series_uncompressed_payload_size(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.shared.metrics_encoding.max_series_uncompressed_payload_size = value.max(0) as usize;
    }

    fn consume_serializer_max_uncompressed_payload_size(&mut self, _leaf: &'static Leaf, value: i64) {
        self.config.shared.metrics_encoding.max_uncompressed_payload_size = value.max(0) as usize;
    }

    fn consume_serializer_zstd_compressor_level(&mut self, leaf: &'static Leaf, value: i64) {
        // ADP keeps its own default of 3 unless an operator asked for the Agent's level, and only
        // provenance separates a configured 1 from the schema default of 1, because drive delivers the
        // key either way. `Compression::effective_zstd_level` applies the precedence.
        let provenance = self.sources.provenance(leaf);
        match i32::try_from(value) {
            Ok(value) => {
                self.config.shared.endpoints.compression.agent_zstd_level = ConfigValue::new(value, provenance);
            }
            Err(error) => self.record_error(TranslateError::new_with_context(
                leaf,
                "compressor level must be between -2147483648 and 2147483647",
                error,
            )),
        }
    }

    fn consume_serverless_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.traces.serverless_enabled = value;
    }

    fn consume_site(&mut self, leaf: &'static Leaf, value: String) {
        let provenance = self.sources.provenance(leaf);
        self.config.shared.endpoints.site = ConfigValue::new(value, provenance);
    }

    fn consume_skip_ssl_validation(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.tls.skip_ssl_validation = value;
    }

    fn consume_sslkeylogfile(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.tls.sslkeylogfile = value;
    }

    fn consume_statsd_forward_host(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.domains.dogstatsd.listeners.forward_host = non_empty(value);
    }

    fn consume_statsd_forward_port(&mut self, leaf: &'static Leaf, value: i64) {
        if let Some(port) = self.parse_port(leaf, value) {
            self.config.domains.dogstatsd.listeners.forward_port = port;
        }
    }

    fn consume_statsd_metric_namespace(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.domains.dogstatsd.prefix_filter.metric_namespace = value;
    }

    fn consume_statsd_metric_namespace_blacklist(&mut self, _leaf: &'static Leaf, value: Vec<String>) {
        self.config.domains.dogstatsd.prefix_filter.metric_namespace_blocklist = value;
    }

    fn consume_syslog_rfc(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.control.logging.syslog_rfc = value;
    }

    fn consume_syslog_uri(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.control.logging.syslog_uri = value;
    }

    fn consume_telemetry_dogstatsd_origin(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.telemetry.origin_breakdown = value;
    }

    fn consume_telemetry_offlinereporter_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.domains.dogstatsd.telemetry.offline_reporter.enabled = value;
    }

    fn consume_telemetry_offlinereporter_heartbeat_interval(&mut self, _leaf: &'static Leaf, value: Duration) {
        // A zero interval turns the offline reporter off.
        self.config
            .domains
            .dogstatsd
            .telemetry
            .offline_reporter
            .heartbeat_interval = value;
    }

    fn consume_use_proxy_for_cloud_metadata(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.proxy.use_proxy_for_cloud_metadata = value;
    }

    fn consume_use_v2_api_series(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.metrics_encoding.use_v2_series_api = value;
    }

    fn consume_use_v3_api_series_enabled(&mut self, leaf: &'static Leaf, value: String) {
        self.config.shared.metrics_encoding.v3_series_mode = parse_v3_series_mode(leaf, &value);
    }

    fn consume_use_v3_api_series_endpoints(&mut self, leaf: &'static Leaf, value: HashMap<String, String>) {
        self.config.shared.metrics_encoding.v3_series_endpoint_modes = value
            .into_iter()
            .map(|(endpoint, mode)| (endpoint, parse_v3_series_mode(leaf, &mode)))
            .collect();
    }

    fn consume_vector_metrics_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.vector_intake.enabled = value;
    }

    fn consume_vector_logs_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.logs.vector_intake.enabled = value;
    }

    fn consume_vector_logs_url(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.logs.vector_intake.url = value;
    }

    fn consume_vector_metrics_url(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.vector_intake.url = value;
    }

    fn consume_vector_metrics_use_v3_api_series(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.vector_intake.use_v3_series = value;
    }

    fn consume_vector_traces_enabled(&mut self, _leaf: &'static Leaf, value: bool) {
        self.config.shared.endpoints.traces.vector_intake.enabled = value;
    }

    fn consume_vector_traces_url(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.shared.endpoints.traces.vector_intake.url = value.trim().to_string();
    }

    fn consume_vsock_addr(&mut self, _leaf: &'static Leaf, value: String) {
        self.config.control.ipc.vsock_addr = value;
    }

    fn translate_errors(&mut self) -> Vec<TranslateError> {
        std::mem::take(&mut self.errors)
    }
}

/// A helper to parse values in the schema that are denominated in seconds (per documentation) but
/// represented as i64 values.
fn parse_seconds(leaf: &'static Leaf, value: i64) -> Result<Duration> {
    let seconds = u64::try_from(value).map_err(|e| {
        TranslateError::new_with_context(leaf, "number of seconds must be greater than or equal to 0", e)
    })?;
    Ok(Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::error::Error as _;
    use std::fmt;
    use std::path::PathBuf;
    use std::time::Duration;

    use agent_data_plane_config::defaults::DEFAULT_ZSTD_COMPRESSOR_LEVEL;
    use agent_data_plane_config::domains::{
        dogstatsd::{MetricFilter, MetricPrefixRule, OriginTagCardinality},
        logs::{
            Batcher, Compression, CompressionKind, EffectiveCompression, ProcessingRuleEntry, ProcessingRules,
            SourceMatch,
        },
        otlp::{
            CumulativeMonotonicMode, DebugVerbosity, InitialCumulativeMonotonicValue, SummaryMode, DEFAULT_DELTA_TTL,
            DEFAULT_GRPC_MAX_RECV_MSG_SIZE_MIB,
        },
        traces::{ApmFeature, ApmMode, SqlObfuscationMode, TagFilter},
    };
    use agent_data_plane_config::shared::{EcsDeploymentMode, V3SeriesMode};
    use agent_data_plane_config::{ConfigValue, SalukiConfiguration};
    use datadog_agent_config::{apply_datadog_env_vars, leaves, DatadogConfiguration, TranslateErrors};
    use saluki_config::dynamic::{ConfigSetting, Provenance as StreamProvenance};
    use serde_json::{json, Value};

    use super::{DatadogTranslator, DEFAULT_SKETCH_SHADOW_SAMPLE_RATE};
    use crate::compatibility::log_capture;
    use crate::saluki_only::SalukiOnly;
    use crate::source::SourceTree;

    /// Returns the text of the cause of the only error in `errors`.
    #[track_caller]
    fn only_cause(errors: &TranslateErrors) -> String {
        let errors: Vec<_> = errors.into_iter().collect();
        let [error] = errors[..] else {
            panic!("expected one error, got {errors:?}");
        };
        error
            .source()
            .expect("the error should keep the parser's error as its cause")
            .to_string()
    }

    /// Translates `sources`, treating every value it supplies as one an input set explicitly.
    ///
    /// This is the local file and environment: a value is present only because someone set it.
    fn translate_explicit(sources: Value) -> (SalukiConfiguration, Option<TranslateErrors>) {
        translate_sources(&SourceTree::all_explicit(sources))
    }

    /// Translates a configuration producer's `(key, value, provenance)` settings.
    ///
    /// Use this when a test turns on whether the producer was given a value or supplied its own
    /// default, which is what the Datadog Agent's configuration stream distinguishes.
    fn translate_stream(
        settings: &[(&str, Value, StreamProvenance)],
    ) -> (SalukiConfiguration, Option<TranslateErrors>) {
        let settings: Vec<_> = settings
            .iter()
            .map(|(key, value, provenance)| ConfigSetting::new(*key, value.clone(), *provenance))
            .collect();

        translate_sources(&SourceTree::from_settings(&settings))
    }

    #[test]
    fn sketch_shadow_sampling_uses_the_adp_default_unless_explicit() {
        let key = "serializer_experimental_use_v3_api.sketches.shadow_sample_rate";
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none(), "{errors:?}");
        assert_eq!(
            config.shared.metrics_encoding.v3_api.sketches.shadow_sample_rate,
            DEFAULT_SKETCH_SHADOW_SAMPLE_RATE
        );

        // A streamed Core default must not disable ADP sampling; an explicit zero must still opt out.
        for (value, provenance, expected) in [
            (0.0, StreamProvenance::Default, DEFAULT_SKETCH_SHADOW_SAMPLE_RATE),
            (0.001, StreamProvenance::Default, DEFAULT_SKETCH_SHADOW_SAMPLE_RATE),
            (0.0, StreamProvenance::Explicit, 0.0),
            (0.5, StreamProvenance::Explicit, 0.5),
            (-1.0, StreamProvenance::Explicit, -1.0),
        ] {
            let (config, errors) = translate_stream(&[(key, json!(value), provenance)]);
            assert!(errors.is_none(), "{errors:?}");
            assert_eq!(
                config.shared.metrics_encoding.v3_api.sketches.shadow_sample_rate,
                expected
            );
        }
    }

    #[test]
    fn disable_rare_sampler_never_changes_enable_rare_sampler() {
        let enable = "apm_config.enable_rare_sampler";
        let disable = "apm_config.disable_rare_sampler";
        let setting = |key, value| (key, json!(value), StreamProvenance::Explicit);

        for enabled in [true, false] {
            for disabled in [true, false] {
                let enable_setting = setting(enable, enabled);
                let disable_setting = setting(disable, disabled);

                // Settings from a file, which has no order.
                let (config, errors) = translate_explicit(
                    json!({ "apm_config": { "enable_rare_sampler": enabled, "disable_rare_sampler": disabled } }),
                );
                assert!(errors.is_none(), "{errors:?}");
                assert_eq!(config.domains.traces.enable_rare_sampler, enabled);

                // Settings from a stream, in either order.
                for settings in [
                    [enable_setting.clone(), disable_setting.clone()],
                    [disable_setting, enable_setting],
                ] {
                    let (config, errors) = translate_stream(&settings);
                    assert!(errors.is_none(), "{errors:?}");
                    assert_eq!(
                        config.domains.traces.enable_rare_sampler, enabled,
                        "enable_rare_sampler: {enabled}, disable_rare_sampler: {disabled}"
                    );
                }
            }
        }

        // Alone, the deprecated key leaves the sampler off.
        for disabled in [true, false] {
            let (config, errors) = translate_explicit(json!({ "apm_config": { "disable_rare_sampler": disabled } }));
            assert!(errors.is_none(), "{errors:?}");
            assert!(!config.domains.traces.enable_rare_sampler);
        }
    }

    /// Returns whether `config` records receiver TLS for the gRPC and HTTP protocols, in that order.
    fn receiver_tls_configured(config: &SalukiConfiguration) -> (bool, bool) {
        let receiver = &config.domains.otlp.receiver;
        (receiver.grpc.tls_configured, receiver.http.tls_configured)
    }

    /// Asserts that `actual` was set explicitly and holds `expected`.
    #[track_caller]
    fn assert_explicit<T, U>(actual: &ConfigValue<T>, expected: U)
    where
        T: fmt::Debug + PartialEq<U>,
        U: fmt::Debug,
    {
        assert!(actual.is_explicit(), "{actual:?} should be explicit");
        assert_eq!(actual.value, expected);
    }

    /// Asserts that nothing set `actual` and that it holds `expected` as its default.
    #[track_caller]
    fn assert_defaulted<T, U>(actual: &ConfigValue<T>, expected: U)
    where
        T: fmt::Debug + PartialEq<U>,
        U: fmt::Debug,
    {
        assert!(!actual.is_explicit(), "{actual:?} should be a default");
        assert_eq!(actual.value, expected);
    }

    /// Deserializes the Datadog source model from `sources` and drives the witness over it.
    fn translate_sources(sources: &SourceTree) -> (SalukiConfiguration, Option<TranslateErrors>) {
        let datadog: DatadogConfiguration =
            serde_json::from_value(sources.to_value()).expect("datadog source deserializes");

        DatadogTranslator::new(&datadog, sources).translate()
    }

    #[test]
    fn apm_config_replace_tags_transports_as_typed_rules() {
        let (config, errors) = translate_explicit(json!({
            "apm_config": {
                "replace_tags": [
                    { "name": "*", "pattern": "token=[A-Za-z0-9]+", "repl": "token=?" },
                    { "name": "resource.name", "pattern": "^POST /pay/", "repl": "POST /v1/payments/" }
                ]
            }
        }));
        assert!(errors.is_none(), "translation should succeed: {errors:?}");

        let traces = &config.domains.traces;
        assert_eq!(traces.replace_tags.len(), 2);
        assert_eq!(traces.replace_tags[0].name, "*");
        assert_eq!(traces.replace_tags[0].pattern, "token=[A-Za-z0-9]+");
        assert_eq!(traces.replace_tags[0].repl, "token=?");
        assert_eq!(traces.replace_tags[1].name, "resource.name");
        assert_eq!(traces.replace_tags[1].pattern, "^POST /pay/");
        assert_eq!(traces.replace_tags[1].repl, "POST /v1/payments/");
    }

    #[test]
    fn apm_config_replace_tags_accepts_json_string_and_missing_fields() {
        // The environment delivers the array as one JSON-encoded string; a missing rule field
        // reads as an empty string.
        let (config, errors) = translate_explicit(json!({
            "apm_config": {
                "replace_tags": "[{\"name\": \"http.url\", \"pattern\": \"p\"}]"
            }
        }));
        assert!(errors.is_none(), "translation should succeed: {errors:?}");

        let traces = &config.domains.traces;
        assert_eq!(traces.replace_tags.len(), 1);
        assert_eq!(traces.replace_tags[0].name, "http.url");
        assert_eq!(traces.replace_tags[0].pattern, "p");
        assert_eq!(traces.replace_tags[0].repl, "");
    }

    #[test]
    fn apm_config_replace_tags_ignores_all_rules_when_one_lacks_a_name_or_pattern() {
        // Matches the trace-agent, which logs these and runs with no replace rules. A null rule reads as an
        // empty map, and the trace-agent compares the decoded string, so an explicit empty value fails like a
        // missing one. The valid first rule shows that one bad rule discards them all.
        for bad_rule in [
            json!(null),
            json!({ "pattern": "p" }),
            json!({ "name": "", "pattern": "p" }),
            json!({ "name": "*", "pattern": "" }),
            json!({ "name": "*", "repl": "x" }),
        ] {
            let rules = json!([{ "name": "http.url", "pattern": "p" }, bad_rule]);
            let (config, errors) = translate_explicit(json!({ "apm_config": { "replace_tags": rules } }));
            assert!(errors.is_none(), "{rules} should not fail translation: {errors:?}");
            assert!(
                config.domains.traces.replace_tags.is_empty(),
                "{rules} should apply no rules"
            );
        }
    }

    #[test]
    fn apm_config_obfuscation_remove_stack_traces_translates() {
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none(), "translation should succeed: {errors:?}");
        assert!(!config.domains.traces.obfuscation.remove_stack_traces);

        let (config, errors) =
            translate_explicit(json!({ "apm_config": { "obfuscation": { "remove_stack_traces": true } } }));
        assert!(errors.is_none(), "translation should succeed: {errors:?}");
        assert!(config.domains.traces.obfuscation.remove_stack_traces);
    }

    #[test]
    fn otelcollector_gateway_mode_translates() {
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none(), "translation should succeed: {errors:?}");
        assert!(!config.domains.traces.otel_gateway_mode);

        for mode in [true, false] {
            let (config, errors) = translate_explicit(json!({ "otelcollector": { "gateway": { "mode": mode } } }));
            assert!(errors.is_none(), "translation should succeed: {errors:?}");
            assert_eq!(config.domains.traces.otel_gateway_mode, mode);
        }
    }

    #[test]
    fn otelcollector_gateway_mode_reads_a_value_that_is_not_a_boolean_as_false() {
        let cases = [
            (json!(true), true),
            (json!("true"), true),
            (json!(1), true),
            (json!("1"), true),
            (json!(false), false),
            (json!("false"), false),
            (json!(0), false),
            (json!(null), false),
            (json!(""), false),
            (json!("disabled"), false),
            (json!([true]), false),
            (json!({ "a": true }), false),
        ];
        for (mode, expected) in cases {
            let (config, errors) = translate_explicit(json!({ "otelcollector": { "gateway": { "mode": mode } } }));
            assert!(errors.is_none(), "translation should succeed for {mode}: {errors:?}");
            assert_eq!(config.domains.traces.otel_gateway_mode, expected, "for {mode}");
        }
    }

    #[test]
    fn apm_config_mode_keeps_only_edge_in_any_case() {
        let cases = [
            (json!({}), None),
            (json!({ "apm_config": { "mode": "" } }), None),
            (json!({ "apm_config": { "mode": "edge" } }), Some(ApmMode::Edge)),
            (json!({ "apm_config": { "mode": "EdGe" } }), Some(ApmMode::Edge)),
            (json!({ "apm_config": { "mode": "core" } }), None),
            (json!({ "apm_config": { "mode": ["edge"] } }), None),
            (json!({ "apm_config": { "mode": { "a": "b" } } }), None),
            (json!({ "apm_config": { "mode": 1 } }), None),
            (json!({ "apm_config": { "mode": true } }), None),
        ];
        for (sources, expected) in cases {
            let (config, errors) = translate_explicit(sources.clone());
            assert!(errors.is_none(), "translation should succeed for {sources}: {errors:?}");
            assert_eq!(config.domains.traces.mode, expected, "for {sources}");
        }
    }

    #[test]
    fn remote_configuration_keys_translate() {
        // Exercise non-default values and distinguish every pair of keys to catch swapped translations.
        for (enabled, sampling, semantics) in [(false, false, true), (false, true, false)] {
            let (config, errors) = translate_explicit(json!({
                "remote_configuration": {
                    "enabled": enabled,
                    "apm_sampling": { "enabled": sampling },
                    "apm_semantics": { "enabled": semantics }
                }
            }));
            assert!(errors.is_none(), "translation should succeed: {errors:?}");

            let rc = &config.domains.remote_configuration;
            assert_eq!(
                (rc.enabled, rc.apm_sampling_enabled, rc.apm_semantics_enabled),
                (enabled, sampling, semantics)
            );
        }
    }

    #[test]
    fn remote_configuration_keys_default_from_the_schema() {
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none(), "translation should succeed: {errors:?}");

        let rc = &config.domains.remote_configuration;
        assert!(rc.enabled);
        assert!(rc.apm_sampling_enabled);
        assert!(!rc.apm_semantics_enabled);
    }

    #[test]
    fn otlp_proxy_keys_translate() {
        // Set one signal at a time to catch swapped translations.
        for (logs, metrics, traces) in [(true, false, false), (false, true, false), (false, false, true)] {
            let (config, errors) = translate_explicit(json!({
                "data_plane": { "experimental": { "otlp": { "proxy": {
                    "logs": logs,
                    "metrics": metrics,
                    "traces": traces,
                    "agent_receiver_grpc_endpoint": "127.0.0.1:5000",
                    "agent_receiver_http_endpoint": "127.0.0.1:5001"
                }}}}
            }));
            assert!(errors.is_none(), "translation should succeed: {errors:?}");

            let proxy = &config.domains.otlp.proxy;
            assert_eq!(
                (proxy.logs_enabled, proxy.metrics_enabled, proxy.traces_enabled),
                (logs, metrics, traces)
            );
            assert_eq!(proxy.grpc_endpoint, "127.0.0.1:5000");
            assert_eq!(proxy.http_endpoint, "127.0.0.1:5001");
            assert!(proxy.enabled());
        }
    }

    #[test]
    fn otlp_proxy_keys_default_from_the_schema() {
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none(), "translation should succeed: {errors:?}");

        let proxy = &config.domains.otlp.proxy;
        assert!(!proxy.logs_enabled);
        assert!(!proxy.metrics_enabled);
        assert!(!proxy.traces_enabled);
        assert!(!proxy.enabled());
        assert_eq!(proxy.grpc_endpoint, "127.0.0.1:4319");
        assert_eq!(proxy.http_endpoint, "127.0.0.1:4320");
    }

    #[test]
    fn otlp_receiver_tls_is_configured_by_an_explicit_value_in_a_local_file() {
        // `cert_file` has a model field and `client_ca_file` has none, but either sets TLS up.
        for protocol in ["grpc", "http"] {
            for field in ["cert_file", "client_ca_file"] {
                let (config, errors) = translate_explicit(json!({
                    "otlp_config": { "receiver": { "protocols": { protocol: { "tls": { field: "/etc/tls.pem" } } } } }
                }));
                assert!(errors.is_none(), "translation should succeed: {errors:?}");
                assert_eq!(
                    receiver_tls_configured(&config),
                    (protocol == "grpc", protocol == "http"),
                    "{protocol} {field} should configure TLS for that protocol only"
                );
            }
        }
    }

    #[test]
    fn otlp_receiver_tls_is_configured_by_an_environment_variable() {
        let vars = [(
            "DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_GRPC_TLS_CERT_FILE".to_string(),
            "/etc/cert.pem".to_string(),
        )];
        let mut base = json!({});
        apply_datadog_env_vars(&mut base, vars, true).expect("environment variables decode");

        let (config, errors) = translate_explicit(base);
        assert!(errors.is_none(), "translation should succeed: {errors:?}");
        assert_eq!(receiver_tls_configured(&config), (true, false));
    }

    #[test]
    fn otlp_receiver_tls_is_configured_by_an_agent_setting_from_a_file() {
        // The Agent reports `source: file` for a value its configuration file set.
        let (config, errors) = translate_stream(&[(
            "otlp_config.receiver.protocols.http.tls.key_file",
            json!("/etc/key.pem"),
            StreamProvenance::Explicit,
        )]);
        assert!(errors.is_none(), "translation should succeed: {errors:?}");
        assert_eq!(receiver_tls_configured(&config), (false, true));
    }

    #[test]
    fn otlp_receiver_tls_is_not_configured_by_defaults() {
        // The Agent streams every key it knows, so its defaults must not count.
        let (config, errors) = translate_stream(&[
            (
                "otlp_config.receiver.protocols.grpc.tls.cert_file",
                json!(""),
                StreamProvenance::Default,
            ),
            (
                "otlp_config.receiver.protocols.http.tls.key_file",
                json!(""),
                StreamProvenance::Default,
            ),
        ]);
        assert!(errors.is_none(), "translation should succeed: {errors:?}");
        assert_eq!(receiver_tls_configured(&config), (false, false));

        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none(), "translation should succeed: {errors:?}");
        assert_eq!(receiver_tls_configured(&config), (false, false));
    }

    // This test pins intended behavior, not a gap. `detect_receiver_tls` gives the reason. A null section is
    // dropped while the local file loads. See `empty_otlp_receiver_tls_sections_are_not_configured` in
    // `loaded.rs`.
    #[test]
    fn otlp_receiver_tls_is_not_configured_by_an_empty_section() {
        let (config, errors) = translate_explicit(json!({
            "data_plane": { "experimental": { "otlp": { "proxy": { "logs": true } } } },
            "otlp_config": { "receiver": { "protocols": {
                "grpc": { "tls": {} },
                "http": { "tls": {} },
            } } }
        }));
        assert!(errors.is_none(), "translation should succeed: {errors:?}");
        assert!(config.domains.otlp.proxy.enabled());
        assert_eq!(receiver_tls_configured(&config), (false, false));
    }

    #[test]
    fn apm_config_features_and_probabilistic_hash_seed_translate() {
        let (config, errors) = translate_explicit(json!({
            "apm_config": {
                "features": ["probabilistic_sampler_full_trace_id", "unrelated_feature"],
                "probabilistic_sampler": { "hash_seed": 22 }
            }
        }));
        assert!(errors.is_none(), "translation should succeed: {errors:?}");

        let traces = &config.domains.traces;
        assert_eq!(traces.probabilistic_sampler.hash_seed, 22);
        assert_eq!(
            traces.features,
            [
                ApmFeature::ProbabilisticSamplerFullTraceId,
                ApmFeature::Other("unrelated_feature".to_owned()),
            ]
        );

        // Unset, both arrive at their schema defaults.
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        assert_eq!(config.domains.traces.probabilistic_sampler.hash_seed, 0);
        assert!(config.domains.traces.features.is_empty());
    }

    #[test]
    fn otlp_span_name_settings_translate_and_default_to_the_agent_defaults() {
        let (config, errors) = translate_explicit(json!({
            "otlp_config": {
                "traces": {
                    "span_name_as_resource_name": true,
                    "span_name_remappings": { "io.opentelemetry.javaagent.spring.client": "spring.client" }
                }
            }
        }));
        assert!(errors.is_none(), "translation should succeed: {errors:?}");

        let traces = &config.domains.otlp.traces;
        assert!(traces.span_name_as_resource_name);
        assert_eq!(
            traces.span_name_remappings,
            HashMap::from([(
                "io.opentelemetry.javaagent.spring.client".to_owned(),
                "spring.client".to_owned()
            )])
        );

        // Unset, both arrive at their schema defaults.
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        assert!(!config.domains.otlp.traces.span_name_as_resource_name);
        assert!(config.domains.otlp.traces.span_name_remappings.is_empty());
    }

    #[test]
    fn span_derived_primary_tags_and_serverless_enabled_translate_and_default_to_off() {
        let (config, errors) = translate_explicit(json!({
            "apm_config": { "span_derived_primary_tags": ["aas.site.name", "aas.resource.group"] },
            "serverless": { "enabled": true }
        }));
        assert!(errors.is_none(), "translation should succeed: {errors:?}");

        let traces = &config.domains.traces;
        assert_eq!(
            traces.span_derived_primary_tags,
            ["aas.site.name".to_owned(), "aas.resource.group".to_owned()]
        );
        assert!(traces.serverless_enabled);

        // Unset, both arrive at their schema defaults, and neither context applies the tags.
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        let traces = &config.domains.traces;
        assert!(traces.span_derived_primary_tags.is_empty());
        assert!(!traces.serverless_enabled);
        assert!(traces.effective_span_derived_primary_tags(true).is_empty());
    }

    #[test]
    fn span_derived_primary_tags_that_are_not_a_list_never_fail_translation() {
        // A deployment outside a serverless context ignores the setting, so a value that the trace-agent wouldn't read
        // as a list must translate. The Agent reads a string from a file as a JSON array of strings, else as its words
        // (`cast.ToStringSliceE`), and a value from the environment only as a JSON array (`ParseEnvJSON`).
        for (file, env, expected) in [
            (json!(["a.tag", "b.tag"]), "", vec!["a.tag", "b.tag"]),
            (json!("a.tag  b.tag"), "", vec!["a.tag", "b.tag"]),
            (json!(r#"["a.tag", "b.tag"]"#), "", vec!["a.tag", "b.tag"]),
            (json!(null), r#"["a.tag", "b.tag"]"#, vec!["a.tag", "b.tag"]),
            (json!(["file.tag"]), "a.tag b.tag", vec![]),
            (json!(r#"{"a": "b"}"#), "", vec![r#"{"a":"#, r#""b"}"#]),
            (json!({ "a": "b" }), "", vec![]),
            (json!(["a.tag", 1, null]), "", vec!["a.tag"]),
            (json!(null), "", vec![]),
        ] {
            let mut base = json!({ "apm_config": { "span_derived_primary_tags": file } });
            if !env.is_empty() {
                let vars = [("DD_APM_SPAN_DERIVED_PRIMARY_TAGS".to_string(), env.to_string())];
                apply_datadog_env_vars(&mut base, vars, true).expect("environment variables decode");
            }

            let (config, errors) = translate_explicit(base);
            assert!(errors.is_none(), "{file} {env:?}: {errors:?}");
            assert_eq!(
                config.domains.traces.span_derived_primary_tags, expected,
                "{file} {env:?}"
            );
        }
    }

    #[test]
    fn apm_config_extra_sample_rate_passes_explicit_values_and_defaults_to_one() {
        // Unset, the schema default of 0 must not pass through: the effective default is 1.0,
        // leaving every computed rate unchanged.
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        assert_eq!(config.domains.traces.extra_sample_rate, 1.0);

        // An explicitly set 0 is meaningful (keeps nothing from the adaptive samplers) and passes
        // through unchanged.
        let (config, errors) = translate_explicit(json!({
            "apm_config": { "extra_sample_rate": 0.0 }
        }));
        assert!(errors.is_none());
        assert_eq!(config.domains.traces.extra_sample_rate, 0.0);

        let (config, errors) = translate_explicit(json!({
            "apm_config": { "extra_sample_rate": 2.5 }
        }));
        assert!(errors.is_none());
        assert_eq!(config.domains.traces.extra_sample_rate, 2.5);
    }

    #[test]
    fn apm_config_bucket_size_seconds_sets_the_stats_bucket_duration() {
        const MAX: i64 = super::MAX_STATS_BUCKET_SECS as i64;
        let (explicit, default) = (StreamProvenance::Explicit, StreamProvenance::Default);

        // A value that the Agent can't use, or that doesn't fit an `i64`, reads as the default of 10 seconds.
        for (value, provenance, expected_secs) in [
            (None, explicit, 10),
            (Some(json!(10)), explicit, 10),
            (Some(json!(5)), explicit, 5),
            (Some(json!("30")), explicit, 30),
            (Some(json!(10)), default, 10),
            (Some(json!(0)), explicit, 10),
            (Some(json!(-1)), explicit, 10),
            (Some(json!(i64::MIN)), explicit, 10),
            (Some(json!(MAX)), explicit, MAX as u64),
            (Some(json!(MAX + 1)), explicit, 10),
            (Some(json!(i64::MAX)), explicit, 10),
            (Some(json!("9223372036854775808")), explicit, 10),
            (Some(json!(9223372036854775808_u64)), explicit, 10),
            (Some(json!(u64::MAX)), explicit, 10),
            (Some(json!("18446744073709551615")), explicit, 10),
            (Some(json!("-9223372036854775809")), explicit, 10),
        ] {
            let settings: Vec<_> = value
                .iter()
                .map(|value| ("apm_config.bucket_size_seconds", value.clone(), provenance))
                .collect();
            let (config, errors) = translate_stream(&settings);
            assert!(
                errors.is_none(),
                "{value:?} should not be a translation error: {errors:?}"
            );
            assert_eq!(
                config.domains.traces.stats_bucket_duration,
                Duration::from_secs(expected_secs),
                "{value:?}"
            );
        }
    }

    #[test]
    fn otlp_receiver_and_apm_probabilistic_sampling_percentages_translate_independently() {
        // Unset, the OTLP receiver keeps every trace while the APM probabilistic sampler stays disabled at 0%.
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        assert_eq!(
            config.domains.otlp.traces.probabilistic_sampler_sampling_percentage,
            100.0
        );
        assert!(!config.domains.traces.probabilistic_sampler.enabled);
        assert_eq!(config.domains.traces.probabilistic_sampler.sampling_percentage, 0.0);

        let (config, errors) = translate_explicit(json!({
            "otlp_config": { "traces": { "probabilistic_sampler": { "sampling_percentage": 25.0 } } },
            "apm_config": { "probabilistic_sampler": { "sampling_percentage": 40.0 } }
        }));
        assert!(errors.is_none());
        assert_eq!(
            config.domains.otlp.traces.probabilistic_sampler_sampling_percentage,
            25.0
        );
        assert_eq!(config.domains.traces.probabilistic_sampler.sampling_percentage, 40.0);
    }

    #[test]
    fn apm_config_enable_container_tags_buffer_defaults_to_true() {
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        assert!(config.domains.traces.enable_container_tags_buffer);

        let (config, errors) = translate_explicit(json!({ "apm_config": { "enable_container_tags_buffer": false } }));
        assert!(errors.is_none());
        assert!(!config.domains.traces.enable_container_tags_buffer);
    }

    #[test]
    fn apm_config_max_catalog_entries_translates_and_rejects_negative() {
        let (config, errors) = translate_explicit(json!({
            "apm_config": { "max_catalog_entries": 100 }
        }));
        assert!(errors.is_none());
        assert_eq!(config.domains.traces.max_catalog_entries, 100);

        // Unset arrives as 0, which the priority sampler's catalog reads as its default.
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        assert_eq!(config.domains.traces.max_catalog_entries, 0);

        let (_, errors) = translate_explicit(json!({
            "apm_config": { "max_catalog_entries": -1 }
        }));
        let errors = errors.expect("negative catalog size should record a translation error");
        assert!(errors.to_string().contains("apm_config.max_catalog_entries"));
    }

    #[test]
    fn deprecated_max_traces_per_second_supplies_target_when_current_key_unset() {
        // Only the deprecated key set: it supplies the target.
        let (config, errors) = translate_explicit(json!({
            "apm_config": { "max_traces_per_second": 100.0 }
        }));
        assert!(errors.is_none());
        assert_eq!(config.domains.traces.target_traces_per_second, 100.0);

        // Both keys set: the current key wins.
        let (config, errors) = translate_explicit(json!({
            "apm_config": {
                "target_traces_per_second": 50.0,
                "max_traces_per_second": 100.0
            }
        }));
        assert!(errors.is_none());
        assert_eq!(config.domains.traces.target_traces_per_second, 50.0);

        // Neither set: the shared default of 10.
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        assert_eq!(config.domains.traces.target_traces_per_second, 10.0);
    }

    #[test]
    fn out_of_range_probabilistic_hash_seed_records_translation_error() {
        // The sampler hashes the seed as four bytes, so values outside u32 are configuration
        // failures rather than clamps.
        for value in [-1, u32::MAX as i64 + 1] {
            let (_, errors) = translate_explicit(json!({
                "apm_config": { "probabilistic_sampler": { "hash_seed": value } }
            }));
            let errors = errors.unwrap_or_else(|| panic!("{value} should record a translation error"));
            assert!(errors
                .to_string()
                .contains("apm_config.probabilistic_sampler.hash_seed"));
        }
    }

    #[test]
    fn translate_small_map_through_witness_and_seed() {
        // A small raw Datadog source map exercising a scalar conversion, an enum parse, a
        // duration parse, and the raw endpoint inputs.
        let (mut config, errors) = translate_explicit(json!({
            "api_key": "abc",
            "dd_url": "https://custom.example.com",
            "dogstatsd_port": 9125,
            "dogstatsd_workers_count": 3,
            "dogstatsd_tag_cardinality": "high",
            "otlp_config": { "metrics": { "tag_cardinality": "orchestrator" } },
            "expected_tags_duration": "15s",
            "telemetry": { "dogstatsd_origin": true },
        }));

        // A small Saluki-only source setting one seeded field.
        let saluki_only: SalukiOnly = serde_json::from_value(json!({
            "dogstatsd_tcp_port": 8126,
        }))
        .expect("saluki-only source deserializes");
        saluki_only.seed(&mut config);
        assert!(errors.is_none());

        // Driven scalar conversion: i64 -> u16.
        assert_eq!(config.domains.dogstatsd.listeners.port, 9125);
        assert_eq!(config.domains.dogstatsd.listeners.workers_count, 3);
        // Driven enum parse.
        assert_eq!(
            config.domains.dogstatsd.origin.tag_cardinality,
            OriginTagCardinality::High
        );
        assert_eq!(
            config.domains.otlp.metrics.tag_cardinality,
            OriginTagCardinality::Orchestrator
        );
        // Driven `format: duration` parse: a Go duration string becomes a `Duration`.
        assert_eq!(config.shared.tags.expected_tags_duration, Duration::from_secs(15));
        // Driven bool in a nested Datadog section.
        assert!(config.domains.dogstatsd.telemetry.origin_breakdown);
        // Raw endpoint inputs: carried through without selecting a primary endpoint here.
        assert_eq!(config.shared.endpoints.api_key, "abc");
        assert_explicit(&config.shared.endpoints.dd_url, "https://custom.example.com");
        // Seeded Saluki-only field.
        assert_eq!(config.domains.dogstatsd.listeners.tcp_port, 8126);
    }

    #[test]
    fn offline_reporter_defaults_to_disabled_with_a_five_second_interval() {
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());

        let reporter = &config.domains.dogstatsd.telemetry.offline_reporter;
        assert!(!reporter.enabled);
        assert_eq!(reporter.heartbeat_interval, Duration::from_secs(5));
    }

    #[test]
    fn offline_reporter_reads_the_agent_keys() {
        let (config, errors) = translate_explicit(json!({
            "telemetry": { "offlinereporter": { "enabled": true } },
        }));
        assert!(errors.is_none());
        assert!(config.domains.dogstatsd.telemetry.offline_reporter.enabled);

        // The interval is a schema duration: a Go duration and bare nanoseconds both work.
        for (value, expected) in [
            ("2m30s", Duration::from_secs(150)),
            ("1000000000", Duration::from_secs(1)),
            ("0s", Duration::ZERO),
        ] {
            let (config, errors) = translate_explicit(json!({
                "telemetry": { "offlinereporter": { "heartbeat_interval": value } },
            }));
            assert!(errors.is_none());
            let interval = config.domains.dogstatsd.telemetry.offline_reporter.heartbeat_interval;
            assert_eq!(interval, expected, "{value}");
        }
    }

    #[test]
    fn offline_reporter_rejects_an_unreadable_heartbeat_interval() {
        // The schema declares the interval as a duration, so a value that isn't one fails the load, as for every
        // other duration setting.
        for value in ["not a duration", "-5s"] {
            let result = serde_json::from_value::<DatadogConfiguration>(json!({
                "telemetry": { "offlinereporter": { "heartbeat_interval": value } },
            }));
            assert!(result.is_err(), "{value}");
        }
    }

    #[test]
    fn basic_telemetry_container_tags_default_and_translation() {
        let defaulted: DatadogConfiguration = serde_json::from_value(json!({})).expect("datadog source deserializes");
        assert_eq!(
            serde_json::to_value(&defaulted).expect("source serializes")["basic_telemetry_add_container_tags"],
            false
        );

        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        assert_eq!(
            serde_json::to_value(&config).expect("typed configuration serializes")["shared"]["basic_telemetry"]
                ["add_container_tags"],
            false
        );

        let (config, errors) = translate_explicit(json!({
            "basic_telemetry_add_container_tags": true,
        }));
        assert!(errors.is_none());
        assert_eq!(
            serde_json::to_value(&config).expect("typed configuration serializes")["shared"]["basic_telemetry"]
                ["add_container_tags"],
            true
        );
    }

    #[test]
    fn negative_dogstatsd_workers_count_records_translation_error() {
        let (config, errors) = translate_explicit(json!({
            "dogstatsd_workers_count": -1,
        }));

        assert_eq!(config.domains.dogstatsd.listeners.workers_count, 0);
        let errors = errors.expect("negative worker count should record a translation error");
        assert!(errors.to_string().contains("dogstatsd_workers_count"));
        assert!(errors.to_string().contains("greater than or equal to 0"));
    }

    #[test]
    fn negative_dogstatsd_buffer_size_records_translation_error() {
        let (config, errors) = translate_explicit(json!({
            "dogstatsd_buffer_size": -1,
        }));

        // The invalid size is not applied, and the recorded error fails the strict startup gate rather
        // than leaving the source with a buffer that truncates every payload.
        assert_eq!(config.domains.dogstatsd.listeners.buffer_size, 0);
        let errors = errors.expect("negative buffer size should record a translation error");
        assert!(errors.to_string().contains("dogstatsd_buffer_size"));
        assert!(errors.to_string().contains("greater than or equal to 0"));
    }

    #[test]
    fn negative_dogstatsd_context_expiry_seconds_records_translation_error() {
        let (_, errors) = translate_explicit(json!({
            "dogstatsd_context_expiry_seconds": -1,
        }));

        let errors = errors.expect("a negative context expiry should record a translation error");
        assert!(errors.to_string().contains("dogstatsd_context_expiry_seconds"));
        assert!(errors.to_string().contains("greater than or equal to 0"));
    }

    #[test]
    fn dogstatsd_queue_size_defaults_to_the_schema_default_and_can_be_set() {
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        assert_eq!(config.domains.dogstatsd.listeners.queue_size, 1024);

        let (config, errors) = translate_explicit(json!({ "dogstatsd_queue_size": 4096 }));
        assert!(errors.is_none());
        assert_eq!(config.domains.dogstatsd.listeners.queue_size, 4096);
    }

    #[test]
    fn negative_dogstatsd_queue_size_records_translation_error() {
        let (_, errors) = translate_explicit(json!({ "dogstatsd_queue_size": -1 }));

        let errors = errors.expect("a negative queue size should record a translation error");
        assert!(errors.to_string().contains("dogstatsd_queue_size"));
        assert!(errors.to_string().contains("greater than or equal to 0"));
    }

    #[test]
    fn negative_dogstatsd_so_rcvbuf_records_translation_error() {
        let (config, errors) = translate_explicit(json!({
            "dogstatsd_so_rcvbuf": -1,
        }));

        // Zero is a meaningful value here, so the invalid size must not silently select the OS default.
        assert_eq!(config.domains.dogstatsd.listeners.so_rcvbuf, 0);
        let errors = errors.expect("a negative socket receive buffer size should record a translation error");
        assert!(errors.to_string().contains("dogstatsd_so_rcvbuf"));
        assert!(errors.to_string().contains("greater than or equal to 0"));
    }

    #[test]
    fn out_of_range_dogstatsd_ports_record_translation_errors() {
        for (key, value) in [
            ("dogstatsd_port", -1),
            ("dogstatsd_port", 70_000),
            ("statsd_forward_port", -1),
            ("statsd_forward_port", 70_000),
        ] {
            let (_, errors) = translate_explicit(json!({ key: value }));

            let errors = errors.unwrap_or_else(|| panic!("{key} = {value} should record a translation error"));
            assert!(errors.to_string().contains(key));
            assert!(errors.to_string().contains("between 0 and 65535"));
        }
    }

    #[test]
    fn apm_receiver_settings_translate_to_the_apm_domain() {
        let (config, errors) = translate_explicit(json!({
            "apm_config": {
                "receiver_port": 9126,
                "receiver_socket": "/tmp/apm.socket",
                "apm_non_local_traffic": true,
            },
        }));

        assert!(errors.is_none());
        let apm = &config.domains.apm;
        assert_eq!(apm.receiver_port, 9126);
        assert_eq!(apm.receiver_socket.as_deref(), Some("/tmp/apm.socket"));
        assert_explicit(&apm.non_local_traffic, true);
    }

    #[test]
    fn trace_agent_reported_settings_default_as_the_trace_agent_reads_them() {
        let (config, errors) = translate_explicit(json!({}));

        assert!(errors.is_none());
        let apm = &config.domains.apm;
        // The trace-agent reads `connection_limit` only when it is set, so its schema default of 2000 never applies.
        assert_eq!(apm.connection_limit, 0);
        assert_eq!(apm.receiver_timeout, 0);
        assert_eq!(apm.max_payload_size, 25 * 1024 * 1024);
        assert_eq!(apm.decoders, 0);
        assert_eq!(apm.decoder_timeout, 1000);
        assert_defaulted(&apm.max_memory, 5e8);
        assert_defaulted(&apm.max_cpu_percent, 50.0);
        assert!(apm.telemetry_enabled);

        let traces = &config.domains.traces;
        assert!(traces.filter_tags.require.is_empty() && traces.filter_tags.reject.is_empty());
        assert!(traces.filter_tags_regex.require.is_empty() && traces.filter_tags_regex.reject.is_empty());
        assert!(traces.ignore_resources.is_empty());
        let obfuscation = &traces.obfuscation;
        assert_eq!(obfuscation.sql_obfuscation_mode, SqlObfuscationMode::Default);
        assert!(!obfuscation.sql_exec_plan_enabled);
        assert!(!obfuscation.sql_exec_plan_normalize_enabled);
        assert!(!obfuscation.remove_stack_traces);
    }

    #[test]
    fn trace_agent_reported_settings_translate_when_set() {
        let (config, errors) = translate_explicit(json!({
            "apm_config": {
                "connection_limit": 100,
                "receiver_timeout": 7,
                "max_payload_size": 1024,
                "decoders": 3,
                "decoder_timeout": 250,
                "max_memory": 1e9,
                "max_cpu_percent": 200,
                "telemetry": { "enabled": false },
                "ignore_resources": ["GET /ping"],
                "sql_obfuscation_mode": "obfuscate_and_normalize",
                "obfuscation": {
                    "sql_exec_plan": { "enabled": true },
                    "sql_exec_plan_normalize": { "enabled": true },
                    "remove_stack_traces": true,
                },
            },
        }));

        assert!(errors.is_none());
        let apm = &config.domains.apm;
        assert_eq!(apm.connection_limit, 100);
        assert_eq!(apm.receiver_timeout, 7);
        assert_eq!(apm.max_payload_size, 1024);
        assert_eq!(apm.decoders, 3);
        assert_eq!(apm.decoder_timeout, 250);
        assert_explicit(&apm.max_memory, 1e9);
        assert_explicit(&apm.max_cpu_percent, 200.0);
        assert!(!apm.telemetry_enabled);

        let traces = &config.domains.traces;
        assert_eq!(traces.ignore_resources, ["GET /ping"]);
        let obfuscation = &traces.obfuscation;
        assert_eq!(
            obfuscation.sql_obfuscation_mode,
            SqlObfuscationMode::ObfuscateAndNormalize
        );
        assert!(obfuscation.sql_exec_plan_enabled);
        assert!(obfuscation.sql_exec_plan_normalize_enabled);
        assert!(obfuscation.remove_stack_traces);
    }

    #[test]
    fn negative_trace_agent_limits_recover_as_the_trace_agent_does() {
        // The trace-agent applies no connection limit and its default timeout for any value up to 0.
        let (config, errors) = translate_explicit(json!({
            "apm_config": { "connection_limit": -1, "receiver_timeout": -5, "decoders": -1, "decoder_timeout": -1 },
        }));
        assert!(errors.is_none());
        assert_eq!(config.domains.apm.connection_limit, 0);
        assert_eq!(config.domains.apm.receiver_timeout, 0);
        // A wait of up to 0 rejects a payload at once, whenever no decoder is free.
        assert_eq!(config.domains.apm.decoder_timeout, 0);
        // The trace-agent panics on a negative decoder count; ADP sizes the pool automatically instead.
        assert_eq!(config.domains.apm.decoders, 0);

        // A negative payload size has no recovery: the trace-agent would reject every request.
        let (_, errors) = translate_explicit(json!({ "apm_config": { "max_payload_size": -1 } }));
        let errors = errors.expect("a negative payload size should record a translation error");
        assert!(errors.to_string().contains("apm_config.max_payload_size"));
    }

    #[test]
    fn an_unknown_sql_obfuscation_mode_falls_back_to_the_default_obfuscator() {
        for features in [json!([]), json!(["sqllexer"])] {
            let (config, errors) = translate_explicit(json!({
                "apm_config": { "sql_obfuscation_mode": "typo", "features": features }
            }));
            assert!(errors.is_none());
            assert_eq!(
                config.domains.traces.obfuscation.sql_obfuscation_mode,
                SqlObfuscationMode::Legacy
            );
        }

        let (config, errors) = translate_explicit(json!({
            "apm_config": { "sql_obfuscation_mode": "", "features": ["sqllexer"] }
        }));
        assert!(errors.is_none());
        assert_eq!(
            config.domains.traces.obfuscation.sql_obfuscation_mode,
            SqlObfuscationMode::Default
        );
    }

    #[test]
    fn filter_tags_split_as_the_trace_agent_does() {
        let (config, errors) = translate_explicit(json!({
            "apm_config": {
                "filter_tags": {
                    "require": [" env : prod ", "team", "empty:", "url:http://a:b"],
                    "reject": ["debug:true"],
                },
                "filter_tags_regex": {
                    "require": ["env:^staging$", "service: ^web.* ", "any:"],
                    "reject": ["debug:^t", "key"],
                },
            },
        }));

        assert!(errors.is_none());
        let rule = |key: &str, value: Option<&str>| TagFilter {
            key: key.to_string(),
            value: value.map(str::to_string),
        };
        let traces = &config.domains.traces;
        assert_eq!(
            traces.filter_tags.require,
            [
                rule("env", Some("prod")),
                rule("team", None),
                rule("empty", None),
                rule("url", Some("http://a:b")),
            ]
        );
        assert_eq!(traces.filter_tags.reject, [rule("debug", Some("true"))]);
        // A regex rule for a key an exact rule in the same list has is dropped, and an empty pattern is kept.
        assert_eq!(
            traces.filter_tags_regex.require,
            [rule("service", Some("^web.*")), rule("any", Some(""))]
        );
        assert_eq!(traces.filter_tags_regex.reject, [rule("key", None)]);
    }

    #[test]
    fn apm_receiver_defaults_match_the_trace_agent() {
        let (config, errors) = translate_explicit(json!({}));

        assert!(errors.is_none());
        let apm = &config.domains.apm;
        assert_eq!(apm.receiver_port, 8126);
        assert!(!apm.non_local_traffic.value);
        // The socket default is platform-specific: on by default only where the trace-agent enables it.
        let expected_socket =
            cfg!(any(target_os = "linux", target_os = "aix")).then_some("/var/run/datadog/apm.socket");
        assert_eq!(apm.receiver_socket.as_deref(), expected_socket);
    }

    #[test]
    fn an_empty_apm_receiver_socket_disables_the_socket() {
        let (config, errors) = translate_explicit(json!({ "apm_config": { "receiver_socket": "" } }));

        assert!(errors.is_none());
        assert_eq!(config.domains.apm.receiver_socket, None);
    }

    #[test]
    fn out_of_range_apm_receiver_ports_record_translation_errors() {
        for value in [-1, 70_000] {
            let (_, errors) = translate_explicit(json!({ "apm_config": { "receiver_port": value } }));

            let errors = errors.unwrap_or_else(|| panic!("receiver_port = {value} should record a translation error"));
            assert!(errors.to_string().contains("apm_config.receiver_port"));
        }
    }

    /// The schema default of `run_path` is its placeholder, so only an explicit placeholder warns.
    #[test]
    fn only_an_explicit_run_path_placeholder_warns() {
        for (sources, expected_warnings) in [(json!({}), 0), (json!({ "run_path": "${run_path}" }), 1)] {
            let ((config, errors), events) = log_capture::capture(|| translate_explicit(sources.clone()));

            assert!(errors.is_none(), "{sources}: {errors:?}");
            assert_eq!(config.shared.run_path, None, "{sources}");
            let warnings = events
                .iter()
                .filter(|event| event.level == tracing::Level::WARN && event.fields["message"].contains("run_path"))
                .count();
            assert_eq!(warnings, expected_warnings, "{sources}");
        }
    }

    /// Translates `value` for the tag cardinality `key`, and returns the cardinality it reads as and the number
    /// of warnings that name the key.
    fn translate_tag_cardinality(key: &str, value: Value) -> (OriginTagCardinality, usize) {
        let sources = match key {
            "dogstatsd_tag_cardinality" => json!({ "dogstatsd_tag_cardinality": value }),
            "otlp_config.metrics.tag_cardinality" => {
                json!({ "otlp_config": { "metrics": { "tag_cardinality": value } } })
            }
            other => panic!("unexpected key `{other}`"),
        };
        let ((config, errors), events) = log_capture::capture(|| translate_explicit(sources));

        assert!(
            errors.is_none(),
            "`{key}` = {value} should translate without error: {errors:?}"
        );
        let cardinality = match key {
            "dogstatsd_tag_cardinality" => config.domains.dogstatsd.origin.tag_cardinality,
            _ => config.domains.otlp.metrics.tag_cardinality,
        };
        let warnings = events
            .iter()
            .filter(|event| {
                event.level == tracing::Level::WARN && event.fields.get("config_key").map(String::as_str) == Some(key)
            })
            .count();
        (cardinality, warnings)
    }

    #[test]
    fn tag_cardinality_accepts_the_agent_spellings() {
        for key in ["dogstatsd_tag_cardinality", "otlp_config.metrics.tag_cardinality"] {
            for (value, expected) in [
                ("low", OriginTagCardinality::Low),
                ("orch", OriginTagCardinality::Orchestrator),
                ("ORCHESTRATOR", OriginTagCardinality::Orchestrator),
                ("High", OriginTagCardinality::High),
                ("none", OriginTagCardinality::None),
            ] {
                assert_eq!(
                    translate_tag_cardinality(key, json!(value)),
                    (expected, 0),
                    "`{key}` = `{value}`"
                );
            }
        }
    }

    /// The Agent uses `low` for a `dogstatsd_tag_cardinality` or an `otlp_config.metrics.tag_cardinality` it can't
    /// parse. Neither fails the configuration in ADP.
    #[test]
    fn invalid_tag_cardinality_warns_and_reads_as_low() {
        for key in ["dogstatsd_tag_cardinality", "otlp_config.metrics.tag_cardinality"] {
            // The Agent lower-cases the value but doesn't trim it, so a padded value is unknown too.
            for value in [
                json!("true"),
                json!(true),
                json!("orchestral"),
                json!(" high "),
                json!(""),
            ] {
                assert_eq!(
                    translate_tag_cardinality(key, value.clone()),
                    (OriginTagCardinality::Low, 1),
                    "`{key}` = {value}"
                );
            }
        }
    }

    #[test]
    fn empty_dogstatsd_listener_paths_translate_to_unset() {
        // The source treats a blank path or host the same as an absent one, so translation must not hand
        // it an empty string to bind or forward to.
        let (config, errors) = translate_explicit(json!({
            "bind_host": "",
            "dogstatsd_pipe_name": "",
            "dogstatsd_socket": "",
            "dogstatsd_stream_socket": "",
            "statsd_forward_host": "",
        }));

        assert!(errors.is_none());
        assert_eq!(config.shared.bind_host.value, None);
        let listeners = &config.domains.dogstatsd.listeners;
        assert_eq!(listeners.pipe_name, None);
        assert_eq!(listeners.socket, None);
        assert_eq!(listeners.stream_socket, None);
        assert_eq!(listeners.forward_host, None);
    }

    #[test]
    fn dogstatsd_socket_defaults_to_the_platform_default() {
        // The schema declares `dogstatsd_socket` per platform: a UDS path on Linux and AIX, unset elsewhere.
        let (config, errors) = translate_explicit(json!({}));

        assert!(errors.is_none());
        let expected =
            cfg!(any(target_os = "linux", target_os = "aix")).then(|| "/var/run/datadog/dsd.socket".to_string());
        assert_eq!(config.domains.dogstatsd.listeners.socket, expected);
    }

    #[test]
    fn dogstatsd_set_timing_unit_translates() {
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        assert!(!config.domains.dogstatsd.listeners.set_timing_unit);

        let (config, errors) = translate_explicit(json!({ "dogstatsd_set_timing_unit": true }));
        assert!(errors.is_none());
        assert!(config.domains.dogstatsd.listeners.set_timing_unit);
    }

    #[test]
    fn dogstatsd_debug_log_configuration_translates() {
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        let debug_log = &config.domains.dogstatsd.debug_log;
        assert!(debug_log.logging_enabled);
        assert!(debug_log.log_file.is_none());
        assert_eq!(debug_log.log_file_max_rolls, 3);
        assert_eq!(debug_log.log_file_max_size, 10_485_760);
        assert!(!debug_log.metrics_stats_enable);

        let (config, errors) = translate_explicit(json!({
            "dogstatsd_log_file": "/tmp/dsd-debug.log",
            "dogstatsd_log_file_max_rolls": 0,
            "dogstatsd_log_file_max_size": "42MB",
            "dogstatsd_logging_enabled": false,
            "dogstatsd_metrics_stats_enable": true,
        }));
        assert!(errors.is_none());
        let debug_log = &config.domains.dogstatsd.debug_log;
        assert_eq!(debug_log.log_file, Some(std::path::PathBuf::from("/tmp/dsd-debug.log")));
        assert_eq!(debug_log.log_file_max_rolls, 0);
        assert_eq!(debug_log.log_file_max_size, 44_040_192);
        assert!(!debug_log.logging_enabled);
        assert!(debug_log.metrics_stats_enable);
    }

    #[test]
    fn negative_dogstatsd_log_file_max_rolls_records_translation_error() {
        let (config, errors) = translate_explicit(json!({ "dogstatsd_log_file_max_rolls": -1 }));

        assert_eq!(config.domains.dogstatsd.debug_log.log_file_max_rolls, 0);
        let error = errors.expect("negative log file max rolls should record an error");
        assert!(error.to_string().contains("dogstatsd_log_file_max_rolls"));
        assert!(error.to_string().contains("greater than or equal to 0"));
    }

    #[test]
    fn negative_dogstatsd_mapper_cache_size_records_translation_error() {
        let (config, errors) = translate_explicit(json!({ "dogstatsd_mapper_cache_size": -1 }));

        assert_eq!(config.domains.dogstatsd.mapper.cache_size, 0);
        let error = errors.expect("a negative mapper cache size should record an error");
        assert!(error.to_string().contains("dogstatsd_mapper_cache_size"));
        assert!(error.to_string().contains("greater than or equal to 0"));
    }

    fn processing_rule_entry(rule_type: &str, name: &str, pattern: &str) -> ProcessingRuleEntry {
        ProcessingRuleEntry {
            rule_type: rule_type.into(),
            name: name.into(),
            pattern: pattern.into(),
            ..Default::default()
        }
    }

    /// Translates `logs_config`, and returns the logs domain and the number of warnings that name a `logs_config` key.
    fn translate_logs_config(logs_config: Value) -> (Batcher, Compression, usize) {
        let ((config, errors), events) =
            log_capture::capture(|| translate_explicit(json!({ "logs_config": logs_config })));
        assert!(errors.is_none(), "{logs_config}: {errors:?}");
        let warnings = events
            .iter()
            .filter(|event| {
                event.level == tracing::Level::WARN
                    && event
                        .fields
                        .get("config_key")
                        .is_some_and(|key| key.starts_with("logs_config."))
            })
            .count();
        let logs = config.domains.logs;
        (logs.batcher, logs.compression, warnings)
    }

    #[test]
    fn logs_batching_defaults_to_the_agent_defaults() {
        let (batcher, compression, warnings) = translate_logs_config(json!({}));

        assert_eq!(
            batcher,
            Batcher {
                max_size: 1000,
                max_content_size: 5_000_000,
                wait: Duration::from_secs(5),
            }
        );
        assert_eq!(compression.effective(), EffectiveCompression::Zstd { level: 1 });
        assert_eq!(warnings, 0);
    }

    #[test]
    fn logs_batching_reads_valid_values() {
        let (batcher, _, warnings) = translate_logs_config(json!({
            "batch_max_size": 10,
            "batch_max_content_size": 1234,
            "batch_wait": 0.1,
        }));

        assert_eq!(
            batcher,
            Batcher {
                max_size: 10,
                max_content_size: 1234,
                wait: Duration::from_millis(100),
            }
        );
        assert_eq!(warnings, 0);

        let (batcher, _, warnings) = translate_logs_config(json!({ "batch_wait": 10 }));
        assert_eq!(batcher.wait, Duration::from_secs(10));
        assert_eq!(warnings, 0);
    }

    #[test]
    fn invalid_logs_batching_values_read_as_the_default_with_a_warning() {
        // Like the Agent, a size of 0 or less and a wait outside 0.1 to 10 seconds select the default.
        for logs_config in [
            json!({ "batch_max_size": 0, "batch_max_content_size": 0, "batch_wait": 0.099 }),
            json!({ "batch_max_size": -1, "batch_max_content_size": -5, "batch_wait": 10.001 }),
        ] {
            let (batcher, _, warnings) = translate_logs_config(logs_config.clone());

            assert_eq!(batcher, Batcher::default(), "{logs_config}");
            assert_eq!(warnings, 3, "{logs_config}");
        }
    }

    #[test]
    fn logs_compression_reads_the_level_of_the_selected_kind() {
        let levels = json!({ "compression_level": 4, "zstd_compression_level": 7 });
        for (kind, use_compression, expected) in [
            ("zstd", true, EffectiveCompression::Zstd { level: 7 }),
            ("gzip", true, EffectiveCompression::Gzip { level: 4 }),
            ("zstd", false, EffectiveCompression::None),
            ("gzip", false, EffectiveCompression::None),
        ] {
            let mut logs_config = levels.clone();
            logs_config["compression_kind"] = json!(kind);
            logs_config["use_compression"] = json!(use_compression);
            let (_, compression, warnings) = translate_logs_config(logs_config);

            assert_eq!(compression.effective(), expected, "{kind}, {use_compression}");
            assert_eq!(warnings, 0);
        }
    }

    #[test]
    fn an_unknown_logs_compression_kind_reads_as_zstd_with_a_warning() {
        // The Agent compares the exact spelling.
        for kind in ["GZIP", "deflate", ""] {
            let (_, compression, warnings) = translate_logs_config(json!({ "compression_kind": kind }));

            assert_eq!(compression.kind, CompressionKind::Zstd, "{kind}");
            assert_eq!(warnings, 1, "{kind}");
        }
    }

    #[test]
    fn logs_gzip_compression_level_is_clamped_to_the_gzip_range() {
        for (level, expected) in [(-3, 0), (0, 0), (9, 9), (12, 9)] {
            let (_, compression, _) =
                translate_logs_config(json!({ "compression_kind": "gzip", "compression_level": level }));

            assert_eq!(
                compression.effective(),
                EffectiveCompression::Gzip { level: expected },
                "{level}"
            );
        }
    }

    #[test]
    fn logs_processing_rules_translate_from_a_sequence() {
        let rules = json!([
            { "type": "exclude_at_match", "name": "exclude", "pattern": "^debug" },
            { "type": "mask_sequences", "name": "mask", "pattern": "(id=)[0-9]+", "replace_placeholder": "${1}x" },
            {
                "type": "remap_source",
                "name": "remap",
                "matching": [{ "attribute": "vendor", "value": "acme", "new_source": "acme_logs" }]
            },
        ]);
        let (config, errors) =
            translate_explicit(json!({ "logs_enabled": true, "logs_config": { "processing_rules": rules } }));

        assert!(errors.is_none(), "unexpected errors: {errors:?}");
        assert_eq!(
            config.domains.logs.processing_rules,
            ProcessingRules::Entries(vec![
                processing_rule_entry("exclude_at_match", "exclude", "^debug"),
                ProcessingRuleEntry {
                    replace_placeholder: "${1}x".into(),
                    ..processing_rule_entry("mask_sequences", "mask", "(id=)[0-9]+")
                },
                ProcessingRuleEntry {
                    matching: vec![SourceMatch {
                        attribute: "vendor".into(),
                        value: "acme".into(),
                        new_source: "acme_logs".into(),
                    }],
                    ..processing_rule_entry("remap_source", "remap", "")
                },
            ])
        );
    }

    #[test]
    fn logs_processing_rules_keep_a_string_as_it_is() {
        // Like the Agent, ADP decodes a string when it starts the logs pipeline, so a string that isn't JSON doesn't fail
        // translation.
        for rules in [
            r#"[{"type": "exclude_at_match", "name": "exclude", "pattern": "^debug"}]"#,
            "- type: exclude_at_match\n  name: exclude\n  pattern: ^debug",
            "",
        ] {
            let (config, errors) =
                translate_explicit(json!({ "logs_enabled": true, "logs_config": { "processing_rules": rules } }));

            assert!(errors.is_none(), "unexpected errors for {rules:?}: {errors:?}");
            assert_eq!(
                config.domains.logs.processing_rules,
                ProcessingRules::Json(rules.into()),
                "{rules:?}"
            );
        }
    }

    #[test]
    fn null_logs_processing_rule_fields_read_as_empty() {
        // A YAML field with no value is null. Like the Agent, read it as an empty value.
        let rule = json!({ "type": "mask_sequences", "name": "strip", "pattern": null, "matching": null });
        let (config, errors) =
            translate_explicit(json!({ "logs_enabled": true, "logs_config": { "processing_rules": [rule] } }));

        assert!(errors.is_none(), "unexpected errors: {errors:?}");
        assert_eq!(
            config.domains.logs.processing_rules,
            ProcessingRules::Entries(vec![processing_rule_entry("mask_sequences", "strip", "")])
        );
    }

    #[test]
    fn logs_tag_filters_translate_as_they_are() {
        // ADP decodes the filters when it starts the logs pipeline, so even a value that doesn't decode translates.
        for filters in [
            json!({ "include": ["env:prod"], "exclude": ["env:*"] }),
            json!({ "exclude": ["env:*"], "bogus": 1 }),
            json!(r#"{"exclude": ["env:*"]}"#),
            json!("not json"),
            json!(["env:*"]),
        ] {
            let (config, errors) =
                translate_explicit(json!({ "logs_enabled": true, "logs_config": { "tag_filters": filters } }));
            assert!(errors.is_none(), "unexpected errors for {filters}: {errors:?}");
            assert_eq!(config.domains.logs.tag_filters, filters);
        }
    }

    #[test]
    fn logs_tag_filters_are_only_read_when_the_logs_agent_is_enabled() {
        let filters = json!({ "exclude": ["env:*"] });
        let (config, errors) = translate_explicit(json!({ "logs_config": { "tag_filters": filters } }));
        assert!(errors.is_none(), "unexpected errors: {errors:?}");
        assert_eq!(config.domains.logs.tag_filters, serde_json::Value::Null);

        for enabling_key in ["logs_enabled", "log_enabled"] {
            let (config, errors) =
                translate_explicit(json!({ enabling_key: true, "logs_config": { "tag_filters": filters } }));
            assert!(errors.is_none(), "unexpected errors for {enabling_key}: {errors:?}");
            assert_eq!(config.domains.logs.tag_filters, filters, "{enabling_key}");
        }
    }

    #[test]
    fn logs_processing_rules_are_only_read_when_the_logs_agent_is_enabled() {
        // Like the Agent, the rules aren't read unless `logs_enabled` or `log_enabled` turns on the logs agent, so even a
        // value of the wrong type doesn't fail translation.
        for rules in [json!([{ "type": "exclude_truncated", "name": "truncated" }]), json!(7)] {
            let (config, errors) = translate_explicit(json!({ "logs_config": { "processing_rules": rules } }));
            assert!(errors.is_none(), "unexpected errors for {rules}: {errors:?}");
            assert_eq!(config.domains.logs.processing_rules, ProcessingRules::default());
        }

        let rules = json!([{ "type": "exclude_truncated", "name": "truncated" }]);
        for enabling_key in ["logs_enabled", "log_enabled"] {
            let (config, errors) =
                translate_explicit(json!({ enabling_key: true, "logs_config": { "processing_rules": rules } }));
            assert!(errors.is_none(), "unexpected errors with {enabling_key}: {errors:?}");
            assert_eq!(
                config.domains.logs.processing_rules,
                ProcessingRules::Entries(vec![processing_rule_entry("exclude_truncated", "truncated", "")]),
                "{enabling_key}"
            );
        }
    }

    #[test]
    fn invalid_logs_processing_rules_translate_without_errors() {
        // The rules are validated when the logs pipeline starts, so an invalid rule doesn't fail translation.
        let rules = json!([
            { "type": "exclude_at_match", "name": "no_pattern" },
            { "type": "drop_everything", "name": "unknown" },
            { "type": "mask_sequences", "name": "bad_pattern", "pattern": "(" },
        ]);
        let (config, errors) =
            translate_explicit(json!({ "logs_enabled": true, "logs_config": { "processing_rules": rules } }));

        assert!(errors.is_none(), "unexpected errors: {errors:?}");
        let ProcessingRules::Entries(entries) = config.domains.logs.processing_rules else {
            panic!("expected entries");
        };
        assert_eq!(entries.len(), 3);
    }

    #[test]
    fn undecodable_logs_processing_rules_fail_naming_the_rule() {
        let rules = json!([
            { "type": "exclude_truncated", "name": "valid" },
            { "type": "exclude_at_match", "name": ["a"], "pattern": "a" },
        ]);
        let (config, errors) =
            translate_explicit(json!({ "logs_enabled": true, "logs_config": { "processing_rules": rules } }));

        let errors = errors.expect("an undecodable rule should fail");
        let text = errors.to_string();
        assert!(
            text.contains("`logs_config.processing_rules`, entry 1, expected a map with text in `type`, `name`, `pattern`, and `replace_placeholder`, and a list in `matching`"),
            "unexpected error: {text}"
        );
        let cause = only_cause(&errors);
        assert!(
            cause.contains("`name` expected a string, got a list"),
            "unexpected cause: {cause}"
        );
        assert_eq!(config.domains.logs.processing_rules, ProcessingRules::default());
    }

    #[test]
    fn a_logs_processing_rules_map_reads_as_one_rule() {
        // Like `mapstructure`, which reads a map where a list is expected as a list of that map.
        for (rules, expected) in [
            (
                json!({ "type": "exclude_at_match", "name": "exclude", "pattern": "^debug" }),
                vec![processing_rule_entry("exclude_at_match", "exclude", "^debug")],
            ),
            (json!({}), vec![]),
        ] {
            let (config, errors) =
                translate_explicit(json!({ "logs_enabled": true, "logs_config": { "processing_rules": rules } }));

            assert!(errors.is_none(), "unexpected errors for {rules}: {errors:?}");
            assert_eq!(
                config.domains.logs.processing_rules,
                ProcessingRules::Entries(expected),
                "{rules}"
            );
        }
    }

    #[test]
    fn logs_processing_rules_of_another_type_fail() {
        let (_, errors) = translate_explicit(json!({ "logs_enabled": true, "logs_config": { "processing_rules": 7 } }));

        let error = errors.expect("a number should fail").to_string();
        assert!(
            error.contains("expected a sequence or a JSON string"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn dogstatsd_mapper_profiles_translate_from_a_sequence_or_json_string() {
        let profiles = json!([{
            "name": "workers",
            "prefix": "worker.",
            "mappings": [{
                "match": "worker.*",
                "match_type": "wildcard",
                "name": "worker",
                "tags": { "worker_name": "$1" }
            }]
        }]);

        for source in [profiles.clone(), Value::String(profiles.to_string())] {
            let (config, errors) = translate_explicit(json!({ "dogstatsd_mapper_profiles": source }));

            assert!(errors.is_none());
            let profile = &config.domains.dogstatsd.mapper.profiles[0];
            assert_eq!(profile.name, "workers");
            assert_eq!(profile.prefix, "worker.");
            let mapping = &profile.mappings[0];
            assert_eq!(mapping.metric_match, "worker.*");
            assert_eq!(mapping.match_type, "wildcard");
            assert_eq!(mapping.name, "worker");
            assert_eq!(mapping.tags["worker_name"], "$1");
        }
    }

    #[test]
    fn malformed_dogstatsd_mapper_profiles_disable_mapping_without_failing() {
        // Like the Datadog Agent, profiles that can't be parsed disable metric mapping, rather than failing the
        // configuration. A valid profile configured alongside a malformed one doesn't apply either.
        let valid = json!({ "name": "valid", "prefix": "valid.", "mappings": [] });
        for malformed in [
            json!({ "prefix": "worker.", "mappings": [] }),
            json!({ "name": "workers", "mappings": [] }),
            json!({
                "name": "workers",
                "prefix": "worker.",
                "mappings": [{ "match": "worker.*" }]
            }),
        ] {
            let (config, errors) =
                translate_explicit(json!({ "dogstatsd_mapper_profiles": [valid.clone(), malformed.clone()] }));

            assert!(
                errors.is_none(),
                "a malformed mapper profile should not fail the configuration: {malformed}"
            );
            assert!(config.domains.dogstatsd.mapper.profiles.is_empty());
        }
    }

    #[test]
    fn mapper_profile_without_mappings_is_accepted() {
        let (config, errors) = translate_explicit(json!({
            "dogstatsd_mapper_profiles": [{ "name": "workers", "prefix": "worker." }]
        }));

        assert!(errors.is_none());
        assert_eq!(config.domains.dogstatsd.mapper.profiles.len(), 1);
        assert!(config.domains.dogstatsd.mapper.profiles[0].mappings.is_empty());
    }

    #[test]
    fn traces_intake_settings_translate_apart_from_the_shared_endpoints() {
        let (config, errors) = translate_explicit(json!({
            "additional_endpoints": { "https://shared.example.com": ["shared-key"] },
            "apm_config": {
                "apm_dd_url": " https://apm.example.com ",
                "additional_endpoints": {
                    "https://apm-additional.example.com": ["key-a", "key-b"],
                },
            },
            "observability_pipelines_worker": { "traces": { "enabled": true, "url": " https://opw.example.com " } },
            "vector": { "traces": { "enabled": true, "url": "https://vector.example.com" } },
        }));

        assert!(errors.is_none());
        let endpoints = &config.shared.endpoints;
        assert_eq!("https://apm.example.com", endpoints.traces.apm_dd_url);
        assert_eq!(
            HashMap::from([(
                "https://apm-additional.example.com".to_string(),
                vec!["key-a".to_string(), "key-b".to_string()],
            )]),
            endpoints.traces.additional_endpoints
        );
        assert!(endpoints.traces.opw_intake.enabled);
        assert_eq!("https://opw.example.com", endpoints.traces.opw_intake.url);
        assert!(endpoints.traces.vector_intake.enabled);
        assert_eq!("https://vector.example.com", endpoints.traces.vector_intake.url);

        // The shared endpoints and the metrics intakes don't see them.
        assert_eq!(
            HashMap::from([("https://shared.example.com".to_string(), vec!["shared-key".to_string()])]),
            endpoints.additional_endpoints
        );
        assert!(!endpoints.opw_intake.enabled);
        assert!(!endpoints.vector_intake.enabled);
    }

    #[test]
    fn the_traces_connection_reset_interval_reads_seconds_and_recovers_from_negatives() {
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        assert_eq!(Duration::ZERO, config.shared.endpoints.traces.connection_reset_interval);

        for (value, expected) in [(30, 30), (0, 0), (-1, 0)] {
            let (config, errors) = translate_explicit(json!({
                "apm_config": { "connection_reset_interval": value },
            }));

            assert!(errors.is_none());
            assert_eq!(
                Duration::from_secs(expected),
                config.shared.endpoints.traces.connection_reset_interval,
                "{value}"
            );
            // Only traces follow the key: the shared forwarder keeps its own interval.
            assert_eq!(0, config.shared.endpoints.forwarder.connection_reset_interval);
        }
    }

    #[test]
    fn the_main_traces_endpoint_is_skipped_when_the_setting_is_false() {
        for (value, expected) in [(false, true), (true, false)] {
            let (config, errors) = translate_explicit(json!({
                "apm_config": { "traces_send_to_main_endpoint": value },
            }));

            assert!(errors.is_none());
            assert_eq!(expected, config.shared.endpoints.traces.skip_main_endpoint, "{value}");
        }
    }

    #[test]
    fn logs_intake_settings_are_unset_by_default() {
        let (config, errors) = translate_explicit(json!({}));

        assert!(errors.is_none());
        assert_eq!(
            agent_data_plane_config::shared::LogsIntake::default(),
            config.shared.endpoints.logs
        );
        assert_eq!(
            "https://agent-http-intake.logs.datadoghq.com",
            config.shared.endpoints.logs_primary_endpoint().unwrap().base_url()
        );
    }

    #[test]
    fn the_logs_intake_reads_every_logs_intake_key_as_written() {
        let (config, errors) = translate_explicit(json!({
            "api_key": "global-key",
            "dd_url": "https://app.example.com",
            "logs_config": {
                "logs_dd_url": "logs.example.com:10516",
                "dd_url": "host.example.com",
                "api_key": "logs-key",
                "logs_no_ssl": true,
                "dev_mode_no_ssl": true,
            },
            "observability_pipelines_worker": { "logs": { "enabled": true, "url": "http://opw.example.com:8080" } },
            "vector": { "logs": { "enabled": true, "url": "http://vector.example.com:8080" } },
        }));

        assert!(errors.is_none());
        let endpoints = &config.shared.endpoints;
        assert_eq!(
            agent_data_plane_config::shared::LogsIntake {
                logs_dd_url: "logs.example.com:10516".to_string(),
                dd_url: "host.example.com".to_string(),
                api_key: "logs-key".to_string(),
                logs_no_ssl: true,
                dev_mode_no_ssl: true,
                opw_intake: agent_data_plane_config::shared::AltLogsIntake {
                    enabled: true,
                    url: "http://opw.example.com:8080".to_string(),
                    ..Default::default()
                },
                vector_intake: agent_data_plane_config::shared::AltLogsIntake {
                    enabled: true,
                    url: "http://vector.example.com:8080".to_string(),
                    ..Default::default()
                },
                additional_endpoints: Vec::new(),
            },
            endpoints.logs
        );
        assert_eq!("logs-key", endpoints.logs_api_key());
        // The global settings keep their own meaning.
        assert_eq!("global-key", endpoints.api_key);
        assert_eq!("https://app.example.com", endpoints.primary_endpoint());
    }

    #[test]
    fn conflicting_global_and_logs_endpoints_resolve_to_the_logs_settings() {
        // (name, configuration, expected logs intake URL, expected logs API key)
        let cases = [
            (
                "the global dd_url and api_key don't apply to logs",
                json!({ "dd_url": "https://app.example.com", "api_key": "global-key" }),
                "https://agent-http-intake.logs.datadoghq.com",
                "global-key",
            ),
            (
                "the site applies to logs",
                json!({ "site": "datadoghq.eu", "api_key": "global-key" }),
                "https://agent-http-intake.logs.datadoghq.eu",
                "global-key",
            ),
            (
                "logs_config wins over the global settings",
                json!({
                    "dd_url": "https://app.example.com",
                    "api_key": "global-key",
                    "logs_config": { "logs_dd_url": "https://logs.example.com/p", "api_key": "logs-key" },
                }),
                "https://logs.example.com/p",
                "logs-key",
            ),
            (
                "an empty logs API key falls back to the global key",
                json!({ "api_key": "global-key", "logs_config": { "api_key": "" } }),
                "https://agent-http-intake.logs.datadoghq.com",
                "global-key",
            ),
        ];

        for (name, sources, url, api_key) in cases {
            let (config, errors) = translate_explicit(sources);

            assert!(errors.is_none(), "{name}");
            let endpoints = &config.shared.endpoints;
            assert_eq!(url, endpoints.logs_primary_endpoint().unwrap().base_url(), "{name}");
            assert_eq!(api_key, endpoints.logs_api_key(), "{name}");
        }
    }

    #[test]
    fn the_logs_sender_reads_every_sender_key() {
        let (config, errors) = translate_explicit(json!({
            "logs_config": {
                "batch_max_concurrent_send": 4,
                "use_v2_api": false,
                "http_timeout": 7,
                "http_protocol": "http1",
                "connection_reset_interval": 300,
                "sender_backoff_base": 0.5,
                "sender_backoff_factor": 3.0,
                "sender_backoff_max": 60.0,
                "sender_recovery_interval": 3,
                "sender_recovery_reset": true,
            },
        }));

        assert!(errors.is_none());
        assert_eq!(
            agent_data_plane_config::domains::logs::Sender {
                max_concurrent_sends: 4,
                use_v2_api: false,
                http_timeout: Duration::from_secs(7),
                http_protocol: agent_data_plane_config::shared::ForwarderHttpProtocol::Http1,
                connection_reset_interval: Duration::from_secs(300),
                backoff: agent_data_plane_config::domains::logs::SenderBackoff {
                    base: Duration::from_millis(500),
                    factor: 3.0,
                    max: Duration::from_secs(60),
                    recovery_interval: 3,
                    recovery_reset: true,
                },
            },
            config.domains.logs.sender
        );
    }

    /// The Agent's logs sender settings, with the values that the Agent uses when nothing sets them.
    fn agent_default_logs_sender() -> agent_data_plane_config::domains::logs::Sender {
        agent_data_plane_config::domains::logs::Sender {
            max_concurrent_sends: 10,
            use_v2_api: true,
            http_timeout: Duration::from_secs(10),
            http_protocol: agent_data_plane_config::shared::ForwarderHttpProtocol::Auto,
            connection_reset_interval: Duration::ZERO,
            backoff: agent_data_plane_config::domains::logs::SenderBackoff {
                base: Duration::from_secs(1),
                factor: 2.0,
                max: Duration::from_secs(120),
                recovery_interval: 2,
                recovery_reset: false,
            },
        }
    }

    #[test]
    fn the_logs_sender_uses_the_agent_defaults() {
        let (config, errors) = translate_explicit(json!({}));

        assert!(errors.is_none());
        assert_eq!(agent_default_logs_sender(), config.domains.logs.sender);
    }

    #[test]
    fn invalid_logs_sender_values_fall_back_as_in_the_agent() {
        // Each invalid value reads as the Agent's default, except where the Agent gives a negative value a meaning of
        // its own: a negative concurrency reads as 0, which means the default, and a negative duration means none.
        let (config, errors) = translate_explicit(json!({
            "logs_config": {
                "batch_max_concurrent_send": -3,
                "http_timeout": -5,
                "http_protocol": "http2",
                "connection_reset_interval": -10,
                "sender_backoff_base": 0.0,
                "sender_backoff_factor": 1.5,
                "sender_backoff_max": -2.0,
                "sender_recovery_interval": 0,
            },
        }));

        assert!(errors.is_none());
        assert_eq!(
            agent_data_plane_config::domains::logs::Sender {
                http_timeout: Duration::ZERO,
                ..agent_default_logs_sender()
            },
            config.domains.logs.sender
        );

        // The Agent holds 0 for its default concurrency.
        let (config, _) = translate_explicit(json!({ "logs_config": { "batch_max_concurrent_send": 0 } }));
        assert_eq!(10, config.domains.logs.sender.max_concurrent_sends);
    }

    #[test]
    fn traces_intake_settings_are_unset_by_default() {
        let (config, errors) = translate_explicit(json!({}));

        assert!(errors.is_none());
        assert_eq!(
            agent_data_plane_config::shared::TracesIntake::default(),
            config.shared.endpoints.traces
        );
    }

    #[test]
    fn v3_series_modes_translate_from_every_form_the_agent_accepts() {
        let (config, errors) = translate_explicit(json!({
            "use_v3_api": {
                "series": {
                    "enabled": true,
                    "endpoints": {
                        "https://app.datadoghq.com": "datadog_only",
                        "https://opw.example.com": false,
                        "https://shadow.example.com": 1.0,
                        "https://null.example.com": null,
                    },
                }
            }
        }));

        assert!(errors.is_none());
        assert_eq!(config.shared.metrics_encoding.v3_series_mode, V3SeriesMode::Enabled);
        assert_eq!(
            config
                .shared
                .metrics_encoding
                .v3_series_endpoint_modes
                .get("https://app.datadoghq.com"),
            Some(&V3SeriesMode::DatadogOnly)
        );
        assert_eq!(
            config
                .shared
                .metrics_encoding
                .v3_series_endpoint_modes
                .get("https://opw.example.com"),
            Some(&V3SeriesMode::Disabled)
        );
        // The Agent's string cast renders `1.0` as `1`, which it reads as true, and a null as the
        // empty string, which it reads as false.
        assert_eq!(
            config
                .shared
                .metrics_encoding
                .v3_series_endpoint_modes
                .get("https://shadow.example.com"),
            Some(&V3SeriesMode::Enabled)
        );
        assert_eq!(
            config
                .shared
                .metrics_encoding
                .v3_series_endpoint_modes
                .get("https://null.example.com"),
            Some(&V3SeriesMode::Disabled)
        );
    }

    #[test]
    fn an_uninterpretable_v3_series_mode_disables_v3_without_failing_translation() {
        // The Agent warns and routes to the older intake for a mode it cannot interpret, so the strict
        // startup gate must not reject a configuration the Agent runs with. The recovered value is
        // disabled rather than the `datadog_only` field default.
        let (config, errors) = translate_explicit(json!({
            "use_v3_api": { "series": { "enabled": "sometimes", "endpoints": { "https://app.datadoghq.com": "often" } } }
        }));

        assert!(errors.is_none());
        assert_eq!(config.shared.metrics_encoding.v3_series_mode, V3SeriesMode::Disabled);
        assert_eq!(
            config
                .shared
                .metrics_encoding
                .v3_series_endpoint_modes
                .get("https://app.datadoghq.com"),
            Some(&V3SeriesMode::Disabled)
        );
    }

    #[test]
    fn apm_listen_host_settings_keep_their_provenance() {
        let (config, errors) = translate_stream(&[
            ("bind_host", json!("localhost"), StreamProvenance::Default),
            (
                "apm_config.apm_non_local_traffic",
                json!(true),
                StreamProvenance::Default,
            ),
        ]);
        assert!(errors.is_none());
        assert_defaulted(&config.shared.bind_host, Some("localhost".to_string()));
        assert_defaulted(&config.domains.apm.non_local_traffic, true);

        let (config, errors) = translate_stream(&[
            ("bind_host", json!("10.0.0.1"), StreamProvenance::Explicit),
            (
                "apm_config.apm_non_local_traffic",
                json!(false),
                StreamProvenance::Explicit,
            ),
        ]);
        assert!(errors.is_none());
        assert_explicit(&config.shared.bind_host, Some("10.0.0.1".to_string()));
        assert_explicit(&config.domains.apm.non_local_traffic, false);
    }

    #[test]
    fn defaulted_environment_settings_stay_distinguishable_from_configured_ones() {
        let (config, errors) = translate_stream(&[
            ("hostname", json!(""), StreamProvenance::Default),
            ("cri_socket_path", json!(""), StreamProvenance::Default),
            ("container_proc_root", json!("/host/proc"), StreamProvenance::Default),
            (
                "container_cgroup_root",
                json!("/host/sys/fs/cgroup/"),
                StreamProvenance::Default,
            ),
        ]);

        assert!(errors.is_none());
        let environment = &config.shared.environment;
        assert_defaulted(&environment.hostname, "");
        assert_defaulted(&environment.containerd.socket_path, PathBuf::from(""));
        assert_defaulted(&environment.container_roots.proc_root, PathBuf::from("/host/proc"));
        assert_defaulted(
            &environment.container_roots.cgroup_root,
            PathBuf::from("/host/sys/fs/cgroup/"),
        );
    }

    #[test]
    fn explicit_environment_settings_are_carried_verbatim() {
        let (config, errors) = translate_stream(&[
            ("hostname", json!("my-host"), StreamProvenance::Explicit),
            ("cri_socket_path", json!(""), StreamProvenance::Explicit),
            ("container_proc_root", json!("/proc"), StreamProvenance::Explicit),
        ]);

        assert!(errors.is_none());
        let environment = &config.shared.environment;
        assert_explicit(&environment.hostname, "my-host");
        assert_explicit(&environment.containerd.socket_path, PathBuf::from(""));
        assert_explicit(&environment.container_roots.proc_root, PathBuf::from("/proc"));
    }

    #[test]
    fn cri_timeouts_become_durations_and_reject_negative_values() {
        let (config, errors) = translate_explicit(json!({ "cri_connection_timeout": 2, "cri_query_timeout": 7 }));

        assert!(errors.is_none());
        assert_eq!(
            config.shared.environment.containerd.connection_timeout,
            Duration::from_secs(2)
        );
        assert_eq!(
            config.shared.environment.containerd.query_timeout,
            Duration::from_secs(7)
        );

        let (config, errors) = translate_explicit(json!({ "cri_query_timeout": -1 }));

        let errors = errors.expect("a negative timeout should record a translation error");
        assert!(errors.to_string().contains("cri_query_timeout"));
        assert_eq!(config.shared.environment.containerd.query_timeout, Duration::ZERO);
    }

    // Issue #1965: the Core Agent streams `dd_url` at its schema default even when the operator
    // configured only `site`. The translator used to compare the URL against that default and treat a
    // match as unset, which also discarded an operator's deliberate choice of the default intake.
    // Provenance separates the two.
    #[test]
    fn a_defaulted_dd_url_is_not_an_override_so_site_wins() {
        let (config, errors) = translate_stream(&[
            ("site", json!("datadoghq.eu"), StreamProvenance::Explicit),
            ("dd_url", json!("https://app.datadoghq.com"), StreamProvenance::Default),
        ]);

        assert!(errors.is_none());
        // The effective value survives, so a consumer that wants the URL need not restate it.
        assert_defaulted(&config.shared.endpoints.dd_url, "https://app.datadoghq.com");
        assert_explicit(&config.shared.endpoints.site, "datadoghq.eu");
    }

    #[test]
    fn trace_env_keys_record_configured_values() {
        // The trace environment selects by whether a key was configured, not by whether it is empty,
        // so each key records its value only when an input set it.
        #[track_caller]
        fn assert_trace_env(config: &SalukiConfiguration, apm_env: Option<&str>, env: Option<&str>) {
            let traces = &config.domains.traces;
            assert_eq!((traces.apm_env.as_deref(), traces.env.as_deref()), (apm_env, env));
        }

        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        assert_trace_env(&config, None, None);

        let (config, errors) = translate_explicit(json!({ "apm_config": { "env": "Staging" } }));
        assert!(errors.is_none());
        assert_trace_env(&config, Some("Staging"), None);

        let (config, errors) = translate_explicit(json!({ "env": "Prod" }));
        assert!(errors.is_none());
        assert_trace_env(&config, None, Some("Prod"));

        // An explicit empty file value is configured.
        let (config, errors) = translate_explicit(json!({ "apm_config": { "env": "" }, "env": "" }));
        assert!(errors.is_none());
        assert_trace_env(&config, Some(""), Some(""));

        // A streamed default is not configured, even when it is nonempty.
        let (config, errors) = translate_stream(&[
            ("apm_config.env", json!("staging"), StreamProvenance::Default),
            ("env", json!("prod"), StreamProvenance::Default),
        ]);
        assert!(errors.is_none());
        assert_trace_env(&config, None, None);

        let (config, errors) = translate_stream(&[
            ("apm_config.env", json!(""), StreamProvenance::Default),
            ("env", json!("prod"), StreamProvenance::Explicit),
        ]);
        assert!(errors.is_none());
        assert_trace_env(&config, None, Some("prod"));

        let (config, errors) = translate_stream(&[
            ("apm_config.env", json!(""), StreamProvenance::Explicit),
            ("env", json!("prod"), StreamProvenance::Explicit),
        ]);
        assert!(errors.is_none());
        assert_trace_env(&config, Some(""), Some("prod"));
    }

    #[test]
    fn an_explicit_dd_url_is_an_override_even_at_the_default_intake() {
        // Comparing values cannot see this: the operator chose the default intake deliberately, and
        // that choice must still override `site`.
        let (config, errors) = translate_explicit(json!({
            "site": "datadoghq.eu",
            "dd_url": "https://app.datadoghq.com",
        }));

        assert!(errors.is_none());
        assert_explicit(&config.shared.endpoints.dd_url, "https://app.datadoghq.com");
    }

    #[test]
    fn a_dd_url_override_is_carried_through() {
        let (config, errors) = translate_explicit(json!({
            "site": "datadoghq.eu",
            "dd_url": "https://proxy.internal.example.com:3128",
        }));

        assert!(errors.is_none());
        assert_explicit(
            &config.shared.endpoints.dd_url,
            "https://proxy.internal.example.com:3128",
        );
    }

    #[test]
    fn an_empty_endpoint_value_keeps_its_provenance() {
        // Empty endpoint strings retain the provenance of the source that supplied them.
        let (config, errors) = translate_explicit(json!({ "site": "", "dd_url": "" }));

        assert!(errors.is_none());
        assert_explicit(&config.shared.endpoints.site, "");
        assert_explicit(&config.shared.endpoints.dd_url, "");

        let (config, errors) = translate_stream(&[
            ("site", json!(""), StreamProvenance::Default),
            ("dd_url", json!(""), StreamProvenance::Default),
        ]);

        assert!(errors.is_none());
        assert_defaulted(&config.shared.endpoints.site, "");
        assert_defaulted(&config.shared.endpoints.dd_url, "");
    }

    #[test]
    fn an_explicit_empty_dd_url_sends_to_the_site() {
        // Configuration management tools write `dd_url: ""`. The Agent then sends to `site`, and so
        // must the primary endpoint, whether the value comes from the file or the Agent's stream.
        let (config, errors) = translate_explicit(json!({ "site": "datadoghq.eu", "dd_url": "" }));
        assert!(errors.is_none());
        assert_eq!(config.shared.endpoints.primary_endpoint(), "https://app.datadoghq.eu");

        let (config, errors) = translate_explicit(json!({ "dd_url": "" }));
        assert!(errors.is_none());
        assert_eq!(config.shared.endpoints.primary_endpoint(), "https://app.datadoghq.com");

        let (config, errors) = translate_stream(&[
            ("site", json!("us5.datadoghq.com"), StreamProvenance::Explicit),
            ("dd_url", json!(""), StreamProvenance::Explicit),
        ]);
        assert!(errors.is_none());
        assert_eq!(
            config.shared.endpoints.primary_endpoint(),
            "https://app.us5.datadoghq.com"
        );
    }

    #[test]
    fn v3_sketch_payload_limits_resolve_fallbacks_and_overrides() {
        for (compressed, uncompressed, points, expected) in [
            (0, 0, 0, (100_000, 300_000, usize::MAX)),
            (-1, -2, -3, (100_000, 300_000, usize::MAX)),
            (110_000, 330_000, 43, (110_000, 330_000, 43)),
            (110_000, 0, 0, (110_000, 300_000, usize::MAX)),
        ] {
            let (config, errors) = translate_explicit(json!({
                "serializer_max_payload_size": 100_000,
                "serializer_max_uncompressed_payload_size": 300_000,
                "serializer_experimental_use_v3_api": {"sketches": {
                    "max_compressed_payload_size": compressed,
                    "max_uncompressed_payload_size": uncompressed,
                    "max_points_per_payload": points,
                }},
            }));
            assert!(errors.is_none(), "{errors:?}");
            let sketches = &config.shared.metrics_encoding.v3_api.sketches;
            assert_eq!(
                (
                    sketches.max_compressed_payload_size,
                    sketches.max_uncompressed_payload_size,
                    sketches.max_points_per_payload
                ),
                expected
            );
        }

        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none(), "{errors:?}");
        let sketches = &config.shared.metrics_encoding.v3_api.sketches;
        assert_eq!(
            (
                sketches.max_compressed_payload_size,
                sketches.max_uncompressed_payload_size,
                sketches.max_points_per_payload
            ),
            (2_621_440, 4_194_304, usize::MAX)
        );
    }

    // The Agent streams `serializer_zstd_compressor_level` at its schema default of 1 even when the
    // operator configured nothing. ADP wants its own default of 3, so it applies the Agent's level only
    // when an input set one. Comparing the value against 1 also discarded an operator who deliberately
    // asked for 1; provenance separates the two.
    #[test]
    fn the_agent_zstd_level_is_honored_only_when_explicit() {
        let (config, errors) =
            translate_stream(&[("serializer_zstd_compressor_level", json!(1), StreamProvenance::Default)]);

        assert!(errors.is_none());
        assert_eq!(
            DEFAULT_ZSTD_COMPRESSOR_LEVEL,
            config.shared.endpoints.compression.effective_zstd_level()
        );

        let (config, errors) = translate_explicit(json!({ "serializer_zstd_compressor_level": 1 }));

        assert!(errors.is_none());
        assert_eq!(1, config.shared.endpoints.compression.effective_zstd_level());
    }

    #[test]
    fn defaulted_data_plane_overrides_do_not_replace_derived_values() {
        let (config, errors) = translate_stream(&[
            ("aggregator_stop_timeout", json!(8), StreamProvenance::Explicit),
            ("forwarder_stop_timeout", json!(9), StreamProvenance::Explicit),
            ("data_plane.stop_timeout", json!(17), StreamProvenance::Default),
            ("serializer_zstd_compressor_level", json!(5), StreamProvenance::Explicit),
            (
                "data_plane.serializer_zstd_compressor_level",
                json!(3),
                StreamProvenance::Default,
            ),
        ]);

        assert!(errors.is_none());
        assert_eq!(config.control.stop_timeout, None);
        assert_eq!(5, config.shared.endpoints.compression.effective_zstd_level());
    }

    #[test]
    fn the_adp_zstd_level_wins_over_an_explicit_agent_level() {
        let (config, errors) = translate_explicit(json!({
            "serializer_zstd_compressor_level": 5,
            "data_plane": { "serializer_zstd_compressor_level": 4 },
        }));

        assert!(errors.is_none());
        assert_eq!(4, config.shared.endpoints.compression.effective_zstd_level());
    }

    #[test]
    fn an_out_of_range_agent_zstd_level_records_a_translation_error() {
        let (config, errors) = translate_explicit(json!({
            "serializer_zstd_compressor_level": i64::from(i32::MAX) + 1,
        }));

        let errors = errors.expect("out-of-range zstd level should record a translation error");
        assert!(errors.to_string().contains("serializer_zstd_compressor_level"));
        assert_eq!(
            DEFAULT_ZSTD_COMPRESSOR_LEVEL,
            config.shared.endpoints.compression.effective_zstd_level()
        );
    }

    #[test]
    fn forwarder_waits_for_inflight_requests_unless_set() {
        let (config, errors) = translate_stream(&[(
            "forwarder_stop_wait_for_inflight",
            json!(false),
            StreamProvenance::Default,
        )]);
        assert!(errors.is_none());
        assert!(config.shared.endpoints.forwarder.stop_wait_for_inflight);

        let (config, errors) = translate_explicit(json!({ "forwarder_stop_wait_for_inflight": false }));
        assert!(errors.is_none());
        assert!(!config.shared.endpoints.forwarder.stop_wait_for_inflight);
    }

    #[test]
    fn an_explicit_data_plane_stop_timeout_is_an_override() {
        let (config, errors) = translate_explicit(json!({
            "data_plane": { "stop_timeout": 45 },
        }));

        assert!(errors.is_none());
        assert_eq!(config.control.stop_timeout, Some(Duration::from_secs(45)));
    }

    #[test]
    fn forwarder_backoff_uses_agent_fallbacks() {
        let (config, errors) = translate_explicit(json!({
            "forwarder_backoff_base": -0.5,
            "forwarder_backoff_factor": 1.5,
            "forwarder_backoff_max": -0.5,
        }));

        assert!(errors.is_none());
        let defaults = DatadogConfiguration::schema_defaults();
        let forwarder = &config.shared.endpoints.forwarder;
        assert_eq!(forwarder.backoff_base, defaults.forwarder_backoff_base);
        assert_eq!(forwarder.backoff_factor, defaults.forwarder_backoff_factor);
        assert_eq!(forwarder.backoff_max, defaults.forwarder_backoff_max);
    }

    #[test]
    fn unsafe_forwarder_backoff_durations_record_translation_errors() {
        let (_, errors) = translate_explicit(json!({ "forwarder_backoff_base": 1e100 }));
        assert!(errors
            .expect("an unrepresentable base should record an error")
            .to_string()
            .contains("forwarder_backoff_base"));

        let (_, errors) = translate_explicit(json!({
            "forwarder_backoff_base": 2.5,
            "forwarder_backoff_max": 2.4,
        }));
        // The reason is fixed text, so this checks that it names the other setting correctly.
        assert_eq!(
            errors
                .expect("a maximum below the base should record an error")
                .into_iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [format!(
                "error translating config key `forwarder_backoff_max`, must be greater than or equal to `{}`",
                leaves::FORWARDER_BACKOFF_BASE.key
            )]
        );
    }

    #[test]
    fn forwarder_storage_path_ignores_only_unresolved_defaults() {
        let (config, errors) = translate_stream(&[(
            "forwarder_storage_path",
            json!("${run_path}/transactions_to_retry"),
            StreamProvenance::Default,
        )]);
        assert!(errors.is_none());
        assert_eq!(config.shared.endpoints.forwarder.storage_path, PathBuf::new());

        let resolved = "/var/lib/datadog/transactions_to_retry";
        let (config, errors) =
            translate_stream(&[("forwarder_storage_path", json!(resolved), StreamProvenance::Default)]);
        assert!(errors.is_none());
        assert_eq!(config.shared.endpoints.forwarder.storage_path, PathBuf::from(resolved));
    }

    #[test]
    fn logging_file_and_max_size_record_whether_an_operator_set_them() {
        let (config, errors) = translate_stream(&[
            (
                "data_plane.log_file",
                json!("/var/log/datadog/agent-data-plane.log"),
                StreamProvenance::Default,
            ),
            ("log_file_max_size", json!("10Mb"), StreamProvenance::Default),
        ]);
        assert!(errors.is_none());
        let logging = &config.control.logging;
        assert_defaulted(&logging.file, "/var/log/datadog/agent-data-plane.log".to_string());
        assert_defaulted(&logging.file_max_size, 10_485_760);

        let (config, errors) = translate_explicit(json!({
            "data_plane": { "log_file": "/tmp/adp.log" },
            "log_file_max_size": "1MiB",
        }));
        assert!(errors.is_none());
        let logging = &config.control.logging;
        assert_explicit(&logging.file, "/tmp/adp.log".to_string());
        assert_explicit(&logging.file_max_size, 1024 * 1024);
    }

    /// Reads one translated byte count out of the model.
    type ReadSize = fn(&SalukiConfiguration) -> u64;

    /// Each `GetSizeInBytes` key with a reader for its translated byte count.
    const SIZE_KEYS: [(&str, ReadSize); 2] = [
        ("log_file_max_size", |config| config.control.logging.file_max_size.value),
        ("dogstatsd_log_file_max_size", |config| {
            config.domains.dogstatsd.debug_log.log_file_max_size
        }),
    ];

    #[test]
    fn size_settings_translate_the_agents_size_grammar() {
        // Each value is an Agent-valid spelling; the exact parser matrix is in `size_in_bytes`.
        for (key, size) in SIZE_KEYS {
            for (raw, expected) in [("10MB", 10_485_760), ("5KB", 5_120), ("0x10KB", 16_384)] {
                let (config, errors) = translate_explicit(json!({ key: raw }));
                assert!(errors.is_none(), "{key}: {raw}");
                assert_eq!(size(&config), expected, "{key}: {raw}");
            }
        }
    }

    #[test]
    fn size_settings_the_agent_cannot_parse_keep_their_bytesize_reading() {
        // The Agent reads each of these as 0. ADP reads them with `bytesize`, in its units, and rejects
        // what `bytesize` cannot parse.
        for (key, size) in SIZE_KEYS {
            for (raw, expected) in [("10MiB", 10_485_760), ("1.5MB", 1_500_000), ("10K", 10_000), ("1B", 1)] {
                let (config, errors) = translate_explicit(json!({ key: raw }));
                assert!(errors.is_none(), "{key}: {raw}");
                assert_eq!(size(&config), expected, "{key}: {raw}");
            }

            for raw in ["-1MB", "abc"] {
                let (_, errors) = translate_explicit(json!({ key: raw }));
                let errors = errors.unwrap_or_else(|| panic!("`{raw}` for {key} should record an error"));
                assert!(
                    errors
                        .to_string()
                        .contains(&format!("`{key}`, expected a size, such as `10MB`")),
                    "{errors}"
                );
                let cause = only_cause(&errors);
                assert!(cause.contains(raw), "{cause}");
            }
        }
    }

    #[test]
    fn negative_log_file_max_rolls_records_translation_error() {
        // A negative roll count is not a smaller retention policy: clamping it would silently accept an
        // invalid setting, so translation rejects it instead.
        let (config, errors) = translate_explicit(json!({ "log_file_max_rolls": -1 }));

        assert_eq!(config.control.logging.file_max_rolls, 0);
        let error = errors.expect("negative log file max rolls should record an error");
        assert!(error.to_string().contains("log_file_max_rolls"));
        assert!(error.to_string().contains("greater than or equal to 0"));
    }

    #[test]
    fn retry_queue_sizes_are_honored_only_when_explicit() {
        // The Core Agent streams both keys even when the operator configured neither. Treating those
        // defaults as explicit settings would hide a value supplied through the deprecated key.
        let (config, errors) = translate_stream(&[
            ("forwarder_retry_queue_max_size", json!(0), StreamProvenance::Default),
            (
                "forwarder_retry_queue_payloads_max_size",
                json!(15 * 1024 * 1024),
                StreamProvenance::Default,
            ),
        ]);
        assert!(errors.is_none());
        // The schema defaults are still the effective values.
        let forwarder = &config.shared.endpoints.forwarder;
        assert_defaulted(&forwarder.retry_queue_max_size, 0);
        assert_defaulted(&forwarder.retry_queue_payloads_max_size, 15 * 1024 * 1024);

        // Only the deprecated key is explicit, so the retry configuration must use it.
        let (config, errors) = translate_explicit(json!({ "forwarder_retry_queue_max_size": 42 }));
        assert!(errors.is_none());
        let forwarder = &config.shared.endpoints.forwarder;
        assert_explicit(&forwarder.retry_queue_max_size, 42);
        assert_defaulted(&forwarder.retry_queue_payloads_max_size, 15 * 1024 * 1024);

        // Only the new key is explicit.
        let (config, errors) = translate_explicit(json!({ "forwarder_retry_queue_payloads_max_size": 1024 }));
        assert!(errors.is_none());
        let forwarder = &config.shared.endpoints.forwarder;
        assert_explicit(&forwarder.retry_queue_payloads_max_size, 1024);
        assert_defaulted(&forwarder.retry_queue_max_size, 0);
    }

    #[test]
    fn an_explicit_retry_queue_size_of_zero_is_not_a_default() {
        // `0` is this deprecated key's schema default and also a value an operator can set. Comparing
        // values conflated the two, silently discarding the operator's setting.
        let (config, errors) = translate_explicit(json!({ "forwarder_retry_queue_max_size": 0 }));

        assert!(errors.is_none());
        assert_explicit(&config.shared.endpoints.forwarder.retry_queue_max_size, 0);
    }

    #[test]
    fn padded_failover_endpoint_settings_are_trimmed() {
        // A padded value must resolve to the same endpoint as a bare one. Carrying the whitespace
        // through would compose an intake URL the forwarder cannot parse.
        let (config, errors) = translate_explicit(json!({
            "multi_region_failover": { "api_key": " mrf-key ", "site": " datadoghq.eu " }
        }));

        assert!(errors.is_none());
        let mrf = &config.domains.multi_region_failover;
        assert_eq!(Some("mrf-key"), mrf.api_key.as_deref());
        assert_eq!(Some("datadoghq.eu"), mrf.site.as_deref());
        assert_eq!(
            Some("https://app.mrf.datadoghq.eu".to_string()),
            mrf.metrics_endpoint_url()
        );
        assert_eq!(
            Some("https://trace.agent.mrf.datadoghq.eu".to_string()),
            mrf.traces_endpoint_url()
        );

        let (config, errors) = translate_explicit(json!({
            "multi_region_failover": { "dd_url": "  https://custom-mrf.example.com  " }
        }));

        assert!(errors.is_none());
        assert_eq!(
            Some("https://custom-mrf.example.com"),
            config.domains.multi_region_failover.dd_url.as_deref()
        );
    }

    #[test]
    fn a_blank_failover_endpoint_setting_is_unset() {
        // A whitespace-only value says no more than an absent one. Retaining it would report the
        // failover region as credentialed when its key is blank.
        let (config, errors) = translate_explicit(json!({
            "multi_region_failover": { "enabled": true, "api_key": "   ", "site": "\t", "dd_url": " " }
        }));

        assert!(errors.is_none());
        let mrf = &config.domains.multi_region_failover;
        assert_eq!(None, mrf.api_key);
        assert_eq!(None, mrf.site);
        assert_eq!(None, mrf.dd_url);
        assert_eq!(None, mrf.metrics_endpoint_url());
        assert_eq!(None, mrf.traces_endpoint_url());
    }

    #[test]
    fn failover_apm_translates_to_apm_failover() {
        for (sources, expected) in [
            (json!({}), false),
            (json!({ "multi_region_failover": { "failover_apm": true } }), true),
            (json!({ "multi_region_failover": { "failover_apm": false } }), false),
        ] {
            let (config, errors) = translate_explicit(sources.clone());

            assert!(errors.is_none());
            assert_eq!(expected, config.domains.multi_region_failover.apm_failover, "{sources}");
        }
    }

    #[test]
    fn secrets_settings_default_to_schema_values_when_unset() {
        let (config, errors) = translate_explicit(json!({}));

        assert!(errors.is_none());
        let secrets = &config.shared.secrets;
        assert_eq!(None, secrets.backend_command);
        assert_eq!(0, secrets.refresh_on_api_key_failure_interval);
        assert!(!secrets.in_use());
    }

    #[test]
    fn secrets_settings_translate_and_normalize() {
        let (config, errors) = translate_explicit(json!({
            "secret_backend_command": "  /usr/bin/fetch-secrets  ",
            "secret_refresh_on_api_key_failure_interval": 5
        }));

        assert!(errors.is_none());
        let secrets = &config.shared.secrets;
        assert_eq!(Some("/usr/bin/fetch-secrets"), secrets.backend_command.as_deref());
        assert_eq!(5, secrets.refresh_on_api_key_failure_interval);
        assert!(secrets.in_use());

        // A blank command says no more than an absent one.
        let (config, errors) = translate_explicit(json!({ "secret_backend_command": "   " }));

        assert!(errors.is_none());
        assert_eq!(None, config.shared.secrets.backend_command);
        assert!(!config.shared.secrets.in_use());
    }

    #[test]
    fn a_negative_secret_refresh_interval_is_clamped_rather_than_rejected() {
        // The Core Agent accepts a negative interval without complaint, and it means the same thing as
        // no interval, so translation must not fail and leave ADP unable to start.
        let (config, errors) = translate_explicit(json!({ "secret_refresh_on_api_key_failure_interval": -1 }));

        assert!(errors.is_none());
        assert_eq!(0, config.shared.secrets.refresh_on_api_key_failure_interval);
        assert!(!config.shared.secrets.in_use());
    }

    #[test]
    fn cluster_agent_settings_default_to_schema_values_when_unset() {
        let (config, errors) = translate_explicit(json!({}));

        assert!(errors.is_none());
        let cluster_agent = &config.shared.cluster_agent;
        assert!(!cluster_agent.enabled);
        assert_eq!(None, cluster_agent.url);
        assert_eq!(None, cluster_agent.auth_token);
        assert_eq!("datadog-cluster-agent", cluster_agent.kubernetes_service_name);
    }

    #[test]
    fn padded_cluster_agent_settings_are_trimmed() {
        // Whitespace around the endpoint would travel into the request URL, and whitespace around the
        // token would be sent as part of the credential.
        let (config, errors) = translate_explicit(json!({
            "cluster_agent": {
                "enabled": true,
                "url": " https://cluster-agent.example.com ",
                "auth_token": " cluster-agent-token ",
                "kubernetes_service_name": " custom-cluster-agent "
            }
        }));

        assert!(errors.is_none());
        let cluster_agent = &config.shared.cluster_agent;
        assert_eq!(Some("https://cluster-agent.example.com"), cluster_agent.url.as_deref());
        assert_eq!(Some("cluster-agent-token"), cluster_agent.auth_token.as_deref());
        assert_eq!("custom-cluster-agent", cluster_agent.kubernetes_service_name);
    }

    #[test]
    fn a_blank_cluster_agent_setting_is_unset() {
        // A blank URL or token says no more than an absent one. A blank service name is different: it
        // is the way to ask that the injected Kubernetes environment variables be ignored, so it stays
        // empty instead of falling back to the schema default.
        let (config, errors) = translate_explicit(json!({
            "cluster_agent": {
                "enabled": true,
                "url": "  ",
                "auth_token": "\t",
                "kubernetes_service_name": "   "
            }
        }));

        assert!(errors.is_none());
        let cluster_agent = &config.shared.cluster_agent;
        assert_eq!(None, cluster_agent.url);
        assert_eq!(None, cluster_agent.auth_token);
        assert_eq!("", cluster_agent.kubernetes_service_name);
    }

    #[test]
    fn metric_filterlist_and_match_prefix_translate_independently() {
        let cases = [
            (
                json!({ "metric_filterlist": ["current"], "metric_filterlist_match_prefix": true }),
                MetricFilter {
                    values: vec!["current".to_string()],
                    match_prefix: true,
                    prefix_rules: Vec::new(),
                },
            ),
            (
                json!({ "metric_filterlist": [], "metric_filterlist_match_prefix": true }),
                MetricFilter {
                    values: Vec::new(),
                    match_prefix: true,
                    prefix_rules: Vec::new(),
                },
            ),
            (json!({}), MetricFilter::default()),
        ];

        for (source, expected) in cases {
            let (config, errors) = translate_explicit(source.clone());
            assert!(errors.is_none(), "{source}");
            assert_eq!(config.domains.dogstatsd.metric_filter, expected, "{source}");
        }
    }

    #[test]
    fn metric_filter_prefix_rules_translate() {
        let (config, errors) = translate_explicit(json!({
            "metric_filterlist_prefix": [
                {
                    "prefix": "service.",
                    "except_prefix": ["service.keep."],
                    "except_exact": ["service.keep.exact"],
                },
                {
                    "prefix": "db.",
                    "except_exact": ["db.status"],
                },
            ],
        }));

        assert!(errors.is_none());
        assert_eq!(
            config.domains.dogstatsd.metric_filter.prefix_rules,
            vec![
                MetricPrefixRule {
                    prefix: "service.".to_string(),
                    except_prefix: vec!["service.keep.".to_string()],
                    except_exact: vec!["service.keep.exact".to_string()],
                },
                MetricPrefixRule {
                    prefix: "db.".to_string(),
                    except_prefix: Vec::new(),
                    except_exact: vec!["db.status".to_string()],
                },
            ]
        );
    }

    #[test]
    fn metric_filter_prefix_rules_without_optional_fields_keep_empty_exceptions() {
        let (config, errors) = translate_explicit(json!({
            "metric_filterlist_prefix": [
                { "prefix": "requests." }
            ],
        }));

        assert!(errors.is_none());
        assert_eq!(
            config.domains.dogstatsd.metric_filter.prefix_rules,
            vec![MetricPrefixRule {
                prefix: "requests.".to_string(),
                except_prefix: Vec::new(),
                except_exact: Vec::new(),
            }]
        );
    }

    #[test]
    fn metric_filter_prefix_rules_with_null_optional_fields_keep_empty_exceptions() {
        let (config, errors) = translate_explicit(json!({
            "metric_filterlist_prefix": [
                {
                    "prefix": "requests.",
                    "except_prefix": null,
                    "except_exact": null,
                }
            ],
        }));

        assert!(errors.is_none());
        assert_eq!(
            config.domains.dogstatsd.metric_filter.prefix_rules,
            vec![MetricPrefixRule {
                prefix: "requests.".to_string(),
                except_prefix: Vec::new(),
                except_exact: Vec::new(),
            }]
        );
    }

    #[test]
    fn metric_filter_prefix_rules_decode_like_mapstructure() {
        // `structure.UnmarshalKey` decodes with weakly typed input: a missing `prefix` is the empty
        // prefix, scalars become strings, and list fields take a comma-separated string or one scalar.
        let (config, errors) = translate_explicit(json!({
            "metric_filterlist_prefix": [
                { "except_exact": ["keep.exact"], "unknown": {"nested": true} },
                { "Prefix": "cased.", "EXCEPT_PREFIX": "cased.a,cased.b", "prefix_typo": "ignored" },
                { "prefix": 1.5, "except_prefix": true, "except_exact": [7, false, null] },
                { "prefix": "empty.", "except_prefix": "", "except_exact": {} },
            ],
        }));

        assert!(errors.is_none());
        assert_eq!(
            config.domains.dogstatsd.metric_filter.prefix_rules,
            vec![
                MetricPrefixRule {
                    prefix: String::new(),
                    except_prefix: Vec::new(),
                    except_exact: vec!["keep.exact".to_string()],
                },
                MetricPrefixRule {
                    prefix: "cased.".to_string(),
                    except_prefix: vec!["cased.a".to_string(), "cased.b".to_string()],
                    except_exact: Vec::new(),
                },
                MetricPrefixRule {
                    prefix: "1.5".to_string(),
                    except_prefix: vec!["1".to_string()],
                    except_exact: vec!["7".to_string(), "0".to_string(), String::new()],
                },
                MetricPrefixRule {
                    prefix: "empty.".to_string(),
                    except_prefix: Vec::new(),
                    except_exact: Vec::new(),
                },
            ]
        );
    }

    #[test]
    fn an_undecodable_metric_filter_prefix_list_yields_no_rules() {
        // The Agent logs the decoding error and runs with no prefix rules at all, so one bad entry
        // also drops the valid ones, and the configuration is not rejected.
        let malformed = [
            json!({ "prefix": ["not", "a", "string"] }),
            json!({ "prefix": { "not": "a string" } }),
            json!({ "prefix": "x.", "except_prefix": { "not": "a list" } }),
            json!({ "prefix": "x.", "except_exact": [["nested"]] }),
        ];
        for entry in malformed {
            let (config, errors) = translate_explicit(json!({
                "metric_filterlist_prefix": [{ "prefix": "valid." }, entry.clone()],
            }));

            assert!(errors.is_none(), "{entry}");
            assert!(
                config.domains.dogstatsd.metric_filter.prefix_rules.is_empty(),
                "{entry}"
            );
        }
    }

    #[test]
    fn metric_namespace_translates_schema_default_and_blacklist() {
        let (default_config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        assert_eq!(
            default_config
                .domains
                .dogstatsd
                .prefix_filter
                .metric_namespace_blocklist,
            DatadogConfiguration::default().statsd_metric_namespace_blacklist
        );

        let (config, errors) = translate_explicit(json!({
            "statsd_metric_namespace": "tenant",
            "statsd_metric_namespace_blacklist": ["custom"],
            // The Agent has no such key, so it is ignored rather than read as the blacklist.
            "statsd_metric_namespace_blocklist": ["ignored"],
        }));
        assert!(errors.is_none());
        assert_eq!(config.domains.dogstatsd.prefix_filter.metric_namespace, "tenant");
        assert_eq!(
            config.domains.dogstatsd.prefix_filter.metric_namespace_blocklist,
            vec!["custom".to_string()]
        );
    }

    #[test]
    fn tag_filter_actions_preserve_tolerant_parsing() {
        use agent_data_plane_config::domains::dogstatsd::FilterAction;

        let (config, errors) = translate_explicit(json!({
            "metric_tag_filterlist": [
                { "metric_name": "missing", "tags": ["a"] },
                { "metric_name": "null", "action": null, "tags": ["b"] },
                { "metric_name": "empty", "action": "", "tags": ["c"] },
                { "metric_name": "include", "action": "include", "tags": ["d"] },
                { "metric_name": "exclude", "action": "exclude", "tags": ["e"] },
                { "metric_name": "unknown", "action": "exlude", "tags": ["f"] },
            ],
        }));

        assert!(errors.is_none());
        let entries = &config.domains.dogstatsd.tag_filterlist;
        let actions: Vec<_> = entries.iter().map(|entry| entry.action).collect();
        assert_eq!(
            actions,
            vec![
                FilterAction::Exclude,
                FilterAction::Exclude,
                FilterAction::Exclude,
                FilterAction::Include,
                FilterAction::Exclude,
                FilterAction::Exclude,
            ]
        );
        assert_eq!(entries[0].metric_name, "missing");
        assert_eq!(entries[5].tags, ["f"]);
    }

    #[test]
    fn tag_filter_entry_without_tags_is_kept_with_no_tags() {
        let (config, errors) = translate_explicit(json!({
            "metric_tag_filterlist": [{ "metric_name": "svc.latency" }],
        }));

        assert!(errors.is_none(), "the Agent accepts an entry without tags");
        let entries = &config.domains.dogstatsd.tag_filterlist;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].metric_name, "svc.latency");
        assert!(entries[0].tags.is_empty());
    }

    #[test]
    fn malformed_tag_filter_entry_does_not_drop_valid_neighbors() {
        let (config, errors) = translate_explicit(json!({
            "metric_tag_filterlist": [
                { "metric_name": "before", "tags": ["a"] },
                { "tags": ["orphan"] },
                { "metric_name": "after", "tags": ["b"] },
            ],
        }));

        let names: Vec<_> = config
            .domains
            .dogstatsd
            .tag_filterlist
            .iter()
            .map(|entry| entry.metric_name.as_str())
            .collect();
        assert_eq!(names, ["before", "after"]);
        assert!(
            errors.is_some(),
            "an entry without a metric name must record a translation error"
        );
    }

    #[test]
    fn each_bad_list_entry_records_an_error_with_its_index() {
        let (_, errors) = translate_explicit(json!({
            "metric_tag_filterlist": ["cr-a", { "metric_name": "valid" }, { "tags": ["orphan"] }],
        }));

        let errors = errors.expect("the bad entries should record translation errors");
        let entries: Vec<_> = errors.into_iter().map(|error| (error.key(), error.entry())).collect();
        assert_eq!(
            entries,
            [("metric_tag_filterlist", Some(0)), ("metric_tag_filterlist", Some(2))]
        );
    }

    #[test]
    fn warnings_for_unusable_list_settings_name_the_entry_and_omit_the_value() {
        // Mapping and prefix rules are dropped with a warning instead of an error.
        for (sources, expected) in [
            (
                json!({ "dogstatsd_mapper_profiles": [{ "name": "valid", "prefix": "valid." }, "secret-api-key"] }),
                "`dogstatsd_mapper_profiles`, entry 1, expected a map with `name` and `prefix`, and optionally a list of `mappings`",
            ),
            (
                json!({ "metric_filterlist_prefix": [{ "prefix": "valid." }, { "prefix": ["secret-api-key"] }] }),
                "`metric_filterlist_prefix`, entry 1, `prefix` can't be read as a string",
            ),
            (
                json!({ "metric_filterlist_prefix": [{ "except_exact": [["secret-api-key"]] }] }),
                "`metric_filterlist_prefix`, entry 0, `except_exact` can't be read as a list of strings",
            ),
        ] {
            let ((_, errors), events) = log_capture::capture(|| translate_explicit(sources));

            assert!(errors.is_none(), "{errors:?}");
            let fields: Vec<_> = events.iter().flat_map(|event| event.fields.values()).collect();
            assert!(fields.iter().any(|field| field.contains(expected)), "{fields:?}");
            assert!(
                !fields.iter().any(|field| field.contains("secret-api-key")),
                "{fields:?}"
            );
        }
    }

    #[test]
    fn ipc_settings_default_to_schema_values_when_unset() {
        // The typed model derives `Default`, so a translation that silently skipped these keys would
        // leave zeroes behind and still look healthy. Pin the schema defaults instead.
        let (config, errors) = translate_explicit(json!({}));

        assert!(errors.is_none());
        assert_eq!(config.control.ipc.cmd_port, 5001);
        assert_eq!(config.control.ipc.grpc_max_message_size, 128 * 1024 * 1024);
        assert_eq!(config.control.ipc.vsock_addr, "");
    }

    #[test]
    fn ipc_auth_paths_preserve_empty_defaults_and_explicit_values() {
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        assert!(config.control.ipc.auth_token_file_path.as_os_str().is_empty());
        assert!(config.control.ipc.ipc_cert_file_path.as_os_str().is_empty());

        let (config, errors) = translate_explicit(json!({
            "auth_token_file_path": "/secret/auth_token",
            "ipc_cert_file_path": "/secret/ipc_cert.pem",
        }));
        assert!(errors.is_none());
        assert_eq!(
            config.control.ipc.auth_token_file_path,
            PathBuf::from("/secret/auth_token")
        );
        assert_eq!(
            config.control.ipc.ipc_cert_file_path,
            PathBuf::from("/secret/ipc_cert.pem")
        );
    }

    #[test]
    fn logs_agent_is_enabled_by_either_logs_enabled_or_log_enabled() {
        // Like the Datadog Agent, the deprecated `log_enabled` isn't a former name of `logs_enabled`: either key being
        // `true` enables the logs agent, whichever of the two is read last.
        let (config, errors) = translate_explicit(json!({}));
        assert!(errors.is_none());
        assert!(!config.control.logs_enabled);

        let (config, errors) = translate_explicit(json!({ "logs_enabled": true, "log_enabled": false }));
        assert!(errors.is_none());
        assert!(config.control.logs_enabled);

        let (config, errors) = translate_explicit(json!({ "logs_enabled": false, "log_enabled": true }));
        assert!(errors.is_none());
        assert!(config.control.logs_enabled);
    }

    #[test]
    fn ipc_host_defaults_to_localhost() {
        let (config, errors) = translate_explicit(json!({}));

        assert!(errors.is_none());
        assert_eq!(config.control.ipc.cmd_host, "localhost");
    }

    #[test]
    fn ipc_host_uses_cmd_host_unless_ipc_address_is_explicitly_set() {
        #[track_caller]
        fn assert_ipc_host(config: &SalukiConfiguration, errors: Option<TranslateErrors>, expected: &str) {
            assert!(errors.is_none());
            assert_eq!(config.control.ipc.cmd_host, expected);
        }

        // `cmd_host` alone.
        let (config, errors) = translate_explicit(json!({ "cmd_host": "::1" }));
        assert_ipc_host(&config, errors, "::1");

        // `ipc_address` alone.
        let (config, errors) = translate_explicit(json!({ "ipc_address": "127.0.0.2" }));
        assert_ipc_host(&config, errors, "127.0.0.2");

        // Like the Datadog Agent, an explicitly set `ipc_address` takes precedence over `cmd_host`.
        let (config, errors) = translate_explicit(json!({ "cmd_host": "127.0.0.2", "ipc_address": "::1" }));
        assert_ipc_host(&config, errors, "::1");

        // The Core Agent streams `ipc_address` at its default even when only `cmd_host` is configured, and that
        // default must not override `cmd_host`.
        let (config, errors) = translate_stream(&[
            ("cmd_host", json!("127.0.0.2"), StreamProvenance::Explicit),
            ("ipc_address", json!("localhost"), StreamProvenance::Default),
        ]);
        assert_ipc_host(&config, errors, "127.0.0.2");
    }

    #[test]
    fn cmd_port_preserves_u16_validation() {
        for value in [0, 5001, u16::MAX as i64] {
            let (config, errors) = translate_explicit(json!({ "cmd_port": value }));

            assert!(errors.is_none());
            assert_eq!(config.control.ipc.cmd_port, value as u16);
        }

        for value in [-1, u16::MAX as i64 + 1] {
            let (config, errors) = translate_explicit(json!({ "cmd_port": value }));

            assert_eq!(config.control.ipc.cmd_port, 0);
            let errors = errors.expect("an out-of-range port should record a translation error");
            assert!(errors.to_string().contains("cmd_port"));
        }
    }

    #[test]
    fn negative_ipc_grpc_max_message_size_is_rejected() {
        let (config, errors) = translate_explicit(json!({
            "agent_ipc": { "grpc_max_message_size": -1 },
        }));

        assert_eq!(config.control.ipc.grpc_max_message_size, 0);
        let errors = errors.expect("a negative maximum message size must record a translation error");
        assert!(errors.to_string().contains("agent_ipc.grpc_max_message_size"));
    }

    #[test]
    fn negative_tag_filter_cache_capacity_is_rejected() {
        let (config, errors) = translate_explicit(json!({
            "data_plane": { "dogstatsd": { "aggregator_tag_filter_cache_capacity": -1 } },
        }));

        assert_eq!(
            config
                .domains
                .dogstatsd
                .aggregation
                .aggregator_tag_filter_cache_capacity,
            0
        );
        let errors = errors.expect("a negative cache capacity must record a translation error");
        assert!(errors
            .to_string()
            .contains("data_plane.dogstatsd.aggregator_tag_filter_cache_capacity"));
    }

    #[test]
    fn otlp_trace_internal_port_preserves_u16_validation() {
        // The typed forwarder receives this value after translation. Rejecting conversion here
        // preserves the u16 validation formerly provided by GenericConfiguration instead of
        // clamping invalid ports.
        for value in [0, 5003, u16::MAX as i64] {
            let (config, errors) = translate_explicit(json!({
                "otlp_config": { "traces": { "internal_port": value } }
            }));

            assert!(errors.is_none());
            assert_eq!(config.domains.otlp.traces.internal_port, value as u16);
        }

        for value in [-1, u16::MAX as i64 + 1] {
            let (config, errors) = translate_explicit(json!({
                "otlp_config": { "traces": { "internal_port": value } }
            }));

            assert_eq!(config.domains.otlp.traces.internal_port, 0);
            let errors = errors.expect("an out-of-range port should record a translation error");
            assert!(errors.to_string().contains("otlp_config.traces.internal_port"));
        }
    }

    #[test]
    fn summary_mode_translates_known_values() {
        let (config, errors) = translate_explicit(json!({
            "otlp_config": {
                "metrics": {
                    "summaries": {
                        "mode": "noquantiles"
                    }
                }
            }
        }));

        assert!(errors.is_none());
        assert_eq!(config.domains.otlp.metrics.summaries.mode, SummaryMode::NoQuantiles);
    }

    #[test]
    fn invalid_summary_mode_records_error_and_keeps_default() {
        let (config, errors) = translate_explicit(json!({
            "otlp_config": {
                "metrics": {
                    "summaries": {
                        "mode": "unsupported"
                    }
                }
            }
        }));

        assert_eq!(config.domains.otlp.metrics.summaries.mode, SummaryMode::Gauges);
        let errors = errors.expect("invalid mode should record a translation error");
        assert!(errors.to_string().contains("otlp_config.metrics.summaries.mode"));
        assert!(errors.to_string().contains("expected `gauges` or `noquantiles`"));
        assert!(only_cause(&errors).contains("unknown summary mode `unsupported`"));
    }

    #[test]
    fn cumulative_monotonic_sum_mode_translates_known_values() {
        let (config, errors) = translate_explicit(json!({
            "otlp_config": {
                "metrics": {
                    "sums": {
                        "cumulative_monotonic_mode": "raw_value"
                    }
                }
            }
        }));

        assert!(errors.is_none());
        assert_eq!(
            config.domains.otlp.metrics.sums.cumulative_monotonic_mode,
            CumulativeMonotonicMode::RawValue
        );
    }

    #[test]
    fn invalid_cumulative_monotonic_sum_mode_records_error_and_keeps_default() {
        let (config, errors) = translate_explicit(json!({
            "otlp_config": {
                "metrics": {
                    "sums": {
                        "cumulative_monotonic_mode": "unsupported"
                    }
                }
            }
        }));

        assert_eq!(
            config.domains.otlp.metrics.sums.cumulative_monotonic_mode,
            CumulativeMonotonicMode::ToDelta
        );
        let errors = errors.expect("invalid mode should record a translation error");
        assert!(errors
            .to_string()
            .contains("otlp_config.metrics.sums.cumulative_monotonic_mode"));
        assert!(errors.to_string().contains("expected `to_delta` or `raw_value`"));
        assert!(only_cause(&errors).contains("unknown cumulative monotonic sum mode `unsupported`"));
    }

    #[test]
    fn initial_cumulative_monotonic_value_translates_known_values() {
        for (value, expected) in [
            ("auto", InitialCumulativeMonotonicValue::Auto),
            ("drop", InitialCumulativeMonotonicValue::Drop),
            ("keep", InitialCumulativeMonotonicValue::Keep),
        ] {
            let (config, errors) = translate_explicit(json!({
                "otlp_config": {
                    "metrics": {
                        "sums": {
                            "initial_cumulative_monotonic_value": value
                        }
                    }
                }
            }));

            assert!(errors.is_none());
            assert_eq!(
                config.domains.otlp.metrics.sums.initial_cumulative_monotonic_value,
                expected
            );
        }
    }

    #[test]
    fn invalid_initial_cumulative_monotonic_value_records_error_and_keeps_default() {
        let (config, errors) = translate_explicit(json!({
            "otlp_config": {
                "metrics": {
                    "sums": {
                        "initial_cumulative_monotonic_value": "unsupported"
                    }
                }
            }
        }));

        assert_eq!(
            config.domains.otlp.metrics.sums.initial_cumulative_monotonic_value,
            InitialCumulativeMonotonicValue::Auto
        );
        let errors = errors.expect("invalid value should record a translation error");
        assert!(errors
            .to_string()
            .contains("otlp_config.metrics.sums.initial_cumulative_monotonic_value"));
        assert!(errors.to_string().contains("expected `auto`, `drop`, or `keep`"));
        assert!(only_cause(&errors).contains("unknown initial cumulative monotonic value `unsupported`"));
    }

    #[test]
    fn grpc_max_recv_msg_size_zero_translates_to_grpc_go_default() {
        // The schema default of `0` selects grpc-go's built-in 4 MiB limit, so translation must
        // substitute the default; any positive value is carried through unchanged.
        for (configured, expected) in [
            (json!({}), DEFAULT_GRPC_MAX_RECV_MSG_SIZE_MIB),
            (
                json!({ "max_recv_msg_size_mib": 0 }),
                DEFAULT_GRPC_MAX_RECV_MSG_SIZE_MIB,
            ),
            (json!({ "max_recv_msg_size_mib": 8 }), 8),
        ] {
            let (config, errors) = translate_explicit(json!({
                "otlp_config": { "receiver": { "protocols": { "grpc": configured } } }
            }));

            assert!(errors.is_none());
            assert_eq!(config.domains.otlp.receiver.grpc.max_recv_msg_size_mib, expected);
        }
    }

    #[test]
    fn otlp_metrics_infra_attributes_as_tags_defaults_to_false() {
        let (config, errors) = translate_explicit(json!({}));

        assert!(errors.is_none());
        assert!(!config.domains.otlp.metrics.infra_attributes_as_tags);
    }

    /// `resource_attributes_as_tags` turns `infra_attributes.as_tags` off with a warning, as in the Agent's
    /// `comp/otelcol/otlp/config.go`.
    #[test]
    fn otlp_metrics_infra_attributes_as_tags_yields_to_resource_attributes_as_tags() {
        for (as_tags, resource_attributes_as_tags, expected) in [
            (false, false, false),
            (true, false, true),
            (false, true, false),
            (true, true, false),
        ] {
            let ((config, errors), events) = log_capture::capture(|| {
                translate_explicit(json!({
                    "otlp_config": { "metrics": {
                        "infra_attributes": { "as_tags": as_tags },
                        "resource_attributes_as_tags": resource_attributes_as_tags,
                    } }
                }))
            });
            let case = format!("as_tags: {as_tags}, resource_attributes_as_tags: {resource_attributes_as_tags}");

            assert!(errors.is_none(), "{case}: {errors:?}");
            let metrics = &config.domains.otlp.metrics;
            assert_eq!(metrics.infra_attributes_as_tags, expected, "{case}");
            assert_eq!(
                metrics.resource_attributes_as_tags, resource_attributes_as_tags,
                "{case}"
            );
            let warnings = events
                .iter()
                .filter(|event| {
                    event.level == tracing::Level::WARN
                        && event.fields["message"].contains("otlp_config.metrics.infra_attributes.as_tags")
                })
                .count();
            assert_eq!(warnings, usize::from(as_tags && resource_attributes_as_tags), "{case}");
        }
    }

    #[test]
    fn otlp_metrics_delta_ttl_translates_explicit_value() {
        // An explicit integer (seconds) is carried through the witness as a `Duration`.
        let (config, errors) = translate_explicit(json!({
            "otlp_config": { "metrics": { "delta_ttl": 7200 } }
        }));

        assert!(errors.is_none());
        assert_eq!(config.domains.otlp.metrics.delta_ttl, Duration::from_secs(7200));
    }

    #[test]
    fn otlp_metrics_delta_ttl_defaults_to_3600s_when_unset() {
        let (config, errors) = translate_explicit(json!({}));

        assert!(errors.is_none());
        assert_eq!(config.domains.otlp.metrics.delta_ttl, DEFAULT_DELTA_TTL);
    }

    #[test]
    fn otlp_metrics_delta_ttl_negative_records_error_and_keeps_default() {
        let (config, errors) = translate_explicit(json!({
            "otlp_config": { "metrics": { "delta_ttl": -1 } }
        }));

        assert_eq!(config.domains.otlp.metrics.delta_ttl, DEFAULT_DELTA_TTL);
        let errors = errors.expect("negative delta_ttl should record a translation error");
        assert!(errors.to_string().contains("otlp_config.metrics.delta_ttl"));
        assert!(errors.to_string().contains("time to live must be positive"));
    }

    #[test]
    fn otlp_metrics_delta_ttl_zero_records_error_and_keeps_default() {
        let (config, errors) = translate_explicit(json!({
            "otlp_config": { "metrics": { "delta_ttl": 0 } }
        }));

        assert_eq!(config.domains.otlp.metrics.delta_ttl, DEFAULT_DELTA_TTL);
        let errors = errors.expect("zero delta_ttl should record a translation error");
        assert!(errors.to_string().contains("otlp_config.metrics.delta_ttl"));
        assert!(errors.to_string().contains("time to live must be positive"));
    }

    #[test]
    fn otlp_logs_batch_defaults_to_the_agent_defaults() {
        use agent_data_plane_config::domains::otlp::LogsBatch;

        let (config, errors) = translate_explicit(json!({}));

        assert!(errors.is_none());
        assert_eq!(
            config.domains.otlp.logs.batch,
            Ok(LogsBatch {
                min_size: 8192,
                max_size: 0,
                flush_timeout: Duration::from_millis(200),
            })
        );
    }

    #[test]
    fn otlp_logs_batch_translates_valid_values() {
        use agent_data_plane_config::domains::otlp::LogsBatch;

        for (min_size, max_size, flush_timeout, expected_timeout) in [
            (json!(10), json!(20), json!("1s"), Duration::from_secs(1)),
            (json!(0), json!(0), json!("1h30m"), Duration::from_secs(5400)),
            (json!(5), json!(5), json!("250us"), Duration::from_micros(250)),
            // A bare integer is a number of nanoseconds, as the Agent reads one from `datadog.yaml`.
            (json!(1), json!(0), json!(5), Duration::from_nanos(5)),
        ] {
            let (config, errors) = translate_explicit(json!({
                "otlp_config": { "logs": { "batch": {
                    "min_size": min_size, "max_size": max_size, "flush_timeout": flush_timeout,
                } } }
            }));

            assert!(errors.is_none(), "{min_size} {max_size} {flush_timeout}");
            assert_eq!(
                config.domains.otlp.logs.batch,
                Ok(LogsBatch {
                    min_size: min_size.as_u64().unwrap(),
                    max_size: max_size.as_u64().unwrap(),
                    flush_timeout: expected_timeout,
                }),
                "{min_size} {max_size} {flush_timeout}"
            );
        }
    }

    #[test]
    fn otlp_logs_batch_records_why_invalid_values_are_invalid_without_failing_translation() {
        let reasons = |batch: Value| {
            let (config, errors) = translate_explicit(json!({ "otlp_config": { "logs": { "batch": batch } } }));
            assert!(
                errors.is_none(),
                "an invalid batch shouldn't fail the translation: {errors:?}"
            );
            match config.domains.otlp.logs.batch {
                Ok(batch) => panic!("expected invalid batch settings, got {batch:?}"),
                Err(invalid) => invalid.reasons,
            }
        };

        assert_eq!(
            reasons(json!({ "min_size": 10, "max_size": 5 })),
            ["`max_size` (5) must be greater or equal to `min_size` (10)"]
        );
        assert_eq!(
            reasons(json!({ "flush_timeout": "0s" })),
            ["flush_timeout value must be greater than 0"]
        );
        assert_eq!(
            reasons(json!({ "flush_timeout": "-1s" })),
            ["flush_timeout value must be greater than 0"]
        );
        assert_eq!(
            reasons(json!({ "min_size": -1 })),
            ["min_size value must be greater than or equal to 0"]
        );
        assert_eq!(
            reasons(json!({ "max_size": -1 })),
            ["max_size value must be greater than or equal to 0"]
        );
        // Every failed check is reported, in the Collector's order.
        assert_eq!(
            reasons(json!({ "min_size": -1, "max_size": -2, "flush_timeout": "0" })),
            [
                "flush_timeout value must be greater than 0",
                "min_size value must be greater than or equal to 0",
                "max_size value must be greater than or equal to 0",
            ]
        );
        let reasons = reasons(json!({ "flush_timeout": "soon" }));
        assert_eq!(reasons.len(), 1, "{reasons:?}");
        assert!(
            reasons[0].starts_with("`flush_timeout`: invalid duration"),
            "{reasons:?}"
        );
    }

    #[test]
    fn otlp_debug_verbosity_translates_each_explicit_level() {
        for (configured, expected) in [
            ("none", DebugVerbosity::None),
            ("basic", DebugVerbosity::Basic),
            ("normal", DebugVerbosity::Normal),
            ("detailed", DebugVerbosity::Detailed),
            ("Basic", DebugVerbosity::Basic),
            ("DETAILED", DebugVerbosity::Detailed),
        ] {
            let (config, errors) = translate_explicit(json!({
                "otlp_config": { "debug": { "verbosity": configured } }
            }));

            assert!(errors.is_none());
            assert_eq!(config.domains.otlp.debug.verbosity, expected);
        }
    }

    #[test]
    fn otlp_debug_verbosity_is_off_when_unset() {
        let (config, errors) = translate_explicit(json!({}));

        assert!(errors.is_none());
        assert_eq!(config.domains.otlp.debug.verbosity, DebugVerbosity::None);
    }

    #[test]
    fn otlp_debug_verbosity_stays_off_when_the_stream_supplies_its_default() {
        // The stream carries the schema default `basic` for every user who configured nothing.
        let (config, errors) =
            translate_stream(&[("otlp_config.debug.verbosity", json!("basic"), StreamProvenance::Default)]);

        assert!(errors.is_none());
        assert_eq!(config.domains.otlp.debug.verbosity, DebugVerbosity::None);
    }

    #[test]
    fn otlp_debug_verbosity_honors_an_explicit_value_from_the_stream() {
        let (config, errors) = translate_stream(&[(
            "otlp_config.debug.verbosity",
            json!("detailed"),
            StreamProvenance::Explicit,
        )]);

        assert!(errors.is_none());
        assert_eq!(config.domains.otlp.debug.verbosity, DebugVerbosity::Detailed);
    }

    #[test]
    fn otlp_debug_verbosity_unknown_value_stays_off_without_failing_translation() {
        let (config, errors) = translate_explicit(json!({
            "otlp_config": { "debug": { "verbosity": "loud" } }
        }));

        assert_eq!(config.domains.otlp.debug.verbosity, DebugVerbosity::None);
        assert!(errors.is_none(), "an unknown verbosity must not fail the configuration");
    }

    #[test]
    fn ecs_deployment_mode_translates_each_mode() {
        for (configured, expected) in [
            ("auto", EcsDeploymentMode::Auto),
            ("", EcsDeploymentMode::Auto),
            ("daemon", EcsDeploymentMode::Daemon),
            ("sidecar", EcsDeploymentMode::Sidecar),
            // The Agent compares the spelling exactly, so another case is no sidecar.
            ("Sidecar", EcsDeploymentMode::Auto),
            ("unknown", EcsDeploymentMode::Auto),
        ] {
            let (config, errors) = translate_explicit(json!({ "ecs_deployment_mode": configured }));

            assert!(errors.is_none(), "`{configured}` must not fail the configuration");
            assert_eq!(config.shared.static_tags.ecs_deployment_mode, expected, "{configured}");
        }
    }
}
