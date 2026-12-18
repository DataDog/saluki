//! Traces domain: APM trace processing, including environment, sampling, and obfuscation.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize, Serializer};

use crate::defaults::{
    DEFAULT_ERROR_SAMPLING_ENABLED, DEFAULT_MAX_RESOURCE_LEN, DEFAULT_RARE_SAMPLER_CARDINALITY,
    DEFAULT_RARE_SAMPLER_COOLDOWN_SECS, DEFAULT_RARE_SAMPLER_TPS,
};

/// A beta APM feature flag.
///
/// The feature inventory is not stable across agent versions: a flag may be promoted to a
/// dedicated setting or dropped. Unrecognized values are carried as `ApmFeature::Other` rather
/// than rejected, so configurations for newer or removed flags load unchanged.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum ApmFeature {
    /// Switches the probabilistic sampler from hashing the low 64 bits of the trace ID to hashing
    /// the full 128-bit ID.
    ProbabilisticSamplerFullTraceId,

    /// Derives OTLP operation and resource names with V1 naming instead of V2.
    DisableOperationAndResourceNameLogicV2,

    /// Converts OTLP spans on the V1 receive path instead of V2.
    DisableReceiveResourceSpansV2,

    /// Uses non-consuming container tags on the V2 OTLP receive path.
    DisableOtlpContainerTagsV2,

    /// Stops emitting the `otel.scope.*` tags on OTLP spans. The deprecated `otel.library.*` tags remain.
    DisableOtelScopeConvention,

    /// `enable_otlp_compute_top_level_by_span_kind`: OTLP spans are marked top-level by their span kind, rather than
    /// by service boundaries, unless `otlp_config.traces.enable_otlp_compute_top_level_by_span_kind` is set.
    EnableOtlpComputeTopLevelBySpanKind,

    /// `429`: the trace receiver answers `429 Too Many Requests`, rather than `200 OK`, to a payload it rejects because
    /// no decoder freed up within `apm_config.decoder_timeout`.
    TooManyRequests,

    /// `disable-convert-traces`: the trace receiver decodes trace payloads into the legacy span model, rather than
    /// converting them to the v1 representation.
    DisableConvertTraces,

    /// `component2name`: trace normalization sets a span's operation name from its `component` tag, rather than the
    /// tracer-provided name.
    Component2Name,

    /// `big_resource`: span resources are truncated at 15,000 bytes, rather than at `apm_config.max_resource_len`.
    BigResource,

    /// Selects the `sqllexer` SQL obfuscator when no SQL obfuscation mode is configured.
    Sqllexer,

    /// Collects the table names of SQL queries into the `sql.tables` tag.
    TableNames,

    /// Replaces digits in SQL table names and identifiers. Same effect as `ReplaceSqlDigits`.
    QuantizeSqlTables,

    /// Replaces digits in SQL table names and identifiers. Same effect as `QuantizeSqlTables`.
    ReplaceSqlDigits,

    /// `disable_cid_stats`: APM stats leave out the container ID, so traces from different containers share stats.
    DisableCidStats,

    /// `disable_process_stats`: APM stats leave out the process tags and their hash, so traces from different
    /// processes share stats.
    DisableProcessStats,

    /// Keeps SQL aliases instead of removing them.
    KeepSqlAlias,

    /// Treats `$func$` dollar-quoted strings specially in PostgreSQL queries.
    DollarQuotedFunc,

    /// An unrecognized feature ID, carried verbatim.
    Other(String),
}

