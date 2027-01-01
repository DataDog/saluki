//! [`SalukiOnly`]: the parsed source values absent from the Datadog Agent schema, plus [`seed`].
//!
//! # What this is
//!
//! Saluki-only keys are values ADP consumes that the Datadog Agent schema does not publish, so they
//! cannot be witnessed and driven like Datadog keys. They arrive through the same source as
//! Datadog config (a `datadog.yaml`-shaped map / `DD_*` env), so [`SalukiOnly`] is the ADP-only
//! sibling of the generated Datadog source model: a hand-written `Deserialize` view over that same
//! merged map. [`seed`] then copies each present value into its home in [`SalukiConfiguration`].
//! `seed` and the Datadog `drive` write disjoint fields, so they never contend.
//!
//! # Ownership doctrine
//!
//! A key's home is decided solely by membership in the vendored Datadog schema. The key name and
//! prefix are irrelevant: `data_plane.*`, `dogstatsd_*`, and every other namespace can contain
//! either kind of key.
//!
//! - A key present in the Datadog schema is witnessed by `DatadogConfiguration` and driven into
//!   the model. It must not also have a `SalukiOnly` field or `seed` path.
//! - A key absent from the Datadog schema is seeded here and copied into the model by [`seed`].
//!
//! Environment names use `DD_` followed by the uppercase path with dots replaced by underscores:
//! `data_plane.standalone_mode` is reached by `DD_DATA_PLANE_STANDALONE_MODE`.
//!
//! `SALUKI_KEYS` in `datadog-agent-config-overlay-model` supplies the documentation's key paths,
//! descriptions, and displayed defaults. Keep those entries consistent with this source model.
//!
//! # The one invariant (read before adding or debugging a value)
//!
//! Serde reads this struct from the merged map. Field names and nesting must match the source keys:
//!
//! - a top-level key (`dogstatsd_tcp_port`, `aggregate_window_duration_seconds`) is a top-level
//!   field of the same name;
//! - a nested key (`apm_config.max_resource_len`) is a field on a matching chain of nested sub-structs.
//!
//! A mismatch does not error. The field deserializes to `None`, `seed` skips it, and the model
//! keeps its default: the value silently fails to transport.
//!
//! # A component isn't getting a Saluki-only value
//!
//! 1. Value doesn't arrive at all: shape/path bug here, or a missing `seed` line. Confirm a field
//!    exists whose full path equals the `yaml_path` in `SALUKI_KEYS` (nesting included), that its
//!    type coerces the source form (durations are [`DurationString`], not `Duration`), and that
//!    `seed` copies it to the model destination the component reads.
//! 2. Value arrives wrong only when the key is absent: the default bug is not here. The default
//!    lives in the model `Default` in `agent-data-plane-config`, because these fields are
//!    `Option<T>` and `seed` writes only when set. Fix the model `Default`, not this struct.
//! 3. Then add or extend the round-trip test below (set the real key, assert the model field). A
//!    missing test is why a silent transport failure was not caught.
//!
//! # Adding a Saluki-only value
//!
//! Add the field (path == `yaml_path`), pick a coercing type, add the `seed` line to the model
//! home, set the model `Default`, and add a round-trip test.
//!
//! [`seed`]: SalukiOnly::seed
// TODO: consider using derive macros on these for inventory management
// TODO: consider separating these into their own namespace, SALUKI_* and saluki.yaml
// TODO: consider not loading these into the same map as Datadog schema configuration

use std::{
    fmt,
    marker::PhantomData,
    num::{NonZeroU64, NonZeroUsize},
    time::Duration,
};

use agent_data_plane_config::control::MemoryMode;
use agent_data_plane_config::defaults::{
    DEFAULT_ENABLE_GLOBAL_LIMITER, DEFAULT_MAX_RESOURCE_LEN, DEFAULT_MEMORY_SLOP_FACTOR, DEFAULT_METRICS_LEVEL,
    DEFAULT_STRING_INTERNER_SIZE_BYTES, DEFAULT_V3_SKETCHES_SHADOW_SAMPLE_RATE, MAX_STRING_INTERNER_SIZE_BYTES,
};
use agent_data_plane_config::domains::dogstatsd::{validate_metric_tag_value_allowlists, MetricTagValueAllowlistEntry};
use agent_data_plane_config::domains::traces::{OttlErrorMode, OttlFilter, OttlTransform};
use agent_data_plane_config::{Provenance, SalukiConfiguration};
use bytesize::ByteSize;
use saluki_config::DurationString;
use serde::de::Visitor;
use serde::{Deserialize, Deserializer};

use crate::source::SourceTree;

// The environment path recorder recognizes this serde newtype marker and decodes the leaf as JSON.
pub(crate) const JSON_SEQUENCE_MARKER: &str = "SalukiJsonSequence";

// The environment path recorder recognizes this serde newtype marker and decodes the leaf as a JSON array of
// strings or, for any other value, as one string.
pub(crate) const JSON_ARRAY_OR_SINGLE_STRING_MARKER: &str = "SalukiJsonArrayOrSingleString";

/// Deserializes a string list that the environment writes as a JSON array or as one string.
///
/// Use it for a list whose items can contain spaces, such as OTTL conditions. The file and the Agent stream
/// already give the list as a sequence, so only the environment form differs from a plain `Vec<String>`.
fn deserialize_json_array_or_single_string<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct ListVisitor;

    impl<'de> Visitor<'de> for ListVisitor {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a list of strings")
        }

        fn visit_newtype_struct<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: Deserializer<'de>,
        {
            Vec::deserialize(deserializer)
        }
    }

    deserializer.deserialize_newtype_struct(JSON_ARRAY_OR_SINGLE_STRING_MARKER, ListVisitor)
}

/// Marks a structured sequence that environment configuration encodes as JSON rather than a string list.
#[derive(Clone, Debug)]
struct JsonSequence<T>(Vec<T>);

impl<'de, T> Deserialize<'de> for JsonSequence<T>
where
    T: Deserialize<'de> + ValidateJsonSequence,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_newtype_struct(JSON_SEQUENCE_MARKER, JsonSequenceVisitor(PhantomData))
    }
}

struct JsonSequenceVisitor<T>(PhantomData<T>);

impl<'de, T> Visitor<'de> for JsonSequenceVisitor<T>
where
    T: Deserialize<'de> + ValidateJsonSequence,
{
    type Value = JsonSequence<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a sequence")
    }

    fn visit_newtype_struct<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        let entries = Vec::deserialize(deserializer)?;
        T::validate_sequence(&entries).map_err(serde::de::Error::custom)?;
        Ok(JsonSequence(entries))
    }
}

trait ValidateJsonSequence: Sized {
    fn validate_sequence(entries: &[Self]) -> Result<(), String>;
}

impl ValidateJsonSequence for MetricTagValueAllowlistEntry {
    fn validate_sequence(entries: &[Self]) -> Result<(), String> {
        validate_metric_tag_value_allowlists(entries).map_err(|error| error.to_string())
    }
}

