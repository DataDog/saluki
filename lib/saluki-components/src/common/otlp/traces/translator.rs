use std::collections::{hash_map::Entry, HashMap};
use std::num::NonZeroUsize;
use std::sync::Arc;

use datadog_agent_apm::semantics::{Registry, SemanticRegistryProvider};
use opentelemetry_semantic_conventions::resource::{CONTAINER_ID, K8S_POD_UID};
use otlp_protos::opentelemetry::proto::common::v1::{self as otlp_common, any_value::Value as OtlpValue};
use otlp_protos::opentelemetry::proto::resource::v1::Resource as OtlpResource;
use otlp_protos::opentelemetry::proto::trace::v1::ResourceSpans;
use saluki_common::collections::FastHashMap;
use saluki_common::strings::StringBuilder;
use saluki_core::data_model::event::trace::{
    AttributeValue, AttributeValueExt, ReceiverMetadata, SamplingPriority, Span as DdSpan, Trace, TraceIngestInfo,
};
use saluki_core::data_model::event::Event;
use saluki_core::data_model::{origin::OriginTagCardinality, tags::TagSet};
use stringtheory::interning::GenericMapInterner;
use stringtheory::MetaString;

use crate::common::datadog::{get_root_span, SAMPLING_PRIORITY_METRIC_KEY};
use crate::common::otlp::container_id::inject_container_id;
use crate::common::otlp::infra_attributes::{process_tags, ContainerTagPromotion, CustomTags};
use crate::common::otlp::origin::OtlpOriginTagResolver;
use crate::common::otlp::source::resolve_source_from_attributes;
use crate::common::otlp::traces::transform::{
    bytes_to_hex_lowercase, get_otel_container_id, get_otel_env, get_otel_resource_tag_value,
    get_resource_container_id_v1, get_resource_env_v1, normalize_http_status_code_tag, normalize_peer_service_tags,
    otel_span_to_dd_span, otel_span_to_dd_span_v1, SpanConversion, SpanNaming, INTERNAL_DD_HOSTNAME_KEY,
};
use crate::common::otlp::util::{
    extract_legacy_trace_container_tags, first_attribute, get_string_attribute, is_datadog_container_tag_attribute,
    resolve_otlp_trace_container_tags, set_resource_attributes, write_infra_tag_attributes, SourceKind,
};
use crate::common::otlp::value::{otlp_value_as_string, otlp_value_to_string};
use crate::common::otlp::Metrics;
use crate::common::traces::normalize::normalized_tag_value;
use crate::config::AgentEnv;

const TELEMETRY_SDK_LANGUAGE: &str = "telemetry.sdk.language";
const TELEMETRY_SDK_VERSION: &str = "telemetry.sdk.version";

pub fn convert_trace_id(trace_id: &[u8]) -> u64 {
    if trace_id.len() < 8 {
        return 0;
    }
    u64::from_be_bytes((&trace_id[(trace_id.len() - 8)..]).try_into().unwrap_or_default())
}

/// Extracts the high 8 bytes of a 128-bit OTLP trace ID as a big-endian u64.
///
/// Returns 0 if the trace ID is shorter than 16 bytes (for example, a 64-bit-only ID).
pub fn convert_trace_id_high(trace_id: &[u8]) -> u64 {
    if trace_id.len() < 16 {
        return 0;
    }
    u64::from_be_bytes((&trace_id[..8]).try_into().unwrap_or_default())
}

pub fn convert_span_id(span_id: &[u8]) -> u64 {
    if span_id.len() != 8 {
        return 0;
    }
    u64::from_be_bytes(span_id.try_into().unwrap_or_default())
}

/// Metadata extracted from OTLP resource attributes for the unified `Trace` fields.
///
/// Built once per `ResourceSpans` batch and shared across all traces derived from
/// the same resource.
struct OtlpResourceMeta {
    /// Environment name of the resource. A trace whose resource has none takes the one of its spans.
    env: MetaString,
    /// Resolved hostname.
    hostname: MetaString,
    /// Whether the first span that has a `_dd.hostname` tag still sets the hostname.
    ///
    /// Only the V1 receive path asks the spans, and only when neither the resource's source nor its `_dd.hostname`
    /// attribute gave a hostname.
    hostname_from_spans: bool,
    /// Resolved container ID.
    container_id: MetaString,
    /// Resolved tracer language name.
    language_name: MetaString,
    /// Resolved tracer SDK version.
    tracer_version: MetaString,
    /// All resource attributes as a typed map (for `Trace::attributes`).
    attributes: Arc<FastHashMap<MetaString, AttributeValue>>,
    /// Container tags resolved from the resource attributes and the enriched tags, as `key:value` tags.
    container_tags: Option<Arc<Vec<MetaString>>>,
    /// Enriched tags that span conversion must see as resource attributes, so they reach every span's meta.
    span_attributes: Vec<otlp_common::KeyValue>,
}

impl OtlpResourceMeta {
    /// Returns the environment and the application version of the payload of a trace with the given spans.
    ///
    /// The environment of the resource wins. Without one, the payload takes the `env` of the trace's root span, or else
    /// of its first other span that has one. The application version always comes from the spans in this way: a span's
    /// `version` is its own, and else the resource's, so it is the most specific value.
    fn payload_env_and_app_version(&self, spans: &[DdSpan]) -> (MetaString, MetaString) {
        let root = get_root_span(spans);
        let span_attribute = |key: &str| root.and_then(|root| root_or_first_span_attribute(spans, root, key));
        let env = if self.env.is_empty() {
            span_attribute("env").unwrap_or_default()
        } else {
            self.env.clone()
        };
        (env, span_attribute("version").unwrap_or_default())
    }
}

/// Returns the string value of an attribute of the root span, or else of the first span that has the attribute.
///
/// A root span that has the attribute with an empty value gives that empty value.
fn root_or_first_span_attribute(spans: &[DdSpan], root: &DdSpan, key: &str) -> Option<MetaString> {
    let attribute = |span: &DdSpan| span.attributes.get(key).and_then(|value| value.as_string()).cloned();
    attribute(root).or_else(|| spans.iter().find_map(attribute))
}

/// Extracts unified trace-level fields from OTLP resource attributes.
///
/// Mirrors the field extraction performed by `receiveResourceSpansV2` in the Go trace agent
/// (`pkg/trace/api/otlp.go`): env from deployment environment semantic conventions, container ID from
/// container semantic conventions, hostname from the resource source, language/version from telemetry SDK attributes.
/// All known fields are also inserted into the returned `attributes` map so that downstream code
/// can use a single map lookup regardless of whether a field is explicitly modelled on `Trace`.
fn extract_resource_meta(
    attributes: &[otlp_common::KeyValue], default_hostname: &MetaString, receive_v1: bool, legacy_container_tags: bool,
    infra_attributes: Option<(&OtlpOriginTagResolver, ContainerTagPromotion)>, interner: &GenericMapInterner,
    string_builder: &mut StringBuilder<GenericMapInterner>,
) -> OtlpResourceMeta {
    // Reuse the existing normalizing helpers (span_attrs = empty, resource_attrs = full).
    let empty: &[otlp_common::KeyValue] = &[];

    let env = get_otel_env(attributes, empty, interner, string_builder);
    let mut container_id = get_otel_container_id(attributes, empty, interner, string_builder);
    if legacy_container_tags && container_id.is_empty() {
        container_id = get_otel_resource_tag_value(attributes, K8S_POD_UID, interner, string_builder);
    }

    let (hostname, hostname_from_spans) = resolve_hostname(attributes, default_hostname, receive_v1, interner);

    // The SDK language and version are normalized as tag values, so `JAVA` and `1.2+build.5` become `java` and
    // `1.2_build.5`. The V1 receive path sends them as they are.
    let sdk_attribute = |key: &str, string_builder: &mut StringBuilder<GenericMapInterner>| {
        if receive_v1 {
            get_string_attribute(attributes, key)
                .map(|s| MetaString::from_interner(s, interner))
                .unwrap_or_default()
        } else {
            get_otel_resource_tag_value(attributes, key, interner, string_builder)
        }
    };
    let language_name = sdk_attribute(TELEMETRY_SDK_LANGUAGE, string_builder);
    let tracer_version = sdk_attribute(TELEMETRY_SDK_VERSION, string_builder);
    // language_version is intentionally not populated for OTLP traces: OTLP has no standardised
    // attribute for the language runtime version, so we leave it empty rather than guess.

    // Keep the first value of each key in the trace attributes, even when it is empty.
    let mut attr_map: FastHashMap<MetaString, AttributeValue> = FastHashMap::default();
    attr_map.reserve(attributes.len());
    for kv in attributes {
        if kv.key.is_empty() {
            continue;
        }
        let Some(wrapper) = &kv.value else { continue };
        let Some(value) = &wrapper.value else { continue };
        let key = MetaString::from_interner(kv.key.as_str(), interner);
        let Entry::Vacant(entry) = attr_map.entry(key) else {
            continue;
        };

        // Scalar types are stored in their native AttributeValue variant so downstream
        // code (e.g. the encoder) can coerce at the output boundary. Arrays and KVLists
        // are stringified via JSON because no wire format accepts them natively.
        // TODO: when implementing the new indexed format this will no longer be necessary.
        let attr_value = match value {
            OtlpValue::StringValue(s) => AttributeValue::String(MetaString::from_interner(s.as_str(), interner)),
            OtlpValue::IntValue(i) => AttributeValue::Int(*i),
            OtlpValue::DoubleValue(d) => AttributeValue::Float(*d),
            OtlpValue::BoolValue(b) => AttributeValue::Bool(*b),
            OtlpValue::BytesValue(b) => AttributeValue::Bytes(b.clone()),
            _ => {
                // Arrays and KVLists are stringified via JSON.
                if let Some(s) = otlp_value_to_string(value) {
                    AttributeValue::String(MetaString::from_interner(s.as_str(), interner))
                } else {
                    continue;
                }
            }
        };

        entry.insert(attr_value);
    }

    // Use low cardinality because the tags also go on the stats buckets of every span.
    let writes = infra_attributes
        .map(|(resolver, promotion)| {
            let infra_tags = resolver.resolve_trace_resource_tags(attributes, OriginTagCardinality::Low);
            write_infra_tag_attributes(infra_tags, promotion, interner, &mut attr_map, legacy_container_tags)
        })
        .unwrap_or_default();

    // The trace attribute map does not preserve the sender's order or value types.
    let container_tags = (!legacy_container_tags)
        .then(|| resolve_otlp_trace_container_tags(attributes, &writes.written, receive_v1))
        .filter(|tags| !tags.is_empty())
        .map(Arc::new);

    OtlpResourceMeta {
        env,
        hostname,
        hostname_from_spans,
        container_id,
        language_name,
        tracer_version,
        attributes: Arc::new(attr_map),
        container_tags,
        span_attributes: writes.span_attributes,
    }
}

/// Resolves trace wire tags without consuming attributes that still belong on spans.
fn resolve_legacy_container_tags(
    attributes: &[otlp_common::KeyValue], container_id: &MetaString, resolver: &OtlpOriginTagResolver,
) -> Option<Arc<Vec<MetaString>>> {
    let mut tags = TagSet::default();
    extract_legacy_trace_container_tags(attributes, &mut tags);
    let mut tags: Vec<_> = tags.into_iter().map(|tag| tag.into_inner()).collect();
    tags.sort_unstable();
    let workload_tags = if container_id.is_empty() {
        Default::default()
    } else {
        resolver.lookup_container_tags(container_id)
    };
    // A source tag is a fallback for the tagger, not for the resource attributes.
    if workload_tags.is_empty() {
        if let Some(source) =
            resolve_source_from_attributes(attributes).filter(|source| source.kind == SourceKind::AwsEcsFargate)
        {
            tags.push(MetaString::from(format!("task_arn:{}", source.identifier)));
        }
    } else {
        tags.extend(workload_tags.into_iter().map(|tag| tag.clone().into_inner()));
    }
    (!tags.is_empty()).then(|| Arc::new(tags))
}

/// Resolves the payload hostname from the resource, and whether the spans can still set it.
///
/// A hostname source gives its identifier, a serverless source gives no hostname, and a resource with no source gets
/// `default_hostname`. The V1 receive path first looks for a `_dd.hostname` attribute on the resource, and then for a
/// `_dd.hostname` tag on the spans, before it uses `default_hostname`. The second element of the result is `true` when
/// the spans can still set the hostname.
///
/// An empty `_dd.hostname` attribute on the resource ends the lookup with an empty payload hostname. Like any trace with
/// an empty payload hostname, it then reports the `_dd.hostname` tag of its root span, if it has one.
fn resolve_hostname(
    attributes: &[otlp_common::KeyValue], default_hostname: &MetaString, receive_v1: bool,
    interner: &GenericMapInterner,
) -> (MetaString, bool) {
    match resolve_source_from_attributes(attributes) {
        Some(source) if source.kind == SourceKind::Hostname => {
            (MetaString::from_interner(&source.identifier, interner), false)
        }
        Some(_) => (MetaString::default(), false),
        None if receive_v1 => match first_attribute(attributes, INTERNAL_DD_HOSTNAME_KEY) {
            Some(value) => (MetaString::from_interner(&otlp_value_as_string(value), interner), false),
            None => (default_hostname.clone(), true),
        },
        None => (default_hostname.clone(), false),
    }
}

/// Resource attribute reporting that APM stats were already computed for the resource's spans.
const KEY_STATS_COMPUTED: &str = "_dd.stats_computed";

/// Returns whether APM stats were already computed for a resource.
///
/// The `_dd.stats_computed` attribute decides when the resource has it, even when its value is empty or false. Any
/// non-empty value other than `false`, in any case, means computed. A resource without the attribute is computed
/// when `header_computed` is set: the request carried a true `Datadog-Client-Computed-Stats` header.
fn resolve_client_computed_stats(attributes: &[otlp_common::KeyValue], header_computed: bool) -> bool {
    let Some(kv) = attributes.iter().find(|kv| kv.key == KEY_STATS_COMPUTED) else {
        return header_computed;
    };
    match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
        None => false,
        Some(OtlpValue::StringValue(s)) => !s.is_empty() && !s.eq_ignore_ascii_case("false"),
        Some(OtlpValue::BoolValue(b)) => *b,
        Some(OtlpValue::BytesValue(b)) => !b.is_empty(),
        // Numbers, arrays, and maps always render as a non-empty string.
        Some(_) => true,
    }
}

/// The payload environment and container ID of the V1 receive path.
///
/// The resource sets them as sent, without normalizing them. A payload whose resource sets none takes them from the
/// first converted span that sets one, and a payload with no environment at all gets the default environment. Last, the
/// environment is normalized as a tag value. [`Self::apply`] replaces the values that [`extract_resource_meta`] derives
/// from the resource.
struct V1PayloadValues {
    env: String,
    container_id: String,
}

impl V1PayloadValues {
    fn from_resource(attributes: &[otlp_common::KeyValue]) -> Self {
        Self {
            env: get_resource_env_v1(attributes),
            container_id: get_resource_container_id_v1(attributes),
        }
    }

    /// Takes the environment and the container ID of a converted span, for each one that no earlier source set.
    ///
    /// A span names its container with `container.id`, or else with `k8s.pod.uid`.
    fn observe(&mut self, span: &DdSpan) {
        let tag = |key: &str| {
            span.attributes
                .get(key)
                .and_then(AttributeValue::as_string)
                .filter(|value| !value.is_empty())
        };
        if self.env.is_empty() {
            if let Some(env) = tag("env") {
                self.env = env.to_string();
            }
        }
        if self.container_id.is_empty() {
            if let Some(container_id) = tag(CONTAINER_ID).or_else(|| tag(K8S_POD_UID)) {
                self.container_id = container_id.to_string();
            }
        }
    }

    fn apply(self, agent_env: &AgentEnv, resource_meta: &mut OtlpResourceMeta, interner: &GenericMapInterner) {
        let env = if self.env.is_empty() {
            agent_env.as_str()
        } else {
            &self.env
        };
        resource_meta.env = normalized_tag_value(&MetaString::from_interner(env, interner));
        resource_meta.container_id = MetaString::from_interner(&self.container_id, interner);
    }
}

struct TraceEntry {
    /// Low 8 bytes of the trace ID. It identifies the trace.
    trace_id_low: u64,
    /// High 8 bytes of the trace ID: the first non-zero high half of the trace's spans, or zero if none has one.
    trace_id_high: u64,
    spans: Vec<DdSpan>,
    priority: Option<SamplingPriority>,
    /// The hex form of the trace ID, for the spans with a zero high half (first) and for the spans with a non-zero one
    /// (second). A trace has at most one non-zero high half, so these two cover all of its spans.
    trace_id_hex: [Option<MetaString>; 2],
    /// Set when any span in the trace has a span ID of zero. Mirrors `normalize`
    /// (`pkg/trace/agent/normalizer.go`), which drops such a span along with the chunk containing it.
    dropped: bool,
    /// Whether the group has an invalid trace ID and must be dropped whole.
    rejected: bool,
}

impl TraceEntry {
    /// Returns the hex form of the trace ID of a span of this trace, given as the span's raw trace ID bytes.
    ///
    /// Spans of the same ID share one string. A span of the trace with another high half gets the hex form of its own
    /// ID, so that each span names its own trace ID.
    fn trace_id_hex(&mut self, trace_id: &[u8]) -> Option<MetaString> {
        let cached = &mut self.trace_id_hex[usize::from(convert_trace_id_high(trace_id) != 0)];
        if let Some(hex) = cached {
            return Some(hex.clone());
        }

        let hex = trace_id_hex_meta(trace_id)?;
        *cached = Some(hex.clone());
        Some(hex)
    }

    fn new(trace_id_high: u64, trace_id_low: u64) -> Self {
        Self {
            trace_id_low,
            trace_id_high,
            spans: Vec::new(),
            priority: None,
            trace_id_hex: [None, None],
            dropped: false,
            rejected: false,
        }
    }
}

/// The traces of one `ResourceSpans`, in order of first appearance.
///
/// The low 64 bits of a trace ID identify a trace. The high 64 bits are an optional extension: a hop that only
/// understands 64-bit IDs drops them, so spans of one trace can arrive with a high half and others without one (zero).
/// A zero high half therefore means "absent" and is compatible with any high half. Spans that share a low half are only
/// split into separate traces when they carry two different non-zero high halves, which is positive evidence of two
/// traces. A span with a zero high half joins the first such trace by order of first appearance, so the result does not
/// depend on hashing.
#[derive(Default)]
struct TraceGroups {
    traces: Vec<TraceEntry>,
    /// The first trace of each low half, by order of first appearance. A span with a zero high half joins it. Its high
    /// half is zero until a span that carries one joins it.
    first_trace_by_low_half: FastHashMap<u64, usize>,
    /// The traces that have a non-zero high half, by their full trace ID. A span with a non-zero high half finds its
    /// trace here, so many traces that share a low half cost no more than one trace does.
    traces_by_full_id: FastHashMap<(u64, u64), usize>,
}

impl TraceGroups {
    fn with_capacity(capacity: usize) -> Self {
        let mut first_trace_by_low_half = FastHashMap::default();
        first_trace_by_low_half.reserve(capacity);
        Self {
            traces: Vec::with_capacity(capacity),
            first_trace_by_low_half,
            traces_by_full_id: FastHashMap::default(),
        }
    }

    /// Returns the trace that a span with the given raw trace ID bytes belongs to, creating it if needed.
    ///
    /// This is the only place that looks at the halves of a span's trace ID. It also validates the ID: a trace ID is
    /// either empty or exactly 16 bytes, and its low half must be non-zero. A span with an invalid ID marks its whole
    /// trace as rejected.
    fn trace_for(&mut self, trace_id: &[u8]) -> &mut TraceEntry {
        let trace_id_low = convert_trace_id(trace_id);
        let trace_id_high = convert_trace_id_high(trace_id);
        let is_valid = (trace_id.is_empty() || trace_id.len() == 16) && trace_id_low != 0;

        let index = if trace_id_high == 0 {
            // A zero high half is absent, so the span joins the first trace of its low half.
            match self.first_trace_by_low_half.get(&trace_id_low) {
                Some(&index) => index,
                None => self.push_trace(0, trace_id_low),
            }
        } else if let Some(&index) = self.traces_by_full_id.get(&(trace_id_high, trace_id_low)) {
            index
        } else {
            let index = match self.first_trace_by_low_half.get(&trace_id_low) {
                // The first trace of this low half has no high half yet, so this span gives it one.
                Some(&index) if self.traces[index].trace_id_high == 0 => {
                    self.traces[index].trace_id_high = trace_id_high;
                    index
                }
                // Any other trace of this low half has a different non-zero high half, so this span starts a new one.
                _ => self.push_trace(trace_id_high, trace_id_low),
            };
            self.traces_by_full_id.insert((trace_id_high, trace_id_low), index);
            index
        };

        let entry = &mut self.traces[index];
        entry.rejected |= !is_valid;
        entry
    }

