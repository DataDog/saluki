//! Metric-type overrides driven by the `datadog.metric.as_type` attribute of a data point or, when resource attributes
//! are tags, of its resource.

use otlp_protos::opentelemetry::proto::common::v1::{any_value::Value as AnyValueKind, KeyValue as OtlpKeyValue};
use saluki_common::rate::TokenBucket;
use tracing::warn;

use super::DataType;

// Outlines whether a metric can be overriden from one metric type into another
pub(super) enum MetricTypeOverride<'a> {
    Known(DataType),
    Unsupported(&'a str),
}

// Different outcomes attributed to overriding a metric type
#[derive(Clone, Copy)]
pub(super) enum MetricTypeOverrideWarningKind {
    InvalidType,
    ZeroInterval,
    UnsupportedValue,
}

/// Per-kind rate limiters for metric type override warnings, so one kind cannot suppress another.
///
/// The zero-interval notice is not a rejected override and repeats for every data point of a continuously reporting
/// metric, so its limiter never refills and it warns once per translator.
pub(super) struct MetricTypeOverrideWarnLimiters {
    invalid_type: TokenBucket,
    zero_interval: TokenBucket,
    unsupported_value: TokenBucket,
}

impl MetricTypeOverrideWarnLimiters {
    pub(super) fn new(rate: f64, burst: usize) -> Self {
        Self {
            invalid_type: TokenBucket::new(rate, burst),
            zero_interval: TokenBucket::new(0.0, 1),
            unsupported_value: TokenBucket::new(rate, burst),
        }
    }

    fn allow(&mut self, kind: MetricTypeOverrideWarningKind) -> bool {
        match kind {
            MetricTypeOverrideWarningKind::InvalidType => self.invalid_type.allow(),
            MetricTypeOverrideWarningKind::ZeroInterval => self.zero_interval.allow(),
            MetricTypeOverrideWarningKind::UnsupportedValue => self.unsupported_value.allow(),
        }
    }
}

const METRIC_TYPE_ATTRIBUTE_KEY: &str = "datadog.metric.as_type";

/// Returns the resource's `datadog.metric.as_type` attribute, if any. The last of duplicate attributes wins.
///
/// Resolve this once per metric rather than once per data point.
pub(super) fn resource_metric_type_attribute(resource_attributes: &[OtlpKeyValue]) -> Option<&OtlpKeyValue> {
    resource_attributes
        .iter()
        .rev()
        .find(|attribute| attribute.key == METRIC_TYPE_ATTRIBUTE_KEY)
}

/// Returns the metric-type override that the `datadog.metric.as_type` attribute requests, if the attribute exists.
///
/// A resource attribute (see [`resource_metric_type_attribute`]) takes precedence over the data point attribute. This
/// matches the Datadog Agent, which copies the resource attributes onto each data point when
/// `resource_attributes_as_tags` is enabled. A missing or non-string value is `Unsupported("")`.
pub(super) fn metric_type_override<'a>(
    attributes: &'a [OtlpKeyValue], resource_attribute: Option<&'a OtlpKeyValue>,
) -> Option<MetricTypeOverride<'a>> {
    let attribute = resource_attribute.or_else(|| {
        attributes
            .iter()
            .find(|attribute| attribute.key == METRIC_TYPE_ATTRIBUTE_KEY)
    })?;
    let value = attribute
        .value
        .as_ref()
        .and_then(|value| value.value.as_ref())
        .and_then(|value| match value {
            AnyValueKind::StringValue(value) => Some(value.as_str()),
            _ => None,
        })
        .unwrap_or_default();

    let data_type = if value.eq_ignore_ascii_case("rate") {
        DataType::Rate
    } else if value.eq_ignore_ascii_case("count") {
        DataType::Count
    } else if value.eq_ignore_ascii_case("gauge") {
        DataType::Gauge
    } else {
        return Some(MetricTypeOverride::Unsupported(value));
    };

    Some(MetricTypeOverride::Known(data_type))
}