impl ApmFeature {
    /// Returns the feature's configuration ID.
    pub fn as_str(&self) -> &str {
        match self {
            ApmFeature::ProbabilisticSamplerFullTraceId => "probabilistic_sampler_full_trace_id",
            ApmFeature::DisableOperationAndResourceNameLogicV2 => "disable_operation_and_resource_name_logic_v2",
            ApmFeature::DisableReceiveResourceSpansV2 => "disable_receive_resource_spans_v2",
            ApmFeature::DisableOtlpContainerTagsV2 => "disable_otlp_container_tags_v2",
            ApmFeature::DisableOtelScopeConvention => "disable_otel_scope_convention",
            ApmFeature::EnableOtlpComputeTopLevelBySpanKind => "enable_otlp_compute_top_level_by_span_kind",
            ApmFeature::TooManyRequests => "429",
            ApmFeature::DisableConvertTraces => "disable-convert-traces",
            ApmFeature::Component2Name => "component2name",
            ApmFeature::BigResource => "big_resource",
            ApmFeature::Sqllexer => "sqllexer",
            ApmFeature::TableNames => "table_names",
            ApmFeature::QuantizeSqlTables => "quantize_sql_tables",
            ApmFeature::ReplaceSqlDigits => "replace_sql_digits",
            ApmFeature::DisableCidStats => "disable_cid_stats",
            ApmFeature::DisableProcessStats => "disable_process_stats",
            ApmFeature::KeepSqlAlias => "keep_sql_alias",
            ApmFeature::DollarQuotedFunc => "dollar_quoted_func",
            ApmFeature::Other(feature) => feature,
        }
    }
}

impl From<&str> for ApmFeature {
    fn from(feature: &str) -> Self {
        match feature {
            "probabilistic_sampler_full_trace_id" => ApmFeature::ProbabilisticSamplerFullTraceId,
            "disable_operation_and_resource_name_logic_v2" => ApmFeature::DisableOperationAndResourceNameLogicV2,
            "disable_receive_resource_spans_v2" => ApmFeature::DisableReceiveResourceSpansV2,
            "disable_otlp_container_tags_v2" => ApmFeature::DisableOtlpContainerTagsV2,
            "disable_otel_scope_convention" => ApmFeature::DisableOtelScopeConvention,
            "enable_otlp_compute_top_level_by_span_kind" => ApmFeature::EnableOtlpComputeTopLevelBySpanKind,
            "429" => ApmFeature::TooManyRequests,
            "disable-convert-traces" => ApmFeature::DisableConvertTraces,
            "component2name" => ApmFeature::Component2Name,
            "big_resource" => ApmFeature::BigResource,
            "sqllexer" => ApmFeature::Sqllexer,
            "table_names" => ApmFeature::TableNames,
            "quantize_sql_tables" => ApmFeature::QuantizeSqlTables,
            "replace_sql_digits" => ApmFeature::ReplaceSqlDigits,
            "disable_cid_stats" => ApmFeature::DisableCidStats,
            "disable_process_stats" => ApmFeature::DisableProcessStats,
            "keep_sql_alias" => ApmFeature::KeepSqlAlias,
            "dollar_quoted_func" => ApmFeature::DollarQuotedFunc,
            other => ApmFeature::Other(other.to_owned()),
        }
    }
}

impl Serialize for ApmFeature {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

/// APM mode of the trace payloads.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ApmMode {
    /// The `edge` mode, the only supported value.
    Edge,
}

impl ApmMode {
    /// Parses a configured mode, case-insensitively. Only `edge` is accepted.
    pub fn parse(value: &str) -> Option<Self> {
        value.eq_ignore_ascii_case("edge").then_some(Self::Edge)
    }
}