/// The parsed Saluki-schema-only configuration, shaped to mirror the source key hierarchy.
///
/// Flat keys are top-level fields; nested keys live on matching nested sub-structs. Every field is
/// `#[serde(default)]` and `Option`-typed (or an empty collection), so a deployment may set no
/// Saluki-only keys at all and each falls back to its model default. Deserialized from the same
/// merged map as the Datadog source model, so unknown (Datadog) keys are ignored.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SalukiOnly {
    // ── top-level scalar keys ────────────────────────────────────────────────
    /// Internal-telemetry verbosity (`metrics_level`). Levels less verbose than `info` are raised to `info`.
    pub metrics_level: Option<String>,
    /// Remote-agent IPC string interner byte budget (`remote_agent_string_interner_size_bytes`).
    /// An explicit `0` fails the load: the interner cannot be built with no capacity.
    pub remote_agent_string_interner_size_bytes: Option<NonZeroUsize>,
    /// Checks IPC endpoint (`checks_ipc_endpoint`).
    pub checks_ipc_endpoint: Option<String>,
    /// Process memory limit (`memory_limit`), given as a bare integer number of bytes or a
    /// byte-size string such as `512MB`. `ByteSize` accepts both forms, so a numeric value does not
    /// fail the load.
    pub memory_limit: Option<ByteSize>,
    /// Memory-accounting slop fraction (`memory_slop_factor`).
    pub memory_slop_factor: Option<f64>,
    /// Whether the global memory limiter is enabled (`enable_global_limiter`).
    pub enable_global_limiter: Option<bool>,
    /// Memory bounds validation and global limiter behavior (`memory_mode`).
    pub memory_mode: MemoryModeSource,
    /// Encoder flush timeout, in seconds (`flush_timeout_secs`).
    pub flush_timeout_secs: Option<u64>,
    /// Maximum metrics per payload (`serializer_max_metrics_per_payload`).
    pub serializer_max_metrics_per_payload: Option<usize>,

    // ── DogStatsD listener/context/mapper keys (all top-level) ────────────────
    /// TCP listen port (`dogstatsd_tcp_port`).
    pub dogstatsd_tcp_port: Option<u16>,
    /// Baseline number of receive buffers (`dogstatsd_buffer_count`).
    pub dogstatsd_buffer_count: Option<usize>,
    /// Maximum number of receive buffers (`dogstatsd_buffer_count_max`).
    pub dogstatsd_buffer_count_max: Option<usize>,
    /// Whether to bind multiple UDP sockets via `SO_REUSEPORT` (`dogstatsd_autoscale_udp_listeners`).
    pub dogstatsd_autoscale_udp_listeners: Option<bool>,
    /// Whether to relax decoder strictness (`dogstatsd_permissive_decoding`).
    pub dogstatsd_permissive_decoding: Option<bool>,
    /// Maximum cached metric contexts (`dogstatsd_cached_contexts_limit`).
    pub dogstatsd_cached_contexts_limit: Option<usize>,
    /// Maximum cached tagsets (`dogstatsd_cached_tagsets_limit`).
    pub dogstatsd_cached_tagsets_limit: Option<usize>,
    /// Explicit byte budget for the context interner (`dogstatsd_string_interner_size_bytes`).
    ///
    /// Accepts a bare integer number of bytes or a human-readable byte-size string such as `12MiB`.
    /// When unset, the runtime derives the budget from `dogstatsd_string_interner_size`.
    pub dogstatsd_string_interner_size_bytes: Option<ByteSize>,
    /// Whether to allow heap allocations for contexts (`dogstatsd_allow_context_heap_allocs`).
    pub dogstatsd_allow_context_heap_allocs: Option<bool>,
    /// Floor for metric sample rates (`dogstatsd_minimum_sample_rate`).
    pub dogstatsd_minimum_sample_rate: Option<f64>,
    /// Mapper string interner byte capacity (`dogstatsd_mapper_string_interner_size`).
    #[serde(deserialize_with = "deserialize_optional_nonzero_byte_size")]
    pub dogstatsd_mapper_string_interner_size: Option<NonZeroUsize>,
    /// Per-metric tag value allow-list rules (`metric_tag_value_allowlist`).
    metric_tag_value_allowlist: Option<JsonSequence<MetricTagValueAllowlistEntry>>,

    // ── aggregation keys (all top-level) ──────────────────────────────────────
    /// Aggregation window size, in seconds (`aggregate_window_duration_seconds`).
    ///
    /// A window of zero seconds cannot be aggregated into, so `0` is rejected here.
    pub aggregate_window_duration_seconds: Option<NonZeroU64>,
    /// Maximum contexts per aggregation window (`aggregate_context_limit`).
    pub aggregate_context_limit: Option<usize>,
    /// Aggregator flush period (`aggregate_flush_interval`).
    pub aggregate_flush_interval: Option<DurationString>,
    /// Passthrough idle flush delay (`aggregate_passthrough_idle_flush_timeout`).
    pub aggregate_passthrough_idle_flush_timeout: Option<DurationString>,

    // ── OTLP metric context keys (all top-level) ──────────────────────────────
    /// Whether to allow heap allocations for OTLP contexts (`otlp_allow_context_heap_allocs`).
    pub otlp_allow_context_heap_allocs: Option<bool>,
    /// Maximum cached OTLP metric contexts (`otlp_cached_contexts_limit`).
    pub otlp_cached_contexts_limit: Option<usize>,
    /// Maximum cached OTLP tagsets (`otlp_cached_tagsets_limit`).
    pub otlp_cached_tagsets_limit: Option<usize>,
    /// OTLP context interner byte budget (`otlp_string_interner_size`). Accepts human-readable sizes
    /// such as `2MiB` as well as a plain byte count.
    pub otlp_string_interner_size: Option<ByteSize>,

    // ── nested sections ───────────────────────────────────────────────────────
    /// Cross-cutting data-plane knobs (`data_plane.*`).
    pub data_plane: DataPlane,
    /// Experimental ADP feature gates (`experimental.*`).
    pub experimental: Experimental,
    /// APM trace knobs (`apm_config.*`).
    pub apm_config: ApmConfig,
    /// OTLP receiver and trace knobs (`otlp_config.*`).
    pub otlp_config: OtlpConfig,
    /// OTTL span-drop filter (`ottl_filter_config`).
    pub ottl_filter_config: Option<OttlFilterConfig>,
    /// OTTL span-transform processor (`ottl_transform_config`).
    pub ottl_transform_config: Option<OttlTransformConfig>,
    /// V3 sketches endpoints and shadow sampling (`serializer_experimental_use_v3_api.*`).
    pub serializer_experimental_use_v3_api: SerializerExperimentalUseV3Api,
}

/// `serializer_experimental_use_v3_api.*`: V3 sketches settings that the Agent no longer reads.
///
/// The Agent removed this section from its schema. It moved the compression level and the sketch size limits to
/// `use_v3_api.*`, which ADP reads as Datadog keys. ADP keeps reading the endpoint list and the shadow sampling
/// settings here, so that their behavior doesn't change.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SerializerExperimentalUseV3Api {
    /// V3 sketches settings (`serializer_experimental_use_v3_api.sketches.*`).
    pub sketches: SerializerExperimentalUseV3ApiSketches,
}

/// `serializer_experimental_use_v3_api.sketches.*`: V3 sketches endpoints and shadow sampling.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SerializerExperimentalUseV3ApiSketches {
    /// Route for sampled V3 sketch copies (`serializer_experimental_use_v3_api.sketches.beta_route`).
    pub beta_route: Option<String>,
    /// Endpoints that receive V3 sketches (`serializer_experimental_use_v3_api.sketches.endpoints`).
    pub endpoints: Option<Vec<String>>,
    /// Probability of shadowing an eligible V2 sketch batch
    /// (`serializer_experimental_use_v3_api.sketches.shadow_sample_rate`).
    pub shadow_sample_rate: Option<f64>,
    /// Sites eligible for shadow sampling (`serializer_experimental_use_v3_api.sketches.shadow_sites`).
    pub shadow_sites: Option<Vec<String>>,
}

