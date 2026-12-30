#![allow(dead_code)]

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::vec::IntoIter;

use ddsketch::DDSketch;
use otlp_protos::opentelemetry::proto::common::v1::KeyValue as OtlpKeyValue;
use otlp_protos::opentelemetry::proto::metrics::v1::{
    metric::Data as OtlpMetricData, AggregationTemporality, Metric as OtlpMetric,
    ResourceMetrics as OtlpResourceMetrics,
};
use saluki_common::collections::FastHashSet;
use saluki_common::rate::TokenBucket;
use saluki_core::data_model::{
    event::{
        metric::{context::ContextResolver, Metric, MetricMetadata, MetricOrigin, MetricValues},
        Event,
    },
    tags::{SharedTagSet, TagSet},
};
use saluki_error::{ErrorContext as _, GenericError};
use stringtheory::MetaString;
use tracing::{debug, trace, warn};

use self::runtime::{
    map_gauge_runtime_metric_with_attributes, map_histogram_runtime_metric_with_attributes,
    map_sum_runtime_metric_with_attributes,
};
use super::cache::PointsCache;
use super::config::{CumulativeMonotonicMode, InitialCumulativeMonotonicValue, OtlpMetricsTranslatorConfig};
use super::dimensions::Dimensions;
use super::internal::{instrumentationlibrary, instrumentationscope};
use super::origin::product_detail_from_scope;
use super::remap;
use super::runtime_metrics::{RUNTIME_METRICS_MAPPINGS, RUNTIME_METRIC_PREFIX_LANGUAGE_MAP};
use super::telemetry::OtlpMetricsTranslatorMetrics;
use crate::common::otlp::attributes::translator::AttributeTranslator;
use crate::common::otlp::attributes::ResourceAttributeTagMode;
use crate::common::otlp::infra_attributes::{process_tags, CustomTags};
use crate::common::otlp::origin::OtlpOriginTagResolver;
use crate::common::otlp::source::{is_gcp_serverless, resolve_source_from_attributes};
use crate::common::otlp::util::{Source, SourceKind};
use crate::sources::otlp::debug_output::count_data_points;
use crate::sources::otlp::Metrics;

mod exponential_histogram;
mod go_float;
mod histogram;
mod metric_type;
use self::metric_type::MetricTypeOverrideWarnLimiters;
mod monotonic;
mod number;
mod runtime;
mod sketch;
mod summary;
mod usage_beacons;

/// Whether OpenTelemetry runtime metrics are remapped to their Datadog-conventional names.
///
/// It also gates the runtime language detection behind the `datadog.agent.otlp.runtime_metrics` usage beacon.
const RUNTIME_REMAPPING_ENABLED: bool = false;

// The exponential histogram observation-limit warning fires for sender-chosen metric names, so it is rate-limited
// to at most one per 10 seconds instead of tracked per name.
const EXPHIST_OBSERVATION_LIMIT_WARN_RATE: f64 = 0.1;
const EXPHIST_OBSERVATION_LIMIT_WARN_BURST: usize = 1;

// Metric type override warnings are rate-limited for the same reason.
const METRIC_TYPE_OVERRIDE_WARN_RATE: f64 = 0.1;
const METRIC_TYPE_OVERRIDE_WARN_BURST: usize = 1;

// The context resolve warning fires for sender-chosen metric names, so it is rate-limited for the same reason.
const CONTEXT_RESOLVE_WARN_RATE: f64 = 0.1;
const CONTEXT_RESOLVE_WARN_BURST: usize = 1;

/// The name of the Agent's APM stats payload metric (`keyStatsPayload`): a Sum that carries APM stats in a bytes
/// attribute of the same name. The Agent's OTLP ingest discards such a Sum without sending a series.
const APM_STATS_PAYLOAD_METRIC_NAME: &str = "dd.internal.stats.payload";

#[derive(Clone, Copy, Debug, PartialEq)]
enum DataType {
    Gauge,
    Count,
    Rate,
}

struct TranslationContext<'a> {
    resource_attributes: &'a [OtlpKeyValue],
    metrics: &'a Metrics,
}

/// A translator for converting OTLP metrics into Saluki `Event::Metric`s.
pub struct OtlpMetricsTranslator {
    config: OtlpMetricsTranslatorConfig,
    default_hostname: MetaString,
    context_resolver: ContextResolver,
    origin_tag_resolver: OtlpOriginTagResolver,
    prev_pts: PointsCache,
    process_start_time_ns: u64, // Used for initial value consumption.
    attribute_translator: AttributeTranslator,
    // Rate limiter for metric type override warnings, which fire for sender-chosen metric names.
    metric_type_override_warns: MetricTypeOverrideWarnLimiters,
    // Rate limiter for the exponential histogram observation-limit warning, which fires for sender-chosen
    // metric names.
    exphist_observation_limit_warns: TokenBucket,
    // Rate limiter for the warning about points dropped because their context could not be resolved.
    context_resolve_warns: TokenBucket,
    // Configured tags (`otlp_config.metrics.tags`) added to every emitted metric.
    metric_tags: SharedTagSet,
    // Self-telemetry for translation errors, dropped points, and processing latency.
    translator_metrics: OtlpMetricsTranslatorMetrics,
}

fn infer_delta_interval(start_ts: u64, ts: u64) -> i64 {
    if start_ts == 0 || start_ts > ts {
        return 0;
    }
    // Convert OTLP nanosecond timestamps to seconds because Datadog interval inference operates on whole-second intervals.
    let delta = (ts - start_ts) as f64 / 1e9;
    let rounded_delta = f64::round(delta);

    if f64::abs(rounded_delta - delta) < 0.05 {
        return rounded_delta as i64;
    }
    0
}

/// Checks if a metric value is `NaN` or `Infinity`.
fn is_skippable(value: f64) -> bool {
    value.is_nan() || value.is_infinite()
}

impl OtlpMetricsTranslator {
    /// Creates an `OtlpMetricsTranslator` from the given configuration, context resolver, and
    /// configured metric tags.
    pub fn new(
        config: OtlpMetricsTranslatorConfig, default_hostname: MetaString, context_resolver: ContextResolver,
        origin_tag_resolver: OtlpOriginTagResolver, metric_tags: SharedTagSet,
        translator_metrics: OtlpMetricsTranslatorMetrics,
    ) -> Result<Self, GenericError> {
        config
            .validate()
            .error_context("Failed to validate OTLP metrics translator configuration.")?;

        let process_start_time_ns = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64;

        Ok(Self {
            config,
            default_hostname,
            context_resolver,
            origin_tag_resolver,
            prev_pts: PointsCache::from_config(config),
            process_start_time_ns,
            attribute_translator: AttributeTranslator::new(),
            metric_type_override_warns: MetricTypeOverrideWarnLimiters::new(
                METRIC_TYPE_OVERRIDE_WARN_RATE,
                METRIC_TYPE_OVERRIDE_WARN_BURST,
            ),
            exphist_observation_limit_warns: TokenBucket::new(
                EXPHIST_OBSERVATION_LIMIT_WARN_RATE,
                EXPHIST_OBSERVATION_LIMIT_WARN_BURST,
            ),
            context_resolve_warns: TokenBucket::new(CONTEXT_RESOLVE_WARN_RATE, CONTEXT_RESOLVE_WARN_BURST),
            metric_tags,
            translator_metrics,
        })
    }

    /// Translates a batch of OTLP `ResourceMetrics` into Saluki `Event`s.
    /// This is the Rust equivalent of the Go `MapMetrics` function.
    ///
    /// Returns the translated events and the set of runtime languages detected from metric names
    /// in this `ResourceMetrics`. Languages are detected only while runtime metrics are remapped, as in
    /// the Agent.
    ///
    /// Every data point of the resource is counted as received in `metrics`, before translation, including points
    /// that are dropped. Copies made by remapping are not counted.
    ///
    /// The processing duration is recorded on the translator's latency histogram regardless of whether the
    /// translation succeeds or fails, so the histogram captures the full distribution of processing times.
    pub fn translate_metrics(
        &mut self, resource_metrics: OtlpResourceMetrics, metrics: &Metrics,
    ) -> Result<(IntoIter<Event>, FastHashSet<&'static str>), GenericError> {
        let start = Instant::now();
        let result = self.translate_metrics_inner(resource_metrics, metrics);
        self.translator_metrics
            .processing_duration()
            .record(start.elapsed().as_secs_f64());
        if result.is_err() {
            self.translator_metrics.errors_translate().increment(1);
        }
        result
    }