/// Resolved traces configuration.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Domain {
    /// Value of `apm_config.enabled` (`DD_APM_ENABLED`).
    ///
    /// Defaults to `true`. Use [`Domain::enabled`] to decide whether the traces pipeline runs.
    pub apm_enabled: bool,

    /// Trace environment configured by `apm_config.env` (`DD_APM_ENV`).
    ///
    /// `None` when no input set the key. An explicit empty value is kept as `Some("")`, which is
    /// distinct from `None`: it still takes precedence over `env` and the `env:` global tags.
    ///
    /// Defaults to `None`. The value is not normalized; the trace pipeline resolves its environment
    /// from this, `env`, and the global tags.
    pub apm_env: Option<String>,

    /// Agent environment configured by the top-level `env` key (`DD_ENV`).
    ///
    /// `None` when no input set the key. An explicit empty value is kept as `Some("")`, which still
    /// takes precedence over the `env:` global tags.
    ///
    /// Defaults to `None`. The value is not normalized; the trace pipeline uses it when `apm_env` is
    /// `None`.
    pub env: Option<String>,

    /// Whether trace stats are computed separately per span kind.
    pub compute_stats_by_span_kind: bool,

    /// Duration of an APM stats bucket, which is also the period between stats flushes
    /// (`apm_config.bucket_size_seconds`).
    ///
    /// Translation replaces a value of `0` or less, or one that overflows the trace-agent's duration, with the
    /// default of 10 seconds.
    pub stats_bucket_duration: Duration,

    /// Span tags promoted to peer tags for peer-service aggregation.
    pub peer_tags: Vec<String>,

    /// Whether stats are aggregated by peer tags.
    pub peer_tags_aggregation: bool,

    /// Span tags that become extra APM stats dimensions, from `apm_config.span_derived_primary_tags`
    /// (`DD_APM_SPAN_DERIVED_PRIMARY_TAGS`).
    ///
    /// Defaults to empty. The trace-agent honors this setting only in a serverless context: use
    /// [`Domain::effective_span_derived_primary_tags`] to read it.
    pub span_derived_primary_tags: Vec<String>,

    /// Whether `serverless.enabled` is set.
    ///
    /// Defaults to `false`. ADP doesn't otherwise support serverless environments: it reads this setting only to decide
    /// whether `apm_config.span_derived_primary_tags` applies.
    pub serverless_enabled: bool,

    /// Whether error spans are sampled independently of the base sampler. (not in Datadog Agent
    /// config schema)
    pub error_sampling_enabled: bool,

    /// Whether error tracking runs standalone, without full trace ingestion.
    pub error_tracking_standalone_enabled: bool,

    /// Target number of error traces sampled per second.
    pub errors_per_second: f64,

    /// Target number of traces sampled per second.
    pub target_traces_per_second: f64,

    /// Multiplier applied to every learned keep-rate of the adaptive samplers.
    ///
    /// Defaults to 1.0, leaving the computed rates unchanged; values above 1.0 keep
    /// proportionally more. A value of `0` drops every trace decided by a learned rate.
    /// Signatures without a learned rate—new, or freshly cleaned up—fall to the sampler's
    /// default rate, which this multiplier does not scale.
    ///
    /// Operators who want coarser or finer sampling than the adaptive target computes can set
    /// this once instead of re-planning the target: raise it temporarily for incident
    /// investigations, lower it to control ingestion cost. The trade-off is coverage against
    /// volume—every adaptive sampler's output scales together, so the per-service distribution
    /// is preserved while the total scales.
    pub extra_sample_rate: f64,

    /// Event extraction rates by service, for the legacy analytics configuration.
    ///
    /// Empty by default, so no spans are nominated through this map. Rates apply only to
    /// top-level spans of the named service. Superseded by `analyzed_spans_by_service`; the
    /// legacy map is ignored when both are set.
    pub analyzed_rate_by_service: HashMap<String, f64>,

    /// Event extraction rates by service and operation name.
    ///
    /// Empty by default. Configured keys combine service and operation as
    /// `service|operation` with exactly one separator; malformed keys and non-numeric rates
    /// are dropped with a warning at translation. Takes precedence over
    /// `analyzed_rate_by_service` when non-empty.
    pub analyzed_spans_by_service: HashMap<String, HashMap<String, f64>>,

    /// Upper bound on the average number of extracted events sampled per second.
    ///
    /// Defaults to 200. A decaying rate estimate caps survivors at this budget; spans of
    /// manually kept traces bypass the budget entirely. Raise it when customers need more
    /// event volume than the default allows; in normal traffic it should sit high enough that
    /// the cap never engages, since capped events are dropped probabilistically.
    pub max_events_per_second: f64,

    /// Maximum number of service signatures the priority sampler tracks rates for.
    ///
    /// Defaults to 5000. If set to `0`, the default of 5000 applies. Distinct services beyond
    /// the cap evict the least recently used entries and lose their learned rates.
    ///
    /// Deployments with more distinct (service, environment) pairs than the default should
    /// raise this. The trade-off is memory—the catalog holds a map entry and an LRU entry
    /// per tracked signature—against rate fidelity, since evicted services re-learn their
    /// rates from cold.
    pub max_catalog_entries: usize,

    /// Beta APM feature flags enabled for traces.
    ///
    /// Empty by default. Unrecognized values are carried as `ApmFeature::Other` and ignored
    /// without a warning: the flag inventory is not stable across versions. Enable
    /// `ApmFeature::ProbabilisticSamplerFullTraceId` on every probabilistic sampler in the
    /// ingestion path so they keep the same traces. The `Disable*` variants select the
    /// older OTLP trace translation.
    pub features: Vec<ApmFeature>,

    /// Whether traces and stats wait for the tags of their container (`apm_config.enable_container_tags_buffer`).
    ///
    /// Defaults to `true`. The wait applies only in Kubernetes.
    pub enable_container_tags_buffer: bool,

    /// Whether the rare-span sampler is enabled.
    pub enable_rare_sampler: bool,

    /// APM mode of the trace payloads (`apm_config.mode`).
    ///
    /// `None` when the key is empty, or holds a value other than `edge`. When set, each trace request carries the
    /// payload tag `_dd.apm_mode`.
    pub mode: Option<ApmMode>,

    /// Whether the trace payloads carry the `_dd.otel.gateway` tag (`otelcollector.gateway.mode`).
    ///
    /// ADP applies the key whether or not it runs an OpenTelemetry Collector. The core agent does the same: its
    /// [trace writer](https://github.com/DataDog/datadog-agent/blob/34beb40867e11e77cb77f7b9c5bcb5c3f51a2386/pkg/trace/writer/trace.go#L280-L297)
    /// tags the payload whenever the key is set.
    pub otel_gateway_mode: bool,

    /// Rare-span sampler settings.
    pub rare_sampler: RareSampler,

    /// Probabilistic sampler settings.
    pub probabilistic_sampler: ProbabilisticSampler,

    /// Per-subsystem trace obfuscation settings.
    pub obfuscation: Obfuscation,

    /// OTTL span-drop filter settings.
    pub ottl_filter: OttlFilter,

    /// OTTL span-transform settings.
    pub ottl_transform: OttlTransform,

    /// Maximum length of a span's resource name, in bytes; longer resources are truncated.
    ///
    /// Defaults to 5000 bytes. If set to `0`, all span resources are truncated to empty strings.
    /// Change this only if legitimate resources exceed the default.
    pub max_resource_len: usize,

    /// Regex-based trace tag replacement rules, used to scrub sensitive values the built-in
    /// obfuscation passes through. Defaults to no rules.
    ///
    /// Rules run in order after obfuscation and before stats and sampling. A `"*"` rule rewrites
    /// every non-`_`-prefixed tag, the resource, and span events; `"resource.name"` only the
    /// resource; any other name only that tag. Matched values are stored as strings, and a
    /// pattern that fails to compile prevents startup.
    pub replace_tags: Vec<ReplaceRule>,

    /// Tag rules a trace is kept or dropped by (`apm_config.filter_tags`).
    ///
    /// Defaults to no rules. Each `key` or `key:value` rule is split at its first `:` and trimmed, and an empty value
    /// matches the key alone, as the trace-agent reads them.
    pub filter_tags: TagFilters,

    /// Tag rules whose values are regular expressions (`apm_config.filter_tags_regex`).
    ///
    /// Defaults to no rules. Rules are split like [`filter_tags`](Self::filter_tags), but an empty value is kept as
    /// an empty pattern. As in the trace-agent, a rule is dropped when [`filter_tags`](Self::filter_tags) has a rule
    /// for the same key in the same list. The patterns are not validated.
    pub filter_tags_regex: TagFilters,

    /// Regular expressions for the resources whose traces are dropped (`apm_config.ignore_resources`).
    ///
    /// Defaults to no patterns. The patterns are not validated.
    pub ignore_resources: Vec<String>,
}