/// `experimental.*`: experimental top-level ADP feature gates.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Experimental {
    /// Experimental programmable metrics execution engine (`experimental.programmable_metrics.*`).
    pub programmable_metrics: ExperimentalProgrammableMetrics,
}

/// `experimental.programmable_metrics.*`: boot-time switch for the single-region fused metric engine.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ExperimentalProgrammableMetrics {
    /// Whether the single-region programmable metrics engine runs instead of the native transform chain
    /// (`experimental.programmable_metrics.enabled`).
    ///
    /// Defaults to `false`.
    pub enabled: Option<bool>,
}

/// `data_plane.*` Saluki-only knobs.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct DataPlane {
    /// Whether ADP runs in standalone mode (`data_plane.standalone_mode`).
    pub standalone_mode: Option<bool>,
    /// Checks pipeline settings (`data_plane.checks.*`).
    pub checks: DataPlaneChecks,
    /// Unstable features (`data_plane.experimental.*`).
    pub experimental: DataPlaneExperimental,
}

/// `data_plane.experimental.*`: unstable ADP features.
///
/// New unstable ADP-only features go here. Settings here may change, move, or be removed without
/// backward compatibility.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct DataPlaneExperimental {
    /// Experimental APM proxy settings (`data_plane.experimental.apm.*`).
    pub apm: DataPlaneExperimentalApm,
}

/// `data_plane.experimental.apm.*`: the APM proxy in front of the trace-agent.
///
/// The proxy's listen addresses come from the trace-agent's own `apm_config.*` keys; see
/// [`agent_data_plane_config::domains::apm`].
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct DataPlaneExperimentalApm {
    /// Whether the APM proxy runs (`data_plane.experimental.apm.enabled`).
    ///
    /// Defaults to `false`.
    pub enabled: Option<bool>,
    /// URL of the relocated trace-agent (`data_plane.experimental.apm.proxy_destination`).
    ///
    /// Defaults to `http://127.0.0.1:8127`.
    pub proxy_destination: Option<String>,
    /// Whether the APM proxy serves the trace intake endpoints itself
    /// (`data_plane.experimental.apm.native_trace_intake`).
    ///
    /// Defaults to `false`.
    pub native_trace_intake: Option<bool>,
    /// Bytes the string references of a v0.5 or v1.0 trace payload may resolve to, per byte of the payload
    /// (`data_plane.experimental.apm.resolved_bytes_per_payload_byte`).
    ///
    /// Defaults to 512.
    pub resolved_bytes_per_payload_byte: Option<usize>,
}

/// `data_plane.checks.*`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct DataPlaneChecks {
    /// Whether the checks pipeline is enabled (`data_plane.checks.enabled`).
    pub enabled: Option<bool>,
    /// Maximum size, in bytes, of a checks IPC request (`data_plane.checks.max_message_size`).
    pub max_message_size: Option<NonZeroUsize>,
}

/// `apm_config.*` Saluki-only knobs. (The Datadog Agent publishes many other `apm_config.*` keys;
/// those are witnessed and ignored here.)
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ApmConfig {
    /// Maximum length of a span's resource name, in bytes (`apm_config.max_resource_len`).
    ///
    /// Defaults to 5000 bytes. If set to `0`, all span resources are truncated to empty strings.
    pub max_resource_len: Option<usize>,
    /// Whether error sampling is enabled (`apm_config.error_sampling_enabled`).
    pub error_sampling_enabled: Option<bool>,
    /// Rare sampler tuning (`apm_config.rare_sampler.*`).
    pub rare_sampler: ApmRareSampler,
    /// SQL obfuscation knobs (`apm_config.obfuscation.*`).
    pub obfuscation: ApmObfuscation,
}

/// `apm_config.rare_sampler.*`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ApmRareSampler {
    /// Tracked-signature cardinality (`apm_config.rare_sampler.cardinality`).
    pub cardinality: Option<usize>,
    /// Cooldown between rare-sample emissions (`apm_config.rare_sampler.cooldown`).
    pub cooldown: Option<f64>,
    /// Rare-sample traces-per-second budget (`apm_config.rare_sampler.tps`).
    pub tps: Option<f64>,
}

/// `apm_config.obfuscation.*`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ApmObfuscation {
    /// SQL obfuscation knobs (`apm_config.obfuscation.sql.*`).
    pub sql: ApmObfuscationSql,
}

/// `apm_config.obfuscation.sql.*`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ApmObfuscationSql {
    /// SQL dialect (`apm_config.obfuscation.sql.dbms`).
    pub dbms: Option<String>,
    /// Preserve dollar-quoted SQL functions (`apm_config.obfuscation.sql.dollar_quoted_func`).
    pub dollar_quoted_func: Option<bool>,
    /// Preserve SQL aliases (`apm_config.obfuscation.sql.keep_sql_alias`).
    pub keep_sql_alias: Option<bool>,
    /// Replace digits during SQL obfuscation (`apm_config.obfuscation.sql.replace_digits`).
    pub replace_digits: Option<bool>,
    /// Collect table names during SQL obfuscation (`apm_config.obfuscation.sql.table_names`).
    pub table_names: Option<bool>,
}

/// `otlp_config.*` Saluki-only knobs. (The Datadog Agent publishes many other `otlp_config.*` keys;
/// those are witnessed and ignored here.)
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct OtlpConfig {
    /// OTLP receiver knobs (`otlp_config.receiver.*`).
    pub receiver: OtlpConfigReceiver,
    /// OTLP trace-ingestion knobs (`otlp_config.traces.*`).
    pub traces: OtlpConfigTraces,
}

/// `otlp_config.receiver.*`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct OtlpConfigReceiver {
    /// OTLP receiver protocol knobs (`otlp_config.receiver.protocols.*`).
    pub protocols: OtlpConfigReceiverProtocols,
}

/// `otlp_config.receiver.protocols.*`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct OtlpConfigReceiverProtocols {
    /// OTLP HTTP receiver knobs (`otlp_config.receiver.protocols.http.*`).
    pub http: OtlpConfigReceiverProtocolsHttp,
}

/// `otlp_config.receiver.protocols.http.*`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct OtlpConfigReceiverProtocolsHttp {
    /// OTLP HTTP receiver transport (`otlp_config.receiver.protocols.http.transport`).
    pub transport: Option<String>,
}

fn byte_size_to_bounded_nonzero_usize<E>(size: ByteSize) -> Result<NonZeroUsize, E>
where
    E: serde::de::Error,
{
    let bytes = usize::try_from(size.as_u64()).map_err(E::custom)?;
    let size = NonZeroUsize::new(bytes).ok_or_else(|| E::custom("value of bytes must be greater than zero"))?;
    if size > MAX_STRING_INTERNER_SIZE_BYTES {
        return Err(E::custom(format!(
            "value of bytes must not exceed {} bytes",
            MAX_STRING_INTERNER_SIZE_BYTES
        )));
    }
    Ok(size)
}

fn deserialize_optional_nonzero_byte_size<'de, D>(deserializer: D) -> Result<Option<NonZeroUsize>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<ByteSize>::deserialize(deserializer)?
        .map(byte_size_to_bounded_nonzero_usize)
        .transpose()
}

fn deserialize_string_interner_size<'de, D>(deserializer: D) -> Result<NonZeroUsize, D::Error>
where
    D: Deserializer<'de>,
{
    byte_size_to_bounded_nonzero_usize(ByteSize::deserialize(deserializer)?)
}