    /// Adds a trace and returns its index.
    fn push_trace(&mut self, trace_id_high: u64, trace_id_low: u64) -> usize {
        let index = self.traces.len();
        self.traces.push(TraceEntry::new(trace_id_high, trace_id_low));
        self.first_trace_by_low_half.entry(trace_id_low).or_insert(index);
        index
    }
}

/// Settings of OTLP trace translation.
#[derive(Clone, Debug, PartialEq)]
pub struct OtlpTracesSettings {
    /// Size of the string interner backing translated traces, in bytes.
    pub string_interner_size: NonZeroUsize,

    /// Percentage of traces the OTLP receiver keeps, stamped on translated traces as their sampling rate. A value of
    /// `0` or below, or `100` or above, stamps a rate of `1.0`.
    pub probabilistic_sampler_sampling_percentage: f64,

    /// Whether spans are marked top-level by their span kind.
    pub enable_compute_top_level_by_span_kind: bool,

    /// Whether to detect a missing `container.id` and add entity and global tags from workload metadata.
    pub infra_attributes_enabled: bool,

    /// How custom infrastructure tags are promoted into container tags.
    pub container_tag_promotion: ContainerTagPromotion,

    /// Whether the span name becomes the operation name of a span without `operation.name`.
    ///
    /// `true` selects V1 operation and resource naming.
    pub span_name_as_resource_name: bool,

    /// Preferred operation names, keyed by the operation name V1 naming derives.
    ///
    /// A non-empty map selects V1 operation and resource naming.
    pub span_name_remappings: HashMap<String, String>,

    /// Whether operation and resource names are derived with V1 naming.
    pub disable_operation_and_resource_name_logic_v2: bool,

    /// Whether spans are converted on the V1 receive path.
    pub disable_receive_resource_spans_v2: bool,

    /// Whether the V2 receive path uses non-consuming container tags and a pod UID fallback.
    pub disable_otlp_container_tags_v2: bool,

    /// Whether the `otel.scope.*` tags are left off spans.
    pub disable_otel_scope_convention: bool,

    /// Whether a span's `component` replaces its operation name.
    pub component2name: bool,

    /// Environment of a payload on the V1 receive path when neither its resource nor a span sets one.
    pub agent_env: AgentEnv,
}

/// Returns trace translation settings carrying the configuration defaults, except that spans are marked top-level by
/// their span kind.
#[cfg(test)]
pub(crate) fn traces_settings() -> OtlpTracesSettings {
    OtlpTracesSettings {
        string_interner_size: NonZeroUsize::new(512 * 1024).unwrap(),
        probabilistic_sampler_sampling_percentage: 0.0,
        enable_compute_top_level_by_span_kind: true,
        infra_attributes_enabled: true,
        container_tag_promotion: ContainerTagPromotion::Off,
        span_name_as_resource_name: false,
        span_name_remappings: HashMap::new(),
        disable_operation_and_resource_name_logic_v2: false,
        disable_receive_resource_spans_v2: false,
        disable_otlp_container_tags_v2: false,
        disable_otel_scope_convention: false,
        component2name: false,
        agent_env: AgentEnv::resolve(None, None, &[], &[]),
    }
}

pub struct OtlpTracesTranslator {
    config: OtlpTracesSettings,
    /// Receiver sampling rate stamped on every translated trace.
    receiver_sampling_rate: f64,
    /// How spans are converted, derived from `config` once.
    conversion: SpanConversion,
    /// Resolves entity and global tags for a resource's container.
    origin_tag_resolver: OtlpOriginTagResolver,
    interner: GenericMapInterner,
    string_builder: StringBuilder<GenericMapInterner>,
    /// Supplies one registry snapshot per `ResourceSpans` batch, so mappings cannot change midway through a batch.
    registry: SemanticRegistryProvider,
    /// Hostname of traces whose resource carries no source.
    default_hostname: MetaString,
}

impl OtlpTracesTranslator {
    /// Creates a translator using `registry` for embedded or remotely updated attribute mappings.
    ///
    /// Reads the current registry at the start of each [`Self::translate_spans`] call, not at construction.
    ///
    /// The configured sampling percentage becomes the receiver sampling rate stamped on every trace. Rates outside
    /// `(0, 1)` and NaN normalize to `1.0`. This matches `OTLPReceiver.samplingRate` in the Go trace agent, except
    /// that the Go trace agent propagates NaN.
    pub fn new(
        config: OtlpTracesSettings, max_resource_len: usize, registry: SemanticRegistryProvider,
        origin_tag_resolver: OtlpOriginTagResolver,
    ) -> Self {
        let interner = GenericMapInterner::new(config.string_interner_size);
        let string_builder = StringBuilder::new().with_interner(interner.clone());
        let rate = config.probabilistic_sampler_sampling_percentage / 100.0;
        let receiver_sampling_rate = if rate > 0.0 && rate < 1.0 { rate } else { 1.0 };
        let conversion = SpanConversion {
            compute_top_level_by_span_kind: config.enable_compute_top_level_by_span_kind,
            max_resource_len,
            naming: SpanNaming::select(
                config.span_name_as_resource_name,
                &config.span_name_remappings,
                config.disable_operation_and_resource_name_logic_v2,
            ),
            emit_otel_scope: !config.disable_otel_scope_convention,
            keep_custom_container_tags: !config.disable_receive_resource_spans_v2
                && config.disable_otlp_container_tags_v2,
            component2name: config.component2name,
        };
        Self {
            config,
            receiver_sampling_rate,
            conversion,
            origin_tag_resolver,
            interner,
            string_builder,
            registry,
            default_hostname: MetaString::default(),
        }
    }

    /// Sets the hostname of traces whose resource carries no source, such as the host the data plane runs on.
    ///
    /// Defaults to an empty hostname.
    pub fn with_default_hostname(mut self, default_hostname: MetaString) -> Self {
        self.default_hostname = default_hostname;
        self
    }

    /// Translates a `ResourceSpans` into trace events.
    ///
    /// `client_computed_stats_header` reports that the request carried a true `Datadog-Client-Computed-Stats` header.
    /// It marks the stats as computed for a resource without the `_dd.stats_computed` attribute.
    pub fn translate_spans(
        &mut self, resource_spans: ResourceSpans, metrics: &Metrics, client_computed_stats_header: bool,
    ) -> impl Iterator<Item = Event> {
        let mut resource: OtlpResource = resource_spans.resource.unwrap_or_default();
        let receive_v1 = self.config.disable_receive_resource_spans_v2;
        if self.config.infra_attributes_enabled {
            if receive_v1 {
                // The V1 receive path reads everything, spans included, from the enriched resource.
                process_tags(
                    &mut resource.attributes,
                    &self.origin_tag_resolver,
                    OriginTagCardinality::Low,
                    CustomTags::Attributes(self.config.container_tag_promotion),
                );
            } else {
                // Detect the container before any consumer reads the resource attributes.
                inject_container_id(&mut resource.attributes, &self.origin_tag_resolver);
            }
        }
        let legacy_container_tags = self.conversion.keep_custom_container_tags;
        let conversion = &self.conversion;
        let interner = &self.interner;
        let string_builder = &mut self.string_builder;
        let registry = self.registry.snapshot();
        let registry: &Registry = &registry;

        // Build unified resource metadata for the new Trace fields. The V1 resource already has the workload tags.
        let infra_attributes = (self.config.infra_attributes_enabled && !receive_v1)
            .then_some((&self.origin_tag_resolver, self.config.container_tag_promotion));
        let mut resource_meta = extract_resource_meta(
            &resource.attributes,
            &self.default_hostname,
            receive_v1,
            legacy_container_tags,
            infra_attributes,
            interner,
            string_builder,
        );

        // V1 takes the payload values from the enriched resource, and then from the first span that has them.
        let mut v1_payload = receive_v1.then(|| V1PayloadValues::from_resource(&resource.attributes));

        // Datadog-convention container tag keys, such as `kube_namespace`, are consumed as container tags before span
        // conversion, so they never reach span meta. `resource_meta` already holds them for the trace's container
        // tags, so only the resource that span conversion sees drops them. The V1 receive path doesn't consume them.
        if !receive_v1 && !legacy_container_tags {
            resource
                .attributes
                .retain(|attribute| !is_datadog_container_tag_attribute(attribute));
        }

        // Span conversion maps resource attributes onto every span, so it must see the enriched custom tags too.
        set_resource_attributes(
            &mut resource.attributes,
            std::mem::take(&mut resource_meta.span_attributes),
        );

        if legacy_container_tags {
            resource_meta.container_tags = resolve_legacy_container_tags(
                &resource.attributes,
                &resource_meta.container_id,
                &self.origin_tag_resolver,
            );
        }

        let trace_count_hint = resource_spans.scope_spans.len();
        let mut trace_groups = TraceGroups::with_capacity(trace_count_hint);

        // On the V1 receive path, a workload tag can replace the sender's SDK language or version. On the other paths,
        // these values are always the sender's.
        let spans_received = metrics
            .spans_received()
            .for_client(&resource_meta.language_name, &resource_meta.tracer_version);

        for scope_spans in resource_spans.scope_spans {
            let scope = scope_spans.scope;
            let scope_ref = scope.as_ref();
            spans_received.increment(scope_spans.spans.len() as u64);
            for span in scope_spans.spans {
                let entry = trace_groups.trace_for(&span.trace_id);

                // Once a trace is headed for the drop bin, skip the remaining spans entirely rather
                // than paying for their conversion only to discard the results at emit time.
                if entry.dropped {
                    metrics.spans_dropped_span_id_zero().increment(1);
                    continue;
                }

                let trace_id_hex = entry.trace_id_hex(&span.trace_id);

                let dd_span = if receive_v1 {
                    otel_span_to_dd_span_v1(
                        &span,
                        &resource,
                        scope_ref,
                        conversion,
                        interner,
                        string_builder,
                        trace_id_hex.as_ref(),
                    )
                } else {
                    otel_span_to_dd_span(
                        &span,
                        &resource,
                        scope_ref,
                        conversion,
                        registry,
                        interner,
                        string_builder,
                        trace_id_hex.as_ref(),
                    )
                };

                if resource_meta.hostname_from_spans {
                    if let Some(hostname) = dd_span
                        .attributes
                        .get(INTERNAL_DD_HOSTNAME_KEY)
                        .and_then(AttributeValue::as_string)
                    {
                        resource_meta.hostname = hostname.clone();
                        resource_meta.hostname_from_spans = false;
                    }
                }
                if let Some(v1_payload) = v1_payload.as_mut() {
                    v1_payload.observe(&dd_span);
                }

                // Mirrors `normalize` (`pkg/trace/agent/normalizer.go`), which the Agent applies to OTLP spans. A span
                // becomes a root when its parent ID equals its span ID and the low 64 bits of its trace ID. A span
                // that is only its own parent stays a child.
                let mut dd_span =
                    if dd_span.parent_id() == entry.trace_id_low && dd_span.parent_id() == dd_span.span_id() {
                        dd_span.with_parent_id(0)
                    } else {
                        dd_span
                    };

                // A zero span ID rejects the whole group; a wrong-length OTLP span ID also
                // decodes to zero.
                if dd_span.span_id() == 0 {
                    entry.rejected = true;
                }

                // Track last-seen priority for this trace (overwrites previous values)
                if let Some(priority_metric) = dd_span
                    .attributes
                    .get(SAMPLING_PRIORITY_METRIC_KEY)
                    .and_then(AttributeValue::as_f64)
                {
                    entry.priority = Some(SamplingPriority::from_f64(priority_metric));
                }

                // A span ID of zero is malformed: drop the span and, like the reference normalizer,
                // the entire chunk containing it.
                if dd_span.span_id() == 0 {
                    if !entry.dropped {
                        entry.dropped = true;
                        metrics.traces_dropped_span_id_zero().increment(1);
                        // Matches the Go trace-agent's separate `SpansDropped += len(chunk)`: count
                        // every span already accepted into this trace plus the zero-ID span itself.
                        metrics
                            .spans_dropped_span_id_zero()
                            .increment(entry.spans.len() as u64 + 1);
                        entry.spans.clear();
                    }
                    continue;
                }

                normalize_peer_service_tags(&mut dd_span, registry, interner, string_builder, metrics);
                normalize_http_status_code_tag(&mut dd_span, metrics);
                entry.spans.push(conversion.finish_name_and_resource(dd_span, registry));
            }
        }

        if let Some(v1_payload) = v1_payload {
            v1_payload.apply(&self.config.agent_env, &mut resource_meta, interner);
        }

        OtlpTraceEventsIter {
            ingest_info: TraceIngestInfo::Otlp {
                receiver_sampling_rate: self.receiver_sampling_rate,
            },
            // The trace-agent's OTLP receiver reports top-level spans as client-computed exactly when it marks them by
            // span kind.
            receiver: Arc::new(ReceiverMetadata {
                client_computed_stats: resolve_client_computed_stats(
                    &resource.attributes,
                    client_computed_stats_header,
                ),
                client_computed_top_level: conversion.compute_top_level_by_span_kind,
                uses_legacy_otlp_container_tags: legacy_container_tags,
                ..ReceiverMetadata::new()
            }),
            resource_meta,
            entries: trace_groups.traces.into_iter(),
            metrics: metrics.clone(),
        }
    }
}

struct OtlpTraceEventsIter {
    ingest_info: TraceIngestInfo,
    receiver: Arc<ReceiverMetadata>,
    resource_meta: OtlpResourceMeta,
    entries: std::vec::IntoIter<TraceEntry>,
    metrics: Metrics,
}

impl Iterator for OtlpTraceEventsIter {
    type Item = Event;

    fn next(&mut self) -> Option<Self::Item> {
        for entry in self.entries.by_ref() {
            if entry.dropped {
                continue;
            }

            if entry.rejected {
                // An invalid trace ID: drop the group whole.
                self.metrics
                    .spans_dropped_invalid_trace_id()
                    .increment(entry.spans.len() as u64);
                continue;
            }

            if entry.spans.is_empty() {
                continue;
            }

            let mut trace = Trace::new(entry.spans, self.ingest_info);
            let (env, app_version) = self.resource_meta.payload_env_and_app_version(trace.spans());

            // Populate unified Trace fields here — after grouping spans by trace ID — because
            // this is the first point where a complete (spans + resource metadata + priority)
            // picture is available for a single trace. Resource metadata is shared across all
            // traces in a ResourceSpans batch, so it lives on the iterator rather than per-entry.
            trace.trace_id_low = entry.trace_id_low;
            trace.trace_id_high = entry.trace_id_high;
            trace.priority = entry.priority;
            trace.payload.env = env;
            trace.payload.hostname = self.resource_meta.hostname.clone();
            trace.payload.container_id = self.resource_meta.container_id.clone();
            trace.payload.app_version = app_version;
            trace.payload.language_name = self.resource_meta.language_name.clone();
            trace.payload.tracer_version = self.resource_meta.tracer_version.clone();
            trace.payload.receiver = Some(Arc::clone(&self.receiver));
            trace.payload.container_tags = self.resource_meta.container_tags.clone();
            trace.attributes = Arc::clone(&self.resource_meta.attributes);

            return Some(Event::Trace(trace));
        }

        None
    }
}

fn trace_id_hex_meta(trace_id: &[u8]) -> Option<MetaString> {
    if trace_id.is_empty() {
        return None;
    }

    let hex = bytes_to_hex_lowercase(trace_id);
    if hex.is_empty() {
        return None;
    }

    Some(MetaString::from(Arc::<str>::from(hex)))
}

/// Translates a span with `custom.status_code` and returns its `http.status_code`.
///
/// The embedded registry does not map `custom.status_code`; [`custom_status_code_registry`] does.
#[cfg(test)]
pub(crate) fn translate_custom_status_code(translator: &mut OtlpTracesTranslator, metrics: &Metrics) -> Option<f64> {
    use otlp_protos::opentelemetry::proto::trace::v1::{ScopeSpans, Span as OtlpSpan};

    let span = OtlpSpan {
        trace_id: vec![1; 16],
        span_id: vec![1; 8],
        name: "span".to_owned(),
        end_time_unix_nano: 2,
        attributes: vec![otlp_common::KeyValue {
            key: "custom.status_code".to_owned(),
            value: Some(otlp_common::AnyValue {
                value: Some(OtlpValue::IntValue(418)),
            }),
        }],
        ..Default::default()
    };
    let resource_spans = ResourceSpans {
        scope_spans: vec![ScopeSpans {
            spans: vec![span],
            ..Default::default()
        }],
        ..Default::default()
    };
    let traces: Vec<Trace> = translator
        .translate_spans(resource_spans, metrics, false)
        .filter_map(Event::try_into_trace)
        .collect();
    traces[0].spans()[0]
        .attributes
        .get("http.status_code")
        .and_then(AttributeValue::as_f64)
}