/// Tag rules that keep or drop a trace.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TagFilters {
    /// Rules a trace must match to be kept.
    pub require: Vec<TagFilter>,

    /// Rules that drop a trace that matches them.
    pub reject: Vec<TagFilter>,
}

/// A tag rule: a tag key, and optionally the value it must have.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TagFilter {
    /// Tag key the rule matches.
    pub key: String,

    /// Value, or value pattern, the tag must have. `None` matches the key with any value.
    pub value: Option<String>,
}

impl Default for Domain {
    fn default() -> Self {
        Self {
            // Witnessed fields start as placeholders and are overwritten by Datadog `drive`.
            apm_enabled: true,
            apm_env: None,
            env: None,
            compute_stats_by_span_kind: false,
            stats_bucket_duration: Duration::ZERO,
            peer_tags: Vec::new(),
            peer_tags_aggregation: false,
            span_derived_primary_tags: Vec::new(),
            serverless_enabled: false,
            error_tracking_standalone_enabled: false,
            errors_per_second: 0.0,
            target_traces_per_second: 0.0,
            extra_sample_rate: 1.0,
            analyzed_rate_by_service: HashMap::new(),
            analyzed_spans_by_service: HashMap::new(),
            max_events_per_second: 0.0,
            max_catalog_entries: 0,
            features: Vec::new(),
            enable_container_tags_buffer: false,
            enable_rare_sampler: false,
            mode: None,
            otel_gateway_mode: false,
            probabilistic_sampler: ProbabilisticSampler::default(),
            obfuscation: Obfuscation::default(),
            // Saluki-only fields own their absent-key behavior here.
            max_resource_len: DEFAULT_MAX_RESOURCE_LEN,
            replace_tags: Vec::new(),
            filter_tags: TagFilters::default(),
            filter_tags_regex: TagFilters::default(),
            ignore_resources: Vec::new(),
            error_sampling_enabled: DEFAULT_ERROR_SAMPLING_ENABLED,
            rare_sampler: RareSampler::default(),
            ottl_filter: OttlFilter::default(),
            ottl_transform: OttlTransform::default(),
        }
    }
}