/// `otlp_config.traces.*`.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct OtlpConfigTraces {
    /// OTLP trace context interner byte budget (`otlp_config.traces.string_interner_size`). Accepts
    /// human-readable sizes such as `512KiB` as well as a plain byte count.
    #[serde(deserialize_with = "deserialize_string_interner_size")]
    pub string_interner_size: NonZeroUsize,
    /// Compute top-level spans by span kind
    /// (`otlp_config.traces.enable_otlp_compute_top_level_by_span_kind`).
    pub enable_otlp_compute_top_level_by_span_kind: Option<bool>,
}

impl Default for OtlpConfigTraces {
    fn default() -> Self {
        Self {
            string_interner_size: DEFAULT_STRING_INTERNER_SIZE_BYTES,
            enable_otlp_compute_top_level_by_span_kind: None,
        }
    }
}

/// The `ottl_filter_config` object: OTTL span-drop filter.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OttlFilterConfig {
    /// Evaluation error handling mode (`ottl_filter_config.error_mode`: `ignore` / `silent` /
    /// `propagate`). Defaults to `propagate`; an unrecognized value is a configuration error.
    pub error_mode: OttlErrorModeSource,
    /// OTTL trace filters (`ottl_filter_config.traces.*`).
    pub traces: OttlFilterTraces,
}

/// `ottl_filter_config.traces.*`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OttlFilterTraces {
    /// OTTL span-drop conditions (`ottl_filter_config.traces.span`).
    ///
    /// The environment form is a JSON array of strings, or any other value as one condition.
    #[serde(deserialize_with = "deserialize_json_array_or_single_string")]
    pub span: Vec<String>,
}

/// The `ottl_transform_config` object: OTTL span-transform processor.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OttlTransformConfig {
    /// Evaluation error handling mode (`ottl_transform_config.error_mode`: `ignore` / `silent` /
    /// `propagate`). Defaults to `propagate`; an unrecognized value is a configuration error.
    pub error_mode: OttlErrorModeSource,
    /// OTTL span-mutating statements (`ottl_transform_config.trace_statements`).
    ///
    /// The environment form is a JSON array of strings, or any other value as one statement.
    #[serde(deserialize_with = "deserialize_json_array_or_single_string")]
    pub trace_statements: Vec<String>,
}

/// Evaluation error handling mode for the OTTL filter/transform processors, as written at
/// `ottl_filter_config.error_mode` / `ottl_transform_config.error_mode`.
///
/// A dedicated, strictly parsed type rather than `Option<String>`: an unrecognized value (for
/// example a typo like `ignroe`) is a deserialization error instead of silently resolving to
/// [`Propagate`](Self::Propagate). Mirrors the OpenTelemetry Collector filter/transform
/// processors' `error_mode` values.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum OttlErrorModeSource {
    /// Log evaluation errors and continue.
    Ignore,
    /// Swallow evaluation errors silently and continue.
    Silent,
    /// Propagate the error up the pipeline; the payload is dropped.
    #[default]
    Propagate,
}

/// Memory bounds behavior as written at `memory_mode`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum MemoryModeSource {
    /// Skip bounds validation and apply no memory limiting.
    #[default]
    Disabled,
    /// Log bounds validation failures and continue.
    Permissive,
    /// Treat bounds validation failures as fatal.
    Strict,
}

impl From<MemoryModeSource> for MemoryMode {
    fn from(mode: MemoryModeSource) -> Self {
        match mode {
            MemoryModeSource::Disabled => MemoryMode::Disabled,
            MemoryModeSource::Permissive => MemoryMode::Permissive,
            MemoryModeSource::Strict => MemoryMode::Strict,
        }
    }
}

impl From<OttlErrorModeSource> for OttlErrorMode {
    fn from(mode: OttlErrorModeSource) -> Self {
        match mode {
            OttlErrorModeSource::Ignore => OttlErrorMode::Ignore,
            OttlErrorModeSource::Silent => OttlErrorMode::Silent,
            OttlErrorModeSource::Propagate => OttlErrorMode::Propagate,
        }
    }
}

