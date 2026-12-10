use http::HeaderValue;
use saluki_common::iter::ReusableDeduplicator;
use saluki_core::data_model::{
    event::metric::{Metric, MetricOrigin, MetricValues},
    tags::SharedTagSet,
};
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};

use super::{metric_tags, SeriesResources, SeriesTagKind};

pub(super) const SERIES_COMPRESSED_SIZE_LIMIT: usize = 2_000_000; // ~2 MiB
pub(super) const SERIES_UNCOMPRESSED_SIZE_LIMIT: usize = 4_000_000; // ~4 MiB

pub(super) static CONTENT_TYPE: HeaderValue = HeaderValue::from_static("application/json");

// JSON framing for the V1 series payload, which wraps the array of `Serie` objects in a top-level object.
pub(super) const SERIES_PAYLOAD_PREFIX: &[u8] = b"{\"series\":[";
pub(super) const SERIES_PAYLOAD_SUFFIX: &[u8] = b"]}";
pub(super) const SERIES_INPUT_SEPARATOR: &[u8] = b",";

pub(super) fn has_emittable_point(metric: &Metric) -> bool {
    match metric.values() {
        MetricValues::Counter(points) | MetricValues::Gauge(points) | MetricValues::Rate(points, _) => {
            points.into_iter().any(|(_, value)| emittable(value))
        }
        MetricValues::Set(points) => points.into_iter().any(|(_, value)| emittable(value)),
        _ => true,
    }
}

pub(super) fn encode_series_metric(
    metric: &Metric, additional_tags: &SharedTagSet, buffer: &mut Vec<u8>,
    tags_deduplicator: &mut ReusableDeduplicator<str>,
) -> Result<(), serde_json::Error> {
    let mut obj = JsonMap::new();

    obj.insert("metric".into(), JsonValue::String(metric.context().name().to_string()));

    let (type_str, points_iter, maybe_interval) = match metric.values() {
        MetricValues::Counter(points) => ("count", points.into_iter(), None),
        MetricValues::Rate(points, interval) => ("rate", points.into_iter(), Some(*interval)),
        MetricValues::Gauge(points) => ("gauge", points.into_iter(), None),
        MetricValues::Set(points) => ("gauge", points.into_iter(), None),
        _ => unreachable!("encode_series_metric called with non-series metric"),
    };

    let mut points = Vec::new();
    for (timestamp, value) in points_iter {
        let value = maybe_interval
            .filter(|interval| !interval.is_zero())
            .map(|interval| value / interval.as_secs_f64())
            .unwrap_or(value);
        if !emittable(value) {
            continue;
        }

        let timestamp = timestamp.map(|ts| ts.get()).unwrap_or(0) as i64;
        let value_json = JsonNumber::from_f64(value)
            .map(JsonValue::Number)
            .unwrap_or_else(|| JsonValue::from(0));
        points.push(JsonValue::Array(vec![JsonValue::from(timestamp), value_json]));
    }
    obj.insert("points".into(), JsonValue::Array(points));

    // The V1 payload has no field for the resources from `dd.internal.resource:` tags, so the encoder drops them, as the
    // Agent does.
    let series_resources = SeriesResources::from_metric(metric, additional_tags, tags_deduplicator);
    let tags_out = tags_deduplicator
        .deduplicated(metric_tags(metric, additional_tags))
        .filter(|tag| matches!(SeriesTagKind::from_tag(tag), SeriesTagKind::Plain))
        .map(|tag| JsonValue::String(tag.to_string()))
        .collect();
    obj.insert("tags".into(), JsonValue::Array(tags_out));

    obj.insert(
        "host".into(),
        JsonValue::String(metric.context().host().unwrap_or_default().to_string()),
    );

    if let Some(device) = series_resources.device {
        obj.insert("device".into(), JsonValue::String(device.to_string()));
    }

    obj.insert("type".into(), JsonValue::String(type_str.into()));

    let interval_secs = maybe_interval.map(|interval| interval.as_secs() as i64).unwrap_or(0);
    obj.insert("interval".into(), JsonValue::from(interval_secs));

    if let Some(MetricOrigin::SourceType(source_type)) = metric.metadata().origin() {
        obj.insert(
            "source_type_name".into(),
            JsonValue::String(source_type.as_ref().to_string()),
        );
    }

    if let Some(unit) = metric.metadata().unit() {
        if !unit.is_empty() {
            obj.insert("unit".into(), JsonValue::String(unit.to_string()));
        }
    }

    serde_json::to_writer(buffer, &JsonValue::Object(obj))
}