/// Warns about a metric type override that cannot be honored.
///
/// Metric names come from the sender, so the warnings are rate-limited per kind instead of tracked per name.
pub(super) fn warn_metric_type_override(
    limiters: &mut MetricTypeOverrideWarnLimiters, metric_name: &str, kind: MetricTypeOverrideWarningKind,
    attribute_value: Option<&str>,
) {
    if !limiters.allow(kind) {
        return;
    }

    match kind {
        MetricTypeOverrideWarningKind::InvalidType => warn!(
            metric_name,
            "Ignoring `datadog.metric.as_type=rate`: it is only supported on OTLP delta Sum metrics."
        ),
        MetricTypeOverrideWarningKind::ZeroInterval => warn!(
            metric_name,
            "Emitting OTLP delta Sum with `datadog.metric.as_type=rate` as an unnormalized Rate because no delta interval is available."
        ),
        MetricTypeOverrideWarningKind::UnsupportedValue => warn!(
            metric_name,
            attribute_value = attribute_value.unwrap_or_default(),
            "Ignoring unsupported `datadog.metric.as_type` value; accepted values are `rate`, `count`, and `gauge`."
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use otlp_protos::opentelemetry::proto::common::v1::AnyValue;
    use otlp_protos::opentelemetry::proto::metrics::v1::{
        metric::Data as OtlpMetricData, number_data_point::Value as OtlpNumberDataPointValue, AggregationTemporality,
        Metric as OtlpMetric, NumberDataPoint as OtlpNumberDataPoint,
    };
    use saluki_core::data_model::{event::metric::MetricValues, tags::SharedTagSet};

    use super::super::tests::{nanos_from_seconds, string_attribute};
    use super::super::OtlpMetricsTranslator;
    use super::*;
    use crate::sources::otlp::Metrics;

    #[test]
    fn warn_limiters_are_independent_per_kind() {
        let mut limiters = MetricTypeOverrideWarnLimiters::new(0.0, 1);
        assert!(limiters.allow(MetricTypeOverrideWarningKind::ZeroInterval));
        assert!(!limiters.allow(MetricTypeOverrideWarningKind::ZeroInterval));
        assert!(limiters.allow(MetricTypeOverrideWarningKind::UnsupportedValue));
        assert!(limiters.allow(MetricTypeOverrideWarningKind::InvalidType));
    }

    #[test]
    fn zero_interval_warning_never_refills_but_rejected_overrides_do() {
        let mut limiters = MetricTypeOverrideWarnLimiters::new(1000.0, 1);
        assert!(limiters.allow(MetricTypeOverrideWarningKind::ZeroInterval));
        assert!(limiters.allow(MetricTypeOverrideWarningKind::UnsupportedValue));
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(!limiters.allow(MetricTypeOverrideWarningKind::ZeroInterval));
        assert!(limiters.allow(MetricTypeOverrideWarningKind::UnsupportedValue));
    }

    fn delta_sum_with_as_type(value: i64, as_type: &str) -> OtlpMetric {
        delta_sum_with_attributes(value, vec![string_attribute(METRIC_TYPE_ATTRIBUTE_KEY, as_type)])
    }

    fn delta_sum_with_attributes(value: i64, attributes: Vec<OtlpKeyValue>) -> OtlpMetric {
        OtlpMetric {
            name: "delta.sum".to_string(),
            data: Some(OtlpMetricData::Sum(
                otlp_protos::opentelemetry::proto::metrics::v1::Sum {
                    aggregation_temporality: AggregationTemporality::Delta as i32,
                    data_points: vec![OtlpNumberDataPoint {
                        value: Some(OtlpNumberDataPointValue::AsInt(value)),
                        time_unix_nano: nanos_from_seconds(2),
                        attributes,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )),
            ..Default::default()
        }
    }

    fn gauge_with_attributes(value: i64, attributes: Vec<OtlpKeyValue>) -> OtlpMetric {
        OtlpMetric {
            name: "gauge".to_string(),
            data: Some(OtlpMetricData::Gauge(
                otlp_protos::opentelemetry::proto::metrics::v1::Gauge {
                    data_points: vec![OtlpNumberDataPoint {
                        value: Some(OtlpNumberDataPointValue::AsInt(value)),
                        time_unix_nano: nanos_from_seconds(2),
                        attributes,
                        ..Default::default()
                    }],
                },
            )),
            ..Default::default()
        }
    }

    // Translates `metric` with resource attributes as tags set to `resource_attributes_as_tags`, and returns the
    // values of its single event and the translator that holds its warnings.
    fn translate_with_resource(
        metric: OtlpMetric, resource_attributes: &[OtlpKeyValue], resource_attributes_as_tags: bool,
    ) -> (MetricValues, OtlpMetricsTranslator) {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config.resource_attributes_as_tags = resource_attributes_as_tags;
        let events =
            translator.map_to_dd_format(metric, &SharedTagSet::default(), None, 0, resource_attributes, &metrics);

        assert_eq!(events.len(), 1);
        let values = events[0].try_as_metric().expect("metric event").values().clone();
        (values, translator)
    }

    #[test]
    fn delta_sum_rate_as_type_emits_rate_and_preserves_attribute_tag() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        let events = translator.map_to_dd_format(
            delta_sum_with_as_type(42, "RaTe"),
            &SharedTagSet::default(),
            None,
            0,
            &[],
            &metrics,
        );

        assert_eq!(events.len(), 1);
        let metric = events[0].try_as_metric().expect("metric event");
        assert_eq!(metric.values(), &MetricValues::rate((2, 42.0), Duration::ZERO));
        assert_eq!(
            metric.context().tags().get_single_tag(METRIC_TYPE_ATTRIBUTE_KEY),
            Some("datadog.metric.as_type:RaTe")
        );
    }

    #[test]
    fn delta_sum_rate_as_type_warns_and_keeps_translating() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        let mut metric = delta_sum_with_as_type(42, "rate");
        let Some(OtlpMetricData::Sum(sum)) = metric.data.as_mut() else {
            unreachable!("expected delta Sum metric");
        };
        sum.data_points.push(sum.data_points[0].clone());

        let events = translator.map_to_dd_format(metric, &SharedTagSet::default(), None, 0, &[], &metrics);

        assert_eq!(events.len(), 2);
    }

    #[test]
    fn delta_sum_non_rate_as_type_values_emit_counts() {
        let metrics = Metrics::for_tests();

        for as_type in ["count", "gauge"] {
            let mut translator = OtlpMetricsTranslator::for_tests();
            let events = translator.map_to_dd_format(
                delta_sum_with_as_type(42, as_type),
                &SharedTagSet::default(),
                None,
                0,
                &[],
                &metrics,
            );

            assert_eq!(events.len(), 1, "expected one event for {as_type}");
            assert_eq!(
                events[0].try_as_metric().expect("metric event").values(),
                &MetricValues::counter((2, 42.0)),
                "expected Count for {as_type}"
            );
        }
    }

    #[test]
    fn unsupported_rate_as_type_value_warns_and_keeps_translating() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        let mut metric = delta_sum_with_as_type(42, "unsupported");
        let Some(OtlpMetricData::Sum(sum)) = metric.data.as_mut() else {
            unreachable!("expected delta Sum metric");
        };
        sum.data_points.push(sum.data_points[0].clone());

        let events = translator.map_to_dd_format(metric, &SharedTagSet::default(), None, 0, &[], &metrics);

        assert_eq!(events.len(), 2);
    }

    #[test]
    fn rate_as_type_does_not_convert_gauges() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        let events = translator.map_to_dd_format(
            gauge_with_attributes(42, vec![string_attribute(METRIC_TYPE_ATTRIBUTE_KEY, "rate")]),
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

    #[test]
    fn resource_rate_as_type_emits_rate() {
        let (values, _) = translate_with_resource(
            delta_sum_with_attributes(42, vec![]),
            &[string_attribute(METRIC_TYPE_ATTRIBUTE_KEY, "rate")],
            true,
        );

        assert_eq!(values, MetricValues::rate((2, 42.0), Duration::ZERO));
    }

    #[test]
    fn resource_as_type_takes_precedence_over_data_point_as_type() {
        let (values, _) = translate_with_resource(
            delta_sum_with_as_type(42, "rate"),
            &[string_attribute(METRIC_TYPE_ATTRIBUTE_KEY, "count")],
            true,
        );
        assert_eq!(values, MetricValues::counter((2, 42.0)));

        let (values, _) = translate_with_resource(
            delta_sum_with_as_type(42, "count"),
            &[string_attribute(METRIC_TYPE_ATTRIBUTE_KEY, "rate")],
            true,
        );
        assert_eq!(values, MetricValues::rate((2, 42.0), Duration::ZERO));
    }

    #[test]
    fn non_string_resource_as_type_takes_precedence_and_warns() {
        let resource_attributes = [OtlpKeyValue {
            key: METRIC_TYPE_ATTRIBUTE_KEY.to_string(),
            value: Some(AnyValue {
                value: Some(AnyValueKind::IntValue(1)),
            }),
        }];
        let (values, _) = translate_with_resource(delta_sum_with_as_type(42, "rate"), &resource_attributes, true);

        assert_eq!(values, MetricValues::counter((2, 42.0)));
    }

    #[test]
    fn last_duplicate_resource_as_type_wins() {
        let (values, _) = translate_with_resource(
            delta_sum_with_attributes(42, vec![]),
            &[
                string_attribute(METRIC_TYPE_ATTRIBUTE_KEY, "rate"),
                string_attribute(METRIC_TYPE_ATTRIBUTE_KEY, "count"),
            ],
            true,
        );

        assert_eq!(values, MetricValues::counter((2, 42.0)));
    }

    #[test]
    fn resource_as_type_is_ignored_when_resource_attributes_are_not_tags() {
        let (values, _) = translate_with_resource(
            delta_sum_with_attributes(42, vec![]),
            &[string_attribute(METRIC_TYPE_ATTRIBUTE_KEY, "rate")],
            false,
        );

        assert_eq!(values, MetricValues::counter((2, 42.0)));
    }

    #[test]
    fn resource_rate_as_type_does_not_convert_gauges() {
        let (values, _) = translate_with_resource(
            gauge_with_attributes(42, vec![]),
            &[string_attribute(METRIC_TYPE_ATTRIBUTE_KEY, "rate")],
            true,
        );

        assert_eq!(values, MetricValues::gauge((2, 42.0)));
    }
}