impl SalukiOnly {
    /// Copies each present Saluki-only value into its destination in `config`.
    ///
    /// Absent values leave the field at its model default. The Datadog `drive` writes a disjoint set
    /// of fields, so it does not matter whether `seed` runs before or after the drive.
    pub(crate) fn seed(&self, config: &mut SalukiConfiguration) {
        // control
        if let Some(v) = self.data_plane.standalone_mode {
            config.control.standalone_mode = v;
        }
        if let Some(v) = self.data_plane.checks.enabled {
            config.control.checks = v;
        }
        if let Some(v) = self.data_plane.experimental.apm.enabled {
            config.control.apm = v;
        }
        if let Some(v) = self.experimental.programmable_metrics.enabled {
            config.control.programmable_metrics = v;
        }
        config.control.memory_limit = self.memory_limit.map(|v| v.as_u64());
        config.control.memory_slop_factor = self.memory_slop_factor.unwrap_or(DEFAULT_MEMORY_SLOP_FACTOR);
        config.control.enable_global_limiter = self.enable_global_limiter.unwrap_or(DEFAULT_ENABLE_GLOBAL_LIMITER);
        config.control.memory_mode = self.memory_mode.into();
        if let Some(v) = self.remote_agent_string_interner_size_bytes {
            config.control.ipc.remote_agent_string_interner_size_bytes = v;
        }

        // shared
        config.shared.metrics_level = self
            .metrics_level
            .clone()
            .unwrap_or_else(|| DEFAULT_METRICS_LEVEL.to_string());
        if let Some(v) = self.flush_timeout_secs {
            config.shared.metrics_encoding.flush_timeout = Duration::from_secs(v);
        }
        if let Some(v) = self.serializer_max_metrics_per_payload {
            config.shared.metrics_encoding.max_metrics_per_payload = v;
        }
        let v3_sketches = &self.serializer_experimental_use_v3_api.sketches;
        let sketches = &mut config.shared.metrics_encoding.v3_api.sketches;
        if let Some(v) = &v3_sketches.beta_route {
            sketches.beta_route.clone_from(v);
        }
        if let Some(v) = &v3_sketches.endpoints {
            sketches.endpoints.clone_from(v);
        }
        // An Agent that predates the section's removal streams its own default rate of `0`. Only a rate that an
        // input set explicitly replaces ADP's default: see `keep_default_sketch_shadow_rate`.
        if let Some(v) = v3_sketches.shadow_sample_rate {
            sketches.shadow_sample_rate = v;
        }
        if let Some(v) = &v3_sketches.shadow_sites {
            sketches.shadow_sites.clone_from(v);
        }

        // domains.dogstatsd
        let dsd = &mut config.domains.dogstatsd;
        if let Some(v) = self.dogstatsd_tcp_port {
            dsd.listeners.tcp_port = v;
        }
        if let Some(v) = self.dogstatsd_buffer_count {
            dsd.listeners.buffer_count = v;
        }
        if let Some(v) = self.dogstatsd_buffer_count_max {
            dsd.listeners.buffer_count_max = v;
        }
        if let Some(v) = self.dogstatsd_autoscale_udp_listeners {
            dsd.listeners.autoscale_udp_listeners = v;
        }
        if let Some(v) = self.dogstatsd_permissive_decoding {
            dsd.listeners.permissive_decoding = v;
        }
        if let Some(v) = self.dogstatsd_cached_contexts_limit {
            dsd.contexts.cached_contexts_limit = v;
        }
        if let Some(v) = self.dogstatsd_cached_tagsets_limit {
            dsd.contexts.cached_tagsets_limit = v;
        }
        if let Some(v) = self.dogstatsd_string_interner_size_bytes {
            dsd.contexts.string_interner_size_bytes = Some(v.as_u64());
        }
        if let Some(v) = self.dogstatsd_allow_context_heap_allocs {
            dsd.contexts.allow_context_heap_allocs = v;
        }
        if let Some(v) = self.dogstatsd_minimum_sample_rate {
            dsd.contexts.minimum_sample_rate = v;
        }
        if let Some(v) = self.dogstatsd_mapper_string_interner_size {
            dsd.mapper.string_interner_size_bytes = v;
        }
        if let Some(entries) = &self.metric_tag_value_allowlist {
            dsd.tag_value_allowlist.clone_from(&entries.0);
        }
        if let Some(v) = self.aggregate_window_duration_seconds {
            dsd.aggregation.window_duration_seconds = v;
        }
        if let Some(v) = self.aggregate_context_limit {
            dsd.aggregation.context_limit = v;
        }
        if let Some(v) = self.aggregate_flush_interval {
            dsd.aggregation.flush_interval = v.as_duration();
        }
        if let Some(v) = self.aggregate_passthrough_idle_flush_timeout {
            dsd.aggregation.passthrough_idle_flush_timeout = v.as_duration();
        }

        // domains.otlp
        let otlp = &mut config.domains.otlp;
        if let Some(v) = self.otlp_allow_context_heap_allocs {
            otlp.contexts.allow_context_heap_allocs = v;
        }
        if let Some(v) = self.otlp_cached_contexts_limit {
            otlp.contexts.cached_contexts_limit = v;
        }
        if let Some(v) = self.otlp_cached_tagsets_limit {
            otlp.contexts.cached_tagsets_limit = v;
        }
        if let Some(v) = self.otlp_string_interner_size {
            otlp.contexts.string_interner_size = v.as_u64();
        }
        if let Some(v) = self.otlp_config.receiver.protocols.http.transport.clone() {
            otlp.receiver.http.transport = v;
        }
        otlp.traces.string_interner_size = self.otlp_config.traces.string_interner_size;
        if let Some(v) = self.otlp_config.traces.enable_otlp_compute_top_level_by_span_kind {
            otlp.traces.enable_compute_top_level_by_span_kind = Some(v);
        }

        // domains.traces
        let traces = &mut config.domains.traces;
        traces.max_resource_len = self.apm_config.max_resource_len.unwrap_or(DEFAULT_MAX_RESOURCE_LEN);
        if let Some(v) = self.apm_config.error_sampling_enabled {
            traces.error_sampling_enabled = v;
        }
        if let Some(v) = self.apm_config.rare_sampler.cardinality {
            traces.rare_sampler.cardinality = v;
        }
        if let Some(v) = self.apm_config.rare_sampler.cooldown {
            traces.rare_sampler.cooldown = v;
        }
        if let Some(v) = self.apm_config.rare_sampler.tps {
            traces.rare_sampler.tps = v;
        }
        if let Some(v) = self.apm_config.obfuscation.sql.dbms.clone() {
            traces.obfuscation.sql.dbms = v;
        }
        if let Some(v) = self.apm_config.obfuscation.sql.dollar_quoted_func {
            traces.obfuscation.sql.dollar_quoted_func = v;
        }
        if let Some(v) = self.apm_config.obfuscation.sql.keep_sql_alias {
            traces.obfuscation.sql.keep_sql_alias = v;
        }
        if let Some(v) = self.apm_config.obfuscation.sql.replace_digits {
            traces.obfuscation.sql.replace_digits = v;
        }
        if let Some(v) = self.apm_config.obfuscation.sql.table_names {
            traces.obfuscation.sql.table_names = v;
        }
        if let Some(filter) = &self.ottl_filter_config {
            traces.ottl_filter = OttlFilter {
                error_mode: filter.error_mode.into(),
                span_conditions: filter.traces.span.clone(),
            };
        }
        if let Some(transform) = &self.ottl_transform_config {
            traces.ottl_transform = OttlTransform {
                error_mode: transform.error_mode.into(),
                trace_statements: transform.trace_statements.clone(),
            };
        }

        // domains.apm
        if let Some(v) = self.data_plane.experimental.apm.proxy_destination.clone() {
            config.domains.apm.proxy_destination = v;
        }
        if let Some(v) = self.data_plane.experimental.apm.native_trace_intake {
            config.domains.apm.native_trace_intake = v;
        }
        if let Some(v) = self.data_plane.experimental.apm.resolved_bytes_per_payload_byte {
            config.domains.apm.resolved_bytes_per_payload_byte = v;
        }

        // domains.checks
        if let Some(v) = &self.checks_ipc_endpoint {
            config.domains.checks.ipc_endpoint = v.clone();
        }
        if let Some(v) = self.data_plane.checks.max_message_size {
            config.domains.checks.max_message_size = v;
        }
    }
}

/// The Saluki-only V3 sketches shadow sample rate, whose value the Agent streamed when it still read it.
pub(crate) const SKETCH_SHADOW_SAMPLE_RATE_KEY: &str = "serializer_experimental_use_v3_api.sketches.shadow_sample_rate";

/// Restores ADP's default V3 sketches shadow sample rate when no input set the rate explicitly.
///
/// An Agent that still reads `serializer_experimental_use_v3_api.sketches.shadow_sample_rate` streams its own
/// default of `0`, which would otherwise turn off ADP's sampling. An explicit `0` still turns it off.
pub(crate) fn keep_default_sketch_shadow_rate(config: &mut SalukiConfiguration, sources: &SourceTree) {
    if sources.provenance(SKETCH_SHADOW_SAMPLE_RATE_KEY) != Provenance::Explicit {
        config.shared.metrics_encoding.v3_api.sketches.shadow_sample_rate = DEFAULT_V3_SKETCHES_SHADOW_SAMPLE_RATE;
    }
}

#[cfg(test)]
mod tests {
    use agent_data_plane_config::defaults::{
        DEFAULT_AGGREGATE_WINDOW_DURATION_SECONDS, DEFAULT_APM_NATIVE_TRACE_INTAKE, DEFAULT_APM_PROXY_DESTINATION,
        DEFAULT_APM_RESOLVED_BYTES_PER_PAYLOAD_BYTE, DEFAULT_DOGSTATSD_MAPPER_STRING_INTERNER_SIZE_BYTES,
        DEFAULT_ENCODER_FLUSH_TIMEOUT, DEFAULT_ERROR_SAMPLING_ENABLED, DEFAULT_MAX_RESOURCE_LEN,
        DEFAULT_RARE_SAMPLER_CARDINALITY, DEFAULT_RARE_SAMPLER_COOLDOWN_SECS, DEFAULT_RARE_SAMPLER_TPS,
        DEFAULT_REMOTE_AGENT_STRING_INTERNER_SIZE_BYTES, DEFAULT_V3_SKETCHES_BETA_ROUTE,
        DEFAULT_V3_SKETCHES_SHADOW_SITES, MAX_STRING_INTERNER_SIZE_BYTES,
    };
    use agent_data_plane_config::domains::dogstatsd::TagValueMismatchAction;
    use serde_json::json;

    use super::*;