impl Domain {
    /// Returns `true` if traces are enabled: `apm_config.enabled` or Error Tracking Standalone is set.
    pub const fn enabled(&self) -> bool {
        self.apm_enabled || self.error_tracking_standalone_enabled
    }

    /// Returns the span tags that become extra APM stats dimensions.
    ///
    /// Like the trace-agent, ADP honors `apm_config.span_derived_primary_tags` only when the process runs in the
    /// Datadog Azure App Services extension or `serverless.enabled` is set. Otherwise the result is empty, whatever the
    /// setting says. `azure_app_services_extension` says whether the extension is detected.
    pub fn effective_span_derived_primary_tags(&self, azure_app_services_extension: bool) -> &[String] {
        if azure_app_services_extension || self.serverless_enabled {
            &self.span_derived_primary_tags
        } else {
            &[]
        }
    }
}

/// A regex-based trace tag replacement rule.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct ReplaceRule {
    /// Tag key the rule targets: `"*"`, `"resource.name"`, or a literal tag key.
    pub name: String,

    /// Regular expression matched against each targeted value.
    pub pattern: String,

    /// Text spliced in place of each match; `$1`-style group references are supported.
    pub repl: String,
}

/// Rare-span sampler.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RareSampler {
    /// Maximum number of distinct span signatures tracked. (not in Datadog Agent config schema)
    pub cardinality: usize,

    /// Cooldown, in seconds, before a signature may be sampled again. (not in Datadog Agent config
    /// schema)
    pub cooldown: f64,

    /// Target rare-span traces sampled per second. (not in Datadog Agent config schema)
    pub tps: f64,
}

impl Default for RareSampler {
    fn default() -> Self {
        Self {
            cardinality: DEFAULT_RARE_SAMPLER_CARDINALITY,
            cooldown: DEFAULT_RARE_SAMPLER_COOLDOWN_SECS,
            tps: DEFAULT_RARE_SAMPLER_TPS,
        }
    }
}