#[inline]
fn emittable(point: f64) -> bool {
    point.is_finite()
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use saluki_common::iter::ReusableDeduplicator;
    use saluki_core::data_model::{
        event::metric::{context::Context, Metric, MetricMetadata, MetricOrigin, MetricValues},
        tags::SharedTagSet,
    };
    use serde_json::Value as JsonValue;
    use stringtheory::MetaString;

    use super::encode_series_metric;

    fn encode_one(metric: &Metric) -> JsonValue {
        let mut buf = Vec::new();
        let host_tags = SharedTagSet::default();
        let mut tags_deduplicator = ReusableDeduplicator::new();
        encode_series_metric(metric, &host_tags, &mut buf, &mut tags_deduplicator)
            .expect("encode_series_metric should succeed");
        serde_json::from_slice(&buf).expect("encoder produced invalid JSON")
    }

    #[test]
    fn drops_non_finite_points() {
        let context = Context::from_static_parts("my.gauge", &[]);
        let gauge = Metric::from_parts(
            context,
            MetricValues::gauge([(1, 1.0_f64), (2, f64::NAN), (3, f64::INFINITY), (4, 2.0)]),
            MetricMetadata::default(),
        );

        let json = encode_one(&gauge);
        let points = json["points"].as_array().expect("points is array");
        let values: Vec<f64> = points
            .iter()
            .map(|point| point[1].as_f64().expect("point value is a number"))
            .collect();
        assert_eq!(values, vec![1.0, 2.0]);
    }

    #[test]
    fn basic_payload_shape() {
        // Each metric variant maps to the right `type` string, points are emitted as [ts, value] tuples,
        // and `interval`/`host` are always present (zero/empty when not set).
        let counter = Metric::counter("my.count", 5.0);
        let counter_json = encode_one(&counter);
        assert_eq!(counter_json["metric"], "my.count");
        assert_eq!(counter_json["type"], "count");
        assert_eq!(counter_json["interval"], 0);
        assert_eq!(counter_json["host"], "");
        assert_eq!(counter_json["tags"], JsonValue::Array(vec![]));
        let points = counter_json["points"].as_array().expect("points is array");
        assert_eq!(points.len(), 1);
        assert_eq!(points[0][0], 0);
        assert_eq!(points[0][1], 5.0);
        // Optional fields must be absent when not set.
        assert!(counter_json.get("unit").is_none());
        assert!(counter_json.get("source_type_name").is_none());
        assert!(counter_json.get("device").is_none());

        let rate = Metric::rate("my.rate", 30.0, Duration::from_secs(10));
        let rate_json = encode_one(&rate);
        assert_eq!(rate_json["type"], "rate");
        assert_eq!(rate_json["interval"], 10);
        // Rate value scaled by interval seconds: 30 / 10 = 3.
        let rate_points = rate_json["points"].as_array().expect("rate points is array");
        assert_eq!(rate_points[0][1], 3.0);

        let unnormalized_rate = Metric::rate("my.unnormalized.rate", 42.0, Duration::ZERO);
        let unnormalized_rate_json = encode_one(&unnormalized_rate);
        assert_eq!(unnormalized_rate_json["type"], "rate");
        assert_eq!(unnormalized_rate_json["interval"], 0);
        let unnormalized_rate_points = unnormalized_rate_json["points"]
            .as_array()
            .expect("unnormalized rate points is array");
        assert_eq!(unnormalized_rate_points[0][1], 42.0);

        let gauge = Metric::gauge("my.gauge", 42.0);
        let gauge_json = encode_one(&gauge);
        assert_eq!(gauge_json["type"], "gauge");

        // Sets are encoded as gauges with the set cardinality as the value, consistent with V2.
        let set = Metric::set("my.set", "alpha");
        let set_json = encode_one(&set);
        assert_eq!(set_json["type"], "gauge");
        let set_points = set_json["points"].as_array().expect("set points is array");
        assert_eq!(set_points[0][1], 1.0);
    }

    #[test]
    fn unit_and_hostname_emitted() {
        let context =
            Context::from_static_parts("my.timer.avg", &[]).with_host(Some(MetaString::from_static("host-1")));
        let metadata = MetricMetadata::default().with_unit(MetaString::from_static("millisecond"));
        let gauge = Metric::from_parts(context, MetricValues::gauge([1.0_f64]), metadata);

        let json = encode_one(&gauge);
        assert_eq!(json["unit"], "millisecond");
        assert_eq!(json["host"], "host-1");
    }

    #[test]
    fn device_tag_extraction() {
        // A `device:<value>` tag is extracted into the `device` JSON field and dropped from `tags`.
        let context = Context::from_static_parts("my.metric", &["device:eth0", "env:prod"]);
        let counter = Metric::from_parts(context, MetricValues::counter([1.0_f64]), MetricMetadata::default());

        let json = encode_one(&counter);
        assert_eq!(json["device"], "eth0");
        let tags = json["tags"].as_array().expect("tags is array");
        let tag_strs: Vec<&str> = tags.iter().filter_map(|v| v.as_str()).collect();
        assert!(
            !tag_strs.iter().any(|t| t.starts_with("device:")),
            "device tag must be removed: {:?}",
            tag_strs
        );
        assert!(tag_strs.contains(&"env:prod"));
    }

    #[test]
    fn device_tag_extraction_keeps_the_value_of_the_last_device_tag() {
        let cases: [(&[&'static str], Option<&str>); 4] = [
            (&["device:eth0", "env:prod", "device:eth1"], Some("eth1")),
            (&["device:", "env:prod", "device:eth0"], Some("eth0")),
            (&["device:eth0", "env:prod", "device:"], None),
            (&["device:", "env:prod"], None),
        ];

        for (tags, expected_device) in cases {
            let context = Context::from_static_parts("my.metric", tags);
            let counter = Metric::from_parts(context, MetricValues::counter([1.0_f64]), MetricMetadata::default());

            let json = encode_one(&counter);
            assert_eq!(
                json.get("device").and_then(JsonValue::as_str),
                expected_device,
                "tags: {tags:?}"
            );
            assert_eq!(json["tags"], serde_json::json!(["env:prod"]), "tags: {tags:?}");
        }
    }

    #[test]
    fn bare_device_and_dd_internal_resource_tags_are_kept() {
        let context = Context::from_static_parts("my.metric", &["device", "dd.internal.resource", "env:prod"]);
        let counter = Metric::from_parts(context, MetricValues::counter([1.0_f64]), MetricMetadata::default());

        let json = encode_one(&counter);
        assert!(json.get("device").is_none());
        assert_eq!(
            json["tags"],
            serde_json::json!(["device", "dd.internal.resource", "env:prod"])
        );
    }

    #[test]
    fn source_type_name_from_source_type_origin() {
        let context = Context::from_static_parts("my.metric", &[]);
        let metadata = MetricMetadata::default().with_source_type(Some(Arc::from("integration_x")));
        let counter = Metric::from_parts(context, MetricValues::counter([1.0_f64]), metadata);

        let json = encode_one(&counter);
        assert_eq!(json["source_type_name"], "integration_x");
    }

    #[test]
    fn origin_metadata_dropped() {
        // OriginMetadata is V2-protobuf only; V1 must drop it.
        let context = Context::from_static_parts("my.metric", &[]);
        let metadata = MetricMetadata::default().with_origin(Some(MetricOrigin::dogstatsd()));
        let counter = Metric::from_parts(context, MetricValues::counter([1.0_f64]), metadata);

        let json = encode_one(&counter);
        assert!(json.get("source_type_name").is_none());
    }

    #[test]
    fn dd_internal_resource_dropped() {
        // `dd.internal.resource` is V2-protobuf-only; V1 must drop these tags silently.
        let context = Context::from_static_parts("my.metric", &["dd.internal.resource:host:foo", "env:prod"]);
        let counter = Metric::from_parts(context, MetricValues::counter([1.0_f64]), MetricMetadata::default());

        let json = encode_one(&counter);
        let tags = json["tags"].as_array().expect("tags is array");
        let tag_strs: Vec<&str> = tags.iter().filter_map(|v| v.as_str()).collect();
        assert!(
            !tag_strs.iter().any(|t| t.starts_with("dd.internal.resource:")),
            "dd.internal.resource tag must be dropped: {:?}",
            tag_strs
        );
        assert!(tag_strs.contains(&"env:prod"));
    }
}