    /// Round-trip guard and executable inventory: set every Saluki-only key at its real config path,
    /// deserialize + seed, and assert it reached its model home. A knob that silently fails to
    /// transport (shape/path mismatch, wrong coercion type, or a missing `seed` line) shows up here
    /// as a failed assertion. Copy a case when adding a knob.
    #[test]
    fn every_saluki_only_key_transports_to_the_model() {
        let map = json!({
            // top-level scalars
            "metrics_level": "debug",
            "remote_agent_string_interner_size_bytes": 4096,
            "checks_ipc_endpoint": "localhost:5006",
            "memory_limit": "512MB",
            "memory_slop_factor": 0.3,
            "enable_global_limiter": false,
            "memory_mode": "strict",
            "flush_timeout_secs": 7,
            "serializer_max_metrics_per_payload": 999,
            // dogstatsd listener/context/mapper
            "dogstatsd_tcp_port": 8126,
            "dogstatsd_buffer_count": 64,
            "dogstatsd_buffer_count_max": 512,
            "dogstatsd_autoscale_udp_listeners": true,
            "dogstatsd_permissive_decoding": false,
            "dogstatsd_cached_contexts_limit": 500000,
            "dogstatsd_cached_tagsets_limit": 400000,
            "dogstatsd_string_interner_size_bytes": 1048576,
            "dogstatsd_allow_context_heap_allocs": true,
            "dogstatsd_minimum_sample_rate": 0.25,
            "dogstatsd_mapper_string_interner_size": 2048,
            "metric_tag_value_allowlist": [{
                "metric_prefix": "requests.",
                "tag_name": "customer_id",
                "values": ["customer-1", "customer-2"],
                "on_miss": "replace",
                "replacement": "other"
            }],
            // aggregation
            "aggregate_window_duration_seconds": 30,
            "aggregate_context_limit": 250000,
            "aggregate_flush_interval": "20s",
            "aggregate_passthrough_idle_flush_timeout": "2s",
            // otlp metric contexts
            "otlp_allow_context_heap_allocs": true,
            "otlp_cached_contexts_limit": 111,
            "otlp_cached_tagsets_limit": 222,
            "otlp_string_interner_size": 333,
            // nested: data_plane
            "data_plane": {
                "standalone_mode": true,
                "checks": { "enabled": true, "max_message_size": 65536 },
                "experimental": {
                    "apm": {
                        "enabled": true,
                        "proxy_destination": "unix:///var/run/datadog/trace-agent.socket",
                        "native_trace_intake": true,
                        "resolved_bytes_per_payload_byte": 1024
                    }
                }
            },
            // nested: experimental
            "experimental": {
                "programmable_metrics": {
                    "enabled": true
                }
            },
            // nested: apm_config
            "apm_config": {
                "max_resource_len": 1234,
                "error_sampling_enabled": true,
                "rare_sampler": { "cardinality": 9, "cooldown": 1.5, "tps": 3.0 },
                "obfuscation": {
                    "sql": {
                        "dbms": "postgresql",
                        "dollar_quoted_func": true,
                        "keep_sql_alias": true,
                        "replace_digits": true,
                        "table_names": true
                    }
                }
            },
            // nested: otlp_config
            "otlp_config": {
                "receiver": { "protocols": { "http": { "transport": "tcp" } } },
                "traces": {
                    "string_interner_size": 777,
                    "enable_otlp_compute_top_level_by_span_kind": true
                }
            },
            // top-level objects
            "ottl_filter_config": { "error_mode": "ignore", "traces": { "span": ["attributes[\"a\"] == \"b\""] } },
            "ottl_transform_config": { "error_mode": "silent", "trace_statements": ["set(name, \"x\")"] },
            // nested: serializer_experimental_use_v3_api
            "serializer_experimental_use_v3_api": {
                "sketches": {
                    "beta_route": "/custom/v3beta/sketches",
                    "endpoints": ["https://v3.example.com"],
                    "shadow_sample_rate": 0.5,
                    "shadow_sites": ["datadoghq.eu"]
                }
            },
        });

        let saluki_only: SalukiOnly = serde_json::from_value(map).expect("saluki-only source deserializes");
        let mut config = SalukiConfiguration::default();
        saluki_only.seed(&mut config);

        // control
        assert!(config.control.standalone_mode);
        assert!(config.control.checks);
        assert!(config.control.apm);
        assert!(config.control.programmable_metrics);
        assert_eq!(config.control.memory_limit, Some(ByteSize::mb(512).as_u64()));
        assert_eq!(config.control.memory_slop_factor, 0.3);
        assert!(!config.control.enable_global_limiter);
        assert_eq!(config.control.memory_mode, MemoryMode::Strict);
        assert_eq!(config.control.ipc.remote_agent_string_interner_size_bytes.get(), 4096);

        // shared
        assert_eq!(config.shared.metrics_level, "debug");
        assert_eq!(config.shared.metrics_encoding.flush_timeout, Duration::from_secs(7));
        assert_eq!(config.shared.metrics_encoding.max_metrics_per_payload, 999);
        let sketches = &config.shared.metrics_encoding.v3_api.sketches;
        assert_eq!(sketches.beta_route, "/custom/v3beta/sketches");
        assert_eq!(sketches.endpoints, ["https://v3.example.com"]);
        assert_eq!(sketches.shadow_sample_rate, 0.5);
        assert_eq!(sketches.shadow_sites, ["datadoghq.eu"]);

        // domains.dogstatsd
        let dsd = &config.domains.dogstatsd;
        assert_eq!(dsd.listeners.tcp_port, 8126);
        assert_eq!(dsd.listeners.buffer_count, 64);
        assert_eq!(dsd.listeners.buffer_count_max, 512);
        assert!(dsd.listeners.autoscale_udp_listeners);
        assert!(!dsd.listeners.permissive_decoding);
        assert_eq!(dsd.contexts.cached_contexts_limit, 500_000);
        assert_eq!(dsd.contexts.cached_tagsets_limit, 400_000);
        assert_eq!(dsd.contexts.string_interner_size_bytes, Some(1_048_576));
        assert!(dsd.contexts.allow_context_heap_allocs);
        assert_eq!(dsd.contexts.minimum_sample_rate, 0.25);
        assert_eq!(dsd.mapper.string_interner_size_bytes.get(), 2048);
        assert_eq!(dsd.tag_value_allowlist.len(), 1);
        let allowlist = &dsd.tag_value_allowlist[0];
        assert_eq!(allowlist.metric_prefix, "requests.");
        assert_eq!(allowlist.tag_name, "customer_id");
        assert_eq!(allowlist.values, ["customer-1", "customer-2"]);
        assert_eq!(allowlist.on_miss, TagValueMismatchAction::Replace);
        assert_eq!(allowlist.replacement, "other");
        assert_eq!(dsd.aggregation.window_duration_seconds, NonZeroU64::new(30).unwrap());
        assert_eq!(dsd.aggregation.context_limit, 250_000);
        assert_eq!(dsd.aggregation.flush_interval, Duration::from_secs(20));
        assert_eq!(dsd.aggregation.passthrough_idle_flush_timeout, Duration::from_secs(2));

        // domains.otlp
        let otlp = &config.domains.otlp;
        assert!(otlp.contexts.allow_context_heap_allocs);
        assert_eq!(otlp.contexts.cached_contexts_limit, 111);
        assert_eq!(otlp.contexts.cached_tagsets_limit, 222);
        assert_eq!(otlp.contexts.string_interner_size, 333);
        assert_eq!(otlp.receiver.http.transport, "tcp");
        assert_eq!(otlp.traces.string_interner_size.get(), 777);
        assert_eq!(otlp.traces.enable_compute_top_level_by_span_kind, Some(true));

        // domains.traces
        let traces = &config.domains.traces;
        assert_eq!(traces.max_resource_len, 1234);
        assert!(traces.error_sampling_enabled);
        assert_eq!(traces.rare_sampler.cardinality, 9);
        assert_eq!(traces.rare_sampler.cooldown, 1.5);
        assert_eq!(traces.rare_sampler.tps, 3.0);
        assert_eq!(traces.obfuscation.sql.dbms, "postgresql");
        assert!(traces.obfuscation.sql.dollar_quoted_func);
        assert!(traces.obfuscation.sql.keep_sql_alias);
        assert!(traces.obfuscation.sql.replace_digits);
        assert!(traces.obfuscation.sql.table_names);
        assert_eq!(traces.ottl_filter.error_mode, OttlErrorMode::Ignore);
        assert_eq!(
            traces.ottl_filter.span_conditions,
            vec!["attributes[\"a\"] == \"b\"".to_string()]
        );
        assert_eq!(traces.ottl_transform.error_mode, OttlErrorMode::Silent);
        assert_eq!(
            traces.ottl_transform.trace_statements,
            vec!["set(name, \"x\")".to_string()]
        );

        // domains.apm
        assert_eq!(
            config.domains.apm.proxy_destination,
            "unix:///var/run/datadog/trace-agent.socket"
        );
        assert!(config.domains.apm.native_trace_intake);
        assert_eq!(config.domains.apm.resolved_bytes_per_payload_byte, 1024);

        // domains.checks
        assert_eq!(config.domains.checks.ipc_endpoint, "localhost:5006");
        assert_eq!(config.domains.checks.max_message_size.get(), 65_536);
    }