/// APM probabilistic sampler.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ProbabilisticSampler {
    /// Whether the probabilistic sampler is enabled.
    pub enabled: bool,

    /// Seed mixed into the trace-ID hash before sampling, from 0 to 4,294,967,295.
    ///
    /// Defaults to `0`. Samplers in the same ingestion path keep the same traces only when their
    /// seeds match, so align this with every other probabilistic sampler that sees the traffic.
    /// Values outside the range fail configuration.
    pub hash_seed: u32,

    /// Percentage of traces the probabilistic sampler keeps.
    pub sampling_percentage: f64,
}

/// Trace obfuscation, one group per supported subsystem.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Obfuscation {
    /// Credit-card obfuscation in span metadata.
    pub credit_cards: CreditCardObfuscation,

    /// Elasticsearch query obfuscation.
    pub elasticsearch: JsonQueryObfuscation,

    /// HTTP path and query obfuscation.
    pub http: HttpObfuscation,

    /// Memcached command obfuscation.
    pub memcached: MemcachedObfuscation,

    /// MongoDB query obfuscation.
    pub mongodb: JsonQueryObfuscation,

    /// OpenSearch query obfuscation.
    pub opensearch: JsonQueryObfuscation,

    /// Redis command obfuscation.
    pub redis: CacheObfuscation,

    /// Whether the `error.stack` and `exception.stacktrace` tags are replaced with `?`.
    pub remove_stack_traces: bool,

    /// Valkey command obfuscation.
    pub valkey: CacheObfuscation,

    /// SQL query obfuscation. (not in Datadog Agent config schema)
    pub sql: SqlObfuscation,

    /// SQL obfuscator mode (`apm_config.sql_obfuscation_mode`).
    pub sql_obfuscation_mode: SqlObfuscationMode,

    /// Whether SQL execution plans are obfuscated (`apm_config.obfuscation.sql_exec_plan.enabled`).
    pub sql_exec_plan_enabled: bool,

    /// Whether SQL execution plans are normalized (`apm_config.obfuscation.sql_exec_plan_normalize.enabled`).
    pub sql_exec_plan_normalize_enabled: bool,
}

/// SQL obfuscator mode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SqlObfuscationMode {
    /// The default obfuscator, configured with an empty value.
    #[default]
    Default,

    /// The legacy obfuscator after an invalid mode, regardless of the `sqllexer` feature.
    Legacy,

    /// Obfuscate the query with the `sqllexer` obfuscator (`obfuscate_only`).
    ObfuscateOnly,

    /// Normalize the query with the `sqllexer` obfuscator (`normalize_only`).
    NormalizeOnly,

    /// Obfuscate and normalize the query with the `sqllexer` obfuscator (`obfuscate_and_normalize`), for better
    /// APM and DBM correlation.
    ObfuscateAndNormalize,
}

impl SqlObfuscationMode {
    /// Returns the mode's configuration value: empty for the default obfuscator.
    pub fn as_str(&self) -> &'static str {
        match self {
            SqlObfuscationMode::Default | SqlObfuscationMode::Legacy => "",
            SqlObfuscationMode::ObfuscateOnly => "obfuscate_only",
            SqlObfuscationMode::NormalizeOnly => "normalize_only",
            SqlObfuscationMode::ObfuscateAndNormalize => "obfuscate_and_normalize",
        }
    }
}

/// Error returned when parsing an unknown SQL obfuscator mode.
#[derive(Debug)]
pub struct UnknownSqlObfuscationMode(String);

impl fmt::Display for UnknownSqlObfuscationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown SQL obfuscator mode `{}`", self.0)
    }
}

impl std::error::Error for UnknownSqlObfuscationMode {}

impl FromStr for SqlObfuscationMode {
    type Err = UnknownSqlObfuscationMode;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "" => Ok(SqlObfuscationMode::Default),
            "obfuscate_only" => Ok(SqlObfuscationMode::ObfuscateOnly),
            "normalize_only" => Ok(SqlObfuscationMode::NormalizeOnly),
            "obfuscate_and_normalize" => Ok(SqlObfuscationMode::ObfuscateAndNormalize),
            other => Err(UnknownSqlObfuscationMode(other.to_owned())),
        }
    }
}