    fn translate_metrics_inner(
        &mut self, resource_metrics: OtlpResourceMetrics, metrics: &Metrics,
    ) -> Result<(IntoIter<Event>, FastHashSet<&'static str>), GenericError> {
        let mut events = Vec::new();
        let mut detected_languages = FastHashSet::default();
        let mut resource = resource_metrics.resource.unwrap_or_default();
        // The entity and global tags become resource attributes, as in the Agent's infra attributes processor. The
        // attribute translation below then turns them into tags, together with the attributes of the sender.
        process_tags(
            &mut resource.attributes,
            &self.origin_tag_resolver,
            self.config.tag_cardinality,
            CustomTags::Attributes(self.config.container_tag_promotion),
        );
        let source = resolve_source_from_attributes(&resource.attributes);

        let resource_tag_mode = if self.config.resource_attributes_as_tags {
            ResourceAttributeTagMode::All
        } else {
            ResourceAttributeTagMode::Mapped
        };
        let resource_attribute_tags = self
            .attribute_translator
            .tags_from_attributes(&resource.attributes, resource_tag_mode);

        // Combine configured and resource-derived tags once per resource, then reuse them for every
        // instrumentation scope.
        let mut resource_tags = self.metric_tags.clone();
        resource_tags.extend_from_shared(&resource_attribute_tags);

        // An empty hostname stays empty rather than falling back to the default host, as in the Agent's
        // `MapMetrics`. Logs instead treat it as missing and fall back to the record's `host.name`.
        let host = match source {
            Some(Source {
                kind: SourceKind::Hostname,
                identifier,
            }) => Some(MetaString::from(identifier)),
            Some(_) => None,
            // A Cloud Run or Cloud Functions resource without a complete identity has no host.
            None if is_gcp_serverless(&resource.attributes) => None,
            None => Some(self.default_hostname.clone()),
        };

        for scope_metrics in resource_metrics.scope_metrics {
            let scope_tags = {
                let mut tags = TagSet::default();

                if self.config.instrumentation_scope_metadata_as_tags {
                    // Always add instrumentation scope tags, even if scope is `None`
                    // to match the datadog agent's behavior which adds "n/a" values
                    let scope_tags = match &scope_metrics.scope {
                        Some(scope) => instrumentationscope::tags_from_instrumentation_scope_metadata(scope),
                        None => instrumentationscope::tags_from_empty_instrumentation_scope(),
                    };
                    for tag in scope_tags {
                        tags.insert_tag(tag);
                    }
                } else if self.config.instrumentation_library_metadata_as_tags {
                    if let Some(scope) = &scope_metrics.scope {
                        for tag in instrumentationlibrary::tags_from_instrumentation_library_metadata(scope) {
                            tags.insert_tag(tag);
                        }
                    }
                }

                tags.into_shared()
            };

            let mut tags = resource_tags.clone();
            tags.extend_from_shared(&scope_tags);

            let scope_name = scope_metrics.scope.as_ref().map_or("", |scope| scope.name.as_str());
            let origin_product_detail = product_detail_from_scope(scope_name);

            let mut new_metrics: Vec<OtlpMetric> = Vec::new();
            for mut metric in scope_metrics.metrics {
                metrics.metrics_received().increment(count_data_points(&metric) as u64);

                // The Agent reads such a Sum as an APM stats payload, and its OTLP ingest discards it.
                if metric.name == APM_STATS_PAYLOAD_METRIC_NAME {
                    if let Some(OtlpMetricData::Sum(sum)) = &metric.data {
                        self.translator_metrics
                            .dropped_apm_stats_payload()
                            .increment(sum.data_points.len() as u64);
                        continue;
                    }
                }

                if let Some(mappings) = RUNTIME_METRICS_MAPPINGS.get(metric.name.as_str()) {
                    if RUNTIME_REMAPPING_ENABLED {
                        // As in the Agent, languages are detected only for runtime metrics that are remapped, so no
                        // `datadog.agent.otlp.runtime_metrics` beacon is sent while the remapping is off.
                        for (prefix, language) in RUNTIME_METRIC_PREFIX_LANGUAGE_MAP.iter() {
                            if metric.name.starts_with(prefix) {
                                detected_languages.insert(*language);
                            }
                        }

                        for mapping in mappings {
                            if mapping.attributes.is_empty() {
                                // If there are no attributes to match, just duplicate the metric with the new name.
                                let mut new_metric = metric.clone();
                                new_metric.name = mapping.mapped_name.to_string();
                                new_metrics.push(new_metric);
                                break;
                            }
                            if let Some(ref data) = metric.data {
                                match data {
                                    OtlpMetricData::Sum(_) => {
                                        map_sum_runtime_metric_with_attributes(&metric, &mut new_metrics, mapping);
                                    }
                                    OtlpMetricData::Gauge(_) => {
                                        map_gauge_runtime_metric_with_attributes(&metric, &mut new_metrics, mapping);
                                    }
                                    OtlpMetricData::Histogram(_) => {
                                        map_histogram_runtime_metric_with_attributes(
                                            &metric,
                                            &mut new_metrics,
                                            mapping,
                                        );
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }

                if self.config.with_remapping {
                    remap::remap_metrics(&mut new_metrics, &metric);
                }

                if self.config.with_otel_prefix {
                    remap::rename_metric(&mut metric);
                }

                let mut translated_events = self.map_to_dd_format(
                    metric,
                    &tags,
                    host.clone(),
                    origin_product_detail,
                    &resource.attributes,
                    metrics,
                );
                events.append(&mut translated_events);
            }

            for metric in new_metrics {
                let mut translated_events = self.map_to_dd_format(
                    metric,
                    &tags,
                    host.clone(),
                    origin_product_detail,
                    &resource.attributes,
                    metrics,
                );
                events.append(&mut translated_events);
            }
        }

        Ok((events.into_iter(), detected_languages))
    }

    /// Creates a new `OtlpMetricsTranslator` for tests.
    #[cfg(test)]
    pub fn for_tests() -> OtlpMetricsTranslator {
        Self::for_tests_with_translator_metrics(OtlpMetricsTranslatorMetrics::for_tests())
    }

    /// Creates a new `OtlpMetricsTranslator` for tests with the given translator telemetry.
    #[cfg(test)]
    pub fn for_tests_with_translator_metrics(
        translator_metrics: OtlpMetricsTranslatorMetrics,
    ) -> OtlpMetricsTranslator {
        let process_start_time_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("System time is before the UNIX epoch, this should not happen.")
            .as_nanos() as u64;

        OtlpMetricsTranslator {
            config: OtlpMetricsTranslatorConfig::for_tests(),
            default_hostname: MetaString::from_static("default-host"),
            context_resolver: saluki_core::data_model::event::metric::context::ContextResolverBuilder::for_tests()
                .build(),
            origin_tag_resolver: OtlpOriginTagResolver::new(std::sync::Arc::new(
                saluki_env::workload::providers::NoopWorkloadProvider,
            )),
            prev_pts: PointsCache::for_tests(),
            process_start_time_ns,
            attribute_translator: AttributeTranslator::new(),
            metric_type_override_warns: MetricTypeOverrideWarnLimiters::new(
                METRIC_TYPE_OVERRIDE_WARN_RATE,
                METRIC_TYPE_OVERRIDE_WARN_BURST,
            ),
            exphist_observation_limit_warns: TokenBucket::new(
                EXPHIST_OBSERVATION_LIMIT_WARN_RATE,
                EXPHIST_OBSERVATION_LIMIT_WARN_BURST,
            ),
            context_resolve_warns: TokenBucket::new(CONTEXT_RESOLVE_WARN_RATE, CONTEXT_RESOLVE_WARN_BURST),
            metric_tags: SharedTagSet::default(),
            translator_metrics,
        }
    }

    /// Translates a single OTLP `Metric` into a collection of Saluki `Event`s.
    fn map_to_dd_format(
        &mut self, metric: OtlpMetric, attribute_tags: &SharedTagSet, host: Option<MetaString>,
        origin_product_detail: u32, resource_attributes: &[OtlpKeyValue], metrics: &Metrics,
    ) -> Vec<Event> {
        let origin_id = self.attribute_translator.origin_id_from_attributes(resource_attributes);
        let base_dims = Dimensions {
            name: metric.name,
            tags: attribute_tags.clone(),
            host,
            origin_id,
            origin_product_detail,
        };

        let context = TranslationContext {
            resource_attributes,
            metrics,
        };

        if let Some(data) = metric.data {
            match data {
                OtlpMetricData::Gauge(gauge) => {
                    self.map_number_metrics(base_dims, gauge.data_points, DataType::Gauge, &context)
                }
                OtlpMetricData::Sum(sum) => match AggregationTemporality::try_from(sum.aggregation_temporality) {
                    Ok(AggregationTemporality::Cumulative) => {
                        if sum.is_monotonic {
                            match self.config.cumulative_monotonic_mode {
                                CumulativeMonotonicMode::ToDelta => {
                                    self.map_number_monotonic_metrics(base_dims, sum.data_points, &context)
                                }
                                CumulativeMonotonicMode::RawValue => {
                                    self.map_number_metrics(base_dims, sum.data_points, DataType::Gauge, &context)
                                }
                            }
                        } else {
                            // Cumulative non-monotonic sums are handled as gauges.
                            self.map_number_metrics(base_dims, sum.data_points, DataType::Gauge, &context)
                        }
                    }
                    Ok(AggregationTemporality::Delta) => {
                        self.map_number_metrics(base_dims, sum.data_points, DataType::Count, &context)
                    }
                    _ => {
                        warn!(
                            metric_name = base_dims.name,
                            temporality = sum.aggregation_temporality,
                            "Unsupported or unknown aggregation temporality for Sum metric."
                        );
                        self.translator_metrics
                            .dropped_unsupported_temporality()
                            .increment(sum.data_points.len() as u64);
                        Vec::new()
                    }
                },
                OtlpMetricData::Histogram(histogram) => {
                    match AggregationTemporality::try_from(histogram.aggregation_temporality) {
                        Ok(AggregationTemporality::Cumulative) => {
                            self.map_histogram_metrics(base_dims, histogram.data_points, false, &context)
                        }
                        Ok(AggregationTemporality::Delta) => {
                            self.map_histogram_metrics(base_dims, histogram.data_points, true, &context)
                        }
                        _ => {
                            warn!(
                                metric_name = base_dims.name,
                                temporality = histogram.aggregation_temporality,
                                "Unsupported or unknown aggregation temporality for Histogram metric."
                            );
                            self.translator_metrics
                                .dropped_unsupported_temporality()
                                .increment(histogram.data_points.len() as u64);
                            Vec::new()
                        }
                    }
                }
                OtlpMetricData::Summary(summary) => self.map_summary_metrics(base_dims, summary.data_points, &context),
                OtlpMetricData::ExponentialHistogram(exponential_histogram) => {
                    match AggregationTemporality::try_from(exponential_histogram.aggregation_temporality) {
                        Ok(AggregationTemporality::Delta) => self.map_exponential_histogram_metrics(
                            base_dims,
                            exponential_histogram.data_points,
                            true,
                            &context,
                        ),
                        _ => {
                            debug!(
                                metric_name = base_dims.name,
                                temporality = exponential_histogram.aggregation_temporality,
                                "Unknown or unsupported aggregation temporality"
                            );
                            self.translator_metrics
                                .dropped_unsupported_temporality()
                                .increment(exponential_histogram.data_points.len() as u64);
                            Vec::new()
                        }
                    }
                }
            }
        } else {
            Vec::new()
        }
    }

    /// Centralized helper to create a metric event and push it to the events vector.
    /// TODO: how do we handle timestamp, hostname?
    fn record_metric_event(
        &mut self, dims: &Dimensions, value: f64, timestamp_ns: u64, data_type: DataType, events: &mut Vec<Event>,
    ) {
        match self
            .context_resolver
            .resolve_with_optional_host(&dims.name, dims.host.as_deref(), &dims.tags, None)
        {
            Some(resolved_context) => {
                let timestamp_s = timestamp_ns / 1_000_000_000;
                let values = match data_type {
                    DataType::Gauge => MetricValues::gauge((timestamp_s, value)),
                    DataType::Count => MetricValues::counter((timestamp_s, value)),
                    DataType::Rate => MetricValues::rate((timestamp_s, value), Duration::ZERO),
                };

                let metadata = MetricMetadata::default().with_origin(MetricOrigin::otlp(dims.origin_product_detail));
                let metric = Metric::from_parts(resolved_context, values, metadata);
                events.push(Event::Metric(metric));
            }
            None => self.record_context_resolve_failure(&dims.name),
        }
    }

    fn record_sketch_event(
        &mut self, dims: &Dimensions, sketch: DDSketch, timestamp_ns: u64, events: &mut Vec<Event>, interval: i64,
    ) {
        match self
            .context_resolver
            .resolve_with_optional_host(&dims.name, dims.host.as_deref(), &dims.tags, None)
        {
            Some(resolved_context) => {
                if interval != 0 {
                    trace!(
                        metric = %dims.name,
                        interval,
                        "Inferred delta interval for OTLP metric."
                    );
                }
                let timestamp_s = timestamp_ns / 1_000_000_000;
                let values = MetricValues::distribution((timestamp_s, sketch));
                let metadata = MetricMetadata::default().with_origin(MetricOrigin::otlp(dims.origin_product_detail));
                let metric = Metric::from_parts(resolved_context, values, metadata);
                events.push(Event::Metric(metric));
            }
            None => self.record_context_resolve_failure(&dims.name),
        }
    }

    /// Counts an event dropped because its context could not be resolved, and warns at a limited rate.
    fn record_context_resolve_failure(&mut self, name: &str) {
        self.translator_metrics.dropped_context_resolve().increment(1);
        if self.context_resolve_warns.allow() {
            warn!(
                metric_name = name,
                "Dropping OTLP metric points whose context could not be resolved: the context interner is full and \
                 the context resolver doesn't allow heap allocations. This warning is rate-limited."
            );
        }
    }

    /// Determines if the initial value of a cumulative monotonic metric should be consumed.
    fn should_consume_initial_value(&self, start_ts: u64, ts: u64) -> bool {
        match self.config.initial_cumulative_monotonic_value {
            InitialCumulativeMonotonicValue::Auto => {
                // We report the first value if the time series started after the translator process started.
                self.process_start_time_ns < start_ts && start_ts != ts
            }
            InitialCumulativeMonotonicValue::Keep => true,
            InitialCumulativeMonotonicValue::Drop => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;
    use std::sync::Arc;

    use otlp_protos::opentelemetry::proto::common::v1::{
        any_value::Value as OtlpAnyValueKind, AnyValue as OtlpAnyValue, InstrumentationScope,
    };
    use otlp_protos::opentelemetry::proto::metrics::v1::{
        number_data_point::Value as OtlpNumberDataPointValue, summary_data_point::ValueAtQuantile, Gauge,
        HistogramDataPoint as OtlpHistogramDataPoint, NumberDataPoint as OtlpNumberDataPoint, ScopeMetrics, Sum,
        Summary, SummaryDataPoint as OtlpSummaryDataPoint,
    };
    use saluki_core::data_model::{
        event::metric::context::ContextResolverBuilder, origin::OriginTagCardinality, tags::BorrowedTag,
    };
    use saluki_env::workload::{providers::TestWorkloadProvider, EntityId};

    use super::*;
    use crate::common::otlp::infra_attributes::ContainerTagPromotion;
    use crate::sources::otlp::metrics::config::{HistogramMode, OtlpMetricsSettings};
    use crate::sources::otlp::tests::metrics_settings;

    // Fixtures shared with the submodules' own test modules.
    pub(super) fn nanos_from_seconds(s: u64) -> u64 {
        s * 1_000_000_000
    }

    pub(super) fn string_attribute(key: &str, value: &str) -> OtlpKeyValue {
        OtlpKeyValue {
            key: key.to_string(),
            value: Some(otlp_protos::opentelemetry::proto::common::v1::AnyValue {
                value: Some(
                    otlp_protos::opentelemetry::proto::common::v1::any_value::Value::StringValue(value.to_string()),
                ),
            }),
        }
    }

    pub(super) fn distribution_sketch(metric: &Metric) -> &DDSketch {
        match metric.values() {
            MetricValues::Distribution(points) => {
                points
                    .into_iter()
                    .next()
                    .expect("distribution should carry one sketch point")
                    .1
            }
            _ => panic!("expected a distribution metric"),
        }
    }

    /// The value of the only point of the scalar metric `metric`.
    pub(super) fn scalar_value(metric: &Metric) -> f64 {
        match metric.values() {
            MetricValues::Counter(points) | MetricValues::Gauge(points) => {
                let mut points = points.into_iter();
                let (_, value) = points.next().expect("scalar metric should carry one point");
                assert!(points.next().is_none(), "scalar metric should carry one point");
                value
            }
            other => panic!("expected a counter or a gauge, got {:?}", other),
        }
    }

    pub(super) fn resource_metrics_with_metric(metric: OtlpMetric) -> OtlpResourceMetrics {
        OtlpResourceMetrics {
            resource: None,
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![metric],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    pub(super) fn metric_by_name<'a>(events: &'a [Event], name: &str) -> &'a Metric {
        events
            .iter()
            .filter_map(|e| e.try_as_metric())
            .find(|m| m.context().name() == name)
            .unwrap_or_else(|| panic!("no metric named {name}"))
    }

    pub(super) fn gauge_metric_named(name: &str) -> OtlpMetric {
        OtlpMetric {
            name: name.to_string(),
            data: Some(OtlpMetricData::Gauge(Gauge {
                data_points: vec![OtlpNumberDataPoint {
                    value: Some(OtlpNumberDataPointValue::AsInt(1)),
                    time_unix_nano: nanos_from_seconds(1),
                    ..Default::default()
                }],
            })),
            ..Default::default()
        }
    }

    fn single_gauge_resource_metrics(resource_host: Option<&str>) -> OtlpResourceMetrics {
        let resource = resource_host.map(|host| otlp_protos::opentelemetry::proto::resource::v1::Resource {
            attributes: vec![OtlpKeyValue {
                key: "host.name".to_string(),
                value: Some(otlp_protos::opentelemetry::proto::common::v1::AnyValue {
                    value: Some(
                        otlp_protos::opentelemetry::proto::common::v1::any_value::Value::StringValue(host.to_string()),
                    ),
                }),
            }],
            ..Default::default()
        });

        OtlpResourceMetrics {
            resource,
            scope_metrics: vec![otlp_protos::opentelemetry::proto::metrics::v1::ScopeMetrics {
                metrics: vec![OtlpMetric {
                    name: "otlp.host.metric".to_string(),
                    data: Some(OtlpMetricData::Gauge(
                        otlp_protos::opentelemetry::proto::metrics::v1::Gauge {
                            data_points: vec![OtlpNumberDataPoint {
                                value: Some(OtlpNumberDataPointValue::AsDouble(1.0)),
                                time_unix_nano: nanos_from_seconds(1),
                                ..Default::default()
                            }],
                        },
                    )),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn translate_metrics_uses_default_host_when_resource_host_is_unset() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();

        let (events_iter, _) = translator
            .translate_metrics(single_gauge_resource_metrics(None), &metrics)
            .expect("translation should succeed");
        let events = events_iter.collect::<Vec<_>>();

        let metric = events[0].try_as_metric().expect("metric event");
        assert_eq!(metric.context().host(), Some("default-host"));
    }

    #[test]
    fn translate_metrics_preserves_resource_host() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();

        let (events_iter, _) = translator
            .translate_metrics(single_gauge_resource_metrics(Some("resource-host")), &metrics)
            .expect("translation should succeed");
        let events = events_iter.collect::<Vec<_>>();

        let metric = events[0].try_as_metric().expect("metric event");
        assert_eq!(metric.context().host(), Some("resource-host"));
    }

    // A context resolver with a full interner and no heap allocations cannot resolve the context of a point whose name
    // does not fit. The translator then drops the point. The test uses noop counters, so it checks the events only;
    // `translate_metrics_counts_a_point_whose_context_does_not_fit_as_dropped` checks the counters.
    #[test]
    fn translate_metrics_drops_a_point_whose_context_does_not_fit_when_the_heap_is_not_allowed() {
        // A name longer than a `MetaString` stores inline, so that the resolver must intern it or allocate it. The
        // interner of the test resolver holds one byte.
        let name = "otlp.context.resolver.limit.gauge";
        let metrics = Metrics::for_tests();
        let translated = |translator: &mut OtlpMetricsTranslator| {
            let (events, _) = translator
                .translate_metrics(resource_metrics_with_metric(gauge_metric_named(name)), &metrics)
                .expect("translation should succeed");
            events.collect::<Vec<_>>()
        };

        let mut without_heap = OtlpMetricsTranslator::for_tests();
        without_heap.context_resolver = ContextResolverBuilder::for_tests().with_heap_allocations(false).build();
        assert!(translated(&mut without_heap).is_empty());

        let events = translated(&mut OtlpMetricsTranslator::for_tests());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].try_as_metric().expect("metric event").context().name(), name);
    }

    #[test]
    fn translate_metrics_truncates_nanosecond_timestamps_to_whole_seconds() {
        // One nanosecond below the next second. Rounding would give 1_700_000_001.
        const TIME_UNIX_NANO: u64 = 1_700_000_000_999_999_999;
        const TIMESTAMP: u64 = 1_700_000_000;

        let gauge = OtlpMetric {
            name: "otlp.truncated.gauge".to_string(),
            data: Some(OtlpMetricData::Gauge(Gauge {
                data_points: vec![OtlpNumberDataPoint {
                    value: Some(OtlpNumberDataPointValue::AsDouble(1.0)),
                    time_unix_nano: TIME_UNIX_NANO,
                    ..Default::default()
                }],
            })),
            ..Default::default()
        };
        let histogram = OtlpMetric {
            name: "otlp.truncated.histogram".to_string(),
            data: Some(OtlpMetricData::Histogram(
                otlp_protos::opentelemetry::proto::metrics::v1::Histogram {
                    aggregation_temporality: AggregationTemporality::Delta as i32,
                    data_points: vec![OtlpHistogramDataPoint {
                        count: 6,
                        sum: Some(23.5),
                        bucket_counts: vec![1, 2, 3],
                        explicit_bounds: vec![1.0, 10.0],
                        time_unix_nano: TIME_UNIX_NANO,
                        ..Default::default()
                    }],
                },
            )),
            ..Default::default()
        };
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();

        let resource_metrics = OtlpResourceMetrics {
            resource: None,
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![gauge, histogram],
                ..Default::default()
            }],
            ..Default::default()
        };
        let (events_iter, _) = translator
            .translate_metrics(resource_metrics, &metrics)
            .expect("translation should succeed");
        let events = events_iter.collect::<Vec<_>>();

        assert_eq!(
            metric_by_name(&events, "otlp.truncated.gauge").values(),
            &MetricValues::gauge((TIMESTAMP, 1.0))
        );
        let MetricValues::Distribution(points) = metric_by_name(&events, "otlp.truncated.histogram").values() else {
            panic!("a histogram should produce a distribution");
        };
        let timestamps: Vec<_> = points.into_iter().map(|(timestamp, _)| timestamp).collect();
        assert_eq!(timestamps, [NonZeroU64::new(TIMESTAMP)]);
    }

    /// A named host resolution case: the resource attributes and the expected metric host.
    type HostCase = (&'static str, Vec<(&'static str, String)>, Option<&'static str>);

    #[test]
    fn translate_metrics_resolves_the_host_of_serverless_resources() {
        let azure = |platform: &str| {
            vec![
                ("cloud.platform", platform.to_string()),
                ("service.name", "app".to_string()),
                ("cloud.account.id", "sub".to_string()),
                ("azure.resource_group.name", "rg".to_string()),
                ("host.name", "resource-host".to_string()),
            ]
        };
        let cases: Vec<HostCase> = vec![
            ("Azure App Service", azure("azure.app_service"), None),
            ("Azure Functions", azure("azure.functions"), None),
            (
                "Azure Container Apps without an identity falls back to the resource host",
                vec![
                    ("cloud.platform", "azure.container_apps".to_string()),
                    ("host.name", "resource-host".to_string()),
                ],
                Some("resource-host"),
            ),
            (
                "incomplete Azure Functions falls back to the resource host",
                azure("azure.functions")
                    .into_iter()
                    .filter(|(key, _)| *key != "azure.resource_group.name")
                    .collect(),
                Some("resource-host"),
            ),
            (
                "incomplete Cloud Run has no host",
                vec![
                    ("cloud.platform", "gcp_cloud_run".to_string()),
                    ("host.name", "resource-host".to_string()),
                ],
                None,
            ),
            (
                "incomplete Cloud Run doesn't fall back to the default host",
                vec![("cloud.platform", "gcp_cloud_run".to_string())],
                None,
            ),
            (
                "an unknown platform falls back to the default host",
                vec![("cloud.platform", "other".to_string())],
                Some("default-host"),
            ),
        ];

        for (name, attributes, expected) in cases {
            let metrics = Metrics::for_tests();
            let mut translator = OtlpMetricsTranslator::for_tests();
            let mut resource_metrics = single_gauge_resource_metrics(None);
            resource_metrics.resource = Some(otlp_protos::opentelemetry::proto::resource::v1::Resource {
                attributes: attributes
                    .into_iter()
                    .map(|(key, value)| OtlpKeyValue {
                        key: key.to_string(),
                        value: Some(otlp_protos::opentelemetry::proto::common::v1::AnyValue {
                            value: Some(
                                otlp_protos::opentelemetry::proto::common::v1::any_value::Value::StringValue(value),
                            ),
                        }),
                    })
                    .collect(),
                ..Default::default()
            });

            let (events_iter, _) = translator
                .translate_metrics(resource_metrics, &metrics)
                .expect("translation should succeed");
            let events = events_iter.collect::<Vec<_>>();
            let metric = events[0].try_as_metric().expect("metric event");
            assert_eq!(metric.context().host(), expected, "{name}");
        }
    }

    #[test]
    fn translate_metrics_leaves_fargate_resource_host_unset() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        let mut resource_metrics = single_gauge_resource_metrics(None);
        resource_metrics.resource = Some(otlp_protos::opentelemetry::proto::resource::v1::Resource {
            attributes: [
                ("aws.ecs.launchtype", "fargate"),
                ("aws.ecs.task.arn", "arn:aws:ecs:region:account:task/task-id"),
            ]
            .into_iter()
            .map(|(key, value)| OtlpKeyValue {
                key: key.to_string(),
                value: Some(otlp_protos::opentelemetry::proto::common::v1::AnyValue {
                    value: Some(
                        otlp_protos::opentelemetry::proto::common::v1::any_value::Value::StringValue(value.to_string()),
                    ),
                }),
            })
            .collect(),
            ..Default::default()
        });

        let (events_iter, _) = translator
            .translate_metrics(resource_metrics, &metrics)
            .expect("translation should succeed");
        let events = events_iter.collect::<Vec<_>>();

        let metric = events[0].try_as_metric().expect("metric event");
        assert_eq!(metric.context().host(), None);
        assert_eq!(
            metric.context().tags().get_single_tag("task_arn"),
            Some("task_arn:arn:aws:ecs:region:account:task/task-id")
        );
    }

    #[test]
    fn translate_metrics_preserves_fargate_task_arn_for_runtime_metrics() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        let mut resource_metrics = single_gauge_with_resource_attributes(vec![
            string_attribute("aws.ecs.launchtype", "fargate"),
            string_attribute("aws.ecs.task.arn", "arn:aws:ecs:region:account:task/resource-task"),
        ]);
        resource_metrics.scope_metrics[0].metrics[0].name = "process.runtime.dotnet.gc.heap.size".to_string();

        let (events_iter, _) = translator
            .translate_metrics(resource_metrics, &metrics)
            .expect("translation should succeed");
        let events = events_iter.collect::<Vec<_>>();

        assert!(events.iter().all(|event| {
            event
                .try_as_metric()
                .expect("metric event")
                .context()
                .tags()
                .get_single_tag("task_arn")
                == Some("task_arn:arn:aws:ecs:region:account:task/resource-task")
        }));
    }

    #[test]
    fn translate_metrics_preserves_configured_and_resource_fargate_task_arns_for_runtime_metrics() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        let mut configured_tags = TagSet::default();
        configured_tags.insert_tag("task_arn:configured-task");
        translator.metric_tags = configured_tags.into_shared();

        let mut resource_metrics = single_gauge_with_resource_attributes(vec![
            string_attribute("aws.ecs.launchtype", "fargate"),
            string_attribute("aws.ecs.task.arn", "arn:aws:ecs:region:account:task/resource-task"),
        ]);
        resource_metrics.scope_metrics[0].metrics[0].name = "process.runtime.dotnet.gc.heap.size".to_string();

        let (events_iter, _) = translator
            .translate_metrics(resource_metrics, &metrics)
            .expect("translation should succeed");
        let events = events_iter.collect::<Vec<_>>();

        assert!(events.iter().all(|event| {
            let task_arns = event
                .try_as_metric()
                .expect("metric event")
                .context()
                .tags()
                .into_iter()
                .map(BorrowedTag::from)
                .filter(|tag| tag.name() == "task_arn")
                .map(|tag| tag.value())
                .collect::<Vec<_>>();

            task_arns.contains(&Some("configured-task"))
                && task_arns.contains(&Some("arn:aws:ecs:region:account:task/resource-task"))
        }));
    }

    #[test]
    fn raw_value_mode_emits_cumulative_monotonic_sums_as_gauges() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config.cumulative_monotonic_mode = CumulativeMonotonicMode::RawValue;

        let events = translator.map_to_dd_format(
            OtlpMetric {
                name: "cumulative.sum".to_string(),
                data: Some(OtlpMetricData::Sum(
                    otlp_protos::opentelemetry::proto::metrics::v1::Sum {
                        aggregation_temporality: AggregationTemporality::Cumulative as i32,
                        is_monotonic: true,
                        data_points: vec![OtlpNumberDataPoint {
                            value: Some(OtlpNumberDataPointValue::AsInt(42)),
                            start_time_unix_nano: nanos_from_seconds(1),
                            time_unix_nano: nanos_from_seconds(2),
                            ..Default::default()
                        }],
                    },
                )),
                ..Default::default()
            },
            &SharedTagSet::default(),
            None,
            0,
            &[],
            &metrics,
        );

        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].try_as_metric().expect("metric event").values(),
            &MetricValues::gauge((2, 42.0))
        );
    }

    fn initial_cumulative_monotonic_sum(value: i64, start_time_unix_nano: u64, time_unix_nano: u64) -> OtlpMetric {
        OtlpMetric {
            name: "cumulative.sum".to_string(),
            data: Some(OtlpMetricData::Sum(
                otlp_protos::opentelemetry::proto::metrics::v1::Sum {
                    aggregation_temporality: AggregationTemporality::Cumulative as i32,
                    is_monotonic: true,
                    data_points: vec![OtlpNumberDataPoint {
                        value: Some(OtlpNumberDataPointValue::AsInt(value)),
                        start_time_unix_nano,
                        time_unix_nano,
                        ..Default::default()
                    }],
                },
            )),
            ..Default::default()
        }
    }

    fn translate_initial_cumulative_monotonic_sum(
        translator: &mut OtlpMetricsTranslator, metrics: &Metrics, value: i64, start_time_unix_nano: u64,
        time_unix_nano: u64,
    ) -> Vec<Event> {
        translator.map_to_dd_format(
            initial_cumulative_monotonic_sum(value, start_time_unix_nano, time_unix_nano),
            &SharedTagSet::default(),
            None,
            0,
            &[],
            metrics,
        )
    }

    #[test]
    fn auto_initial_cumulative_monotonic_value_mode_reports_new_series() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        let start_time = translator.process_start_time_ns + 1;
        let timestamp = start_time + nanos_from_seconds(1);

        let events = translate_initial_cumulative_monotonic_sum(&mut translator, &metrics, 42, start_time, timestamp);

        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].try_as_metric().expect("metric event").values(),
            &MetricValues::counter((timestamp / 1_000_000_000, 42.0))
        );
    }

    #[test]
    fn keep_initial_cumulative_monotonic_value_mode_reports_first_value() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config.initial_cumulative_monotonic_value = InitialCumulativeMonotonicValue::Keep;
        let timestamp = translator.process_start_time_ns;

        let events = translate_initial_cumulative_monotonic_sum(&mut translator, &metrics, 42, timestamp, timestamp);

        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].try_as_metric().expect("metric event").values(),
            &MetricValues::counter((timestamp / 1_000_000_000, 42.0))
        );
    }

    #[test]
    fn drop_initial_cumulative_monotonic_value_mode_drops_new_series() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config.initial_cumulative_monotonic_value = InitialCumulativeMonotonicValue::Drop;
        let start_time = translator.process_start_time_ns + 1;
        let timestamp = start_time + nanos_from_seconds(1);

        let events = translate_initial_cumulative_monotonic_sum(&mut translator, &metrics, 42, start_time, timestamp);

        assert!(events.is_empty());
    }

    fn single_gauge_with_resource_attributes(attributes: Vec<OtlpKeyValue>) -> OtlpResourceMetrics {
        OtlpResourceMetrics {
            resource: Some(otlp_protos::opentelemetry::proto::resource::v1::Resource {
                attributes,
                ..Default::default()
            }),
            scope_metrics: vec![otlp_protos::opentelemetry::proto::metrics::v1::ScopeMetrics {
                metrics: vec![OtlpMetric {
                    name: "otlpresource.metric".to_string(),
                    data: Some(OtlpMetricData::Gauge(
                        otlp_protos::opentelemetry::proto::metrics::v1::Gauge {
                            data_points: vec![OtlpNumberDataPoint {
                                value: Some(OtlpNumberDataPointValue::AsDouble(1.0)),
                                time_unix_nano: nanos_from_seconds(1),
                                ..Default::default()
                            }],
                        },
                    )),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn resource_attributes_as_tags_disabled_keeps_only_semantic_mapping() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        assert!(!translator.config.resource_attributes_as_tags);

        let resource_metrics = single_gauge_with_resource_attributes(vec![
            string_attribute("service.name", "otlp-test"),
            string_attribute("custom.resource.attribute", "present"),
        ]);

        let (events_iter, _) = translator
            .translate_metrics(resource_metrics, &metrics)
            .expect("translation should succeed");
        let events = events_iter.collect::<Vec<_>>();

        let tags = events[0].try_as_metric().expect("metric event").context().tags();

        // The semantic-convention mapping is always applied.
        assert_eq!(tags.get_single_tag("service"), Some("service:otlp-test"));

        // The raw resource attributes are not added when the flag is disabled.
        assert_eq!(tags.get_single_tag("service.name"), None);
        assert_eq!(tags.get_single_tag("custom.resource.attribute"), None);
    }

    #[test]
    fn resource_attributes_as_tags_enabled_adds_raw_attributes() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config.resource_attributes_as_tags = true;

        // Configured tags and resource tags may be stored in separate shared chunks. Exact
        // duplicates must still resolve to one tag in the metric context.
        let mut configured_tags = TagSet::default();
        configured_tags.insert_tag("service:otlp-test");
        configured_tags.insert_tag("custom.resource.attribute:present");
        translator.metric_tags = configured_tags.into_shared();

        let resource_metrics = single_gauge_with_resource_attributes(vec![
            string_attribute("service.name", "otlp-test"),
            string_attribute("custom.resource.attribute", "present"),
        ]);

        let (events_iter, _) = translator
            .translate_metrics(resource_metrics, &metrics)
            .expect("translation should succeed");
        let events = events_iter.collect::<Vec<_>>();

        let tags = events[0].try_as_metric().expect("metric event").context().tags();

        // The semantic-convention mapping remains intact.
        assert_eq!(tags.get_single_tag("service"), Some("service:otlp-test"));

        // Every resource attribute is also emitted as a raw tag.
        assert_eq!(tags.get_single_tag("service.name"), Some("service.name:otlp-test"));
        assert_eq!(
            tags.get_single_tag("custom.resource.attribute"),
            Some("custom.resource.attribute:present")
        );
        assert_eq!(
            tags.into_iter()
                .filter(|tag| BorrowedTag::from(*tag).name() == "service")
                .count(),
            1
        );
        assert_eq!(
            tags.into_iter()
                .filter(|tag| BorrowedTag::from(*tag).name() == "custom.resource.attribute")
                .count(),
            1
        );
    }

    #[test]
    fn configured_metric_tags_are_added_to_every_metric() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();

        let mut configured = TagSet::default();
        configured.insert_tag("correctness:configured");
        translator.metric_tags = configured.into_shared();

        let (events_iter, _) = translator
            .translate_metrics(single_gauge_with_resource_attributes(vec![]), &metrics)
            .expect("translation should succeed");
        let events = events_iter.collect::<Vec<_>>();

        let tags = events[0].try_as_metric().expect("metric event").context().tags();
        assert_eq!(tags.get_single_tag("correctness"), Some("correctness:configured"));
    }

    #[test]
    fn conflicting_service_values_all_coexist() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config.resource_attributes_as_tags = true;

        // A configured `service` tag with a value that differs from the resource's `service.name`.
        let mut configured = TagSet::default();
        configured.insert_tag("service:configured");
        translator.metric_tags = configured.into_shared();

        let resource_metrics =
            single_gauge_with_resource_attributes(vec![string_attribute("service.name", "resource")]);

        let (events_iter, _) = translator
            .translate_metrics(resource_metrics, &metrics)
            .expect("translation should succeed");
        let events = events_iter.collect::<Vec<_>>();

        let tags = events[0].try_as_metric().expect("metric event").context().tags();

        // Distinct values for the same tag name coexist; tags are not keyed by name alone.
        let service_values: Vec<&str> = tags
            .into_iter()
            .map(BorrowedTag::from)
            .filter(|tag| tag.name() == "service")
            .map(|tag| tag.value().unwrap_or(""))
            .collect();
        assert!(service_values.contains(&"configured"), "got {service_values:?}");
        assert!(service_values.contains(&"resource"), "got {service_values:?}");

        // The raw resource attribute is also present under its original key.
        assert_eq!(tags.get_single_tag("service.name"), Some("service.name:resource"));
    }

    #[test]
    fn resource_attribute_shadows_colliding_datapoint_attribute() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config.resource_attributes_as_tags = true;

        // A data-point attribute collides with a resource attribute of the same key.
        let resource = otlp_protos::opentelemetry::proto::resource::v1::Resource {
            attributes: vec![string_attribute("custom.key", "resource")],
            ..Default::default()
        };
        let resource_metrics = OtlpResourceMetrics {
            resource: Some(resource),
            scope_metrics: vec![otlp_protos::opentelemetry::proto::metrics::v1::ScopeMetrics {
                metrics: vec![OtlpMetric {
                    name: "otlpresource.metric".to_string(),
                    data: Some(OtlpMetricData::Gauge(
                        otlp_protos::opentelemetry::proto::metrics::v1::Gauge {
                            data_points: vec![OtlpNumberDataPoint {
                                value: Some(OtlpNumberDataPointValue::AsDouble(1.0)),
                                time_unix_nano: nanos_from_seconds(1),
                                attributes: vec![string_attribute("custom.key", "datapoint")],
                                ..Default::default()
                            }],
                        },
                    )),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };

        let (events_iter, _) = translator
            .translate_metrics(resource_metrics, &metrics)
            .expect("translation should succeed");
        let events = events_iter.collect::<Vec<_>>();

        let tags = events[0].try_as_metric().expect("metric event").context().tags();

        // The resource value wins; the data-point value is dropped.
        let values: Vec<&str> = tags
            .into_iter()
            .map(BorrowedTag::from)
            .filter(|tag| tag.name() == "custom.key")
            .map(|tag| tag.value().unwrap_or(""))
            .collect();
        assert_eq!(values, vec!["resource"]);
    }

    /// Returns a translator that resolves entity and global tags with `provider`, and adds no scope tags.
    fn translator_with_provider(provider: TestWorkloadProvider) -> OtlpMetricsTranslator {
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.origin_tag_resolver = OtlpOriginTagResolver::new(Arc::new(provider));
        translator.config.instrumentation_scope_metadata_as_tags = false;
        translator
    }

    /// Translates one gauge with the resource `attributes`, and returns the sorted tags of its context.
    fn gauge_tags(translator: &mut OtlpMetricsTranslator, attributes: Vec<OtlpKeyValue>) -> Vec<String> {
        let metrics = Metrics::for_tests();
        let (events, _) = translator
            .translate_metrics(single_gauge_with_resource_attributes(attributes), &metrics)
            .expect("translation should succeed");
        let events = events.collect::<Vec<_>>();
        assert_eq!(events.len(), 1);
        let mut tags = events[0]
            .try_as_metric()
            .expect("metric event")
            .context()
            .tags()
            .into_iter()
            .map(|tag| tag.to_string())
            .collect::<Vec<_>>();
        tags.sort();
        tags
    }

    /// Returns a provider that knows the container `c1` and global tags. Each tag key has a different kind:
    ///
    /// - `kube_namespace` is a known convention key.
    /// - `kube_service` is a Kubernetes Datadog tag key, but not a known convention key.
    /// - `team` is a custom key of the container, and `owner` is a custom global key.
    /// - `datadog.container.tag.zone` has the prefix of custom container tags.
    fn provider_with_each_kind_of_tag() -> TestWorkloadProvider {
        let mut provider = TestWorkloadProvider::new();
        provider
            .add_entity(
                EntityId::Container("c1".into()),
                &[
                    "kube_namespace:ns",
                    "kube_service:svc",
                    "team:platform",
                    "datadog.container.tag.zone:a",
                ],
            )
            .add_entity(EntityId::Global, &["owner:global"]);
        provider
    }

    /// Ports `TestInfraAttributesMetricProcessorMetricsAttributesAsTags`
    /// and checks the tags that the Agent's metrics translator then emits.
    #[test]
    fn infra_attributes_as_tags_controls_custom_tags() {
        let cases = [
            (
                ContainerTagPromotion::Off,
                vec!["container_id:c1", "kube_namespace:ns", "kube_service:svc", "zone:a"],
            ),
            (
                ContainerTagPromotion::Duplicate,
                vec![
                    "container_id:c1",
                    "kube_namespace:ns",
                    "kube_service:svc",
                    "owner:global",
                    "team:platform",
                    "zone:a",
                ],
            ),
        ];
        for (promotion, expected) in cases {
            let mut translator = translator_with_provider(provider_with_each_kind_of_tag());
            translator.config.container_tag_promotion = promotion;

            let tags = gauge_tags(&mut translator, vec![string_attribute("container.id", "c1")]);
            assert_eq!(tags, expected, "promotion: {promotion:?}");
        }
    }

    /// A `datadog.container.tag.` attribute of the sender wins over the tagger's value of the custom key.
    #[test]
    fn sender_container_tag_wins_over_promoted_custom_tag() {
        let mut translator = translator_with_provider(provider_with_each_kind_of_tag());
        translator.config.container_tag_promotion = ContainerTagPromotion::Duplicate;

        let tags = gauge_tags(
            &mut translator,
            vec![
                string_attribute("container.id", "c1"),
                string_attribute("datadog.container.tag.team", "sender"),
            ],
        );
        assert!(tags.contains(&"team:sender".to_owned()), "{tags:?}");
        assert!(!tags.contains(&"team:platform".to_owned()), "{tags:?}");
    }

    /// A tagger `service` fills `service.name` only when the sender has none, so the metric has one `service` tag.
    #[test]
    fn tagger_service_yields_to_the_sender_service_name() {
        for (attributes, expected) in [
            (vec![], "service:tagger"),
            (vec![string_attribute("service.name", "sender")], "service:sender"),
        ] {
            let mut translator =
                translator_with_provider(TestWorkloadProvider::with_entity(EntityId::Global, &["service:tagger"]));
            let tags = gauge_tags(&mut translator, attributes);
            let services = tags
                .iter()
                .filter(|tag| tag.starts_with("service:"))
                .collect::<Vec<_>>();
            assert_eq!(services, [expected]);
        }
    }

    #[test]
    fn tagger_value_overwrites_a_sender_attribute_of_a_known_key() {
        let mut translator = translator_with_provider(provider_with_each_kind_of_tag());

        let tags = gauge_tags(
            &mut translator,
            vec![
                string_attribute("container.id", "c1"),
                string_attribute("kube_namespace", "sender"),
            ],
        );
        let namespaces = tags
            .iter()
            .filter(|tag| tag.starts_with("kube_namespace:"))
            .collect::<Vec<_>>();
        assert_eq!(namespaces, ["kube_namespace:ns"]);
    }

    /// A tagger tag whose key is the Datadog name of a container mapping, but not a Kubernetes Datadog tag key, gets no
    /// prefixed copy and is not a metric tag, as in the Agent.
    #[test]
    fn known_convention_keys_outside_kubernetes_dd_tags_are_not_metric_tags() {
        for promotion in [ContainerTagPromotion::Off, ContainerTagPromotion::Duplicate] {
            let mut translator = translator_with_provider(TestWorkloadProvider::with_entity(
                EntityId::Container("c1".into()),
                &["kube_node:node-1", "eks_cluster_arn:arn"],
            ));
            translator.config.container_tag_promotion = promotion;

            let tags = gauge_tags(&mut translator, vec![string_attribute("container.id", "c1")]);
            assert_eq!(tags, ["container_id:c1"], "promotion: {promotion:?}");
        }
    }

    /// With `resource_attributes_as_tags`, the translator ignores `infra_attributes_as_tags`, as the Agent does. Each
    /// custom tag then arrives as a raw tag, and no `datadog.container.tag.` copy exists to arrive with it.
    #[test]
    fn resource_attributes_as_tags_emits_custom_tags_raw() {
        let mut provider = TestWorkloadProvider::new();
        provider
            .add_entity(EntityId::Container("c1".into()), &["team:platform"])
            .add_entity(EntityId::Global, &["owner:global"]);
        let mut translator = translator_with_provider(provider);
        translator.config = OtlpMetricsTranslatorConfig::from_settings(&OtlpMetricsSettings {
            resource_attributes_as_tags: true,
            infra_attributes_as_tags: true,
            instrumentation_scope_metadata_as_tags: false,
            ..metrics_settings()
        });

        let tags = gauge_tags(&mut translator, vec![string_attribute("container.id", "c1")]);
        assert!(tags.contains(&"team:platform".to_owned()), "{tags:?}");
        assert!(tags.contains(&"owner:global".to_owned()), "{tags:?}");
        assert!(
            !tags.iter().any(|tag| tag.starts_with("datadog.container.tag.")),
            "{tags:?}"
        );
    }

    fn int_attribute(key: &str, value: i64) -> OtlpKeyValue {
        OtlpKeyValue {
            key: key.to_string(),
            value: Some(OtlpAnyValue {
                value: Some(OtlpAnyValueKind::IntValue(value)),
            }),
        }
    }

    /// The configured cardinality selects the entity and global tags. The cardinality `none` adds none, but the
    /// translator still detects the container.
    #[test]
    fn tag_cardinality_selects_the_enrichment_tags() {
        let cases = [
            (OriginTagCardinality::None, vec!["container_id:c1"]),
            (OriginTagCardinality::Low, vec!["container_id:c1", "kube_namespace:ns"]),
            (
                OriginTagCardinality::Orchestrator,
                vec!["container_id:c1", "kube_namespace:ns", "pod_name:pod"],
            ),
            (
                OriginTagCardinality::High,
                vec![
                    "container_id:c1",
                    "container_name:app",
                    "kube_namespace:ns",
                    "pod_name:pod",
                ],
            ),
        ];
        for (cardinality, expected) in cases {
            let mut provider = TestWorkloadProvider::with_entity_cardinalities(
                EntityId::Container("c1".into()),
                &["kube_namespace:ns"],
                &["pod_name:pod"],
                &["container_name:app"],
            );
            provider.add_process_container(12345, "c1");
            let mut translator = translator_with_provider(provider);
            translator.config.tag_cardinality = cardinality;

            let tags = gauge_tags(&mut translator, vec![int_attribute("process.pid", 12345)]);
            assert_eq!(tags, expected, "cardinality: {cardinality:?}");
        }
    }

    /// Ports the container detection cases of `standardTests`.
    /// The detected container has no tags, and the metric still gets its `container_id` (#3638).
    #[test]
    fn detects_the_container_of_a_resource() {
        let pod_uid = "01234567-89ab-cdef-0123-456789abcdef";
        let cases = [
            ("process ID", vec![int_attribute("process.pid", 12345)]),
            (
                "cgroup inode",
                vec![int_attribute("datadog.container.cgroup_inode", 12345)],
            ),
            (
                "pod UID and container name",
                vec![
                    string_attribute("k8s.pod.uid", pod_uid),
                    string_attribute("k8s.container.name", "mycontainer"),
                ],
            ),
        ];
        for (name, attributes) in cases {
            let mut provider = TestWorkloadProvider::new();
            provider
                .add_process_container(12345, "test")
                .add_inode_container(12345, "test")
                .add_external_data_container(pod_uid, "mycontainer", "test");
            let mut translator = translator_with_provider(provider);

            let tags = gauge_tags(&mut translator, attributes);
            assert!(tags.contains(&"container_id:test".to_owned()), "{name}: {tags:?}");
        }
    }

    /// Translates one point of the cumulative monotonic sum `detected.sum` from a resource with the process ID `pid`.
    fn translate_cumulative_point(
        translator: &mut OtlpMetricsTranslator, pid: i64, seconds: u64, value: i64,
    ) -> Vec<(Vec<String>, f64)> {
        let metrics = Metrics::for_tests();
        let mut resource_metrics = resource_metrics_with_metric(OtlpMetric {
            name: "detected.sum".to_string(),
            data: Some(OtlpMetricData::Sum(Sum {
                aggregation_temporality: AggregationTemporality::Cumulative as i32,
                is_monotonic: true,
                data_points: vec![OtlpNumberDataPoint {
                    value: Some(OtlpNumberDataPointValue::AsInt(value)),
                    time_unix_nano: nanos_from_seconds(seconds),
                    ..Default::default()
                }],
            })),
            ..Default::default()
        });
        resource_metrics.resource = Some(otlp_protos::opentelemetry::proto::resource::v1::Resource {
            attributes: vec![int_attribute("process.pid", pid)],
            ..Default::default()
        });
        let (events, _) = translator
            .translate_metrics(resource_metrics, &metrics)
            .expect("translation should succeed");
        events
            .map(|event| {
                let metric = event.try_as_metric().expect("metric event");
                let tags = metric.context().tags().into_iter().map(|tag| tag.to_string()).collect();
                (tags, scalar_value(metric))
            })
            .collect()
    }

    /// Two resources of different containers keep separate cumulative state, even when the containers have no tags.
    #[test]
    fn detected_containers_have_independent_deltas() {
        let mut provider = TestWorkloadProvider::new();
        provider.add_process_container(1, "a").add_process_container(2, "b");
        let mut translator = translator_with_provider(provider);

        assert!(translate_cumulative_point(&mut translator, 1, 10, 10).is_empty());
        assert!(translate_cumulative_point(&mut translator, 2, 10, 100).is_empty());
        assert_eq!(
            translate_cumulative_point(&mut translator, 1, 20, 15),
            [(vec!["container_id:a".to_owned()], 5.0)]
        );
        assert_eq!(
            translate_cumulative_point(&mut translator, 2, 20, 107),
            [(vec!["container_id:b".to_owned()], 7.0)]
        );
    }

    /// A point whose attribute repeats a tagger tag keeps cumulative state apart from a point without the attribute, as
    /// in the Agent, though both points have the same tags.
    #[test]
    fn attribute_repeating_a_tagger_tag_has_independent_deltas() {
        let mut translator =
            translator_with_provider(TestWorkloadProvider::with_entity(EntityId::Global, &["env:prod"]));
        let metrics = Metrics::for_tests();
        let mut translate = |seconds, tagged_value, untagged_value| {
            let point = |attributes, value| OtlpNumberDataPoint {
                attributes,
                value: Some(OtlpNumberDataPointValue::AsInt(value)),
                time_unix_nano: nanos_from_seconds(seconds),
                ..Default::default()
            };
            let resource_metrics = resource_metrics_with_metric(OtlpMetric {
                name: "tagged.sum".to_string(),
                data: Some(OtlpMetricData::Sum(Sum {
                    aggregation_temporality: AggregationTemporality::Cumulative as i32,
                    is_monotonic: true,
                    data_points: vec![
                        point(vec![string_attribute("env", "prod")], tagged_value),
                        point(vec![], untagged_value),
                    ],
                })),
                ..Default::default()
            });
            let (events, _) = translator
                .translate_metrics(resource_metrics, &metrics)
                .expect("translation should succeed");
            events
                .map(|event| scalar_value(event.try_as_metric().expect("metric event")))
                .collect::<Vec<_>>()
        };

        assert!(translate(10, 10, 100).is_empty());
        assert_eq!(translate(20, 15, 107), [5.0, 7.0]);
    }

    /// A resource attribute that maps to a tagger tag keeps cumulative state apart from a resource without the
    /// attribute, as in the Agent, though both points have the same tags.
    #[test]
    fn resource_attribute_repeating_a_tagger_tag_has_independent_deltas() {
        let mut translator = translator_with_provider(TestWorkloadProvider::with_entity(
            EntityId::Container("c1".into()),
            &["kube_namespace:ns"],
        ));
        let metrics = Metrics::for_tests();
        let mut translate = |attributes: Vec<OtlpKeyValue>, seconds, value| {
            let mut resource_metrics = resource_metrics_with_metric(OtlpMetric {
                name: "namespaced.sum".to_string(),
                data: Some(OtlpMetricData::Sum(Sum {
                    aggregation_temporality: AggregationTemporality::Cumulative as i32,
                    is_monotonic: true,
                    data_points: vec![OtlpNumberDataPoint {
                        value: Some(OtlpNumberDataPointValue::AsInt(value)),
                        time_unix_nano: nanos_from_seconds(seconds),
                        ..Default::default()
                    }],
                })),
                ..Default::default()
            });
            resource_metrics.resource = Some(otlp_protos::opentelemetry::proto::resource::v1::Resource {
                attributes,
                ..Default::default()
            });
            let (events, _) = translator
                .translate_metrics(resource_metrics, &metrics)
                .expect("translation should succeed");
            events
                .map(|event| {
                    let metric = event.try_as_metric().expect("metric event");
                    let mut tags = metric
                        .context()
                        .tags()
                        .into_iter()
                        .map(|tag| tag.to_string())
                        .collect::<Vec<_>>();
                    tags.sort();
                    (tags, scalar_value(metric))
                })
                .collect::<Vec<_>>()
        };
        let container = || string_attribute("container.id", "c1");
        let namespaced = || vec![container(), string_attribute("k8s.namespace.name", "ns")];

        assert!(translate(namespaced(), 10, 10).is_empty());
        assert!(translate(vec![container()], 10, 100).is_empty());
        let tags = vec!["container_id:c1".to_owned(), "kube_namespace:ns".to_owned()];
        assert_eq!(translate(namespaced(), 20, 15), [(tags.clone(), 5.0)]);
        assert_eq!(translate(vec![container()], 20, 107), [(tags, 7.0)]);
    }

    /// A container that the workload provider finds between two points starts a new series, with a new baseline.
    #[test]
    fn container_detection_between_points_starts_a_new_baseline() {
        let mut translator = translator_with_provider(TestWorkloadProvider::new());
        assert!(translate_cumulative_point(&mut translator, 1, 10, 10).is_empty());

        let mut provider = TestWorkloadProvider::new();
        provider.add_process_container(1, "a");
        translator.origin_tag_resolver = OtlpOriginTagResolver::new(Arc::new(provider));
        assert!(translate_cumulative_point(&mut translator, 1, 20, 15).is_empty());
        assert_eq!(
            translate_cumulative_point(&mut translator, 1, 30, 22),
            [(vec!["container_id:a".to_owned()], 7.0)]
        );
    }

    // Self-telemetry: error, dropped-point, and latency metrics.

    use saluki_core::components::ComponentContext;
    use saluki_metrics::test::TestRecorder;

    use crate::common::otlp::build_metrics;

    pub(super) fn test_translator_metrics(recorder: &TestRecorder) -> OtlpMetricsTranslatorMetrics {
        let _ = recorder; // recorder is already set as the default local recorder by the caller
        OtlpMetricsTranslatorMetrics::from_component_context(&ComponentContext::test_source("otlp_test"))
    }

    /// Default tags attached to every metric registered via `ComponentContext::test_source("otlp_test")`.
    const TELEMETRY_DEFAULT_TAGS: &[(&str, &str)] = &[("component_id", "otlp_test"), ("component_type", "source")];

    #[test]
    fn translate_metrics_records_processing_duration_on_success() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let translator_metrics = test_translator_metrics(&recorder);
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests_with_translator_metrics(translator_metrics);

        let _ = translator.translate_metrics(single_gauge_resource_metrics(None), &metrics);

        let samples = recorder
            .histogram(("component_processing_duration_seconds", TELEMETRY_DEFAULT_TAGS))
            .expect("processing duration histogram should have a sample");
        assert_eq!(samples.len(), 1, "exactly one latency sample should be recorded");
        assert!(samples[0] >= 0.0, "duration should be non-negative");
    }

    #[test]
    fn translate_metrics_increments_dropped_points_for_unsupported_temporality() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let translator_metrics = test_translator_metrics(&recorder);
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests_with_translator_metrics(translator_metrics);

        // A Sum with an invalid aggregation temporality (99) triggers the unsupported-temporality drop path.
        // Two data points are dropped, so the counter should increment by 2.
        let metric = OtlpMetric {
            name: "unsupported.temporality".to_string(),
            data: Some(OtlpMetricData::Sum(Sum {
                aggregation_temporality: 99,
                is_monotonic: false,
                data_points: vec![
                    OtlpNumberDataPoint {
                        value: Some(OtlpNumberDataPointValue::AsDouble(1.0)),
                        time_unix_nano: nanos_from_seconds(1),
                        ..Default::default()
                    },
                    OtlpNumberDataPoint {
                        value: Some(OtlpNumberDataPointValue::AsDouble(2.0)),
                        time_unix_nano: nanos_from_seconds(2),
                        ..Default::default()
                    },
                ],
            })),
            ..Default::default()
        };

        let _ = translator.translate_metrics(resource_metrics_with_metric(metric), &metrics);

        let tags: &[(&str, &str)] = &[
            ("component_id", "otlp_test"),
            ("component_type", "source"),
            ("reason", "unsupported_temporality"),
        ];
        assert_eq!(recorder.counter(("component_events_dropped_total", tags)), Some(2));
    }

    #[test]
    fn translate_metrics_increments_dropped_points_for_invalid_value() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let translator_metrics = test_translator_metrics(&recorder);
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests_with_translator_metrics(translator_metrics);

        // A gauge with a NaN value triggers the invalid-value drop path.
        let metric = OtlpMetric {
            name: "nan.gauge".to_string(),
            data: Some(OtlpMetricData::Gauge(Gauge {
                data_points: vec![OtlpNumberDataPoint {
                    value: Some(OtlpNumberDataPointValue::AsDouble(f64::NAN)),
                    time_unix_nano: nanos_from_seconds(1),
                    ..Default::default()
                }],
            })),
            ..Default::default()
        };

        let _ = translator.translate_metrics(resource_metrics_with_metric(metric), &metrics);

        let tags: &[(&str, &str)] = &[
            ("component_id", "otlp_test"),
            ("component_type", "source"),
            ("reason", "invalid_value"),
        ];
        assert_eq!(recorder.counter(("component_events_dropped_total", tags)), Some(1));
    }

    #[test]
    fn translate_metrics_increments_dropped_points_for_histogram_conversion_failure() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let translator_metrics = test_translator_metrics(&recorder);
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests_with_translator_metrics(translator_metrics);
        translator.config.hist_mode = HistogramMode::Distributions;

        // Mismatched bucket/bound counts trigger the histogram conversion failure path.
        let metric = OtlpMetric {
            name: "bad.histogram".to_string(),
            data: Some(OtlpMetricData::Histogram(
                otlp_protos::opentelemetry::proto::metrics::v1::Histogram {
                    aggregation_temporality: AggregationTemporality::Delta as i32,
                    data_points: vec![OtlpHistogramDataPoint {
                        count: 1,
                        sum: Some(0.5),
                        bucket_counts: vec![1],
                        explicit_bounds: vec![1.0, 2.0],
                        time_unix_nano: nanos_from_seconds(1),
                        ..Default::default()
                    }],
                },
            )),
            ..Default::default()
        };

        let _ = translator.translate_metrics(resource_metrics_with_metric(metric), &metrics);

        let tags: &[(&str, &str)] = &[
            ("component_id", "otlp_test"),
            ("component_type", "source"),
            ("reason", "histogram_conversion"),
        ];
        assert_eq!(recorder.counter(("component_events_dropped_total", tags)), Some(1));
    }

    #[test]
    fn translate_metrics_counts_a_dropped_distribution_of_a_point_with_count_zero_and_populated_buckets() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let translator_metrics = test_translator_metrics(&recorder);
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests_with_translator_metrics(translator_metrics);
        translator.config.hist_mode = HistogramMode::Distributions;

        let explicit = OtlpMetric {
            name: "contradictory.histogram".to_string(),
            data: Some(OtlpMetricData::Histogram(
                otlp_protos::opentelemetry::proto::metrics::v1::Histogram {
                    aggregation_temporality: AggregationTemporality::Delta as i32,
                    data_points: vec![OtlpHistogramDataPoint {
                        count: 0,
                        sum: Some(12.5),
                        bucket_counts: vec![0, 10, 0],
                        explicit_bounds: vec![10.0, 100.0],
                        time_unix_nano: nanos_from_seconds(1),
                        ..Default::default()
                    }],
                },
            )),
            ..Default::default()
        };
        let exponential = OtlpMetric {
            name: "contradictory.exponential".to_string(),
            data: Some(OtlpMetricData::ExponentialHistogram(
                otlp_protos::opentelemetry::proto::metrics::v1::ExponentialHistogram {
                    aggregation_temporality: AggregationTemporality::Delta as i32,
                    data_points: vec![
                        otlp_protos::opentelemetry::proto::metrics::v1::ExponentialHistogramDataPoint {
                            count: 0,
                            sum: Some(3.0),
                            positive: Some(
                                otlp_protos::opentelemetry::proto::metrics::v1::exponential_histogram_data_point::Buckets {
                                    offset: 0,
                                    bucket_counts: vec![2],
                                },
                            ),
                            time_unix_nano: nanos_from_seconds(1),
                            ..Default::default()
                        },
                    ],
                },
            )),
            ..Default::default()
        };

        for metric in [explicit, exponential] {
            let _ = translator.translate_metrics(resource_metrics_with_metric(metric), &metrics);
        }

        assert_eq!(dropped_points(&recorder, "histogram_conversion"), 2);
    }

    #[test]
    fn translate_metrics_does_not_increment_drop_counters_on_success() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let translator_metrics = test_translator_metrics(&recorder);
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests_with_translator_metrics(translator_metrics);

        // A valid gauge should not increment any drop counter.
        let _ = translator.translate_metrics(single_gauge_resource_metrics(None), &metrics);

        for reason in [
            "unsupported_temporality",
            "histogram_conversion",
            "invalid_value",
            "apm_stats_payload",
            "context_resolve",
            "translate",
        ] {
            let tags: &[(&str, &str)] = &[
                ("component_id", "otlp_test"),
                ("component_type", "source"),
                ("reason", reason),
            ];
            let counter_name = if reason == "translate" {
                "component_errors_total"
            } else {
                "component_events_dropped_total"
            };
            assert_eq!(
                recorder.counter((counter_name, tags)),
                Some(0),
                "counter {counter_name} with reason={reason} should be zero after a successful translation"
            );
        }
    }

    // APM stats payload sums.

    /// The number of points that the translator of `test_translator_metrics` dropped with the reason `reason`.
    pub(super) fn dropped_points(recorder: &TestRecorder, reason: &'static str) -> u64 {
        let tags: &[(&str, &str)] = &[
            ("component_id", "otlp_test"),
            ("component_type", "source"),
            ("reason", reason),
        ];
        recorder
            .counter(("component_events_dropped_total", tags))
            .unwrap_or_default()
    }

    fn bytes_attribute(key: &str, value: &[u8]) -> OtlpKeyValue {
        OtlpKeyValue {
            key: key.to_string(),
            value: Some(OtlpAnyValue {
                value: Some(OtlpAnyValueKind::BytesValue(value.to_vec())),
            }),
        }
    }

    /// A Sum named `name` with one point per value of `values`, each with the attributes `attributes`.
    fn sum_metric(
        name: &str, temporality: AggregationTemporality, is_monotonic: bool, attributes: Vec<OtlpKeyValue>,
        values: &[f64],
    ) -> OtlpMetric {
        let data_points = values
            .iter()
            .zip(1..)
            .map(|(value, seconds)| OtlpNumberDataPoint {
                value: Some(OtlpNumberDataPointValue::AsDouble(*value)),
                attributes: attributes.clone(),
                start_time_unix_nano: nanos_from_seconds(1),
                time_unix_nano: nanos_from_seconds(1 + seconds),
                ..Default::default()
            })
            .collect();
        OtlpMetric {
            name: name.to_string(),
            data: Some(OtlpMetricData::Sum(Sum {
                aggregation_temporality: temporality as i32,
                is_monotonic,
                data_points,
            })),
            ..Default::default()
        }
    }

    /// The Sum that carries APM stats, as a Collector sends it.
    fn apm_stats_payload_envelope() -> OtlpMetric {
        sum_metric(
            APM_STATS_PAYLOAD_METRIC_NAME,
            AggregationTemporality::Unspecified,
            false,
            vec![bytes_attribute(APM_STATS_PAYLOAD_METRIC_NAME, &[0x81, 0xa8])],
            &[0.0],
        )
    }

    fn translate(translator: &mut OtlpMetricsTranslator, resource_metrics: OtlpResourceMetrics) -> Vec<Event> {
        let metrics = Metrics::for_tests();
        let (events, _) = translator
            .translate_metrics(resource_metrics, &metrics)
            .expect("translation should succeed");
        events.collect()
    }

    #[test]
    fn translate_metrics_skips_the_apm_stats_payload_envelope() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let mut translator =
            OtlpMetricsTranslator::for_tests_with_translator_metrics(test_translator_metrics(&recorder));

        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        let (events, _) = translator
            .translate_metrics(resource_metrics_with_metric(apm_stats_payload_envelope()), &metrics)
            .expect("translation should succeed");

        assert_eq!(events.count(), 0);
        assert_eq!(points_received(&recorder), Some(1));
        assert_eq!(dropped_points(&recorder, "apm_stats_payload"), 1);
        assert_eq!(dropped_points(&recorder, "unsupported_temporality"), 0);
    }

    #[test]
    fn translate_metrics_skips_apm_stats_payload_sums_of_every_temporality() {
        use AggregationTemporality::{Cumulative, Delta};
        use CumulativeMonotonicMode::{RawValue, ToDelta};

        let cases = [
            (Delta, true, ToDelta),
            (Delta, false, ToDelta),
            (Cumulative, true, ToDelta),
            (Cumulative, true, RawValue),
            (Cumulative, false, ToDelta),
        ];
        for (temporality, is_monotonic, mode) in cases {
            let recorder = TestRecorder::default();
            let _recorder_guard = metrics::set_default_local_recorder(&recorder);
            let mut translator =
                OtlpMetricsTranslator::for_tests_with_translator_metrics(test_translator_metrics(&recorder));
            translator.config.cumulative_monotonic_mode = mode;
            let metric = sum_metric(
                APM_STATS_PAYLOAD_METRIC_NAME,
                temporality,
                is_monotonic,
                vec![],
                &[1.0, 3.0],
            );

            let events = translate(&mut translator, resource_metrics_with_metric(metric));

            let case = format!("{temporality:?}, monotonic {is_monotonic}, {mode:?}");
            assert!(events.is_empty(), "{case}");
            assert_eq!(dropped_points(&recorder, "apm_stats_payload"), 2, "{case}");
        }
    }

    #[test]
    fn translate_metrics_translates_a_gauge_with_the_name_of_the_apm_stats_payload() {
        let mut translator = OtlpMetricsTranslator::for_tests();

        let events = translate(
            &mut translator,
            resource_metrics_with_metric(gauge_metric_named(APM_STATS_PAYLOAD_METRIC_NAME)),
        );

        assert_eq!(events.len(), 1);
        let metric = metric_by_name(&events, APM_STATS_PAYLOAD_METRIC_NAME);
        assert_eq!(metric.values(), &MetricValues::gauge((1, 1.0)));
    }

    #[test]
    fn translate_metrics_skips_the_apm_stats_payload_and_keeps_the_other_metrics_of_its_scope() {
        let mut resource_metrics = resource_metrics_with_metric(apm_stats_payload_envelope());
        resource_metrics.scope_metrics[0]
            .metrics
            .push(gauge_metric_named("ordinary.gauge"));

        let events = translate(&mut OtlpMetricsTranslator::for_tests(), resource_metrics);

        assert_eq!(events.len(), 1);
        let metric = metric_by_name(&events, "ordinary.gauge");
        assert_eq!(metric.values(), &MetricValues::gauge((1, 1.0)));
    }

    #[test]
    fn translate_metrics_skips_only_the_exact_name_of_the_apm_stats_payload() {
        let mut translator = OtlpMetricsTranslator::for_tests();
        let name = format!("{APM_STATS_PAYLOAD_METRIC_NAME}.x");
        let metric = sum_metric(&name, AggregationTemporality::Delta, true, vec![], &[3.0]);

        let events = translate(&mut translator, resource_metrics_with_metric(metric));

        assert_eq!(events.len(), 1);
        assert_eq!(
            metric_by_name(&events, &name).values(),
            &MetricValues::counter((2, 3.0))
        );
    }

    /// The number of points that the metrics of `build_metrics` counted as received.
    fn points_received(recorder: &TestRecorder) -> Option<u64> {
        let tags: &[(&str, &str)] = &[
            ("component_id", "otlp_test"),
            ("component_type", "source"),
            ("message_type", "otlp_metrics"),
        ];
        recorder.counter(("component_events_received_total", tags))
    }

    /// The number of events that the translator of `test_translator_metrics` dropped with the reason `reason`.
    fn events_dropped(recorder: &TestRecorder, reason: &'static str) -> Option<u64> {
        let tags: &[(&str, &str)] = &[
            ("component_id", "otlp_test"),
            ("component_type", "source"),
            ("reason", reason),
        ];
        recorder.counter(("component_events_dropped_total", tags))
    }

    /// A gauge named `name` with one point for each of `values`.
    fn gauge_metric_with_values(name: &str, values: &[f64]) -> OtlpMetric {
        OtlpMetric {
            name: name.to_string(),
            data: Some(OtlpMetricData::Gauge(Gauge {
                data_points: values
                    .iter()
                    .map(|value| OtlpNumberDataPoint {
                        value: Some(OtlpNumberDataPointValue::AsDouble(*value)),
                        time_unix_nano: nanos_from_seconds(1),
                        ..Default::default()
                    })
                    .collect(),
            })),
            ..Default::default()
        }
    }

    /// A delta histogram named `name` with one point.
    fn delta_histogram_metric_named(name: &str) -> OtlpMetric {
        OtlpMetric {
            name: name.to_string(),
            data: Some(OtlpMetricData::Histogram(
                otlp_protos::opentelemetry::proto::metrics::v1::Histogram {
                    aggregation_temporality: AggregationTemporality::Delta as i32,
                    data_points: vec![OtlpHistogramDataPoint {
                        count: 3,
                        sum: Some(6.0),
                        bucket_counts: vec![1, 2],
                        explicit_bounds: vec![2.0],
                        time_unix_nano: nanos_from_seconds(1),
                        ..Default::default()
                    }],
                },
            )),
            ..Default::default()
        }
    }

    #[test]
    fn translate_metrics_counts_each_point_as_received_once() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        let mut translator =
            OtlpMetricsTranslator::for_tests_with_translator_metrics(test_translator_metrics(&recorder));

        let (events, _) = translator
            .translate_metrics(
                resource_metrics_with_metric(gauge_metric_with_values("one.point", &[1.0])),
                &metrics,
            )
            .expect("translation should succeed");
        assert_eq!(events.count(), 1);
        assert_eq!(points_received(&recorder), Some(1));

        let (events, _) = translator
            .translate_metrics(
                resource_metrics_with_metric(gauge_metric_with_values("three.points", &[1.0, 2.0, 3.0])),
                &metrics,
            )
            .expect("translation should succeed");
        assert_eq!(events.count(), 3);
        assert_eq!(points_received(&recorder), Some(4));
    }

    #[test]
    fn translate_metrics_counts_a_histogram_point_once() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        let mut translator =
            OtlpMetricsTranslator::for_tests_with_translator_metrics(test_translator_metrics(&recorder));
        translator.config.hist_mode = HistogramMode::Counters;
        translator.config.send_histogram_aggregations = true;

        let (events, _) = translator
            .translate_metrics(
                resource_metrics_with_metric(delta_histogram_metric_named("counted.histogram")),
                &metrics,
            )
            .expect("translation should succeed");
        assert!(
            events.count() > 1,
            "a histogram point should translate to several events"
        );
        assert_eq!(points_received(&recorder), Some(1));
    }

    #[test]
    fn translate_metrics_counts_dropped_points_as_received() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        let mut translator =
            OtlpMetricsTranslator::for_tests_with_translator_metrics(test_translator_metrics(&recorder));

        let (events, _) = translator
            .translate_metrics(
                resource_metrics_with_metric(gauge_metric_with_values("partly.nan.gauge", &[f64::NAN, 1.0])),
                &metrics,
            )
            .expect("translation should succeed");
        assert_eq!(events.count(), 1);
        assert_eq!(points_received(&recorder), Some(2));
        assert_eq!(events_dropped(&recorder, "invalid_value"), Some(1));
    }

    #[test]
    fn translate_metrics_does_not_count_remapped_copies() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        let mut translator =
            OtlpMetricsTranslator::for_tests_with_translator_metrics(test_translator_metrics(&recorder));
        translator.config.with_remapping = true;

        let (events, _) = translator
            .translate_metrics(
                resource_metrics_with_metric(gauge_metric_with_values("system.cpu.load_average.1m", &[0.5])),
                &metrics,
            )
            .expect("translation should succeed");
        let events = events.collect::<Vec<_>>();
        assert_eq!(events.len(), 2);
        metric_by_name(&events, "system.load.1");
        assert_eq!(points_received(&recorder), Some(1));
    }

    #[test]
    fn translate_metrics_counts_a_point_whose_context_does_not_fit_as_dropped() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));
        let mut translator =
            OtlpMetricsTranslator::for_tests_with_translator_metrics(test_translator_metrics(&recorder));
        translator.context_resolver = ContextResolverBuilder::for_tests().with_heap_allocations(false).build();
        // A name longer than a `MetaString` stores inline, so that the resolver must intern it or allocate it. The
        // interner of the test resolver holds one byte.
        let name = "otlp.context.resolver.limit.gauge";

        let (events, _) = translator
            .translate_metrics(resource_metrics_with_metric(gauge_metric_named(name)), &metrics)
            .expect("translation should succeed");
        assert_eq!(events.count(), 0);
        assert_eq!(points_received(&recorder), Some(1));
        assert_eq!(events_dropped(&recorder, "context_resolve"), Some(1));

        translator.config.hist_mode = HistogramMode::Distributions;
        let (events, _) = translator
            .translate_metrics(
                resource_metrics_with_metric(delta_histogram_metric_named(name)),
                &metrics,
            )
            .expect("translation should succeed");
        assert_eq!(events.count(), 0);
        assert_eq!(events_dropped(&recorder, "context_resolve"), Some(2));
    }

    const HOST_METRICS_SCOPE: &str =
        "github.com/open-telemetry/opentelemetry-collector-contrib/receiver/hostmetricsreceiver/cpu";
    const REDIS_SCOPE: &str = "github.com/open-telemetry/opentelemetry-collector-contrib/receiver/redisreceiver";

    /// One resource with a scope for each entry. An entry without a name has no scope message.
    fn resource_metrics_with_scopes(scopes: Vec<(Option<&str>, Vec<OtlpMetric>)>) -> OtlpResourceMetrics {
        OtlpResourceMetrics {
            scope_metrics: scopes
                .into_iter()
                .map(|(name, metrics)| ScopeMetrics {
                    scope: name.map(|name| InstrumentationScope {
                        name: name.to_string(),
                        ..Default::default()
                    }),
                    metrics,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    /// The name and the origin of each metric, in order.
    fn names_and_origins(events: &[Event]) -> Vec<(&str, Option<&MetricOrigin>)> {
        events
            .iter()
            .map(|event| {
                let metric = event.try_as_metric().expect("event should be a metric");
                (metric.context().name(), metric.metadata().origin())
            })
            .collect()
    }

    #[test]
    fn translate_metrics_gives_each_metric_the_origin_of_its_scope() {
        let mut translator = OtlpMetricsTranslator::for_tests();
        // Scope tags would give the two `shared.gauge` series different contexts.
        translator.config.instrumentation_scope_metadata_as_tags = false;

        let events = translate(
            &mut translator,
            resource_metrics_with_scopes(vec![
                (Some(HOST_METRICS_SCOPE), vec![gauge_metric_named("shared.gauge")]),
                (Some(REDIS_SCOPE), vec![gauge_metric_named("shared.gauge")]),
                (Some("my-instrument"), vec![gauge_metric_named("unknown.gauge")]),
                (Some(""), vec![gauge_metric_named("empty.gauge")]),
                (None, vec![gauge_metric_named("absent.gauge")]),
            ]),
        );

        assert_eq!(
            names_and_origins(&events),
            [
                ("shared.gauge", Some(&MetricOrigin::otlp(224))),
                ("shared.gauge", Some(&MetricOrigin::otlp(240))),
                ("unknown.gauge", Some(&MetricOrigin::otlp(0))),
                ("empty.gauge", Some(&MetricOrigin::otlp(0))),
                ("absent.gauge", Some(&MetricOrigin::otlp(0))),
            ]
        );
    }

    #[test]
    fn translate_metrics_keeps_the_origin_on_derived_and_remapped_metrics() {
        let summary = OtlpMetric {
            name: "derived.summary".to_string(),
            data: Some(OtlpMetricData::Summary(Summary {
                data_points: [1, 2]
                    .map(|seconds| OtlpSummaryDataPoint {
                        time_unix_nano: nanos_from_seconds(seconds),
                        count: seconds,
                        sum: seconds as f64,
                        quantile_values: vec![ValueAtQuantile {
                            quantile: 0.5,
                            value: 1.0,
                        }],
                        ..Default::default()
                    })
                    .to_vec(),
            })),
            ..Default::default()
        };
        let scope_metrics = vec![
            delta_histogram_metric_named("derived.histogram"),
            summary,
            gauge_metric_named("system.cpu.load_average.1m"),
        ];

        for (mode, histogram_series) in [
            (HistogramMode::Counters, "derived.histogram.bucket"),
            (HistogramMode::Distributions, "derived.histogram"),
        ] {
            let mut translator = OtlpMetricsTranslator::for_tests();
            translator.config.hist_mode = mode;
            translator.config.send_histogram_aggregations = true;
            translator.config.quantiles = true;
            translator.config.with_remapping = true;

            let events = translate(
                &mut translator,
                resource_metrics_with_scopes(vec![(Some(HOST_METRICS_SCOPE), scope_metrics.clone())]),
            );

            let series = names_and_origins(&events);
            for name in [
                histogram_series,
                "derived.histogram.count",
                "derived.histogram.sum",
                "derived.summary.count",
                "derived.summary.sum",
                "derived.summary.quantile",
                "system.cpu.load_average.1m",
                "system.load.1",
            ] {
                assert!(series.iter().any(|(other, _)| *other == name), "{}: {:?}", name, series);
            }
            for (name, origin) in series {
                assert_eq!(origin, Some(&MetricOrigin::otlp(224)), "{}", name);
            }
        }
    }

    // Two scopes that send one cumulative series share its state, as in the Agent. So the point of the second scope
    // gives the delta, with the origin of the second scope.
    #[test]
    fn translate_metrics_gives_a_delta_the_origin_of_the_scope_that_completes_it() {
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config.instrumentation_scope_metadata_as_tags = false;
        let cumulative = |value, seconds| {
            let mut metric = sum_metric("shared.sum", AggregationTemporality::Cumulative, true, vec![], &[value]);
            if let Some(OtlpMetricData::Sum(sum)) = &mut metric.data {
                sum.data_points[0].time_unix_nano = nanos_from_seconds(seconds);
            }
            metric
        };

        let events = translate(
            &mut translator,
            resource_metrics_with_scopes(vec![
                (Some(HOST_METRICS_SCOPE), vec![cumulative(10.0, 2)]),
                (Some(REDIS_SCOPE), vec![cumulative(15.0, 3)]),
            ]),
        );

        assert_eq!(
            names_and_origins(&events),
            [("shared.sum", Some(&MetricOrigin::otlp(240)))]
        );
        assert_eq!(
            metric_by_name(&events, "shared.sum").values(),
            &MetricValues::counter((3, 5.0))
        );
    }
}