    /// `memory_limit` is a byte size the source may express as a bare integer (bytes) or a suffixed
    /// string. Both must deserialize to the same byte count; a bare integer previously failed the
    /// whole config load.
    #[test]
    fn memory_limit_accepts_a_bare_integer_or_a_string() {
        for (value, expected) in [
            (json!({ "memory_limit": 1 }), 1),
            (json!({ "memory_limit": "512MB" }), ByteSize::mb(512).as_u64()),
        ] {
            let saluki_only: SalukiOnly = serde_json::from_value(value).expect("memory_limit deserializes");
            let mut config = SalukiConfiguration::default();
            saluki_only.seed(&mut config);
            assert_eq!(config.control.memory_limit, Some(expected));
        }
    }

    #[test]
    fn memory_limit_distinguishes_absence_from_an_explicit_zero() {
        for (value, expected) in [(json!({}), None), (json!({ "memory_limit": 0 }), Some(0))] {
            let saluki_only: SalukiOnly = serde_json::from_value(value).expect("memory_limit deserializes");
            let mut config = SalukiConfiguration::default();
            saluki_only.seed(&mut config);
            assert_eq!(config.control.memory_limit, expected);
        }
    }

    #[test]
    fn memory_accounting_defaults_resolve_and_explicit_values_seed() {
        let saluki_only: SalukiOnly = serde_json::from_value(json!({})).expect("empty source deserializes");
        let mut config = SalukiConfiguration::default();
        saluki_only.seed(&mut config);
        assert_eq!(config.control.memory_slop_factor, DEFAULT_MEMORY_SLOP_FACTOR);
        assert_eq!(config.control.enable_global_limiter, DEFAULT_ENABLE_GLOBAL_LIMITER);
        assert_eq!(config.control.memory_mode, MemoryMode::Disabled);

        let saluki_only: SalukiOnly =
            serde_json::from_value(json!({ "memory_slop_factor": 0.0, "enable_global_limiter": false }))
                .expect("explicit memory accounting values deserialize");
        let mut config = SalukiConfiguration::default();
        saluki_only.seed(&mut config);
        assert_eq!(config.control.memory_slop_factor, 0.0);
        assert!(!config.control.enable_global_limiter);
    }

    #[test]
    fn memory_mode_values_round_trip_and_reject_unknown_spellings() {
        for (source, expected) in [
            ("disabled", MemoryMode::Disabled),
            ("permissive", MemoryMode::Permissive),
            ("strict", MemoryMode::Strict),
        ] {
            let saluki_only: SalukiOnly =
                serde_json::from_value(json!({ "memory_mode": source })).expect("valid memory_mode deserializes");
            let mut config = SalukiConfiguration::default();
            saluki_only.seed(&mut config);
            assert_eq!(config.control.memory_mode, expected, "memory_mode={source}");
        }

        assert!(
            serde_json::from_value::<SalukiOnly>(json!({ "memory_mode": "disabeld" })).is_err(),
            "an unrecognized memory_mode should fail the load"
        );
    }

    /// An unrecognized `error_mode` must fail deserialization rather than silently resolving to
    /// `Propagate`. Covers both `ottl_filter_config` and `ottl_transform_config`.
    #[test]
    fn ottl_error_mode_rejects_an_unrecognized_value() {
        for value in [
            json!({ "ottl_filter_config": { "error_mode": "ignroe" } }),
            json!({ "ottl_transform_config": { "error_mode": "ignroe" } }),
        ] {
            let result: Result<SalukiOnly, _> = serde_json::from_value(value);
            assert!(
                result.is_err(),
                "an unrecognized error_mode value must be a deserialization error, not a silent default"
            );
        }
    }

    /// Nothing can be aggregated into a zero-length window, so the source rejects `0` rather than
    /// seeding a window the aggregate transform cannot use.
    #[test]
    fn a_zero_aggregation_window_is_rejected() {
        let result: Result<SalukiOnly, _> = serde_json::from_value(json!({ "aggregate_window_duration_seconds": 0 }));
        assert!(
            result.is_err(),
            "a zero-length aggregation window must be a deserialization error"
        );
    }

    #[test]
    fn mapper_string_interner_size_accepts_bytes_or_a_byte_size_string() {
        for (value, expected) in [(json!(2048), 2048), (json!("64KiB"), 64 * 1024)] {
            let saluki_only: SalukiOnly =
                serde_json::from_value(json!({ "dogstatsd_mapper_string_interner_size": value }))
                    .expect("mapper string interner size should deserialize");
            let mut config = SalukiConfiguration::default();
            saluki_only.seed(&mut config);
            assert_eq!(
                config.domains.dogstatsd.mapper.string_interner_size_bytes.get(),
                expected
            );
        }
    }

    #[test]
    fn remote_agent_string_interner_size_resolves_the_default_and_rejects_zero() {
        let saluki_only: SalukiOnly = serde_json::from_value(json!({})).expect("empty source deserializes");
        let mut config = SalukiConfiguration::default();
        saluki_only.seed(&mut config);
        assert_eq!(
            config.control.ipc.remote_agent_string_interner_size_bytes,
            DEFAULT_REMOTE_AGENT_STRING_INTERNER_SIZE_BYTES
        );

        let saluki_only: SalukiOnly =
            serde_json::from_value(json!({ "remote_agent_string_interner_size_bytes": 8192 }))
                .expect("explicit interner budget deserializes");
        let mut config = SalukiConfiguration::default();
        saluki_only.seed(&mut config);
        assert_eq!(config.control.ipc.remote_agent_string_interner_size_bytes.get(), 8192);

        assert!(
            serde_json::from_value::<SalukiOnly>(json!({ "remote_agent_string_interner_size_bytes": 0 })).is_err(),
            "a zero remote-agent string interner budget must fail the load"
        );
    }

    #[test]
    fn a_zero_mapper_string_interner_size_is_rejected() {
        let result: Result<SalukiOnly, _> =
            serde_json::from_value(json!({ "dogstatsd_mapper_string_interner_size": 0 }));
        assert!(result.is_err(), "a zero mapper string interner must be rejected");
    }