impl Serialize for SqlObfuscationMode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

/// Credit-card obfuscation.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct CreditCardObfuscation {
    /// Whether credit-card numbers are obfuscated.
    pub enabled: bool,

    /// Tag or field names whose values are not obfuscated.
    pub keep_values: Vec<String>,

    /// Whether a Luhn check is applied before a value is treated as a card number.
    pub luhn: bool,
}

/// Obfuscation shape shared by the JSON-query engines (Elasticsearch, MongoDB, OpenSearch).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct JsonQueryObfuscation {
    /// Whether queries are obfuscated.
    pub enabled: bool,

    /// JSON keys whose values are not obfuscated.
    pub keep_values: Vec<String>,

    /// JSON keys whose values are obfuscated as embedded SQL.
    pub obfuscate_sql_values: Vec<String>,
}

/// HTTP path/query obfuscation.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct HttpObfuscation {
    /// Whether path segments containing digits are removed.
    pub remove_paths_with_digits: bool,

    /// Whether the query string is removed.
    pub remove_query_string: bool,
}

/// Memcached command obfuscation.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct MemcachedObfuscation {
    /// Whether Memcached commands are obfuscated.
    pub enabled: bool,

    /// Whether the command verb is preserved.
    pub keep_command: bool,
}

/// Obfuscation shape shared by the key/value caches (redis, valkey).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct CacheObfuscation {
    /// Whether cache commands are obfuscated.
    pub enabled: bool,

    /// Whether all command arguments are removed.
    pub remove_all_args: bool,
}

/// SQL obfuscation.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SqlObfuscation {
    /// SQL dialect the obfuscator parses against.
    pub dbms: String,

    /// Whether dollar-quoted function bodies are preserved.
    pub dollar_quoted_func: bool,

    /// Whether column and table aliases are preserved.
    pub keep_sql_alias: bool,

    /// Whether digits in identifiers are replaced with a placeholder.
    pub replace_digits: bool,

    /// Whether table names are collected as metadata.
    pub table_names: bool,
}

/// Error-handling mode for OTTL condition/statement evaluation, shared by the OTTL filter and
/// transform processors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum OttlErrorMode {
    /// Log evaluation errors and continue.
    Ignore,
    /// Swallow evaluation errors silently and continue.
    Silent,
    /// Propagate the error up the pipeline; the payload is dropped.
    #[default]
    Propagate,
}

/// OTTL filter processor: span-drop conditions applied during trace enrichment.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct OttlFilter {
    /// How evaluation errors in the filter conditions are handled. (not in Datadog Agent config
    /// schema)
    pub error_mode: OttlErrorMode,

    /// OTTL conditions; a span matching any of them is dropped. (not in Datadog Agent config
    /// schema)
    pub span_conditions: Vec<String>,
}