/// Returns a registry document that maps `http.status_code` from `custom.status_code`.
#[cfg(test)]
pub(crate) fn custom_status_code_registry() -> String {
    datadog_agent_apm::semantics::test_util::registry_json(
        r#"{"http.status_code":{"fallbacks":[{"name":"custom.status_code","provider":"otel","type":"int64"}]}}"#,
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use datadog_agent_apm::semantics::test_util::{registry_json, TestRegistryPublisher};
    use opentelemetry_semantic_conventions::resource::{K8S_CONTAINER_NAME, PROCESS_PID};
    use otlp_protos::opentelemetry::proto::common::v1::any_value::Value;
    use otlp_protos::opentelemetry::proto::common::v1::{AnyValue, ArrayValue, KeyValue};
    use otlp_protos::opentelemetry::proto::resource::v1::Resource;
    use otlp_protos::opentelemetry::proto::trace::v1::{ResourceSpans, ScopeSpans, Span as OtlpSpan};
    use saluki_core::components::ComponentContext;
    use saluki_core::data_model::tags::TagSet;
    use saluki_env::workload::{providers::TestWorkloadProvider, EntityId};
    use saluki_metrics::test::TestRecorder;

    use super::*;
    use crate::common::datadog::get_tracer_hostname;
    use crate::common::otlp::origin::OtlpOriginTagResolver;
    use crate::common::otlp::util::{extract_container_tags_from_attributes_map, KEY_DATADOG_CONTAINER_CGROUP_INODE};
    use crate::common::otlp::{build_metrics, Metrics};

    /// Default maximum resource name length, in bytes.
    const MAX_RESOURCE_LEN: usize = 5000;

    /// Translates a single-span OTLP trace with the given resource attributes.
    pub(crate) fn translate_trace_with_resource(
        settings: OtlpTracesSettings, provider: TestWorkloadProvider, attributes: Vec<KeyValue>,
    ) -> Trace {
        let resource_spans = ResourceSpans {
            resource: Some(OtlpResource {
                attributes,
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                spans: vec![OtlpSpan {
                    trace_id: vec![1; 16],
                    span_id: vec![1; 8],
                    name: "span".to_owned(),
                    end_time_unix_nano: 2,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut translator = OtlpTracesTranslator::new(
            settings,
            MAX_RESOURCE_LEN,
            SemanticRegistryProvider::default(),
            OtlpOriginTagResolver::new(Arc::new(provider)),
        );
        let metrics = Metrics::for_tests();
        let mut events = translator.translate_spans(resource_spans, &metrics, false);
        let trace = events.next().and_then(Event::try_into_trace).expect("one trace");
        assert!(events.next().is_none());
        trace
    }

    fn string_kv(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(Value::StringValue(value.to_string())),
            }),
        }
    }

    fn int_kv(key: &str, value: i64) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(Value::IntValue(value)),
            }),
        }
    }

    fn span(trace_id: [u8; 16], span_id: [u8; 8], attributes: Vec<KeyValue>) -> OtlpSpan {
        span_raw(trace_id.to_vec(), span_id, attributes)
    }

    fn span_with_parent(
        trace_id: [u8; 16], span_id: [u8; 8], parent_span_id: [u8; 8], attributes: Vec<KeyValue>,
    ) -> OtlpSpan {
        OtlpSpan {
            trace_id: trace_id.to_vec(),
            span_id: span_id.to_vec(),
            parent_span_id: parent_span_id.to_vec(),
            name: "span".to_string(),
            end_time_unix_nano: 2,
            attributes,
            ..Default::default()
        }
    }

    fn span_raw(trace_id: Vec<u8>, span_id: [u8; 8], attributes: Vec<KeyValue>) -> OtlpSpan {
        OtlpSpan {
            trace_id,
            span_id: span_id.to_vec(),
            name: "span".to_string(),
            end_time_unix_nano: 2,
            attributes,
            ..Default::default()
        }
    }

    /// Builds a 16-byte big-endian trace ID from its high and low u64 halves.
    fn trace_id16(high: u64, low: u64) -> [u8; 16] {
        let mut id = [0u8; 16];
        id[..8].copy_from_slice(&high.to_be_bytes());
        id[8..].copy_from_slice(&low.to_be_bytes());
        id
    }

    fn build_resource_spans(resource_attrs: Vec<KeyValue>, spans: Vec<OtlpSpan>) -> ResourceSpans {
        ResourceSpans {
            resource: Some(Resource {
                attributes: resource_attrs,
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                spans,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn translator_config() -> OtlpTracesSettings {
        OtlpTracesSettings {
            string_interner_size: std::num::NonZeroUsize::new(64 * 1024).unwrap(),
            enable_compute_top_level_by_span_kind: true,
            ..traces_settings()
        }
    }

    fn translate(resource_spans: ResourceSpans) -> Vec<Trace> {
        translate_with_header(resource_spans, false)
    }

    /// Translates a request whose `Datadog-Client-Computed-Stats` header is true when `client_computed_stats_header`.
    fn translate_with_header(resource_spans: ResourceSpans, client_computed_stats_header: bool) -> Vec<Trace> {
        let mut translator = OtlpTracesTranslator::new(
            OtlpTracesSettings {
                string_interner_size: std::num::NonZeroUsize::new(64 * 1024).unwrap(),
                enable_compute_top_level_by_span_kind: true,
                ..traces_settings()
            },
            MAX_RESOURCE_LEN,
            SemanticRegistryProvider::default(),
            OtlpOriginTagResolver::new(Arc::new(TestWorkloadProvider::new())),
        );
        let metrics = Metrics::for_tests();
        translator
            .translate_spans(resource_spans, &metrics, client_computed_stats_header)
            .filter_map(Event::try_into_trace)
            .collect()
    }

    fn translate_with_enrichment(
        provider: TestWorkloadProvider, promotion: ContainerTagPromotion, enabled: bool, resource_spans: ResourceSpans,
    ) -> Vec<Trace> {
        let config = OtlpTracesSettings {
            infra_attributes_enabled: enabled,
            container_tag_promotion: promotion,
            ..translator_config()
        };
        translate_with_provider(config, provider, resource_spans)
    }

    fn translate_with_provider(
        settings: OtlpTracesSettings, provider: TestWorkloadProvider, resource_spans: ResourceSpans,
    ) -> Vec<Trace> {
        let mut translator = OtlpTracesTranslator::new(
            settings,
            MAX_RESOURCE_LEN,
            SemanticRegistryProvider::default(),
            OtlpOriginTagResolver::new(Arc::new(provider)),
        );
        let metrics = Metrics::for_tests();
        translator
            .translate_spans(resource_spans, &metrics, false)
            .filter_map(Event::try_into_trace)
            .collect()
    }

    /// Returns the string value of a trace attribute, or `None` when the key is absent or non-string.
    fn attr(trace: &Trace, key: &str) -> Option<String> {
        trace
            .attributes
            .get(key)
            .and_then(|value| value.as_string())
            .map(|value| value.as_ref().to_string())
    }

    #[test]
    fn translate_spans_selects_the_conversion_from_the_settings() {
        use otlp_protos::opentelemetry::proto::common::v1::InstrumentationScope;
        use otlp_protos::opentelemetry::proto::trace::v1::span::SpanKind;

        let translate_span = |settings: OtlpTracesSettings| {
            let mut client_span = span([1; 16], [2; 8], vec![string_kv("db.system", "redis")]);
            client_span.kind = SpanKind::Client as i32;
            let resource_spans = ResourceSpans {
                resource: Some(Resource::default()),
                scope_spans: vec![ScopeSpans {
                    scope: Some(InstrumentationScope {
                        name: "lib".to_string(),
                        ..Default::default()
                    }),
                    spans: vec![client_span],
                    ..Default::default()
                }],
                ..Default::default()
            };
            let mut translator = OtlpTracesTranslator::new(
                settings,
                MAX_RESOURCE_LEN,
                SemanticRegistryProvider::default(),
                OtlpOriginTagResolver::new(Arc::new(TestWorkloadProvider::new())),
            );
            let mut traces: Vec<Trace> = translator
                .translate_spans(resource_spans, &Metrics::for_tests(), false)
                .filter_map(Event::try_into_trace)
                .collect();
            assert_eq!(traces.len(), 1);
            traces.remove(0).spans().first().cloned().expect("one span")
        };
        let scope_name = |span: &DdSpan| span.attributes.get("otel.scope.name").cloned();

        let default = translate_span(translator_config());
        assert_eq!(default.span_type(), "redis");
        assert_eq!(default.name(), "redis.query");
        assert!(scope_name(&default).is_some());

        let v1_receive = translate_span(OtlpTracesSettings {
            disable_receive_resource_spans_v2: true,
            ..translator_config()
        });
        assert_eq!(v1_receive.span_type(), "cache");
        assert_eq!(scope_name(&v1_receive), None);

        let no_scope_convention = translate_span(OtlpTracesSettings {
            disable_otel_scope_convention: true,
            ..translator_config()
        });
        assert_eq!(no_scope_convention.span_type(), "redis");
        assert_eq!(scope_name(&no_scope_convention), None);

        let v1_naming = translate_span(OtlpTracesSettings {
            disable_operation_and_resource_name_logic_v2: true,
            ..translator_config()
        });
        assert_eq!(v1_naming.name(), "lib.client");

        let remapped = translate_span(OtlpTracesSettings {
            span_name_remappings: HashMap::from([("lib.client".to_string(), "renamed".to_string())]),
            ..translator_config()
        });
        assert_eq!(remapped.name(), "renamed");
    }

    #[test]
    fn translate_spans_deletes_an_invalid_http_status_code_tag_on_both_receive_paths() {
        for disable_receive_resource_spans_v2 in [false, true] {
            let mut translator = OtlpTracesTranslator::new(
                OtlpTracesSettings {
                    disable_receive_resource_spans_v2,
                    ..translator_config()
                },
                MAX_RESOURCE_LEN,
                SemanticRegistryProvider::default(),
                OtlpOriginTagResolver::new(Arc::new(TestWorkloadProvider::new())),
            );
            let spans = vec![
                span([1; 16], [1; 8], vec![string_kv("http.status_code", "abc")]),
                span([2; 16], [2; 8], vec![string_kv("http.status_code", "99x")]),
            ];
            let traces: Vec<Trace> = translator
                .translate_spans(build_resource_spans(vec![], spans), &Metrics::for_tests(), false)
                .filter_map(Event::try_into_trace)
                .collect();

            assert_eq!(traces.len(), 2);
            for trace in &traces {
                assert!(
                    !trace.spans()[0].attributes.contains_key("http.status_code"),
                    "receive v2 disabled: {disable_receive_resource_spans_v2}"
                );
            }
        }
    }

    #[test]
    fn translate_spans_uses_registry_published_after_construction() {
        let (publisher, provider) = TestRegistryPublisher::new();
        let mut translator = OtlpTracesTranslator::new(
            OtlpTracesSettings {
                string_interner_size: std::num::NonZeroUsize::new(64 * 1024).unwrap(),
                ..traces_settings()
            },
            MAX_RESOURCE_LEN,
            provider,
            OtlpOriginTagResolver::new(Arc::new(TestWorkloadProvider::new())),
        );
        let metrics = Metrics::for_tests();
        let mut http_status_code = || {
            let rs = build_resource_spans(
                vec![],
                vec![span([1u8; 16], [1u8; 8], vec![int_kv("custom.status_code", 418)])],
            );
            let traces: Vec<Trace> = translator
                .translate_spans(rs, &metrics, false)
                .filter_map(Event::try_into_trace)
                .collect();
            traces[0].spans()[0]
                .attributes
                .get("http.status_code")
                .and_then(AttributeValue::as_f64)
        };

        assert_eq!(
            http_status_code(),
            None,
            "the embedded registry does not map `custom.status_code`"
        );

        let remapped = registry_json(
            r#"{
                "http.status_code": {
                    "fallbacks": [{"name": "custom.status_code", "provider": "otel", "type": "int64"}]
                }
            }"#,
        );
        publisher.accept_registry(
            Registry::from_json(&remapped).expect("remapped registry should parse"),
            "remapped",
        );

        assert_eq!(
            http_status_code(),
            Some(418.0),
            "the next batch must resolve with the published registry"
        );
    }

    #[test]
    fn translate_spans_resolves_peer_service_with_registry_published_after_construction() {
        let (publisher, provider) = TestRegistryPublisher::new();
        let mut translator = OtlpTracesTranslator::new(
            OtlpTracesSettings {
                string_interner_size: std::num::NonZeroUsize::new(64 * 1024).unwrap(),
                ..traces_settings()
            },
            MAX_RESOURCE_LEN,
            provider,
            OtlpOriginTagResolver::new(Arc::new(TestWorkloadProvider::new())),
        );
        let metrics = Metrics::for_tests();
        let mut peer_service = || {
            let rs = build_resource_spans(
                vec![],
                vec![span([1u8; 16], [1u8; 8], vec![string_kv("custom.peer", "Checkouts")])],
            );
            let traces: Vec<Trace> = translator
                .translate_spans(rs, &metrics, false)
                .filter_map(Event::try_into_trace)
                .collect();
            traces[0].spans()[0]
                .attributes
                .get("peer.service")
                .and_then(AttributeValue::as_string)
                .map(|value| value.to_string())
        };

        assert_eq!(peer_service(), None, "the embedded registry does not map `custom.peer`");

        let remapped = registry_json(
            r#"{"peer.service": {"fallbacks": [{"name": "custom.peer", "provider": "otel", "type": "string"}]}}"#,
        );
        publisher.accept_registry(
            Registry::from_json(&remapped).expect("remapped registry should parse"),
            "remapped",
        );

        assert_eq!(
            peer_service().as_deref(),
            Some("checkouts"),
            "the next batch must normalize `peer.service` with the published registry"
        );
    }

    /// Translates one span whose scope has `scope_attributes`, and returns the converted span.
    fn translate_span_in_scope(
        settings: OtlpTracesSettings, max_resource_len: usize, resource_attributes: Vec<KeyValue>,
        scope_attributes: Vec<KeyValue>, span: OtlpSpan,
    ) -> DdSpan {
        use otlp_protos::opentelemetry::proto::common::v1::InstrumentationScope;

        let mut resource_spans = build_resource_spans(resource_attributes, vec![span]);
        resource_spans.scope_spans[0].scope = Some(InstrumentationScope {
            attributes: scope_attributes,
            ..Default::default()
        });
        let mut translator = OtlpTracesTranslator::new(
            settings,
            max_resource_len,
            SemanticRegistryProvider::default(),
            OtlpOriginTagResolver::new(Arc::new(TestWorkloadProvider::new())),
        );
        let traces: Vec<Trace> = translator
            .translate_spans(resource_spans, &Metrics::for_tests(), false)
            .filter_map(Event::try_into_trace)
            .collect();
        traces[0].spans()[0].clone()
    }

    fn component2name_settings(receive_v1: bool, component2name: bool) -> OtlpTracesSettings {
        OtlpTracesSettings {
            disable_receive_resource_spans_v2: receive_v1,
            component2name,
            ..translator_config()
        }
    }

    #[test]
    fn translate_spans_names_a_span_after_its_component_with_component2name() {
        for receive_v1 in [false, true] {
            for component2name in [false, true] {
                let case = format!("receive v1: {receive_v1}, component2name: {component2name}");
                let translate = |settings: OtlpTracesSettings, attributes: Vec<KeyValue>| {
                    translate_span_in_scope(
                        settings,
                        MAX_RESOURCE_LEN,
                        vec![],
                        vec![],
                        span([1; 16], [1; 8], attributes),
                    )
                };

                // The component wins over `operation.name`, and leaves the explicit resource and itself as they are.
                let named = translate(
                    component2name_settings(receive_v1, component2name),
                    vec![
                        string_kv("operation.name", "op"),
                        string_kv("resource.name", "res"),
                        string_kv("component", "probe-http-lib"),
                    ],
                );
                let expected = if component2name { "probe_http_lib" } else { "op" };
                assert_eq!(named.name(), expected, "{case}");
                assert_eq!(named.resource(), "res", "{case}");
                assert_eq!(
                    named.attributes.get("component").and_then(AttributeValue::as_string),
                    Some(&MetaString::from("probe-http-lib")),
                    "{case}"
                );

                // The component wins over a remapped V1 name.
                let remapped = translate(
                    OtlpTracesSettings {
                        span_name_remappings: HashMap::from([(
                            "opentelemetry.unspecified".to_string(),
                            "renamed".to_string(),
                        )]),
                        ..component2name_settings(receive_v1, component2name)
                    },
                    vec![string_kv("component", "probe-http-lib")],
                );
                let expected = if component2name { "probe_http_lib" } else { "renamed" };
                assert_eq!(remapped.name(), expected, "{case}");
            }
        }
    }

    #[test]
    fn translate_spans_takes_the_component_from_the_converted_span() {
        let int_component = int_kv("component", 5);
        // Each case: the resource, scope, and span attributes, then the name on the V2 and the V1 receive paths.
        let cases = [
            (
                vec![string_kv("component", "res-lib")],
                vec![],
                vec![],
                "res_lib",
                "res_lib",
            ),
            // An empty or numeric span `component` hides the one of the resource.
            (
                vec![string_kv("component", "res-lib")],
                vec![],
                vec![string_kv("component", "")],
                "span",
                "span",
            ),
            (
                vec![string_kv("component", "res-lib")],
                vec![],
                vec![int_component.clone()],
                "span",
                "span",
            ),
            // V2 writes the scope attributes last, even an empty one. V1 ignores them.
            (
                vec![],
                vec![string_kv("component", "scope-lib")],
                vec![string_kv("component", "span-lib")],
                "scope_lib",
                "span_lib",
            ),
            (
                vec![],
                vec![string_kv("component", "")],
                vec![string_kv("component", "span-lib")],
                "span",
                "span_lib",
            ),
            (
                vec![],
                vec![string_kv("component", "scope-lib")],
                vec![int_component],
                "scope_lib",
                "span",
            ),
        ];
        for (resource_attributes, scope_attributes, span_attributes, v2_name, v1_name) in cases {
            for (receive_v1, expected) in [(false, v2_name), (true, v1_name)] {
                let dd_span = translate_span_in_scope(
                    OtlpTracesSettings {
                        span_name_as_resource_name: true,
                        ..component2name_settings(receive_v1, true)
                    },
                    MAX_RESOURCE_LEN,
                    resource_attributes.clone(),
                    scope_attributes.clone(),
                    span([1; 16], [1; 8], span_attributes.clone()),
                );
                assert_eq!(
                    dd_span.name(),
                    expected,
                    "receive v1: {receive_v1}, resource: {resource_attributes:?}, scope: {scope_attributes:?}, \
                     span: {span_attributes:?}"
                );
            }
        }
    }

    #[test]
    fn translate_spans_derives_an_empty_resource_from_the_final_name_before_the_resource_cap() {
        for receive_v1 in [false, true] {
            let translate = |component2name: bool, max_resource_len: usize, attributes: Vec<KeyValue>| {
                // A span without a name has no derived resource.
                let mut otlp_span = span([1; 16], [1; 8], attributes);
                otlp_span.name = String::new();
                translate_span_in_scope(
                    component2name_settings(receive_v1, component2name),
                    max_resource_len,
                    vec![],
                    vec![],
                    otlp_span,
                )
            };
            let component = || vec![string_kv("component", "probe-http-lib")];
            let case = format!("receive v1: {receive_v1}");

            let unnamed = translate(false, MAX_RESOURCE_LEN, component());
            assert_eq!(unnamed.resource(), unnamed.name(), "{case}");
            assert_ne!(unnamed.name(), "probe_http_lib", "{case}");
            assert_eq!(
                translate(true, MAX_RESOURCE_LEN, component()).resource(),
                "probe_http_lib",
                "{case}"
            );

            // The resource cap applies to a resource taken from the name, even below the 100 bytes of a name.
            let capped = translate(true, 5, component());
            assert_eq!(
                (capped.name(), capped.resource()),
                ("probe_http_lib", "probe"),
                "{case}"
            );

            // A resource that the cap cuts to nothing stays empty.
            let cut = translate(
                true,
                1,
                vec![string_kv("resource.name", "é"), string_kv("component", "lib")],
            );
            assert_eq!((cut.name(), cut.resource()), ("lib", ""), "{case}");

            // A long resource is cut at the default cap, or at the configured one.
            let long_resource = || vec![string_kv("resource.name", &"r".repeat(MAX_RESOURCE_LEN + 1))];
            assert_eq!(
                translate(false, MAX_RESOURCE_LEN, long_resource()).resource().len(),
                MAX_RESOURCE_LEN,
                "{case}"
            );
            assert_eq!(translate(false, 100, long_resource()).resource().len(), 100, "{case}");
        }
    }

    #[test]
    fn translate_spans_resolves_component_with_registry_published_after_construction() {
        let (publisher, provider) = TestRegistryPublisher::new();
        let mut translator = OtlpTracesTranslator::new(
            OtlpTracesSettings {
                span_name_as_resource_name: true,
                ..component2name_settings(false, true)
            },
            MAX_RESOURCE_LEN,
            provider,
            OtlpOriginTagResolver::new(Arc::new(TestWorkloadProvider::new())),
        );
        let metrics = Metrics::for_tests();
        let mut name = || {
            let rs = build_resource_spans(
                vec![],
                vec![span(
                    [1u8; 16],
                    [1u8; 8],
                    vec![string_kv("custom.component", "custom-lib")],
                )],
            );
            let traces: Vec<Trace> = translator
                .translate_spans(rs, &metrics, false)
                .filter_map(Event::try_into_trace)
                .collect();
            traces[0].spans()[0].name().to_string()
        };

        assert_eq!(name(), "span", "the embedded registry does not map `custom.component`");

        let remapped = registry_json(
            r#"{"component": {"fallbacks": [{"name": "custom.component", "provider": "otel", "type": "string"}]}}"#,
        );
        publisher.accept_registry(
            Registry::from_json(&remapped).expect("remapped registry should parse"),
            "remapped",
        );

        assert_eq!(
            name(),
            "custom_lib",
            "the next batch must name the span with the published registry"
        );
    }

    /// Ported from `OTLPReceiver.samplingRate` in the Go trace agent, except that NaN normalizes to `1.0` rather
    /// than propagating:
    /// https://github.com/DataDog/datadog-agent/blob/c6f7e0bc2d5744601a10f231751948ac7a4ee781/pkg/trace/api/otlp.go#L249-L258
    #[test]
    fn translate_spans_stamps_normalized_receiver_sampling_rate_on_every_trace() {
        let cases = [
            (50.0, 0.5),
            (12.5, 0.125),
            (100.0, 1.0),
            (150.0, 1.0),
            (0.0, 1.0),
            (-10.0, 1.0),
            (f64::NAN, 1.0),
            (f64::INFINITY, 1.0),
            (f64::NEG_INFINITY, 1.0),
        ];
        for (percentage, expected) in cases {
            let mut translator = OtlpTracesTranslator::new(
                OtlpTracesSettings {
                    probabilistic_sampler_sampling_percentage: percentage,
                    string_interner_size: std::num::NonZeroUsize::new(64 * 1024).unwrap(),
                    ..traces_settings()
                },
                MAX_RESOURCE_LEN,
                SemanticRegistryProvider::default(),
                OtlpOriginTagResolver::new(Arc::new(TestWorkloadProvider::new())),
            );
            let rs = build_resource_spans(
                vec![],
                vec![span([0xAA; 16], [1u8; 8], vec![]), span([0xBB; 16], [2u8; 8], vec![])],
            );
            let traces: Vec<Trace> = translator
                .translate_spans(rs, &Metrics::for_tests(), false)
                .filter_map(Event::try_into_trace)
                .collect();

            assert_eq!(traces.len(), 2);
            for trace in &traces {
                assert_eq!(
                    trace.ingest_info(),
                    TraceIngestInfo::Otlp {
                        receiver_sampling_rate: expected
                    },
                    "sampling percentage {percentage}"
                );
            }
        }
    }

    fn translate_hostname(settings: OtlpTracesSettings, resource_attrs: Vec<KeyValue>) -> String {
        translate_hostname_of_spans(settings, resource_attrs, vec![vec![]])
    }

    /// Translates one trace with a span per entry of `span_attrs`, and returns the hostname of its payload.
    fn translate_hostname_of_spans(
        settings: OtlpTracesSettings, resource_attrs: Vec<KeyValue>, span_attrs: Vec<Vec<KeyValue>>,
    ) -> String {
        translate_trace_of_spans(settings, resource_attrs, span_attrs)
            .payload
            .hostname
            .to_string()
    }

    /// Translates one trace with a span per entry of `span_attrs`.
    fn translate_trace_of_spans(
        settings: OtlpTracesSettings, resource_attrs: Vec<KeyValue>, span_attrs: Vec<Vec<KeyValue>>,
    ) -> Trace {
        let mut translator = OtlpTracesTranslator::new(
            settings,
            MAX_RESOURCE_LEN,
            SemanticRegistryProvider::default(),
            OtlpOriginTagResolver::new(Arc::new(TestWorkloadProvider::new())),
        )
        .with_default_hostname(MetaString::from("agent-host"));
        let spans = span_attrs
            .into_iter()
            .zip(1u8..)
            .map(|(attributes, id)| span([1u8; 16], [id; 8], attributes))
            .collect();
        let rs = build_resource_spans(resource_attrs, spans);
        let traces: Vec<Trace> = translator
            .translate_spans(rs, &Metrics::for_tests(), false)
            .filter_map(Event::try_into_trace)
            .collect();
        assert_eq!(traces.len(), 1);
        traces.into_iter().next().expect("one trace")
    }

    #[test]
    fn translate_spans_resolves_hostname_from_datadog_host_name() {
        let hostname = translate_hostname(traces_settings(), vec![string_kv("datadog.host.name", "my-host")]);
        assert_eq!(hostname, "my-host");
    }

    #[test]
    fn translate_spans_resolves_hostname_with_the_agent_cascade() {
        // `datadog.host.name` outranks every cloud and host attribute.
        let hostname = translate_hostname(
            traces_settings(),
            vec![
                string_kv("datadog.host.name", "custom"),
                string_kv("host.name", "other"),
            ],
        );
        assert_eq!(hostname, "custom");

        // Cloud provider attributes take the provider-specific form.
        let hostname = translate_hostname(
            traces_settings(),
            vec![
                string_kv("cloud.provider", "gcp"),
                string_kv("cloud.account.id", "project"),
                string_kv("host.name", "vm.internal"),
            ],
        );
        assert_eq!(hostname, "vm.internal.project");

        // Kubernetes node names come before `host.id` and `host.name`.
        let hostname = translate_hostname(
            traces_settings(),
            vec![
                string_kv("k8s.node.name", "node-1"),
                string_kv("host.id", "i-1"),
                string_kv("host.name", "other"),
            ],
        );
        assert_eq!(hostname, "node-1");

        let hostname = translate_hostname(traces_settings(), vec![string_kv("host.name", "my-host")]);
        assert_eq!(hostname, "my-host");
    }

    #[test]
    fn translate_spans_falls_back_to_the_default_hostname_without_a_source() {
        assert_eq!(translate_hostname(traces_settings(), vec![]), "agent-host");
        // Loopback names are not valid hostnames.
        let hostname = translate_hostname(traces_settings(), vec![string_kv("host.name", "localhost")]);
        assert_eq!(hostname, "agent-host");
    }

    #[test]
    fn translate_spans_v1_falls_back_to_dd_hostname_when_the_resource_has_no_source() {
        let v1 = |disable_receive_resource_spans_v2| OtlpTracesSettings {
            disable_receive_resource_spans_v2,
            ..traces_settings()
        };
        let dd_hostname = |value: &str| vec![string_kv("_dd.hostname", value)];
        let lambda = vec![
            string_kv("cloud.provider", "aws"),
            string_kv("cloud.platform", "aws_lambda"),
            string_kv("faas.id", "arn:aws:lambda:us-east-1:123456789012:function:orders"),
        ];
        let cases = [
            (
                "a hostname source beats the resource and the spans",
                v1(true),
                [
                    string_kv("host.name", "node"),
                    string_kv("_dd.hostname", "from-resource"),
                ]
                .to_vec(),
                vec![dd_hostname("from-span")],
                "node",
            ),
            (
                "a serverless source gives no hostname",
                v1(true),
                [lambda, dd_hostname("from-resource")].concat(),
                vec![dd_hostname("from-span")],
                "",
            ),
            (
                "the resource beats the spans",
                v1(true),
                dd_hostname("from-resource"),
                vec![dd_hostname("from-span")],
                "from-resource",
            ),
            (
                "an empty value on the resource still counts",
                v1(true),
                dd_hostname(""),
                vec![dd_hostname("from-span")],
                "",
            ),
            (
                "a loopback host name is no source",
                v1(true),
                [
                    string_kv("host.name", "localhost"),
                    string_kv("_dd.hostname", "from-resource"),
                ]
                .to_vec(),
                vec![vec![]],
                "from-resource",
            ),
            (
                "the first span with a tag wins",
                v1(true),
                vec![],
                vec![vec![], dd_hostname("first"), dd_hostname("second")],
                "first",
            ),
            (
                "no hostname anywhere",
                v1(true),
                vec![],
                vec![vec![], vec![]],
                "agent-host",
            ),
            (
                "the default path ignores `_dd.hostname`",
                v1(false),
                dd_hostname("from-resource"),
                vec![dd_hostname("from-span")],
                "agent-host",
            ),
        ];
        for (name, settings, resource_attrs, span_attrs, expected) in cases {
            let hostname = translate_hostname_of_spans(settings, resource_attrs, span_attrs);
            assert_eq!(hostname, expected, "{name}");
        }
    }

    #[test]
    fn translate_spans_v1_reports_the_root_span_hostname_when_the_resource_hostname_is_empty() {
        let settings = || OtlpTracesSettings {
            disable_receive_resource_spans_v2: true,
            ..traces_settings()
        };
        let dd_hostname = |value: &str| vec![string_kv("_dd.hostname", value)];
        // (name, resource attributes, root span attributes, payload hostname, reported hostname)
        let cases = [
            (
                "an empty resource value leaves the root span to report",
                dd_hostname(""),
                dd_hostname("from-span"),
                "",
                Some("from-span"),
            ),
            (
                "an empty resource value and no root span value reports none",
                dd_hostname(""),
                vec![],
                "",
                None,
            ),
            (
                "a resource value beats the root span",
                dd_hostname("from-resource"),
                dd_hostname("from-span"),
                "from-resource",
                Some("from-resource"),
            ),
        ];
        for (name, resource_attrs, span_attrs, payload_hostname, reported) in cases {
            let trace = translate_trace_of_spans(settings(), resource_attrs, vec![span_attrs]);
            assert_eq!(trace.payload.hostname.as_ref(), payload_hostname, "{name}");
            assert_eq!(
                get_tracer_hostname(&trace).map(|hostname| hostname.as_ref()),
                reported,
                "{name}"
            );
        }
    }

    #[test]
    fn translate_spans_leaves_hostname_empty_for_serverless_sources() {
        let lambda = vec![
            string_kv("cloud.provider", "aws"),
            string_kv("cloud.platform", "aws_lambda"),
            string_kv("faas.id", "arn:aws:lambda:us-east-1:123456789012:function:orders"),
            string_kv("host.name", "ip-10-0-0-1"),
        ];
        assert_eq!(translate_hostname(traces_settings(), lambda), "");

        let fargate = vec![
            string_kv("aws.ecs.launchtype", "fargate"),
            string_kv("aws.ecs.task.arn", "arn:task"),
            string_kv("host.name", "ignored"),
        ];
        assert_eq!(translate_hostname(traces_settings(), fargate), "");
    }

    #[test]
    fn translate_spans_groups_spans_by_trace_id() {
        let trace_a = [0xAAu8; 16];
        let trace_b = [0xBBu8; 16];
        let rs = build_resource_spans(
            vec![],
            vec![
                span(trace_a, [1u8; 8], vec![]),
                span(trace_a, [2u8; 8], vec![]),
                span(trace_b, [3u8; 8], vec![]),
            ],
        );

        let mut traces = translate(rs);
        assert_eq!(traces.len(), 2, "expected one trace per distinct trace ID");

        traces.sort_by_key(|t| t.spans().len());
        assert_eq!(traces[0].spans().len(), 1);

        let grouped = &traces[1];
        assert_eq!(grouped.spans().len(), 2, "spans sharing a trace ID group together");
        // Trace ID low/high bytes are captured from the 16-byte OTLP trace ID.
        assert_eq!(grouped.trace_id_low, u64::from_be_bytes([0xAA; 8]));
        assert_eq!(grouped.trace_id_high, u64::from_be_bytes([0xAA; 8]));
    }

    #[test]
    fn translate_spans_tracks_last_seen_sampling_priority() {
        let trace = [0xCCu8; 16];
        let rs = build_resource_spans(
            vec![],
            vec![
                span(trace, [1u8; 8], vec![int_kv("sampling.priority", 1)]),
                span(trace, [2u8; 8], vec![int_kv("sampling.priority", 2)]),
            ],
        );

        let traces = translate(rs);
        assert_eq!(traces.len(), 1);
        assert_eq!(
            traces[0].priority,
            Some(SamplingPriority::UserKeep),
            "the last span's sampling priority wins"
        );
    }

    #[test]
    fn translate_spans_populates_resource_metadata() {
        let rs = build_resource_spans(
            vec![
                string_kv("deployment.environment", "prod"),
                string_kv("service.version", "1.2.3"),
                string_kv("container.id", "abc123"),
                string_kv("telemetry.sdk.language", "go"),
                string_kv("telemetry.sdk.version", "1.0"),
            ],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );

        let traces = translate(rs);
        assert_eq!(traces.len(), 1);
        let payload = &traces[0].payload;
        assert_eq!(payload.env.as_ref(), "prod");
        assert_eq!(payload.app_version.as_ref(), "1.2.3");
        assert_eq!(payload.container_id.as_ref(), "abc123");
        assert_eq!(payload.language_name.as_ref(), "go");
        assert_eq!(payload.tracer_version.as_ref(), "1.0");
    }

    #[test]
    fn translate_spans_normalizes_the_sdk_language_and_version_of_the_payload_as_tag_values() {
        let long_language = "A".repeat(201);
        for (language, version, expected_language, expected_version) in [
            ("JAVA", "1.2+build.5", "java", "1.2_build.5"),
            // An invalid character becomes `_`, and one at the end goes.
            ("Go Lang!", "1.2+", "go_lang", "1.2"),
            // A value with nothing valid is empty.
            ("+++", "+++", "", ""),
            // A tag value has at most 200 characters.
            (long_language.as_str(), "1", &long_language.to_lowercase()[..200], "1"),
        ] {
            let rs = build_resource_spans(
                vec![
                    string_kv("telemetry.sdk.language", language),
                    string_kv("telemetry.sdk.version", version),
                ],
                vec![span([1u8; 16], [1u8; 8], vec![])],
            );

            let traces = translate(rs);
            assert_eq!(traces.len(), 1);
            assert_eq!(
                traces[0].payload.language_name.as_ref(),
                expected_language,
                "{language}"
            );
            assert_eq!(traces[0].payload.tracer_version.as_ref(), expected_version, "{version}");
        }
    }

    #[test]
    fn translate_spans_leaves_the_sdk_language_and_version_empty_when_the_resource_has_none() {
        let traces = translate(build_resource_spans(vec![], vec![span([1u8; 16], [1u8; 8], vec![])]));

        assert_eq!(traces[0].payload.language_name.as_ref(), "");
        assert_eq!(traces[0].payload.tracer_version.as_ref(), "");
    }

    #[test]
    fn translate_spans_keeps_the_sdk_language_and_version_as_sent_on_the_v1_receive_path() {
        let rs = build_resource_spans(
            vec![
                string_kv("telemetry.sdk.language", "JAVA"),
                string_kv("telemetry.sdk.version", "1.2+build.5"),
            ],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );

        let traces = translate_with_settings(
            OtlpTracesSettings {
                disable_receive_resource_spans_v2: true,
                ..translator_config()
            },
            rs,
        );

        assert_eq!(traces[0].payload.language_name.as_ref(), "JAVA");
        assert_eq!(traces[0].payload.tracer_version.as_ref(), "1.2+build.5");
    }

    #[test]
    fn translate_spans_takes_the_payload_environment_and_version_from_the_spans_when_the_resource_has_none() {
        let rs = build_resource_spans(
            vec![],
            vec![span(
                [1u8; 16],
                [1u8; 8],
                vec![
                    string_kv("deployment.environment", "conv-only-span-env"),
                    string_kv("service.version", "8.8.8"),
                ],
            )],
        );

        let traces = translate(rs);
        assert_eq!(traces[0].payload.env.as_ref(), "conv-only-span-env");
        assert_eq!(traces[0].payload.app_version.as_ref(), "8.8.8");
    }

    #[test]
    fn translate_spans_takes_the_payload_version_of_the_span_over_the_one_of_the_resource() {
        let rs = build_resource_spans(
            vec![
                string_kv("deployment.environment.name", "resource-env"),
                string_kv("service.version", "1.2.3"),
            ],
            vec![span(
                [1u8; 16],
                [1u8; 8],
                vec![
                    string_kv("deployment.environment", "span-env"),
                    string_kv("service.version", "9.9.9"),
                ],
            )],
        );

        let traces = translate(rs);
        // The environment of the resource wins, and the version of the span does.
        assert_eq!(traces[0].payload.env.as_ref(), "resource-env");
        assert_eq!(traces[0].payload.app_version.as_ref(), "9.9.9");
    }

    #[test]
    fn translate_spans_takes_the_payload_version_of_the_resource_for_a_span_without_one() {
        let rs = build_resource_spans(
            vec![string_kv("service.version", "1.2.3")],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );

        assert_eq!(translate(rs)[0].payload.app_version.as_ref(), "1.2.3");
    }

    #[test]
    fn translate_spans_looks_for_the_payload_environment_and_version_in_the_root_span_first() {
        let trace_id = [1u8; 16];
        let root_id = [2u8; 8];
        let with = |env: &str, version: &str| {
            vec![
                string_kv("deployment.environment", env),
                string_kv("service.version", version),
            ]
        };

        // The child comes first, and the root wins.
        let rs = build_resource_spans(
            vec![],
            vec![
                span_with_parent(trace_id, [1u8; 8], root_id, with("child-env", "child-v")),
                span(trace_id, root_id, with("root-env", "root-v")),
            ],
        );
        let traces = translate(rs);
        assert_eq!(traces[0].payload.env.as_ref(), "root-env");
        assert_eq!(traces[0].payload.app_version.as_ref(), "root-v");

        // A root span with no environment leaves it to the first other span that has one.
        let rs = build_resource_spans(
            vec![],
            vec![
                span_with_parent(trace_id, [1u8; 8], root_id, vec![]),
                span_with_parent(trace_id, [3u8; 8], root_id, with("second-env", "second-v")),
                span(trace_id, root_id, vec![]),
            ],
        );
        let traces = translate(rs);
        assert_eq!(traces[0].payload.env.as_ref(), "second-env");
        assert_eq!(traces[0].payload.app_version.as_ref(), "second-v");
    }

    #[test]
    fn translate_spans_leaves_the_payload_environment_and_version_empty_when_nothing_has_them() {
        let traces = translate(build_resource_spans(vec![], vec![span([1u8; 16], [1u8; 8], vec![])]));

        assert_eq!(traces[0].payload.env.as_ref(), "");
        assert_eq!(traces[0].payload.app_version.as_ref(), "");
    }

    #[test]
    fn translate_spans_gives_each_trace_the_environment_and_version_of_its_own_spans() {
        let rs = build_resource_spans(
            vec![],
            vec![
                span(
                    [1u8; 16],
                    [1u8; 8],
                    vec![
                        string_kv("deployment.environment", "env-a"),
                        string_kv("service.version", "1"),
                    ],
                ),
                span(
                    [2u8; 16],
                    [2u8; 8],
                    vec![
                        string_kv("deployment.environment", "env-b"),
                        string_kv("service.version", "2"),
                    ],
                ),
            ],
        );

        let traces = translate(rs);
        assert_eq!(traces.len(), 2);
        assert_eq!(
            (traces[0].payload.env.as_ref(), traces[0].payload.app_version.as_ref()),
            ("env-a", "1")
        );
        assert_eq!(
            (traces[1].payload.env.as_ref(), traces[1].payload.app_version.as_ref()),
            ("env-b", "2")
        );
    }

    fn array_kv(key: &str, values: Vec<Value>) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(Value::ArrayValue(ArrayValue {
                    values: values
                        .into_iter()
                        .map(|value| AnyValue { value: Some(value) })
                        .collect(),
                })),
            }),
        }
    }

    fn string_array_kv(key: &str, values: &[&str]) -> KeyValue {
        array_kv(
            key,
            values
                .iter()
                .map(|value| Value::StringValue((*value).to_string()))
                .collect(),
        )
    }

    /// Returns the container tags of the only trace translated from a resource with `attributes`, sorted.
    fn container_tags(attributes: Vec<KeyValue>) -> Vec<String> {
        container_tags_with_settings(translator_config(), attributes)
    }

    /// Returns the container tags of the only trace that `settings` translate from a resource with `attributes`,
    /// sorted.
    fn container_tags_with_settings(settings: OtlpTracesSettings, attributes: Vec<KeyValue>) -> Vec<String> {
        let rs = build_resource_spans(attributes, vec![span([1u8; 16], [1u8; 8], vec![])]);
        let traces = translate_with_settings(settings, rs);
        assert_eq!(traces.len(), 1);
        resolved_container_tags(&traces[0])
    }

    fn resolved_container_tags(trace: &Trace) -> Vec<String> {
        let mut tags: Vec<String> = trace
            .payload
            .resolved_container_tags()
            .iter()
            .map(|tag| tag.as_ref().to_string())
            .collect();
        tags.sort();
        tags
    }

    // A later duplicate in the trace attribute map is not a workload tag that replaces the first value (#3893).
    #[test]
    fn translate_spans_resolves_repeated_container_attributes() {
        const POD: &str = "k8s.pod.name";
        const TEAM: &str = "datadog.container.tag.team";
        const CLUSTER: &str = "aws.ecs.cluster.arn";
        const ARN: &str = "arn:aws:ecs:us-east-1:123456789012:cluster/prod";
        const IMAGES: &str = "container.image.tags";
        let cluster_arn = format!("cluster_arn:{ARN}");
        let cases = [
            (
                "semantic key",
                vec![string_kv(POD, "first"), string_kv(POD, "second")],
                [vec!["pod_name:first"], vec!["pod_name:second"]],
            ),
            (
                "invalid semantic values",
                vec![
                    string_kv(POD, ""),
                    int_kv(POD, 7),
                    string_array_kv(POD, &["arr"]),
                    string_kv(POD, "valid"),
                    string_kv(POD, ""),
                ],
                [vec!["pod_name:valid"], vec!["pod_name:valid"]],
            ),
            (
                "custom key",
                vec![string_kv(TEAM, "a"), string_kv(TEAM, "b")],
                [vec!["team:a"], vec!["team:a"]],
            ),
            (
                "empty custom value",
                vec![string_kv(TEAM, ""), string_kv(TEAM, "b")],
                [vec!["team:b"], vec!["team:b"]],
            ),
            (
                "pre-mapped key",
                vec![string_kv("pod_name", "a"), string_kv("pod_name", "b")],
                [vec!["pod_name:a"], vec!["pod_name:a"]],
            ),
            (
                "bare cluster name first",
                vec![string_kv(CLUSTER, "bare"), string_kv(CLUSTER, ARN)],
                [
                    vec!["ecs_cluster_name:bare"],
                    vec![&cluster_arn, "ecs_cluster_name:prod"],
                ],
            ),
            (
                "cluster ARN first",
                vec![string_kv(CLUSTER, ARN), string_kv(CLUSTER, "bare")],
                [
                    vec![&cluster_arn, "ecs_cluster_name:prod"],
                    vec![&cluster_arn, "ecs_cluster_name:bare"],
                ],
            ),
            (
                "image tag arrays",
                vec![
                    string_array_kv(IMAGES, &["", "not-used"]),
                    string_array_kv(IMAGES, &["v1", "x"]),
                    string_array_kv(IMAGES, &["v2"]),
                ],
                [vec!["image_tag:v1"], vec!["image_tag:v2"]],
            ),
            (
                "array at a key that needs a string",
                vec![string_array_kv(POD, &["a"]), string_kv("container.name", "web")],
                [vec!["container_name:web"], vec!["container_name:web"]],
            ),
        ];

        for (case, attributes, [v2, v1]) in cases {
            assert_eq!(container_tags(attributes.clone()), v2, "V2: {case}");
            assert_eq!(
                container_tags_with_settings(v1_settings(), attributes),
                v1,
                "V1: {case}"
            );
        }
    }

    fn translate_enriched_trace(
        settings: OtlpTracesSettings, provider: TestWorkloadProvider, attributes: Vec<KeyValue>,
    ) -> Trace {
        let resource_spans = build_resource_spans(attributes, vec![span([1u8; 16], [1u8; 8], vec![])]);
        let mut traces = translate_with_provider(
            OtlpTracesSettings {
                infra_attributes_enabled: true,
                container_tag_promotion: ContainerTagPromotion::Off,
                ..settings
            },
            provider,
            resource_spans,
        );
        assert_eq!(traces.len(), 1);
        traces.remove(0)
    }

    #[test]
    fn translate_spans_puts_an_enriched_value_in_the_place_of_the_first_repeated_attribute() {
        const POD: &str = "k8s.pod.name";
        const TEAM: &str = "datadog.container.tag.team";
        const IMAGE: &str = "container.image.tag";
        const IMAGES: &str = "container.image.tags";
        let cases = [
            (
                "k8s.pod.name:E",
                vec![string_kv(POD, "first"), string_kv(POD, "second")],
                ["pod_name:E", "pod_name:second"],
            ),
            (
                "k8s.pod.name:E",
                vec![string_kv(POD, ""), string_kv(POD, "second")],
                ["pod_name:E", "pod_name:second"],
            ),
            (
                "k8s.pod.name:second",
                vec![string_kv(POD, "first"), string_kv(POD, "second")],
                ["pod_name:second", "pod_name:second"],
            ),
            (
                "pod_name:E",
                vec![string_kv("pod_name", "a"), string_kv("pod_name", "b")],
                ["pod_name:E", "pod_name:E"],
            ),
            (
                "datadog.container.tag.team:E",
                vec![string_kv(TEAM, "a"), string_kv(TEAM, "b")],
                ["team:E", "team:E"],
            ),
            (
                "container.image.tag:E",
                vec![
                    string_kv(IMAGE, ""),
                    string_array_kv(IMAGES, &["v1"]),
                    string_kv(IMAGE, "s"),
                ],
                ["image_tag:E", "image_tag:s"],
            ),
            (
                "container.image.tag:E",
                vec![string_array_kv(IMAGES, &["v1"])],
                ["image_tag:v1", "image_tag:E"],
            ),
            ("cloud.region:E", vec![], ["region:E", "region:E"]),
        ];

        for (tag, mut attributes, [v2, v1]) in cases {
            attributes.push(string_kv("container.id", "abc123"));
            for (settings, expected) in [(translator_config(), v2), (v1_settings(), v1)] {
                let receive_v1 = settings.disable_receive_resource_spans_v2;
                let provider = TestWorkloadProvider::with_entity(EntityId::Container("abc123".into()), &[tag]);
                let trace = translate_enriched_trace(settings, provider, attributes.clone());
                assert_eq!(
                    resolved_container_tags(&trace),
                    ["container_id:abc123", expected],
                    "tag={tag}, receive_v1={receive_v1}, attributes={attributes:?}"
                );
            }
        }
    }

    #[test]
    fn translate_spans_keeps_the_first_of_a_repeated_attribute_in_trace_attributes() {
        let resource = build_resource_spans(
            vec![string_kv("x", ""), string_kv("x", "y")],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );
        let traces = translate(resource);
        assert_eq!(traces.len(), 1);
        assert_eq!(attr(&traces[0], "x").as_deref(), Some(""));

        let provider = TestWorkloadProvider::with_entity(EntityId::Container("abc123".into()), &["k8s.pod.name:E"]);
        let trace = translate_enriched_trace(
            translator_config(),
            provider,
            vec![
                string_kv("container.id", "abc123"),
                string_kv("k8s.pod.name", "first"),
                string_kv("k8s.pod.name", "second"),
            ],
        );
        assert_eq!(attr(&trace, "k8s.pod.name").as_deref(), Some("E"));
    }

    #[test]
    fn translate_spans_enriches_from_the_first_of_two_container_ids() {
        let mut provider = TestWorkloadProvider::new();
        provider
            .add_entity(EntityId::Container("container-a".into()), &["cloud.region:region-a"])
            .add_entity(EntityId::Container("container-b".into()), &["cloud.region:region-b"]);
        let trace = translate_enriched_trace(
            translator_config(),
            provider,
            vec![
                string_kv("container.id", "container-a"),
                string_kv("container.id", "container-b"),
            ],
        );

        assert_eq!(trace.payload.container_id.as_ref(), "container-a");
        assert_eq!(
            resolved_container_tags(&trace),
            ["container_id:container-a", "region:region-a"]
        );
    }

    #[test]
    fn translate_spans_maps_aws_eks_cluster_arn_to_the_eks_cluster_arn_container_tag() {
        const ARN: &str = "arn:aws:eks:us-east-1:123456789012:cluster/prod";
        let expected = format!("eks_cluster_arn:{ARN}");

        // The semantic convention is a container tag and stays in span meta.
        let rs = build_resource_spans(
            vec![string_kv("aws.eks.cluster.arn", ARN)],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );
        let traces = translate(rs);
        assert_eq!(traces.len(), 1);
        assert_eq!(span_attr(&traces[0], "aws.eks.cluster.arn").as_deref(), Some(ARN));
        assert_eq!(traces[0].payload.resolved_container_tags().len(), 1);
        assert_eq!(
            container_tags(vec![string_kv("aws.eks.cluster.arn", ARN)]),
            vec![expected.clone()]
        );

        // A pre-mapped attribute is a container tag and doesn't reach span meta.
        let rs = build_resource_spans(
            vec![string_kv("eks_cluster_arn", ARN)],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );
        let traces = translate(rs);
        assert_eq!(traces.len(), 1);
        assert_eq!(span_attr(&traces[0], "eks_cluster_arn"), None);
        assert_eq!(
            container_tags(vec![string_kv("eks_cluster_arn", ARN)]),
            vec![expected.clone()]
        );

        // The semantic convention wins over the custom and pre-mapped sources.
        let tags = container_tags(vec![
            string_kv("eks_cluster_arn", "pre-mapped"),
            string_kv("datadog.container.tag.eks_cluster_arn", "custom"),
            string_kv("aws.eks.cluster.arn", ARN),
        ]);
        assert_eq!(tags, vec![expected]);
    }

    #[test]
    fn translate_spans_maps_container_image_tags_to_the_image_tag_container_tag() {
        let tags = container_tags(vec![
            string_array_kv("container.image.tags", &["v1", "latest"]),
            string_kv("container.name", "web"),
        ]);
        assert_eq!(tags, vec!["container_name:web", "image_tag:v1"]);
    }

    #[test]
    fn translate_spans_resolves_the_image_tag_like_the_reference() {
        let image_tags = |values: &[&str]| string_array_kv("container.image.tags", values);
        let custom = || string_kv("datadog.container.tag.image_tag", "custom");
        let pre_mapped = || string_kv("image_tag", "pre-mapped");
        let old = || string_kv("container.image.tag", "old");

        // (resource attributes in order, expected `image_tag` value)
        let cases: Vec<(&str, Vec<KeyValue>, Option<&str>)> = vec![
            (
                "first of several elements",
                vec![image_tags(&["v1", "latest"])],
                Some("v1"),
            ),
            (
                "scalar string",
                vec![string_kv("container.image.tags", "v1")],
                Some("v1"),
            ),
            ("empty array", vec![image_tags(&[])], None),
            ("empty scalar", vec![string_kv("container.image.tags", "")], None),
            (
                "empty first element is not skipped",
                vec![image_tags(&["", "latest"])],
                None,
            ),
            (
                "non-string first element is not skipped",
                vec![array_kv(
                    "container.image.tags",
                    vec![Value::IntValue(1), Value::StringValue("latest".to_string())],
                )],
                None,
            ),
            (
                "older tag first wins over later tags",
                vec![old(), image_tags(&["new"])],
                Some("old"),
            ),
            (
                "tags first wins over later older tag",
                vec![image_tags(&["new"]), old()],
                Some("new"),
            ),
            (
                "tags beat custom, custom first",
                vec![custom(), image_tags(&["v1"])],
                Some("v1"),
            ),
            (
                "tags beat custom, tags first",
                vec![image_tags(&["v1"]), custom()],
                Some("v1"),
            ),
            (
                "tags beat pre-mapped, pre-mapped first",
                vec![pre_mapped(), image_tags(&["v1"])],
                Some("v1"),
            ),
            (
                "tags beat pre-mapped, tags first",
                vec![image_tags(&["v1"]), pre_mapped()],
                Some("v1"),
            ),
            ("custom beats pre-mapped", vec![pre_mapped(), custom()], Some("custom")),
            (
                "invalid tags leave the pre-mapped tag",
                vec![image_tags(&[""]), pre_mapped()],
                Some("pre-mapped"),
            ),
            (
                "invalid tags leave the custom tag",
                vec![image_tags(&[]), custom()],
                Some("custom"),
            ),
            (
                "invalid tags leave a later older tag",
                vec![image_tags(&[""]), old()],
                Some("old"),
            ),
        ];

        for (name, attributes, expected) in cases {
            let image_tag = container_tags(attributes)
                .into_iter()
                .find_map(|tag| tag.strip_prefix("image_tag:").map(str::to_string));
            assert_eq!(image_tag.as_deref(), expected, "{name}");
        }
    }

    #[test]
    fn translate_spans_keeps_container_image_tags_on_spans_and_in_trace_attributes() {
        let rs = build_resource_spans(
            vec![string_array_kv("container.image.tags", &["v1", "latest"])],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );

        let traces = translate(rs);
        assert_eq!(traces.len(), 1);

        // Selecting the first element for the container tag doesn't rewrite the attribute itself.
        let span_value = span_attr(&traces[0], "container.image.tags").expect("the span keeps the attribute");
        assert!(
            span_value.contains("v1") && span_value.contains("latest"),
            "got {span_value}"
        );
        let trace_value = attr(&traces[0], "container.image.tags").expect("the trace keeps the attribute");
        assert!(
            trace_value.contains("v1") && trace_value.contains("latest"),
            "got {trace_value}"
        );
    }

    #[test]
    fn translate_spans_keeps_the_enriched_value_of_an_overwritten_convention_tag() {
        // A workload tag can take the name of a semantic-convention key, replacing the sender's value in the typed
        // attributes. The resolved container tags must keep the enriched value, so they can't disagree with
        // `Trace::attributes`.
        let provider = TestWorkloadProvider::with_entity(
            EntityId::Container(MetaString::from("abc123")),
            &["cloud.region:enriched"],
        );
        let rs = build_resource_spans(
            vec![
                string_kv("container.id", "abc123"),
                string_kv("cloud.region", "sender-r"),
            ],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );

        let traces = translate_with_enrichment(provider, ContainerTagPromotion::Off, true, rs);
        assert_eq!(traces.len(), 1);

        assert_eq!(attr(&traces[0], "cloud.region").as_deref(), Some("enriched"));
        let tags: Vec<&str> = traces[0]
            .payload
            .resolved_container_tags()
            .iter()
            .map(AsRef::as_ref)
            .collect();
        assert!(tags.contains(&"region:enriched"), "got {tags:?}");
        assert!(
            !tags.iter().any(|tag| tag.starts_with("region:sender-r")),
            "got {tags:?}"
        );
    }

    #[test]
    fn translate_spans_enriches_from_the_container_id_and_ignores_the_datadog_alias() {
        let provider = || {
            let mut provider = TestWorkloadProvider::new();
            provider
                .add_entity(EntityId::Container("container-a".into()), &["cloud.region:region-a"])
                .add_entity(EntityId::Container("container-b".into()), &["cloud.region:region-b"]);
            provider
        };

        // The payload and the enrichment both identify `container-a`.
        let rs = build_resource_spans(
            vec![
                string_kv("container.id", "container-a"),
                string_kv("datadog.container_id", "container-b"),
            ],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );
        let traces = translate_with_enrichment(provider(), ContainerTagPromotion::Off, true, rs);
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].payload.container_id.as_ref(), "container-a");
        assert_eq!(attr(&traces[0], "cloud.region").as_deref(), Some("region-a"));

        // The alias alone identifies no container.
        let rs = build_resource_spans(
            vec![string_kv("datadog.container_id", "container-b")],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );
        let traces = translate_with_enrichment(provider(), ContainerTagPromotion::Off, true, rs);
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].payload.container_id.as_ref(), "");
        assert_eq!(attr(&traces[0], "cloud.region"), None);
    }

    #[test]
    fn translate_spans_keeps_an_enriched_image_tag_at_its_attribute_position() {
        // Enrichment replaces the value of `container.image.tag`, not its place among the sender's attributes, so
        // the first valid image tag still wins in attribute order.
        let enrich_image_tag = || {
            TestWorkloadProvider::with_entity(
                EntityId::Container(MetaString::from("abc123")),
                &["container.image.tag:enriched"],
            )
        };
        let image_tag_of = |attributes: Vec<KeyValue>| {
            let rs = build_resource_spans(attributes, vec![span([1u8; 16], [1u8; 8], vec![])]);
            let traces = translate_with_enrichment(enrich_image_tag(), ContainerTagPromotion::Off, true, rs);
            assert_eq!(traces.len(), 1);
            traces[0]
                .payload
                .resolved_container_tags()
                .iter()
                .find_map(|tag| tag.as_ref().strip_prefix("image_tag:").map(str::to_string))
        };
        let container = || string_kv("container.id", "abc123");

        // The enriched tag took the place of the sender's, which came before the array.
        assert_eq!(
            image_tag_of(vec![
                container(),
                string_kv("container.image.tag", "sender"),
                string_array_kv("container.image.tags", &["later"]),
            ])
            .as_deref(),
            Some("enriched")
        );
        // The array came first, so it still wins.
        assert_eq!(
            image_tag_of(vec![
                container(),
                string_array_kv("container.image.tags", &["first"]),
                string_kv("container.image.tag", "sender"),
            ])
            .as_deref(),
            Some("first")
        );
    }

    #[test]
    fn translate_spans_keeps_an_enriched_replacement_of_the_image_tags_array() {
        // With promotion Off or Duplicate, a workload tag named `container.image.tags` replaces the sender's
        // array in the typed attributes and on spans. The replacement is a scalar string, so it must win over the
        // sender's first element and agree with `Trace::attributes`.
        let provider = TestWorkloadProvider::with_entity(
            EntityId::Container(MetaString::from("abc123")),
            &["container.image.tags:enriched"],
        );
        let rs = build_resource_spans(
            vec![
                string_kv("container.id", "abc123"),
                string_array_kv("container.image.tags", &["sender", "latest"]),
            ],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );

        let traces = translate_with_enrichment(provider, ContainerTagPromotion::Off, true, rs);
        assert_eq!(traces.len(), 1);
        // The typed attributes hold the replacement, not the stringified array.
        assert_eq!(attr(&traces[0], "container.image.tags").as_deref(), Some("enriched"));
        let tags: Vec<&str> = traces[0]
            .payload
            .resolved_container_tags()
            .iter()
            .map(AsRef::as_ref)
            .collect();
        assert!(tags.contains(&"image_tag:enriched"), "got {tags:?}");
        assert!(
            !tags.iter().any(|tag| tag.starts_with("image_tag:sender")),
            "got {tags:?}"
        );
    }

    #[test]
    fn translate_spans_resolves_client_computed_stats_from_the_attribute_then_the_header() {
        let stats_computed = |value: &str| string_kv("_dd.stats_computed", value);
        // The attribute decides when present, even if it's false or empty. The header decides when it's absent.
        let cases = [
            (vec![], false, false),
            (vec![], true, true),
            (vec![stats_computed("true")], false, true),
            (vec![stats_computed("true")], true, true),
            (vec![stats_computed("False")], false, false),
            (vec![stats_computed("False")], true, false),
            (vec![stats_computed("")], true, false),
            (vec![int_kv("_dd.stats_computed", 1)], false, true),
        ];

        for (attributes, header, expected) in cases {
            let resource_spans = build_resource_spans(attributes.clone(), vec![span([1u8; 16], [1u8; 8], vec![])]);
            let traces = translate_with_header(resource_spans, header);
            let receiver = traces[0].payload.receiver();
            assert_eq!(
                receiver.client_computed_stats, expected,
                "attributes: {attributes:?}, header: {header}"
            );
            assert!(
                receiver.client_computed_top_level,
                "top-level follows the span-kind setting"
            );
        }
    }

    /// Returns a provider holding one convention tag and one custom tag for the given container.
    fn provider_for_container() -> TestWorkloadProvider {
        TestWorkloadProvider::with_entity(
            EntityId::Container(MetaString::from("abc123")),
            &["kube_namespace:payments", "team:checkout"],
        )
    }

    /// Returns the string value of the first span's attribute, or `None` when the key is absent or non-string.
    fn span_attr(trace: &Trace, key: &str) -> Option<String> {
        trace.spans()[0]
            .attributes
            .get(key)
            .and_then(|value| value.as_string())
            .map(|value| value.as_ref().to_string())
    }

    fn container_detection_settings() -> [(&'static str, OtlpTracesSettings); 3] {
        [
            ("v2", translator_config()),
            (
                "v2 with legacy container tags",
                OtlpTracesSettings {
                    disable_otlp_container_tags_v2: true,
                    ..translator_config()
                },
            ),
            ("v1", v1_settings()),
        ]
    }

    const ORIGIN_POD_UID: &str = "01234567-89ab-cdef-0123-456789abcdef";

    fn origin_resources() -> [Vec<KeyValue>; 3] {
        [
            vec![int_kv(PROCESS_PID, 12345)],
            vec![int_kv(KEY_DATADOG_CONTAINER_CGROUP_INODE, 12345)],
            vec![
                string_kv(K8S_POD_UID, ORIGIN_POD_UID),
                string_kv(K8S_CONTAINER_NAME, "mycontainer"),
                KeyValue {
                    key: "datadog.container.is_init".to_owned(),
                    value: Some(AnyValue {
                        value: Some(Value::BoolValue(true)),
                    }),
                },
            ],
        ]
    }

    fn origin_provider() -> TestWorkloadProvider {
        let mut provider = TestWorkloadProvider::new();
        provider
            .add_process_container(12345, "test")
            .add_inode_container(12345, "test")
            .add_external_data_container(ORIGIN_POD_UID, "mycontainer", "test");
        provider
    }

    #[track_caller]
    fn assert_container_id(trace: &Trace, expected: &str, context: &str) {
        assert_eq!(trace.payload.container_id, expected, "{context}");
        assert_eq!(attr(trace, CONTAINER_ID).as_deref(), Some(expected), "{context}");
        assert_eq!(span_attr(trace, CONTAINER_ID).as_deref(), Some(expected), "{context}");
        if !expected.is_empty() {
            assert!(
                trace
                    .payload
                    .resolved_container_tags()
                    .iter()
                    .any(|tag| tag.strip_prefix("container_id:") == Some(expected)),
                "{context}"
            );
        }
    }

    #[test]
    fn translate_spans_injects_the_detected_container_id() {
        // These origin cases match the Agent's infraattributesprocessor/traces_test.go, lines 103–163, at
        // https://github.com/DataDog/datadog-agent/tree/8c16757707054a5c6611510798a0588aba1b6723
        for (mode, settings) in container_detection_settings() {
            for attributes in origin_resources() {
                let mut provider = origin_provider();
                provider
                    .add_entity(EntityId::Container("test".into()), &["container:id"])
                    .add_entity(EntityId::Global, &["global:tag"]);
                let trace = translate_trace_with_resource(settings.clone(), provider, attributes);
                assert_container_id(&trace, "test", mode);
                assert_eq!(attr(&trace, "container").as_deref(), Some("id"), "{mode}");
                assert_eq!(attr(&trace, "global").as_deref(), Some("tag"), "{mode}");
            }
        }
    }

    #[test]
    fn translate_spans_injects_the_id_of_a_container_without_tags() {
        for (mode, settings) in container_detection_settings() {
            for attributes in origin_resources() {
                let trace = translate_trace_with_resource(settings.clone(), origin_provider(), attributes);
                assert_container_id(&trace, "test", mode);
            }
        }
    }

    #[test]
    fn translate_spans_uses_the_first_container_that_resolves() {
        for (mode, settings) in container_detection_settings() {
            let mut provider = origin_provider();
            provider
                .add_inode_container(12345, "other")
                .add_entity(EntityId::Container("other".into()), &["kube_namespace:other"]);
            let trace = translate_trace_with_resource(
                settings,
                provider,
                vec![
                    int_kv(PROCESS_PID, 12345),
                    int_kv(KEY_DATADOG_CONTAINER_CGROUP_INODE, 12345),
                ],
            );
            assert_container_id(&trace, "test", mode);
            assert_eq!(attr(&trace, "kube_namespace"), None, "{mode}");
            assert_eq!(
                trace.payload.resolved_container_tags(),
                &[MetaString::from("container_id:test")],
                "{mode}"
            );
        }
    }

    #[test]
    fn translate_spans_keeps_a_container_id_that_the_resource_has() {
        for (mode, settings) in container_detection_settings() {
            for id in ["", "sender"] {
                let mut provider = origin_provider();
                provider
                    .add_entity(EntityId::Container("test".into()), &["kube_namespace:detected"])
                    .add_entity(EntityId::ContainerPid(12345), &["kube_namespace:detected"]);
                let trace = translate_trace_with_resource(
                    settings.clone(),
                    provider,
                    vec![string_kv(CONTAINER_ID, id), int_kv(PROCESS_PID, 12345)],
                );
                assert_container_id(&trace, id, mode);
                assert_eq!(attr(&trace, "kube_namespace"), None, "{mode}: {id:?}");
            }
        }
    }

    #[test]
    fn translate_spans_detects_no_container_with_infra_attributes_disabled() {
        for (mode, mut settings) in container_detection_settings() {
            settings.infra_attributes_enabled = false;
            let pod_fallback = if settings.disable_receive_resource_spans_v2 {
                "POD-UID"
            } else if settings.disable_otlp_container_tags_v2 {
                "pod-uid"
            } else {
                ""
            };
            for (attributes, expected) in [
                (vec![int_kv(PROCESS_PID, 12345)], ""),
                (
                    vec![string_kv(K8S_POD_UID, "POD-UID"), string_kv(K8S_CONTAINER_NAME, "app")],
                    pod_fallback,
                ),
            ] {
                let mut provider = origin_provider();
                provider.add_external_data_container("POD-UID", "app", "test");
                let trace = translate_trace_with_resource(settings.clone(), provider, attributes);
                assert_eq!(trace.payload.container_id, expected, "{mode}");
                assert!(!trace.attributes.contains_key(CONTAINER_ID), "{mode}");
                assert!(!trace.spans()[0].attributes.contains_key(CONTAINER_ID), "{mode}");
            }
        }
    }

    #[test]
    fn translate_spans_prefers_the_detected_container_to_the_pod_uid() {
        for (mode, settings) in container_detection_settings() {
            let legacy = settings.disable_otlp_container_tags_v2;
            if !legacy && !settings.disable_receive_resource_spans_v2 {
                continue;
            }
            let mut provider = origin_provider();
            provider.add_entity_cardinalities(EntityId::Container("test".into()), &[], &[], &["pod_name:app-1"]);
            let trace = translate_trace_with_resource(
                settings,
                provider,
                vec![
                    string_kv(K8S_POD_UID, ORIGIN_POD_UID),
                    string_kv(K8S_CONTAINER_NAME, "mycontainer"),
                ],
            );
            assert_container_id(&trace, "test", mode);
            assert_eq!(
                trace
                    .payload
                    .resolved_container_tags()
                    .iter()
                    .any(|tag| tag == "pod_name:app-1"),
                legacy,
                "{mode}"
            );
        }
    }

    #[test]
    fn translate_spans_enriches_resource_attributes_with_workload_tags() {
        let rs = build_resource_spans(
            vec![string_kv("container.id", "abc123")],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );

        let traces = translate_with_enrichment(provider_for_container(), ContainerTagPromotion::Off, true, rs);
        assert_eq!(traces.len(), 1);
        assert_eq!(attr(&traces[0], "kube_namespace").as_deref(), Some("payments"));
        assert_eq!(attr(&traces[0], "team").as_deref(), Some("checkout"));

        // The custom tag stays a plain resource attribute, so span conversion maps it onto the span. The recognized
        // convention key is consumed as a container tag and must not be duplicated onto spans.
        assert_eq!(span_attr(&traces[0], "team").as_deref(), Some("checkout"));
        assert_eq!(span_attr(&traces[0], "kube_namespace"), None);

        // The enriched convention tag is a container tag, and the plain custom tag is not.
        let tags: Vec<&str> = traces[0]
            .payload
            .resolved_container_tags()
            .iter()
            .map(AsRef::as_ref)
            .collect();
        assert!(tags.contains(&"kube_namespace:payments"), "got {tags:?}");
        assert!(!tags.iter().any(|tag| tag.starts_with("team:")), "got {tags:?}");
    }

    /// Resource attributes holding the same container identity under Datadog and OTel convention keys.
    fn container_convention_resource_attributes() -> Vec<KeyValue> {
        vec![
            string_kv("kube_namespace", "payments"),
            string_kv("pod_name", "web-1"),
            string_kv("container_id", "abc123"),
            string_kv("container.id", "abc123"),
            string_kv("k8s.namespace.name", "payments"),
        ]
    }

    fn translate_with_settings(settings: OtlpTracesSettings, resource_spans: ResourceSpans) -> Vec<Trace> {
        translate_with_provider(settings, TestWorkloadProvider::new(), resource_spans)
    }

    #[test]
    fn translate_spans_consumes_datadog_convention_container_keys_before_span_conversion() {
        let mut resource_attributes = container_convention_resource_attributes();
        // Generic-looking names are Datadog-convention keys too, so a string value is consumed like any other.
        resource_attributes.push(string_kv("region", "us-east-1"));
        resource_attributes.push(string_kv("zone", "us-east-1a"));
        // Only non-empty string values are consumed as container tags.
        resource_attributes.push(int_kv("cloud_provider", 7));
        resource_attributes.push(string_kv("kube_node", ""));
        let rs = build_resource_spans(resource_attributes, vec![span([1u8; 16], [1u8; 8], vec![])]);

        let traces = translate(rs);
        assert_eq!(traces.len(), 1);

        // Datadog convention keys stay out of span meta, while OTel convention keys still reach it.
        assert_eq!(span_attr(&traces[0], "kube_namespace"), None);
        assert_eq!(span_attr(&traces[0], "pod_name"), None);
        assert_eq!(span_attr(&traces[0], "container_id"), None);
        assert_eq!(span_attr(&traces[0], "container.id").as_deref(), Some("abc123"));
        assert_eq!(span_attr(&traces[0], "k8s.namespace.name").as_deref(), Some("payments"));
        assert_eq!(span_attr(&traces[0], "region"), None);
        assert_eq!(span_attr(&traces[0], "zone"), None);
        assert_eq!(span_attr(&traces[0], "cloud_provider").as_deref(), Some("7"));
        assert_eq!(span_attr(&traces[0], "kube_node").as_deref(), Some(""));

        // The trace's own attributes keep them, so the encoder still emits them as container tags.
        assert_eq!(attr(&traces[0], "kube_namespace").as_deref(), Some("payments"));
        assert_eq!(attr(&traces[0], "pod_name").as_deref(), Some("web-1"));
        assert_eq!(attr(&traces[0], "container_id").as_deref(), Some("abc123"));
        let mut tags = TagSet::default();
        extract_container_tags_from_attributes_map(&traces[0].attributes, &mut tags);
        let tags: Vec<_> = tags.into_iter().map(|tag| tag.as_str().to_string()).collect();
        assert!(tags.contains(&"kube_namespace:payments".to_string()), "got {tags:?}");
        assert!(tags.contains(&"pod_name:web-1".to_string()), "got {tags:?}");
    }

    #[test]
    fn translate_spans_splits_ecs_cluster_arn_into_container_tags() {
        const ARN: &str = "arn:aws:ecs:us-east-1:123456789012:cluster/prod";
        let cluster = |value: &str| string_kv("aws.ecs.cluster.arn", value);
        let custom_arn = || string_kv("datadog.container.tag.cluster_arn", "custom");
        let split = vec![format!("cluster_arn:{ARN}"), "ecs_cluster_name:prod".to_string()];
        // `disable_otlp_container_tags_v2` resolves container tags with the metrics rule, as the Agent does.
        let legacy_container_tags = |attributes: Vec<KeyValue>| {
            let settings = OtlpTracesSettings {
                disable_otlp_container_tags_v2: true,
                ..translator_config()
            };
            container_tags_with_settings(settings, attributes)
        };

        assert_eq!(container_tags(vec![cluster(ARN)]), split);
        assert_eq!(legacy_container_tags(vec![cluster(ARN)]), split);
        assert_eq!(legacy_container_tags(vec![custom_arn(), cluster(ARN)]), split);
        assert_eq!(legacy_container_tags(vec![cluster(ARN), custom_arn()]), split);
        // The legacy path keeps the last semantic-convention name and the last ARN, where the default path keeps
        // the first.
        assert_eq!(legacy_container_tags(vec![cluster("prod-bare"), cluster(ARN)]), split);
        assert_eq!(
            legacy_container_tags(vec![cluster(ARN), cluster("other")]),
            vec![format!("cluster_arn:{ARN}"), "ecs_cluster_name:other".to_string()]
        );
        assert_eq!(container_tags(vec![custom_arn(), cluster(ARN)]), split);
        assert_eq!(container_tags(vec![cluster(ARN), custom_arn()]), split);
        assert_eq!(container_tags(vec![cluster("prod")]), vec!["ecs_cluster_name:prod"]);
        // A pre-mapped `ecs_cluster_name` keeps its value.
        assert_eq!(
            container_tags(vec![string_kv("ecs_cluster_name", ARN)]),
            vec![format!("ecs_cluster_name:{ARN}")]
        );

        // `cluster_arn` exists only as a container tag, while the semantic-convention attribute stays on spans.
        let rs = build_resource_spans(vec![cluster(ARN)], vec![span([1u8; 16], [1u8; 8], vec![])]);
        let traces = translate(rs);
        assert_eq!(traces.len(), 1);
        assert_eq!(span_attr(&traces[0], "aws.ecs.cluster.arn").as_deref(), Some(ARN));
        assert_eq!(span_attr(&traces[0], "cluster_arn"), None);
        let mut tags = TagSet::default();
        extract_container_tags_from_attributes_map(&traces[0].attributes, &mut tags);
        let mut tags: Vec<_> = tags.into_iter().map(|tag| tag.as_str().to_string()).collect();
        tags.sort();
        assert_eq!(tags, split);

        // A pre-mapped `cluster_arn` is not a container tag, so it stays on spans.
        let rs = build_resource_spans(
            vec![string_kv("cluster_arn", "x")],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );
        let traces = translate(rs);
        assert_eq!(traces.len(), 1);
        assert!(traces[0].payload.resolved_container_tags().is_empty());
        assert_eq!(span_attr(&traces[0], "cluster_arn").as_deref(), Some("x"));
    }

    #[test]
    fn translate_spans_leaves_container_keys_on_spans_on_the_v1_receive_path() {
        let rs = build_resource_spans(
            container_convention_resource_attributes(),
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );

        let traces = translate_with_settings(
            OtlpTracesSettings {
                disable_receive_resource_spans_v2: true,
                ..translator_config()
            },
            rs,
        );
        assert_eq!(traces.len(), 1);
        assert_eq!(span_attr(&traces[0], "kube_namespace").as_deref(), Some("payments"));
        assert_eq!(span_attr(&traces[0], "pod_name").as_deref(), Some("web-1"));
        assert_eq!(span_attr(&traces[0], "container_id").as_deref(), Some("abc123"));
    }

    #[test]
    fn translate_spans_applies_duplicate_promotion_to_custom_tags() {
        let rs = build_resource_spans(
            vec![string_kv("container.id", "abc123")],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );

        let traces = translate_with_enrichment(provider_for_container(), ContainerTagPromotion::Duplicate, true, rs);
        assert_eq!(traces.len(), 1);

        assert_eq!(attr(&traces[0], "kube_namespace").as_deref(), Some("payments"));
        assert!(traces[0]
            .attributes
            .get("datadog.container.tag.kube_namespace")
            .is_none());

        assert_eq!(attr(&traces[0], "team").as_deref(), Some("checkout"));
        assert_eq!(
            attr(&traces[0], "datadog.container.tag.team").as_deref(),
            Some("checkout")
        );

        // The unprefixed form reaches span meta; the prefixed copy is consumed as a container tag.
        let tags: Vec<&str> = traces[0]
            .payload
            .resolved_container_tags()
            .iter()
            .map(AsRef::as_ref)
            .collect();
        assert!(tags.contains(&"team:checkout"), "got {tags:?}");
        assert_eq!(span_attr(&traces[0], "team").as_deref(), Some("checkout"));
        assert_eq!(span_attr(&traces[0], "datadog.container.tag.team"), None);
    }

    #[test]
    fn translate_spans_applies_rename_promotion_to_custom_tags() {
        let rs = build_resource_spans(
            vec![string_kv("container.id", "abc123")],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );

        let traces = translate_with_enrichment(provider_for_container(), ContainerTagPromotion::Rename, true, rs);
        assert_eq!(traces.len(), 1);

        assert_eq!(attr(&traces[0], "kube_namespace").as_deref(), Some("payments"));
        assert_eq!(
            attr(&traces[0], "datadog.container.tag.team").as_deref(),
            Some("checkout")
        );
        assert!(traces[0].attributes.get("team").is_none());

        // Only the prefixed form exists, and it is consumed as a container tag, so nothing reaches span meta.
        assert_eq!(span_attr(&traces[0], "team"), None);
        assert_eq!(span_attr(&traces[0], "datadog.container.tag.team"), None);
    }

    #[test]
    fn translate_spans_preserves_sender_provided_prefixed_attributes() {
        let rs = build_resource_spans(
            vec![
                string_kv("container.id", "abc123"),
                string_kv("datadog.container.tag.env", "prod"),
            ],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );

        let traces = translate_with_enrichment(provider_for_container(), ContainerTagPromotion::Duplicate, true, rs);
        assert_eq!(traces.len(), 1);

        assert_eq!(attr(&traces[0], "datadog.container.tag.env").as_deref(), Some("prod"));
    }

    #[test]
    fn translate_spans_skips_enrichment_when_disabled() {
        let rs = build_resource_spans(
            vec![string_kv("container.id", "abc123")],
            vec![span([1u8; 16], [1u8; 8], vec![])],
        );

        let traces = translate_with_enrichment(provider_for_container(), ContainerTagPromotion::Duplicate, false, rs);
        assert_eq!(traces.len(), 1);

        assert!(traces[0].attributes.get("kube_namespace").is_none());
        assert!(traces[0].attributes.get("team").is_none());
        assert!(traces[0].attributes.get("datadog.container.tag.team").is_none());
    }

    /// A span whose span ID converts to zero is dropped along with the trace containing it, mirroring
    /// `normalize` (`pkg/trace/agent/normalizer.go`). https://github.com/DataDog/saluki/issues/2382
    #[test]
    fn translate_spans_drops_trace_containing_zero_span_id() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let mut translator = OtlpTracesTranslator::new(
            OtlpTracesSettings {
                string_interner_size: std::num::NonZeroUsize::new(64 * 1024).unwrap(),
                ..traces_settings()
            },
            5000,
            SemanticRegistryProvider::default(),
            OtlpOriginTagResolver::new(Arc::new(TestWorkloadProvider::new())),
        );
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));

        let trace = [0xDDu8; 16];
        let rs = build_resource_spans(
            vec![],
            vec![
                span(trace, [1u8; 8], vec![]),
                span(trace, [0u8; 8], vec![]), // zero span ID drops the whole trace
                span(trace, [2u8; 8], vec![]),
            ],
        );

        let traces: Vec<Trace> = translator
            .translate_spans(rs, &metrics, false)
            .filter_map(Event::try_into_trace)
            .collect();
        assert!(
            traces.is_empty(),
            "the trace containing the zero-ID span must be dropped"
        );

        // Exactly one trace-level drop is counted, but all three spans in that trace are counted at
        // the span level, mirroring the Go trace-agent's separate `TracesDropped`/`SpansDropped`
        // counters.
        let trace_tags: &[(&str, &str)] = &[
            ("component_id", "otlp_test"),
            ("component_type", "source"),
            ("intentional", "true"),
            ("drop_reason", "span_id_zero"),
        ];
        assert_eq!(
            recorder.counter(("component_events_dropped_total", trace_tags)),
            Some(1)
        );

        let span_tags: &[(&str, &str)] = &[
            ("component_id", "otlp_test"),
            ("component_type", "source"),
            ("intentional", "true"),
            ("drop_reason", "span_id_zero"),
            ("message_type", "otlp_spans"),
        ];
        assert_eq!(recorder.counter(("component_events_dropped_total", span_tags)), Some(3));
    }

    /// Translates a batch of two spans from a resource with the given attributes and returns the span counts recorded
    /// for the given client tags.
    fn spans_received_for(
        resource_attrs: Vec<KeyValue>, client_tags: &'static [(&'static str, &'static str)],
    ) -> Option<u64> {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let mut translator = OtlpTracesTranslator::new(
            OtlpTracesSettings {
                string_interner_size: std::num::NonZeroUsize::new(64 * 1024).unwrap(),
                ..traces_settings()
            },
            5000,
            SemanticRegistryProvider::default(),
            OtlpOriginTagResolver::new(Arc::new(TestWorkloadProvider::new())),
        );
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));

        let trace = [0xAAu8; 16];
        let rs = build_resource_spans(
            resource_attrs,
            vec![span(trace, [1u8; 8], vec![]), span(trace, [2u8; 8], vec![])],
        );
        let _ = translator.translate_spans(rs, &metrics, false).count();

        recorder.counter(("component_events_received_total", client_tags))
    }

    /// The span counter carries the sending client's language and `otlp-`-prefixed SDK version.
    /// https://github.com/DataDog/saluki/issues/2391
    #[test]
    fn translate_spans_tags_received_spans_with_the_client_language_and_version() {
        let received = spans_received_for(
            vec![
                string_kv("telemetry.sdk.language", "Go"),
                string_kv("telemetry.sdk.version", "1.2.3"),
            ],
            &[
                ("component_id", "otlp_test"),
                ("component_type", "source"),
                ("message_type", "otlp_spans"),
                ("lang", "go"),
                ("tracer_version", "otlp-1.2.3"),
                ("endpoint_version", "opentelemetry_grpc_v1"),
            ],
        );
        assert_eq!(received, Some(2));
    }

    /// Infrastructure enrichment can write a tag under the same key as an SDK attribute, replacing the sender's value
    /// on the resource. On the default receive path, the counter must still name the sender.
    #[test]
    fn translate_spans_tags_received_spans_with_the_sender_sdk_when_enrichment_uses_the_same_keys() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let provider = TestWorkloadProvider::with_entity(
            EntityId::Container(MetaString::from("abc123")),
            &["telemetry.sdk.language:enriched", "telemetry.sdk.version:9.9.9"],
        );
        let mut translator = OtlpTracesTranslator::new(
            OtlpTracesSettings {
                infra_attributes_enabled: true,
                container_tag_promotion: ContainerTagPromotion::Off,
                ..translator_config()
            },
            MAX_RESOURCE_LEN,
            SemanticRegistryProvider::default(),
            OtlpOriginTagResolver::new(Arc::new(provider)),
        );
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));

        let trace = [0xBBu8; 16];
        let rs = build_resource_spans(
            vec![
                string_kv("container.id", "abc123"),
                string_kv("telemetry.sdk.language", "go"),
                string_kv("telemetry.sdk.version", "1.2.3"),
            ],
            vec![span(trace, [1u8; 8], vec![]), span(trace, [2u8; 8], vec![])],
        );
        let _ = translator.translate_spans(rs, &metrics, false).count();

        let sender: &[(&str, &str)] = &[
            ("component_id", "otlp_test"),
            ("component_type", "source"),
            ("message_type", "otlp_spans"),
            ("lang", "go"),
            ("tracer_version", "otlp-1.2.3"),
            ("endpoint_version", "opentelemetry_grpc_v1"),
        ];
        let enriched: &[(&str, &str)] = &[
            ("component_id", "otlp_test"),
            ("component_type", "source"),
            ("message_type", "otlp_spans"),
            ("lang", "enriched"),
            ("tracer_version", "otlp-9.9.9"),
            ("endpoint_version", "opentelemetry_grpc_v1"),
        ];
        assert_eq!(recorder.counter(("component_events_received_total", sender)), Some(2));
        assert_eq!(recorder.counter(("component_events_received_total", enriched)), None);
    }

    /// Without `telemetry.sdk.language` the `lang` tag is left off.
    #[test]
    fn translate_spans_omits_lang_without_an_sdk_language() {
        let received = spans_received_for(
            vec![string_kv("telemetry.sdk.version", "1.2.3")],
            &[
                ("component_id", "otlp_test"),
                ("component_type", "source"),
                ("message_type", "otlp_spans"),
                ("tracer_version", "otlp-1.2.3"),
                ("endpoint_version", "opentelemetry_grpc_v1"),
            ],
        );
        assert_eq!(received, Some(2));
    }

    /// Without `telemetry.sdk.version` the tracer version is still emitted, as a bare `otlp-`.
    #[test]
    fn translate_spans_keeps_the_otlp_tracer_version_prefix_without_an_sdk_version() {
        let received = spans_received_for(
            vec![string_kv("telemetry.sdk.language", "go")],
            &[
                ("component_id", "otlp_test"),
                ("component_type", "source"),
                ("message_type", "otlp_spans"),
                ("lang", "go"),
                ("tracer_version", "otlp-"),
                ("endpoint_version", "opentelemetry_grpc_v1"),
            ],
        );
        assert_eq!(received, Some(2));
    }

    /// A zero-ID span in one trace must not affect a well-formed trace in the same batch.
    #[test]
    fn translate_spans_keeps_well_formed_trace_alongside_dropped_trace() {
        let bad_trace = [0xEEu8; 16];
        let good_trace = [0xFFu8; 16];
        let rs = build_resource_spans(
            vec![],
            vec![span(bad_trace, [0u8; 8], vec![]), span(good_trace, [1u8; 8], vec![])],
        );

        let traces = translate(rs);
        assert_eq!(traces.len(), 1, "only the well-formed trace survives");
        assert_eq!(traces[0].trace_id_low, u64::from_be_bytes([0xFF; 8]));
        assert_eq!(traces[0].spans().len(), 1);
    }

    #[test]
    fn convert_trace_id_splits_the_grouping_key_into_halves() {
        // Pins the two halves of the grouping key: the low 8 bytes and the high 8 bytes of the
        // 16-byte big-endian trace ID.
        let id: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        assert_eq!(
            convert_trace_id(&id),
            u64::from_be_bytes([8, 9, 10, 11, 12, 13, 14, 15])
        );
        assert_eq!(convert_trace_id_high(&id), u64::from_be_bytes([0, 1, 2, 3, 4, 5, 6, 7]));

        // A zero-padded 64-bit trace ID: its value lives entirely in the low half.
        let id64 = trace_id16(0, 0x1234_5678_9abc_def0);
        assert_eq!(convert_trace_id(&id64), 0x1234_5678_9abc_def0);
        assert_eq!(convert_trace_id_high(&id64), 0);

        assert_eq!(convert_trace_id(&[1, 2, 3]), 0);
        assert_eq!(convert_trace_id_high(&[0xAA; 8]), 0);
    }

    const LOW_HALF: u64 = 0xAAAA_AAAA_AAAA_AAAA;

    /// Returns the span IDs of a trace, as the first byte of each, in span order.
    fn span_id_bytes(trace: &Trace) -> Vec<u8> {
        trace
            .spans()
            .iter()
            .map(|span| span.span_id().to_be_bytes()[0])
            .collect()
    }

    #[test]
    fn translate_spans_keeps_a_zero_and_a_nonzero_high_half_of_one_low_half_in_one_trace() {
        // A zero high half is absent, so it is compatible with a non-zero one in either span order. The trace carries
        // the non-zero high half.
        for (first, second) in [(0, 5), (5, 0)] {
            let rs = build_resource_spans(
                vec![],
                vec![
                    span(trace_id16(first, LOW_HALF), [1u8; 8], vec![]),
                    span(trace_id16(second, LOW_HALF), [2u8; 8], vec![]),
                ],
            );

            let traces = translate(rs);
            assert_eq!(traces.len(), 1, "high halves {first} and {second} are one trace");
            assert_eq!(span_id_bytes(&traces[0]), vec![1, 2]);
            assert_eq!(traces[0].trace_id_low, LOW_HALF);
            assert_eq!(traces[0].trace_id_high, 5);
        }
    }

    #[test]
    fn translate_spans_splits_two_different_nonzero_high_halves_of_one_low_half() {
        let rs = build_resource_spans(
            vec![],
            vec![
                span(trace_id16(1, LOW_HALF), [1u8; 8], vec![]),
                span(trace_id16(2, LOW_HALF), [2u8; 8], vec![]),
                span(trace_id16(0, 0x0BBB_BBBB_BBBB_BBBB), [3u8; 8], vec![]),
            ],
        );

        let traces = translate(rs);
        assert_eq!(traces.len(), 3, "each trace is kept, in order of first appearance");

        assert_eq!((traces[0].trace_id_high, traces[0].trace_id_low), (1, LOW_HALF));
        assert_eq!(span_id_bytes(&traces[0]), vec![1]);
        assert_eq!((traces[1].trace_id_high, traces[1].trace_id_low), (2, LOW_HALF));
        assert_eq!(span_id_bytes(&traces[1]), vec![2]);
        assert_eq!(
            (traces[2].trace_id_high, traces[2].trace_id_low),
            (0, 0x0BBB_BBBB_BBBB_BBBB)
        );
        assert_eq!(span_id_bytes(&traces[2]), vec![3]);
    }

    // A request can carry many spans whose trace IDs share a low half and differ in a non-zero high half. Each span must
    // find its trace directly, not by scanning the traces before it, or one request could make grouping quadratic.
    #[test]
    fn trace_groups_find_each_of_many_high_halves_of_one_low_half_directly() {
        let count = 20_000u64;
        let mut groups = TraceGroups::with_capacity(0);

        for high in 1..=count {
            assert_eq!(groups.trace_for(&trace_id16(high, LOW_HALF)).trace_id_high, high);
        }
        for high in (1..=count).rev() {
            assert_eq!(groups.trace_for(&trace_id16(high, LOW_HALF)).trace_id_high, high);
        }

        assert_eq!(groups.traces.len(), count as usize);
    }

    #[test]
    fn trace_groups_apply_the_zero_high_half_rule() {
        let mut groups = TraceGroups::with_capacity(0);

        // A zero high half creates a trace, and a later non-zero one joins it and gives it its high half.
        assert_eq!(groups.trace_for(&trace_id16(0, LOW_HALF)).trace_id_high, 0);
        assert_eq!(groups.trace_for(&trace_id16(5, LOW_HALF)).trace_id_high, 5);
        assert_eq!(groups.traces.len(), 1);

        // A different non-zero high half is another trace, and each is found again by its own high half.
        assert_eq!(groups.trace_for(&trace_id16(6, LOW_HALF)).trace_id_high, 6);
        assert_eq!(groups.traces.len(), 2);
        assert_eq!(groups.trace_for(&trace_id16(5, LOW_HALF)).trace_id_high, 5);
        assert_eq!(groups.trace_for(&trace_id16(6, LOW_HALF)).trace_id_high, 6);
        assert_eq!(groups.traces.len(), 2);

        // A zero high half joins the first trace of its low half by order of appearance.
        assert_eq!(groups.trace_for(&trace_id16(0, LOW_HALF)).trace_id_high, 5);
        assert_eq!(groups.traces.len(), 2);

        // Another low half is independent.
        assert_eq!(groups.trace_for(&trace_id16(0, LOW_HALF + 1)).trace_id_high, 0);
        assert_eq!(groups.traces.len(), 3);
    }

    #[test]
    fn trace_groups_reject_an_invalid_trace_id_for_its_whole_trace() {
        // A valid ID, then the invalid ones: no ID (its low half is zero), a wrong length, and a zero low half.
        assert!(!TraceGroups::default().trace_for(&trace_id16(5, LOW_HALF)).rejected);
        assert!(TraceGroups::default().trace_for(&[]).rejected);
        assert!(TraceGroups::default().trace_for(&[0xAA; 8]).rejected);
        assert!(TraceGroups::default().trace_for(&trace_id16(5, 0)).rejected);

        // The rejection stays with the trace: a valid span of the same trace does not undo it.
        let mut groups = TraceGroups::default();
        assert!(!groups.trace_for(&trace_id16(5, LOW_HALF)).rejected);
        assert!(groups.trace_for(&[0xAA; 8]).rejected);
        assert!(groups.trace_for(&trace_id16(5, LOW_HALF)).rejected);
    }

    // The hex form of a trace ID is shared by the spans that have the same ID, also in a trace whose spans do not all
    // carry the same high half.
    #[test]
    fn trace_entries_share_one_hex_string_for_each_high_half_of_a_mixed_trace() {
        let mut entry = TraceEntry::new(0, LOW_HALF);
        let without_high = trace_id16(0, LOW_HALF);
        let with_high = trace_id16(5, LOW_HALF);

        let first_without_high = entry.trace_id_hex(&without_high).unwrap();
        let first_with_high = entry.trace_id_hex(&with_high).unwrap();
        let second_with_high = entry.trace_id_hex(&with_high).unwrap();
        let second_without_high = entry.trace_id_hex(&without_high).unwrap();

        assert_ne!(first_without_high, first_with_high, "each span names its own trace ID");
        assert_eq!(first_with_high.as_ptr(), second_with_high.as_ptr());
        assert_eq!(first_without_high.as_ptr(), second_without_high.as_ptr());
    }

    #[test]
    fn translate_spans_puts_a_zero_high_half_in_the_first_nonzero_trace_by_appearance() {
        // The span with a zero high half joins the trace of the first non-zero high half to appear, wherever it sits
        // among the spans. The spans have the span IDs 1, 2 and 3 in the order they are sent.
        for (high_halves, expected) in [
            // Zero first: high half 1 appears first among the non-zero ones.
            ([0, 1, 2], [(1, vec![1, 2]), (2, vec![3])]),
            ([1, 0, 2], [(1, vec![1, 2]), (2, vec![3])]),
            ([1, 2, 0], [(1, vec![1, 3]), (2, vec![2])]),
            ([2, 1, 0], [(2, vec![1, 3]), (1, vec![2])]),
        ] {
            let spans = high_halves
                .into_iter()
                .zip(1u8..)
                .map(|(high, span_id)| span(trace_id16(high, LOW_HALF), [span_id; 8], vec![]))
                .collect();

            let traces = translate(build_resource_spans(vec![], spans));
            let actual: Vec<(u64, Vec<u8>)> = traces
                .iter()
                .map(|trace| (trace.trace_id_high, span_id_bytes(trace)))
                .collect();
            assert_eq!(actual, expected, "high halves {high_halves:?}");
        }
    }

    #[test]
    fn translate_spans_tags_each_span_with_its_own_trace_id() {
        // Spans of one trace that carry different high halves keep the hex form of their own ID.
        let rs = build_resource_spans(
            vec![],
            vec![
                span(trace_id16(0, LOW_HALF), [1u8; 8], vec![]),
                span(trace_id16(5, LOW_HALF), [2u8; 8], vec![]),
                span(trace_id16(5, LOW_HALF), [3u8; 8], vec![]),
            ],
        );

        let traces = translate(rs);
        assert_eq!(traces.len(), 1);
        let hex = |index: usize| {
            traces[0].spans()[index]
                .attributes
                .get("otel.trace_id")
                .and_then(AttributeValue::as_string)
                .map(|value| value.to_string())
        };
        assert_eq!(hex(0).as_deref(), Some("0000000000000000aaaaaaaaaaaaaaaa"));
        assert_eq!(hex(1).as_deref(), Some("0000000000000005aaaaaaaaaaaaaaaa"));
        assert_eq!(hex(2).as_deref(), Some("0000000000000005aaaaaaaaaaaaaaaa"));
    }

    #[test]
    fn translate_spans_groups_spans_with_the_same_full_trace_id() {
        let id = trace_id16(0x0101_0101_0101_0101, LOW_HALF);
        let rs = build_resource_spans(vec![], vec![span(id, [1u8; 8], vec![]), span(id, [2u8; 8], vec![])]);

        let traces = translate(rs);
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].spans().len(), 2);
        assert_eq!(traces[0].trace_id_high, 0x0101_0101_0101_0101);
        assert_eq!(traces[0].trace_id_low, LOW_HALF);
    }

    #[test]
    fn translate_spans_merges_equal_nonzero_high_halves_across_scope_spans() {
        // Grouping covers every scope of one ResourceSpans: equal non-zero high halves and a zero one share a trace,
        // and a different non-zero high half does not.
        let scope = |spans| ScopeSpans {
            spans,
            ..Default::default()
        };
        let rs = ResourceSpans {
            scope_spans: vec![
                scope(vec![
                    span(trace_id16(1, LOW_HALF), [1u8; 8], vec![]),
                    span(trace_id16(2, LOW_HALF), [2u8; 8], vec![]),
                ]),
                scope(vec![
                    span(trace_id16(1, LOW_HALF), [3u8; 8], vec![]),
                    span(trace_id16(0, LOW_HALF), [4u8; 8], vec![]),
                ]),
            ],
            ..Default::default()
        };

        let traces = translate(rs);
        assert_eq!(traces.len(), 2);
        assert_eq!(traces[0].trace_id_high, 1);
        assert_eq!(span_id_bytes(&traces[0]), vec![1, 3, 4]);
        assert_eq!(traces[1].trace_id_high, 2);
        assert_eq!(span_id_bytes(&traces[1]), vec![2]);
    }

    #[test]
    fn translate_spans_drops_only_the_zero_span_id_trace_among_same_low_half_traces() {
        // The span ID zero rule applies to the trace the span belongs to, not to every trace with the same low half.
        let rs = build_resource_spans(
            vec![],
            vec![
                span(trace_id16(1, LOW_HALF), [0u8; 8], vec![]),
                span(trace_id16(2, LOW_HALF), [2u8; 8], vec![]),
            ],
        );

        let traces = translate(rs);
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].trace_id_high, 2);
    }

    #[test]
    fn translate_spans_drops_a_zero_high_span_with_a_zero_span_id_with_its_trace() {
        // A span with a zero high half and a zero span ID belongs to the trace it is compatible with, so that whole
        // trace is dropped, while a trace with another non-zero high half survives.
        let rs = build_resource_spans(
            vec![],
            vec![
                span(trace_id16(1, LOW_HALF), [1u8; 8], vec![]),
                span(trace_id16(2, LOW_HALF), [2u8; 8], vec![]),
                span(trace_id16(0, LOW_HALF), [0u8; 8], vec![]),
            ],
        );

        let traces = translate(rs);
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].trace_id_high, 2);
    }

    #[test]
    fn translate_spans_accepts_consistent_zero_high_halves() {
        // Two 16-byte IDs with the same zero high half and same low half are one trace.
        let id_zero_high = trace_id16(0, u64::from_be_bytes([0xAA; 8]));

        let rs = build_resource_spans(
            vec![],
            vec![
                span(id_zero_high, [1u8; 8], vec![]),
                span(id_zero_high, [2u8; 8], vec![]),
            ],
        );
        let traces = translate(rs);
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].spans().len(), 2);
        assert_eq!(traces[0].trace_id_high, 0);
    }

    #[test]
    fn translate_spans_rejects_non_canonical_length_trace_ids() {
        // A trace ID is valid only when it is empty or exactly 16 bytes; anything else is
        // decode-invalid, and the trace is dropped.
        for raw_id in [vec![0xAA; 8], vec![0xAA; 12], vec![0xAA; 20]] {
            let rs = build_resource_spans(vec![], vec![span_raw(raw_id.clone(), [1u8; 8], vec![])]);
            assert_eq!(
                translate(rs).len(),
                0,
                "non-canonical length {} is dropped",
                raw_id.len()
            );
        }

        // A short ID in a group also rejects the whole group, not just the malformed span.
        let rs = build_resource_spans(
            vec![],
            vec![
                span_raw(vec![0xAA; 8], [1u8; 8], vec![]),
                span(trace_id16(0, u64::from_be_bytes([0xAA; 8])), [2u8; 8], vec![]),
            ],
        );
        assert_eq!(
            translate(rs).len(),
            0,
            "the group containing a short trace ID is dropped whole"
        );
    }

    #[test]
    fn translate_spans_rejects_zero_trace_ids() {
        // A zero low half is invalid regardless of the high half: a 16-byte ID with a zero
        // low half is zero, and an empty ID decodes to zero.
        for raw_id in [
            trace_id16(0x0101_0101_0101_0101, 0).to_vec(),
            trace_id16(0, 0).to_vec(),
            Vec::new(),
        ] {
            let rs = build_resource_spans(vec![], vec![span_raw(raw_id, [1u8; 8], vec![])]);
            assert_eq!(translate(rs).len(), 0, "zero trace IDs are dropped");
        }
    }

    #[test]
    fn translate_spans_rejects_zero_span_ids() {
        // A zero span ID drops the whole trace; a wrong-length OTLP span ID also decodes to
        // zero. Duplicate span IDs, by contrast, are only counted as malformed, so they stay
        // accepted.
        let rs = build_resource_spans(vec![], vec![span(trace_id16(0, 1), [0u8; 8], vec![])]);
        assert_eq!(translate(rs).len(), 0, "an all-zero span ID drops the trace");

        let mut zero_len_span = span(trace_id16(0, 1), [1u8; 8], vec![]);
        zero_len_span.span_id = vec![];
        let rs = build_resource_spans(vec![], vec![zero_len_span]);
        assert_eq!(
            translate(rs).len(),
            0,
            "an empty span ID decodes to zero and drops the trace"
        );

        let rs = build_resource_spans(
            vec![],
            vec![
                span(trace_id16(0, 1), [1u8; 8], vec![]),
                span(trace_id16(0, 1), [1u8; 8], vec![]),
            ],
        );
        let traces = translate(rs);
        assert_eq!(traces.len(), 1, "duplicate span IDs are tolerated");
        assert_eq!(traces_spans_len(&traces), 2);
    }

    /// A span ID that is not 8 bytes long decodes to zero, so its trace is dropped as for a zero span ID. A trace in the
    /// same request survives. The Agent rejects the whole request when it decodes such an ID, so this is a known
    /// difference of the receivers, which `otlp-rcv-http` checks.
    #[test]
    fn translate_spans_drops_trace_with_non_canonical_span_id() {
        for raw_span_id in [vec![0xABu8; 4], vec![0xABu8; 9]] {
            let recorder = TestRecorder::default();
            let _recorder_guard = metrics::set_default_local_recorder(&recorder);

            let mut translator = OtlpTracesTranslator::new(
                OtlpTracesSettings {
                    string_interner_size: std::num::NonZeroUsize::new(64 * 1024).unwrap(),
                    ..traces_settings()
                },
                5000,
                SemanticRegistryProvider::default(),
                OtlpOriginTagResolver::new(Arc::new(TestWorkloadProvider::new())),
            );
            let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));

            let bad_trace = [0xEEu8; 16];
            let good_trace = [0xFFu8; 16];
            let mut wrong_length = span(bad_trace, [2u8; 8], vec![]);
            wrong_length.span_id = raw_span_id.clone();
            let rs = build_resource_spans(
                vec![],
                vec![
                    span(bad_trace, [1u8; 8], vec![]),
                    wrong_length,
                    span(good_trace, [3u8; 8], vec![]),
                ],
            );

            let traces: Vec<Trace> = translator
                .translate_spans(rs, &metrics, false)
                .filter_map(Event::try_into_trace)
                .collect();
            let length = raw_span_id.len();
            assert_eq!(
                traces.len(),
                1,
                "span ID of {length} bytes: only the sibling trace survives"
            );
            assert_eq!(traces[0].trace_id_low, u64::from_be_bytes([0xFF; 8]));
            assert_eq!(traces[0].spans().len(), 1);

            // One trace is dropped. Its two spans are counted, the span that was already accepted and the one with
            // the wrong length.
            let trace_tags: &[(&str, &str)] = &[
                ("component_id", "otlp_test"),
                ("component_type", "source"),
                ("intentional", "true"),
                ("drop_reason", "span_id_zero"),
            ];
            assert_eq!(
                recorder.counter(("component_events_dropped_total", trace_tags)),
                Some(1),
                "span ID of {length} bytes"
            );
            let span_tags: &[(&str, &str)] = &[
                ("component_id", "otlp_test"),
                ("component_type", "source"),
                ("intentional", "true"),
                ("drop_reason", "span_id_zero"),
                ("message_type", "otlp_spans"),
            ];
            assert_eq!(
                recorder.counter(("component_events_dropped_total", span_tags)),
                Some(2),
                "span ID of {length} bytes"
            );
        }
    }

    /// A parent ID that is not 8 bytes long decodes to zero, so the span becomes a root and the trace keeps it. The
    /// Agent rejects the whole request when it decodes such an ID, so this is a known difference of the receivers,
    /// which `otlp-rcv-http` checks.
    #[test]
    fn translate_spans_turns_non_canonical_parent_id_into_root() {
        let trace = trace_id16(0, 1);
        let root = span(trace, [1u8; 8], vec![]);
        let child = span_with_parent(trace, [2u8; 8], [1u8; 8], vec![]);
        let mut short_parent = span(trace, [3u8; 8], vec![]);
        short_parent.parent_span_id = vec![1u8; 4];
        let mut long_parent = span(trace, [4u8; 8], vec![]);
        long_parent.parent_span_id = vec![1u8; 9];

        let traces = translate(build_resource_spans(
            vec![],
            vec![root, child, short_parent, long_parent],
        ));
        assert_eq!(traces.len(), 1, "the trace is kept");

        let spans = traces[0].spans();
        assert_eq!(spans.len(), 4, "every span is kept");
        let parent_of = |id: u8| {
            spans
                .iter()
                .find(|s| s.span_id() == u64::from_be_bytes([id; 8]))
                .expect("the span is present")
                .parent_id()
        };
        assert_eq!(parent_of(1), 0);
        assert_eq!(parent_of(2), u64::from_be_bytes([1; 8]), "a valid parent is kept");
        assert_eq!(parent_of(3), 0, "a parent of 4 bytes becomes a root");
        assert_eq!(parent_of(4), 0, "a parent of 9 bytes becomes a root");
    }

    fn traces_spans_len(traces: &[Trace]) -> usize {
        traces.iter().map(|t| t.spans().len()).sum()
    }

    /// Translates `spans` once on each receive path and asserts that the `(span_id, parent_id)` pairs of the
    /// resulting spans, sorted, equal `expected`.
    fn assert_parent_ids_on_both_receive_paths(spans: Vec<OtlpSpan>, expected: &[(u64, u64)]) {
        for disable_receive_resource_spans_v2 in [false, true] {
            let settings = OtlpTracesSettings {
                disable_receive_resource_spans_v2,
                ..translator_config()
            };
            let traces = translate_with_settings(settings, build_resource_spans(vec![], spans.clone()));
            let mut parent_ids: Vec<(u64, u64)> = traces
                .iter()
                .flat_map(Trace::spans)
                .map(|span| (span.span_id(), span.parent_id()))
                .collect();
            parent_ids.sort_unstable();
            assert_eq!(
                parent_ids, expected,
                "receive v2 disabled: {disable_receive_resource_spans_v2}"
            );
        }
    }

    /// A span whose parent, span, and trace IDs are all equal becomes a root. The Agent applies `normalize`
    /// (`pkg/trace/agent/normalizer.go`) to OTLP spans, and it compares only the low 64 bits of the trace ID.
    #[test]
    fn translate_spans_clears_a_parent_id_equal_to_the_span_and_trace_ids() {
        let spans = vec![
            span_with_parent(trace_id16(0, 1), 1u64.to_be_bytes(), 1u64.to_be_bytes(), vec![]),
            span_with_parent(trace_id16(0, 1), 2u64.to_be_bytes(), 1u64.to_be_bytes(), vec![]),
            span_with_parent(trace_id16(9, 3), 3u64.to_be_bytes(), 3u64.to_be_bytes(), vec![]),
        ];
        assert_parent_ids_on_both_receive_paths(spans, &[(1, 0), (2, 1), (3, 0)]);
    }

    /// A span whose parent ID equals its span ID, but not the low 64 bits of its trace ID, keeps its parent ID. The
    /// Agent applies `normalize` (`pkg/trace/agent/normalizer.go`) to OTLP spans, so the span stays
    /// a child. Regression test for https://github.com/DataDog/saluki/issues/3414.
    #[test]
    fn translate_spans_keeps_a_span_that_is_only_its_own_parent() {
        let spans = vec![span_with_parent(
            trace_id16(0, 7),
            1u64.to_be_bytes(),
            1u64.to_be_bytes(),
            vec![],
        )];
        assert_parent_ids_on_both_receive_paths(spans, &[(1, 1)]);
    }

    /// Translates the spans of one resource into its single trace. Each entry of `span_attributes` is one span.
    fn translate_one_trace(
        settings: OtlpTracesSettings, provider: TestWorkloadProvider, resource_attributes: Vec<KeyValue>,
        span_attributes: Vec<Vec<KeyValue>>,
    ) -> Trace {
        let mut translator = OtlpTracesTranslator::new(
            OtlpTracesSettings {
                infra_attributes_enabled: false,
                ..settings
            },
            MAX_RESOURCE_LEN,
            SemanticRegistryProvider::default(),
            OtlpOriginTagResolver::new(Arc::new(provider)),
        );
        let spans = span_attributes
            .into_iter()
            .zip(1u8..)
            .map(|(attributes, id)| span([1u8; 16], [id; 8], attributes))
            .collect();
        let mut traces: Vec<Trace> = translator
            .translate_spans(
                build_resource_spans(resource_attributes, spans),
                &Metrics::for_tests(),
                false,
            )
            .filter_map(Event::try_into_trace)
            .collect();
        assert_eq!(traces.len(), 1);
        traces.remove(0)
    }

    fn v1_settings() -> OtlpTracesSettings {
        OtlpTracesSettings {
            disable_receive_resource_spans_v2: true,
            ..translator_config()
        }
    }

    #[test]
    fn translate_spans_v1_container_id_follows_the_resource_then_the_first_span_with_one() {
        let container_id = |value: &str| string_kv("container.id", value);
        let pod_uid = |value: &str| string_kv("k8s.pod.uid", value);
        let cases = [
            (
                "the resource's container id",
                vec![container_id("cid"), pod_uid("pod")],
                vec![vec![]],
                "cid",
            ),
            ("the resource's pod uid", vec![pod_uid("pod")], vec![vec![]], "pod"),
            (
                "an empty container id gives way to the pod uid",
                vec![container_id(""), pod_uid("pod")],
                vec![vec![]],
                "pod",
            ),
            (
                "a span's container id",
                vec![],
                vec![vec![], vec![container_id("span-cid")]],
                "span-cid",
            ),
            ("a span's pod uid", vec![], vec![vec![pod_uid("span-pod")]], "span-pod"),
            (
                "a span's container id beats its pod uid",
                vec![],
                vec![vec![pod_uid("span-pod"), container_id("span-cid")]],
                "span-cid",
            ),
            (
                "the first span with an id wins",
                vec![],
                vec![vec![pod_uid("first")], vec![container_id("second")]],
                "first",
            ),
            (
                "the resource beats the spans",
                vec![container_id("res")],
                vec![vec![container_id("span")]],
                "res",
            ),
            (
                "the resource's pod uid beats a span's container id",
                vec![pod_uid("res-pod")],
                vec![vec![container_id("span")]],
                "res-pod",
            ),
            (
                "the id is not normalized",
                vec![container_id("Container-ABC")],
                vec![vec![]],
                "Container-ABC",
            ),
            (
                "a number is rendered as a string",
                vec![int_kv("container.id", 42)],
                vec![vec![]],
                "42",
            ),
            ("no id anywhere", vec![], vec![vec![]], ""),
        ];
        for (name, resource_attributes, span_attributes, expected) in cases {
            let trace = translate_one_trace(
                v1_settings(),
                TestWorkloadProvider::new(),
                resource_attributes,
                span_attributes,
            );
            assert_eq!(trace.payload.container_id.as_ref(), expected, "{name}");
        }
    }

    #[test]
    fn translate_spans_v1_env_follows_the_resource_then_the_first_span_then_the_default() {
        let env_name = |value: &str| string_kv("deployment.environment.name", value);
        let env_old = |value: &str| string_kv("deployment.environment", value);
        let env_tag = |value: &str| string_kv("env", value);
        let staging_default = AgentEnv::resolve(Some("staging"), None, &[], &[]);
        let cases = [
            (
                "the resource's environment",
                vec![env_name("prod")],
                vec![vec![]],
                None,
                "prod",
            ),
            (
                "the older environment key",
                vec![env_old("prod")],
                vec![vec![]],
                None,
                "prod",
            ),
            (
                "the current key beats the older one",
                vec![env_old("old"), env_name("current")],
                vec![vec![]],
                None,
                "current",
            ),
            (
                "the resource's environment is normalized",
                vec![env_name("Prod Env")],
                vec![vec![]],
                None,
                "prod_env",
            ),
            (
                "a leading digit stays in the resource's environment",
                vec![env_name("1prod")],
                vec![vec![]],
                None,
                "1prod",
            ),
            (
                "an env attribute of the resource",
                vec![env_tag("res-tag")],
                vec![vec![]],
                None,
                "res-tag",
            ),
            (
                "a span's env",
                vec![],
                vec![vec![env_tag("Staging Env")]],
                None,
                "staging_env",
            ),
            (
                "a span's environment attribute",
                vec![],
                vec![vec![env_name("span-env")]],
                None,
                "span-env",
            ),
            (
                "the first span with an env wins",
                vec![],
                vec![vec![], vec![env_tag("first")], vec![env_tag("second")]],
                None,
                "first",
            ),
            (
                "the resource beats the spans",
                vec![env_name("res")],
                vec![vec![env_tag("span")]],
                None,
                "res",
            ),
            ("no environment gets the default", vec![], vec![vec![]], None, "none"),
            (
                "the configured environment is the default",
                vec![],
                vec![vec![]],
                Some(staging_default),
                "staging",
            ),
            (
                "an environment that normalizes to nothing is not replaced",
                vec![env_name("!!!")],
                vec![vec![]],
                None,
                "",
            ),
        ];
        for (name, resource_attributes, span_attributes, agent_env, expected) in cases {
            let settings = OtlpTracesSettings {
                agent_env: agent_env.unwrap_or_else(|| AgentEnv::resolve(None, None, &[], &[])),
                ..v1_settings()
            };
            let trace = translate_one_trace(
                settings,
                TestWorkloadProvider::new(),
                resource_attributes,
                span_attributes,
            );
            assert_eq!(trace.payload.env.as_ref(), expected, "{name}");
        }

        // The other receive path leaves a payload without an environment as it is.
        let trace = translate_one_trace(translator_config(), TestWorkloadProvider::new(), vec![], vec![vec![]]);
        assert_eq!(trace.payload.env.as_ref(), "");
    }

    /// Translates one span from the container `abc123`, whose workload tags are `tags`, with enrichment on.
    fn translate_with_workload_tags(
        settings: OtlpTracesSettings, promotion: ContainerTagPromotion, tags: &[&str],
        mut resource_attributes: Vec<KeyValue>, span_attributes: Vec<KeyValue>,
    ) -> Trace {
        resource_attributes.push(string_kv(CONTAINER_ID, "abc123"));
        let mut traces = translate_with_provider(
            OtlpTracesSettings {
                infra_attributes_enabled: true,
                container_tag_promotion: promotion,
                ..settings
            },
            TestWorkloadProvider::with_entity(EntityId::Container("abc123".into()), tags),
            build_resource_spans(resource_attributes, vec![span([1u8; 16], [1u8; 8], span_attributes)]),
        );
        assert_eq!(traces.len(), 1);
        traces.remove(0)
    }

    const PROMOTIONS: [ContainerTagPromotion; 3] = [
        ContainerTagPromotion::Off,
        ContainerTagPromotion::Duplicate,
        ContainerTagPromotion::Rename,
    ];

    /// Workload tags that every promotion mode leaves under their own key.
    const KNOWN_WORKLOAD_TAGS: [(&str, &str); 4] = [
        ("k8s.pod.name", "web-1"),
        ("container.image.tags", "v1"),
        ("kube_namespace", "payments"),
        ("datadog.container.tag.squad", "blue"),
    ];

    /// Guards against <https://github.com/DataDog/saluki/issues/4205>, where only some workload tags reach the spans of
    /// the V1 receive path. The expected values are those of `ProcessTags` and `receiveResourceSpansV1` in the Agent:
    /// <https://github.com/DataDog/datadog-agent/blob/a74ab72e6d8d6753b3cb43c4bef55f4a7baf7633/comp/otelcol/otlp/components/processor/infraattributesprocessor/common.go#L87-L206>
    /// <https://github.com/DataDog/datadog-agent/blob/a74ab72e6d8d6753b3cb43c4bef55f4a7baf7633/pkg/trace/api/otlp.go#L983-L986>
    #[test]
    fn translate_spans_v1_copies_every_workload_tag_to_spans() {
        let mut tags: Vec<String> = KNOWN_WORKLOAD_TAGS.map(|(key, value)| format!("{key}:{value}")).into();
        tags.push("team:checkout".to_owned());
        let tags: Vec<&str> = tags.iter().map(String::as_str).collect();
        for (promotion, team, prefixed_team) in [
            (ContainerTagPromotion::Off, Some("checkout"), None),
            (ContainerTagPromotion::Duplicate, Some("checkout"), Some("checkout")),
            (ContainerTagPromotion::Rename, None, Some("checkout")),
        ] {
            let trace = translate_with_workload_tags(v1_settings(), promotion, &tags, vec![], vec![]);
            for (key, value) in KNOWN_WORKLOAD_TAGS {
                assert_eq!(span_attr(&trace, key).as_deref(), Some(value), "{promotion:?}, {key}");
            }
            assert_eq!(span_attr(&trace, "team").as_deref(), team, "{promotion:?}");
            assert_eq!(
                span_attr(&trace, "datadog.container.tag.team").as_deref(),
                prefixed_team,
                "{promotion:?}"
            );
            assert_eq!(
                span_attr(&trace, "datadog.container.tag.kube_namespace"),
                None,
                "{promotion:?}"
            );
        }
    }

    #[test]
    fn translate_spans_v1_merges_workload_tags_with_sender_attributes() {
        const NAMESPACE: &str = "kube_namespace";
        const TEAM: &str = "team";
        const PREFIXED_TEAM: &str = "datadog.container.tag.team";
        let valueless = |key: &str| KeyValue {
            key: key.to_owned(),
            value: None,
        };

        // Enrichment replaces the first attribute with the key of the tag, and the span keeps the last one.
        for key in [NAMESPACE, TEAM] {
            let tag = format!("{key}:W");
            for (sender, expected) in [
                (vec![string_kv(key, "S")], "W"),
                (vec![int_kv(key, 7)], "W"),
                (vec![string_array_kv(key, &["S"])], "W"),
                (vec![string_kv(key, "")], "W"),
                (vec![valueless(key)], "W"),
                (vec![string_kv(key, "S1"), string_kv(key, "S2")], "S2"),
                (vec![valueless(key), string_kv(key, "S2")], "S2"),
            ] {
                let trace = translate_with_workload_tags(
                    v1_settings(),
                    ContainerTagPromotion::Off,
                    &[&tag],
                    sender.clone(),
                    vec![],
                );
                assert_eq!(span_attr(&trace, key).as_deref(), Some(expected), "{sender:?}");
            }
        }

        // The generated copy never replaces an attribute of the sender, even one without a value.
        for promotion in [ContainerTagPromotion::Duplicate, ContainerTagPromotion::Rename] {
            for (sender, expected) in [
                (vec![string_kv(PREFIXED_TEAM, "S")], "S"),
                (vec![int_kv(PREFIXED_TEAM, 7)], "7"),
                (vec![string_array_kv(PREFIXED_TEAM, &["S"])], r#"["S"]"#),
                (vec![string_kv(PREFIXED_TEAM, "")], ""),
                (vec![valueless(PREFIXED_TEAM)], ""),
                (
                    vec![string_kv(PREFIXED_TEAM, "S1"), string_kv(PREFIXED_TEAM, "S2")],
                    "S2",
                ),
                (vec![valueless(PREFIXED_TEAM), string_kv(PREFIXED_TEAM, "S2")], "S2"),
            ] {
                let trace = translate_with_workload_tags(v1_settings(), promotion, &["team:W"], sender.clone(), vec![]);
                assert_eq!(
                    span_attr(&trace, PREFIXED_TEAM).as_deref(),
                    Some(expected),
                    "{promotion:?}, {sender:?}"
                );
            }
        }

        // A workload tag that already has the prefix wins over the generated copy, in either order.
        for tags in [
            ["team:C", "datadog.container.tag.team:PX"],
            ["datadog.container.tag.team:PX", "team:C"],
        ] {
            let trace =
                translate_with_workload_tags(v1_settings(), ContainerTagPromotion::Duplicate, &tags, vec![], vec![]);
            assert_eq!(span_attr(&trace, TEAM).as_deref(), Some("C"), "{tags:?}");
            assert_eq!(span_attr(&trace, PREFIXED_TEAM).as_deref(), Some("PX"), "{tags:?}");
        }

        // A span attribute replaces the resource value.
        for (span_attribute, expected) in [
            (string_kv(NAMESPACE, "span"), AttributeValue::String("span".into())),
            (string_kv(NAMESPACE, ""), AttributeValue::String("".into())),
            (int_kv(NAMESPACE, 7), AttributeValue::Int(7)),
        ] {
            let trace = translate_with_workload_tags(
                v1_settings(),
                ContainerTagPromotion::Off,
                &["kube_namespace:W"],
                vec![],
                vec![span_attribute],
            );
            assert_eq!(trace.spans()[0].attributes.get(NAMESPACE), Some(&expected));
        }
    }

    #[test]
    fn translate_spans_v1_fills_unified_service_tags_only_when_absent() {
        const TAGS: [&str; 3] = ["service:work-svc", "env:work-env", "version:work-ver"];
        let sender = |service: &str, env_key: &str, env: &str, version: &str| {
            vec![
                string_kv("service.name", service),
                string_kv(env_key, env),
                string_kv("service.version", version),
            ]
        };
        // Each case has the span's service, `env` and `version`, and then the environment of the payload.
        let cases = [
            (
                "absent",
                vec![],
                ("work-svc", Some("work-env"), Some("work-ver"), "work-env"),
            ),
            (
                "set",
                sender("sent-svc", "deployment.environment", "sent-env", "sent-ver"),
                ("sent-svc", Some("sent-env"), Some("sent-ver"), "sent-env"),
            ),
            (
                "set, with the current environment key",
                sender("sent-svc", "deployment.environment.name", "sent-env", "sent-ver"),
                ("sent-svc", Some("sent-env"), Some("sent-ver"), "sent-env"),
            ),
            (
                "empty",
                sender("", "deployment.environment", "", ""),
                ("otlpresourcenoservicename", None, None, "none"),
            ),
        ];
        for promotion in PROMOTIONS {
            for (case, resource_attributes, (service, env, version, payload_env)) in cases.clone() {
                let trace = translate_with_workload_tags(v1_settings(), promotion, &TAGS, resource_attributes, vec![]);
                let context = format!("{promotion:?}, {case}");
                assert_eq!(trace.spans()[0].service(), service, "{context}");
                assert_eq!(span_attr(&trace, "env").as_deref(), env, "{context}");
                assert_eq!(span_attr(&trace, "version").as_deref(), version, "{context}");
                assert_eq!(trace.payload.env, payload_env, "{context}");
                assert_eq!(span_attr(&trace, "service"), None, "{context}");
                assert_eq!(span_attr(&trace, "datadog.container.tag.service"), None, "{context}");
            }
        }
    }

    #[test]
    fn translate_spans_v1_reads_payload_values_after_enrichment() {
        let trace = translate_with_workload_tags(
            v1_settings(),
            ContainerTagPromotion::Off,
            &[
                "host:work-host",
                "container.id:work-container",
                "telemetry.sdk.language:work-lang",
                "telemetry.sdk.version:9.9.9",
            ],
            vec![
                string_kv("host.name", "sent-host"),
                string_kv(TELEMETRY_SDK_LANGUAGE, "go"),
                string_kv(TELEMETRY_SDK_VERSION, "1.2.3"),
            ],
            vec![],
        );
        assert_eq!(trace.payload.hostname, "work-host");
        assert_eq!(trace.payload.container_id, "work-container");
        assert_eq!(trace.payload.language_name, "work-lang");
        assert_eq!(trace.payload.tracer_version, "9.9.9");
    }

    #[test]
    fn translate_spans_keeps_known_workload_tags_off_spans_on_the_default_path() {
        for promotion in PROMOTIONS {
            let trace = translate_with_workload_tags(
                translator_config(),
                promotion,
                &["kube_namespace:payments", "datadog.container.tag.squad:blue"],
                vec![],
                vec![],
            );
            assert_eq!(span_attr(&trace, "kube_namespace"), None, "{promotion:?}");
            assert_eq!(span_attr(&trace, "datadog.container.tag.squad"), None, "{promotion:?}");
            assert_eq!(
                resolved_container_tags(&trace),
                ["container_id:abc123", "kube_namespace:payments", "squad:blue"],
                "{promotion:?}"
            );
        }
    }

    #[test]
    fn translate_spans_copies_known_workload_tags_on_the_legacy_tags_path() {
        for promotion in PROMOTIONS {
            let settings = OtlpTracesSettings {
                disable_otlp_container_tags_v2: true,
                ..translator_config()
            };
            let trace = translate_with_workload_tags(
                settings,
                promotion,
                &["kube_namespace:payments", "datadog.container.tag.squad:blue"],
                vec![],
                vec![],
            );
            assert_eq!(
                span_attr(&trace, "kube_namespace").as_deref(),
                Some("payments"),
                "{promotion:?}"
            );
            assert_eq!(
                span_attr(&trace, "datadog.container.tag.squad").as_deref(),
                Some("blue"),
                "{promotion:?}"
            );
        }
    }
}