    #[test]
    fn an_oversized_mapper_string_interner_size_is_rejected() {
        let result: Result<SalukiOnly, _> = serde_json::from_value(json!({
            "dogstatsd_mapper_string_interner_size": MAX_STRING_INTERNER_SIZE_BYTES.get() + 1
        }));
        assert!(result.is_err(), "an oversized mapper string interner must be rejected");
    }

    /// A key that ADP no longer declares, such as the retired `otlp_config.traces.ignore_missing_datadog_fields`,
    /// is an unknown key: it doesn't fail deserialization and it changes no seeded value.
    #[test]
    fn a_retired_otlp_traces_key_is_ignored() {
        let seeded = |value: serde_json::Value| {
            let saluki_only: SalukiOnly = serde_json::from_value(value).expect("an unknown key is not an error");
            let mut config = SalukiConfiguration::default();
            saluki_only.seed(&mut config);
            config
        };

        let with_key = seeded(json!({ "otlp_config": { "traces": { "ignore_missing_datadog_fields": true } } }));
        let without_key = seeded(json!({}));
        assert_eq!(
            format!("{:?}", with_key.domains.otlp),
            format!("{:?}", without_key.domains.otlp)
        );
    }

    /// An unknown field under `ottl_filter_config` or `ottl_transform_config` must fail
    /// deserialization, matching the `deny_unknown_fields` behavior of the adapters these types
    /// replaced.
    #[test]
    fn ottl_config_rejects_unknown_fields() {
        for value in [
            json!({ "ottl_filter_config": { "not_a_real_field": true } }),
            json!({ "ottl_filter_config": { "traces": { "span_event": [] } } }),
            json!({ "ottl_transform_config": { "not_a_real_field": true } }),
        ] {
            let result: Result<SalukiOnly, _> = serde_json::from_value(value);
            assert!(result.is_err(), "an unknown field must be a deserialization error");
        }
    }

    /// Every valid `error_mode` string round-trips to its domain `OttlErrorMode`, and an absent
    /// `error_mode` defaults to `Propagate`.
    #[test]
    fn ottl_error_mode_valid_values_round_trip() {
        for (source, expected) in [
            ("ignore", OttlErrorMode::Ignore),
            ("silent", OttlErrorMode::Silent),
            ("propagate", OttlErrorMode::Propagate),
        ] {
            let saluki_only: SalukiOnly =
                serde_json::from_value(json!({ "ottl_filter_config": { "error_mode": source } }))
                    .expect("valid error_mode deserializes");
            let mut config = SalukiConfiguration::default();
            saluki_only.seed(&mut config);
            assert_eq!(
                config.domains.traces.ottl_filter.error_mode, expected,
                "error_mode={source}"
            );
        }

        let saluki_only: SalukiOnly =
            serde_json::from_value(json!({})).expect("absent ottl_filter_config deserializes");
        let mut config = SalukiConfiguration::default();
        saluki_only.seed(&mut config);
        assert_eq!(config.domains.traces.ottl_filter.error_mode, OttlErrorMode::Propagate);
    }

    /// `dogstatsd_string_interner_size_bytes` is a byte size the source may express as a bare
    /// integer or a suffixed string. Both forms must reach the same runtime byte budget.
    #[test]
    fn dogstatsd_string_interner_size_bytes_accepts_a_bare_integer_or_a_string() {
        for (value, expected) in [
            (
                json!({ "dogstatsd_string_interner_size_bytes": 12_582_912 }),
                12_582_912,
            ),
            (
                json!({ "dogstatsd_string_interner_size_bytes": "12MiB" }),
                ByteSize::mib(12).as_u64(),
            ),
        ] {
            let saluki_only: SalukiOnly =
                serde_json::from_value(value).expect("dogstatsd interner byte size deserializes");
            let mut config = SalukiConfiguration::default();
            saluki_only.seed(&mut config);
            assert_eq!(
                config.domains.dogstatsd.contexts.string_interner_size_bytes,
                Some(expected)
            );
        }
    }

    #[test]
    fn metrics_level_resolves_to_the_canonical_default_when_absent() {
        for (value, expected) in [
            (json!({}), DEFAULT_METRICS_LEVEL),
            (json!({ "metrics_level": "warn" }), "warn"),
        ] {
            let saluki_only: SalukiOnly = serde_json::from_value(value).expect("metrics level deserializes");
            let mut config = SalukiConfiguration::default();
            saluki_only.seed(&mut config);
            assert_eq!(config.shared.metrics_level, expected);
        }
    }

    /// An absent key leaves the model default in place (the common case). `seed` writes only present
    /// options, so this exercises the `Option`-in-source / default-in-model split. A wrong value
    /// here means the model `Default` is wrong, not this struct.
    #[test]
    fn absent_keys_leave_model_defaults() {
        let saluki_only: SalukiOnly = serde_json::from_value(json!({})).expect("empty source deserializes");
        let mut config = SalukiConfiguration::default();
        saluki_only.seed(&mut config);

        let agg = &config.domains.dogstatsd.aggregation;
        assert_eq!(agg.window_duration_seconds, DEFAULT_AGGREGATE_WINDOW_DURATION_SECONDS);
        assert_eq!(agg.context_limit, 1_000_000);
        assert_eq!(agg.flush_interval, Duration::from_secs(15));
        assert_eq!(agg.passthrough_idle_flush_timeout, Duration::from_secs(1));
        assert_eq!(
            config.domains.dogstatsd.mapper.string_interner_size_bytes,
            DEFAULT_DOGSTATSD_MAPPER_STRING_INTERNER_SIZE_BYTES
        );

        let otlp = &config.domains.otlp;
        assert_eq!(otlp.traces.string_interner_size, DEFAULT_STRING_INTERNER_SIZE_BYTES);

        assert_eq!(
            config.shared.metrics_encoding.flush_timeout,
            DEFAULT_ENCODER_FLUSH_TIMEOUT
        );

        // V3 sketches shadow sampling is on by default in ADP: the Agent no longer reads these settings.
        let sketches = &config.shared.metrics_encoding.v3_api.sketches;
        assert_eq!(sketches.beta_route, DEFAULT_V3_SKETCHES_BETA_ROUTE);
        assert_eq!(sketches.shadow_sample_rate, DEFAULT_V3_SKETCHES_SHADOW_SAMPLE_RATE);
        assert_eq!(sketches.shadow_sites, DEFAULT_V3_SKETCHES_SHADOW_SITES);
        assert!(sketches.endpoints.is_empty());

        // Saluki-only trace defaults live in the traces-domain model, so absent keys must leave
        // ADP's historical sampler defaults in place.
        let traces = &config.domains.traces;
        assert_eq!(traces.max_resource_len, DEFAULT_MAX_RESOURCE_LEN);
        assert_eq!(traces.error_sampling_enabled, DEFAULT_ERROR_SAMPLING_ENABLED);
        assert_eq!(traces.rare_sampler.tps, DEFAULT_RARE_SAMPLER_TPS);
        assert_eq!(traces.rare_sampler.cooldown, DEFAULT_RARE_SAMPLER_COOLDOWN_SECS);
        assert_eq!(traces.rare_sampler.cardinality, DEFAULT_RARE_SAMPLER_CARDINALITY);

        assert!(!config.control.apm);
        assert!(!config.control.programmable_metrics);
        assert_eq!(config.domains.apm.proxy_destination, DEFAULT_APM_PROXY_DESTINATION);
        assert_eq!(config.domains.apm.native_trace_intake, DEFAULT_APM_NATIVE_TRACE_INTAKE);
        assert_eq!(
            config.domains.apm.resolved_bytes_per_payload_byte,
            DEFAULT_APM_RESOLVED_BYTES_PER_PAYLOAD_BYTE
        );
    }
}