/// OTTL transform processor: span-mutating statements applied during trace enrichment.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct OttlTransform {
    /// How evaluation errors in the transform statements are handled. (not in Datadog Agent config
    /// schema)
    pub error_mode: OttlErrorMode,

    /// OTTL statements applied to each span. (not in Datadog Agent config schema)
    pub trace_statements: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn domain_with_span_derived_tags(tags: &[&str], serverless_enabled: bool) -> Domain {
        Domain {
            span_derived_primary_tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            serverless_enabled,
            ..Domain::default()
        }
    }

    #[test]
    fn span_derived_primary_tags_apply_only_in_the_app_services_extension_or_serverless() {
        let tags = ["aas.resource.group", "aas.site.name"];

        // Neither the extension nor `serverless.enabled`: the setting is ignored.
        assert!(domain_with_span_derived_tags(&tags, false)
            .effective_span_derived_primary_tags(false)
            .is_empty());

        // Either one alone makes the setting apply.
        assert_eq!(
            domain_with_span_derived_tags(&tags, false).effective_span_derived_primary_tags(true),
            tags
        );
        assert_eq!(
            domain_with_span_derived_tags(&tags, true).effective_span_derived_primary_tags(false),
            tags
        );
        assert_eq!(
            domain_with_span_derived_tags(&tags, true).effective_span_derived_primary_tags(true),
            tags
        );
    }

    #[test]
    fn span_derived_primary_tags_default_to_none_even_in_the_extension() {
        let domain = Domain::default();
        assert!(!domain.serverless_enabled);
        assert!(domain.effective_span_derived_primary_tags(true).is_empty());
    }

    #[test]
    fn known_feature_ids_map_to_their_variants() {
        for (id, feature) in [
            (
                "probabilistic_sampler_full_trace_id",
                ApmFeature::ProbabilisticSamplerFullTraceId,
            ),
            (
                "disable_operation_and_resource_name_logic_v2",
                ApmFeature::DisableOperationAndResourceNameLogicV2,
            ),
            (
                "disable_receive_resource_spans_v2",
                ApmFeature::DisableReceiveResourceSpansV2,
            ),
            ("disable_otlp_container_tags_v2", ApmFeature::DisableOtlpContainerTagsV2),
            ("disable_otel_scope_convention", ApmFeature::DisableOtelScopeConvention),
            (
                "enable_otlp_compute_top_level_by_span_kind",
                ApmFeature::EnableOtlpComputeTopLevelBySpanKind,
            ),
            ("429", ApmFeature::TooManyRequests),
            ("disable-convert-traces", ApmFeature::DisableConvertTraces),
            ("component2name", ApmFeature::Component2Name),
            ("big_resource", ApmFeature::BigResource),
            ("sqllexer", ApmFeature::Sqllexer),
            ("table_names", ApmFeature::TableNames),
            ("quantize_sql_tables", ApmFeature::QuantizeSqlTables),
            ("replace_sql_digits", ApmFeature::ReplaceSqlDigits),
            ("disable_cid_stats", ApmFeature::DisableCidStats),
            ("disable_process_stats", ApmFeature::DisableProcessStats),
            ("keep_sql_alias", ApmFeature::KeepSqlAlias),
            ("dollar_quoted_func", ApmFeature::DollarQuotedFunc),
        ] {
            assert_eq!(ApmFeature::from(id), feature, "{id}");
        }
        assert_eq!(
            ApmFeature::from("error_rare_sample_tracer_drop"),
            ApmFeature::Other("error_rare_sample_tracer_drop".to_owned())
        );
    }

    #[test]
    fn sql_obfuscation_modes_round_trip_through_as_str() {
        for mode in [
            SqlObfuscationMode::Default,
            SqlObfuscationMode::ObfuscateOnly,
            SqlObfuscationMode::NormalizeOnly,
            SqlObfuscationMode::ObfuscateAndNormalize,
        ] {
            assert_eq!(mode.as_str().parse::<SqlObfuscationMode>().unwrap(), mode);
        }
        assert!("obfuscate".parse::<SqlObfuscationMode>().is_err());
    }

    #[test]
    fn feature_ids_round_trip_through_as_str() {
        for feature in [
            ApmFeature::ProbabilisticSamplerFullTraceId,
            ApmFeature::DisableOperationAndResourceNameLogicV2,
            ApmFeature::DisableReceiveResourceSpansV2,
            ApmFeature::DisableOtlpContainerTagsV2,
            ApmFeature::DisableOtelScopeConvention,
            ApmFeature::EnableOtlpComputeTopLevelBySpanKind,
            ApmFeature::TooManyRequests,
            ApmFeature::DisableConvertTraces,
            ApmFeature::Component2Name,
            ApmFeature::Sqllexer,
            ApmFeature::TableNames,
            ApmFeature::QuantizeSqlTables,
            ApmFeature::ReplaceSqlDigits,
            ApmFeature::DisableCidStats,
            ApmFeature::DisableProcessStats,
            ApmFeature::KeepSqlAlias,
            ApmFeature::DollarQuotedFunc,
            ApmFeature::Other("error_rare_sample_tracer_drop".to_owned()),
        ] {
            assert_eq!(ApmFeature::from(feature.as_str()), feature);
        }
    }
}
