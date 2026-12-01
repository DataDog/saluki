use std::{fmt, io, num::NonZeroU64};

use datadog_protos::metrics::builders::{
    MetadataBuilder, MetricPayloadBuilder, MetricSeriesBuilder, MetricType, SketchBuilder, SketchPayloadBuilder,
};
use ddsketch::DDSketch;
use http::{uri::PathAndQuery, HeaderValue, Method, Uri};
use piecemeal::{ScratchBuffer, ScratchWriter};
use saluki_common::iter::ReusableDeduplicator;
use saluki_core::data_model::{
    event::metric::{Metric, MetricOrigin, MetricValues},
    tags::SharedTagSet,
};
use saluki_error::GenericError;
use tracing::debug;

use super::{
    emittable_point_count,
    endpoint::{EndpointConfiguration, MetricsEndpoint},
    histogram_to_sketch, metric_has_emittable_values, metric_tags, sketch_has_emittable_values, v1, SeriesResources,
};
use crate::common::datadog::{
    io::RB_BUFFER_CHUNK_SIZE,
    request_builder::{EndpointEncoder, RequestBuilder},
    DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT, DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT, METRICS_SERIES_V1_PATH,
    METRICS_SERIES_V2_PATH, METRICS_SKETCHES_PATH,
};

pub(super) const SERIES_V2_COMPRESSED_SIZE_LIMIT: usize = 512_000; // 500 KiB
pub(super) const SERIES_V2_UNCOMPRESSED_SIZE_LIMIT: usize = 5_242_880; // 5 MiB

#[cfg(test)]
mod legacy;

/// Creates a V2 request builder for the given endpoint.
///
/// # Errors
///
/// If the request builder cannot be created, an error is returned.
pub async fn create_v2_request_builder(
    endpoint: MetricsEndpoint, endpoint_config: &EndpointConfiguration,
) -> Result<RequestBuilder<MetricsEndpointEncoder>, GenericError> {
    let encoder =
        MetricsEndpointEncoder::from_endpoint(endpoint).with_additional_tags(endpoint_config.additional_tags().clone());

    let mut request_builder =
        RequestBuilder::new(encoder, endpoint_config.compression_scheme(), RB_BUFFER_CHUNK_SIZE).await?;
    request_builder.with_max_inputs_per_payload(endpoint_config.max_metrics_per_payload());
    if matches!(endpoint, MetricsEndpoint::SeriesV1 | MetricsEndpoint::SeriesV2) {
        request_builder.with_max_data_points_per_payload(endpoint_config.max_series_points_per_payload());
    }

    Ok(request_builder)
}

/// An encoder for V2 metrics.
///
/// This also handles the legacy V1 JSON series endpoint when `use_v2_api_series` is disabled.
#[derive(Debug)]
pub struct MetricsEndpointEncoder {
    endpoint: MetricsEndpoint,
    scratch: ScratchWriter<Vec<u8>>,
    additional_tags: SharedTagSet,
    tags_deduplicator: ReusableDeduplicator<str>,
}

impl MetricsEndpointEncoder {
    /// Creates a new `MetricsEndpointEncoder` for the given endpoint.
    pub fn from_endpoint(endpoint: MetricsEndpoint) -> Self {
        Self {
            endpoint,
            scratch: ScratchWriter::default(),
            additional_tags: SharedTagSet::default(),
            tags_deduplicator: ReusableDeduplicator::new(),
        }
    }

    /// Sets the additional tags to be included with every metric encoded by this encoder.
    ///
    /// These tags are added in a deduplicated fashion, the same as instrumented tags and origin tags. This is an
    /// optimized codepath for tag inclusion in high-volume scenarios, where creating new additional contexts
    /// through the traditional means (for example, `ContextResolver`) would be too expensive.
    pub fn with_additional_tags(mut self, additional_tags: SharedTagSet) -> Self {
        self.additional_tags = additional_tags;
        self
    }
}

/// Error returned when a metric fails to encode for either the V1 JSON or V2 protobuf intake.
#[derive(Debug)]
pub enum MetricsEncodeError {
    /// Protobuf encoding failed.
    Protobuf(io::Error),

    /// JSON encoding failed.
    Json(serde_json::Error),
}

impl fmt::Display for MetricsEncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protobuf(e) => write!(f, "protobuf encode error: {}", e),
            Self::Json(e) => write!(f, "json encode error: {}", e),
        }
    }
}

impl std::error::Error for MetricsEncodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Protobuf(e) => Some(e),
            Self::Json(e) => Some(e),
        }
    }
}

impl From<io::Error> for MetricsEncodeError {
    fn from(value: io::Error) -> Self {
        Self::Protobuf(value)
    }
}

impl From<serde_json::Error> for MetricsEncodeError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

impl EndpointEncoder for MetricsEndpointEncoder {
    type Input = Metric;
    type EncodeError = MetricsEncodeError;

    fn encoder_name() -> &'static str {
        "metrics"
    }

    fn compressed_size_limit(&self) -> usize {
        match self.endpoint {
            MetricsEndpoint::SeriesV1 => v1::SERIES_COMPRESSED_SIZE_LIMIT,
            MetricsEndpoint::SeriesV2 => SERIES_V2_COMPRESSED_SIZE_LIMIT,
            MetricsEndpoint::Sketches => DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT,
        }
    }

    fn uncompressed_size_limit(&self) -> usize {
        match self.endpoint {
            MetricsEndpoint::SeriesV1 => v1::SERIES_UNCOMPRESSED_SIZE_LIMIT,
            MetricsEndpoint::SeriesV2 => SERIES_V2_UNCOMPRESSED_SIZE_LIMIT,
            MetricsEndpoint::Sketches => DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT,
        }
    }

    fn input_data_point_count(&self, input: &Self::Input) -> usize {
        emittable_point_count(input)
    }

    fn is_valid_input(&self, input: &Self::Input) -> bool {
        let is_series_input = matches!(
            input.values(),
            MetricValues::Counter(..) | MetricValues::Rate(..) | MetricValues::Gauge(..) | MetricValues::Set(..)
        );

        match self.endpoint {
            MetricsEndpoint::SeriesV1 | MetricsEndpoint::SeriesV2 => is_series_input && v1::has_emittable_point(input),
            MetricsEndpoint::Sketches => !is_series_input && metric_has_emittable_values(input),
        }
    }

    fn get_payload_prefix(&self) -> Option<&'static [u8]> {
        match self.endpoint {
            MetricsEndpoint::SeriesV1 => Some(v1::SERIES_PAYLOAD_PREFIX),
            _ => None,
        }
    }

    fn get_payload_suffix(&self) -> Option<&'static [u8]> {
        match self.endpoint {
            MetricsEndpoint::SeriesV1 => Some(v1::SERIES_PAYLOAD_SUFFIX),
            _ => None,
        }
    }

    fn get_input_separator(&self) -> Option<&'static [u8]> {
        match self.endpoint {
            MetricsEndpoint::SeriesV1 => Some(v1::SERIES_INPUT_SEPARATOR),
            _ => None,
        }
    }

    fn encode(&mut self, input: &Self::Input, buffer: &mut Vec<u8>) -> Result<(), Self::EncodeError> {
        match self.endpoint {
            MetricsEndpoint::SeriesV1 => {
                v1::encode_series_metric(input, &self.additional_tags, buffer, &mut self.tags_deduplicator)?;
            }
            MetricsEndpoint::SeriesV2 | MetricsEndpoint::Sketches => match input.values() {
                MetricValues::Counter(..)
                | MetricValues::Rate(..)
                | MetricValues::Gauge(..)
                | MetricValues::Set(..) => {
                    let mut payload = MetricPayloadBuilder::new(&mut self.scratch);
                    payload.add_series(|series| {
                        encode_series_metric(series, input, &self.additional_tags, &mut self.tags_deduplicator)
                    })?;
                    payload.finish(buffer)?;
                }
                MetricValues::Histogram(..) | MetricValues::Distribution(..) => {
                    let mut payload = SketchPayloadBuilder::new(&mut self.scratch);
                    payload.add_sketches(|sketch| {
                        encode_sketch_metric(sketch, input, &self.additional_tags, &mut self.tags_deduplicator)
                    })?;
                    payload.finish(buffer)?;
                }
            },
        }

        Ok(())
    }

    fn endpoint_uri(&self) -> Uri {
        match self.endpoint {
            MetricsEndpoint::SeriesV1 => PathAndQuery::from_static(METRICS_SERIES_V1_PATH).into(),
            MetricsEndpoint::SeriesV2 => PathAndQuery::from_static(METRICS_SERIES_V2_PATH).into(),
            MetricsEndpoint::Sketches => PathAndQuery::from_static(METRICS_SKETCHES_PATH).into(),
        }
    }

    fn endpoint_method(&self) -> Method {
        // All endpoints use POST.
        Method::POST
    }

    fn content_type(&self) -> HeaderValue {
        match self.endpoint {
            MetricsEndpoint::SeriesV1 => v1::CONTENT_TYPE.clone(),
            MetricsEndpoint::SeriesV2 | MetricsEndpoint::Sketches => HeaderValue::from_static("application/x-protobuf"),
        }
    }
}

fn encode_series_metric<S: ScratchBuffer>(
    series: &mut MetricSeriesBuilder<'_, S>, metric: &Metric, additional_tags: &SharedTagSet,
    tags_deduplicator: &mut ReusableDeduplicator<str>,
) -> io::Result<()> {
    series.metric(metric.context().name())?;

    let series_resources = SeriesResources::from_metric(metric, additional_tags, tags_deduplicator);
    let deduplicated_tags = tags_deduplicator
        .deduplicated(metric_tags(metric, additional_tags))
        .filter(|tag| series_resources.keeps_tag(tag));
    series.tags(|tags| tags.add_many(deduplicated_tags))?;

    // Write the host resource, then the resources from the tags. The Agent leaves the host out when it is empty.
    let host = metric.context().host().filter(|host| !host.is_empty());
    let resources = host
        .map(|host| ("host", host))
        .into_iter()
        .chain(series_resources.device.map(|device| ("device", device)))
        .chain(series_resources.resources);
    for (resource_type, resource_name) in resources {
        series.add_resources(|resource| {
            resource.r#type(resource_type)?.name(resource_name)?;
            Ok(())
        })?;
    }

    // Write the origin metadata, if it exists.
    if let Some(origin) = metric.metadata().origin() {
        match origin {
            MetricOrigin::SourceType(source_type) => {
                series.source_type_name(source_type)?;
            }
            MetricOrigin::OriginMetadata {
                product,
                subproduct,
                product_detail,
            } => {
                series.metadata(|metadata| write_origin_metadata(metadata, *product, *subproduct, *product_detail))?;
            }
        }
    }

    // Now write out our metric type, points, and interval (if applicable).
    let (metric_type, points, maybe_interval) = match metric.values() {
        MetricValues::Counter(points) => (MetricType::COUNT, points.into_iter(), None),
        MetricValues::Rate(points, interval) => (MetricType::RATE, points.into_iter(), Some(interval)),
        MetricValues::Gauge(points) => (MetricType::GAUGE, points.into_iter(), None),
        MetricValues::Set(points) => (MetricType::GAUGE, points.into_iter(), None),
        _ => unreachable!(),
    };

    series.r#type(metric_type)?;

    if let Some(unit) = metric.metadata().unit() {
        series.unit(unit)?;
    }

    for (timestamp, value) in points {
        // If this is a rate metric with an interval, scale our value by the interval in seconds.
        // A zero interval represents an unnormalized rate and is emitted without scaling.
        let value = maybe_interval
            .filter(|interval| !interval.is_zero())
            .map(|interval| value / interval.as_secs_f64())
            .unwrap_or(value);
        if !emittable(value) {
            continue;
        }

        let timestamp = timestamp.map(|ts| ts.get()).unwrap_or(0) as i64;

        series.add_points(|point| {
            point.value(value)?.timestamp(timestamp)?;
            Ok(())
        })?;
    }

    if let Some(interval) = maybe_interval {
        series.interval(interval.as_secs() as i64)?;
    }

    Ok(())
}

#[inline]
fn emittable(point: f64) -> bool {
    point.is_finite()
}

fn encode_sketch_metric<S: ScratchBuffer>(
    sketch: &mut SketchBuilder<'_, S>, metric: &Metric, additional_tags: &SharedTagSet,
    tags_deduplicator: &mut ReusableDeduplicator<str>,
) -> io::Result<()> {
    sketch.metric(metric.context().name())?;

    // A sketch keeps the `device:` and `dd.internal.resource:` tags as tags, as the Agent does.
    let deduplicated_tags = tags_deduplicator.deduplicated(metric_tags(metric, additional_tags));
    sketch.tags(|tags| tags.add_many(deduplicated_tags))?;

    sketch.host(metric.context().host().unwrap_or_default())?;

    if let Some(MetricOrigin::OriginMetadata {
        product,
        subproduct,
        product_detail,
    }) = metric.metadata().origin()
    {
        sketch.metadata(|metadata| write_origin_metadata(metadata, *product, *subproduct, *product_detail))?;
    }

    // Write out our sketches.
    match metric.values() {
        MetricValues::Distribution(sketches) => {
            for (timestamp, value) in sketches {
                write_dogsketch(sketch, timestamp, value)?;
            }
        }
        MetricValues::Histogram(points) => {
            for (timestamp, histogram) in points {
                let ddsketch = histogram_to_sketch(histogram);
                write_dogsketch(sketch, timestamp, &ddsketch)?;
            }
        }
        _ => unreachable!(),
    }

    Ok(())
}

fn write_origin_metadata<S: ScratchBuffer>(
    metadata: &mut MetadataBuilder<'_, S>, origin_product: u32, origin_category: u32, origin_service: u32,
) -> io::Result<()> {
    metadata.origin(|origin| {
        origin
            .origin_product(origin_product)?
            .origin_category(origin_category)?
            .origin_service(origin_service)?;
        Ok(())
    })?;

    Ok(())
}

fn write_dogsketch<S: ScratchBuffer>(
    sketch: &mut SketchBuilder<'_, S>, timestamp: Option<NonZeroU64>, ddsketch: &DDSketch,
) -> io::Result<()> {
    // This check comes before `add_dogsketches`, which always writes an entry, even an empty one.
    if !sketch_has_emittable_values(ddsketch) {
        // `is_valid_input` has already admitted the metric, so this is one skipped point of a metric that has others.
        debug!("Skipping a sketch point with no emittable values.");
        return Ok(());
    }

    sketch.add_dogsketches(|dogsketch| {
        dogsketch
            .ts(timestamp.map_or(0, |ts| ts.get() as i64))?
            .cnt(ddsketch.count() as i64)?
            .min(ddsketch.stored_min())?
            .max(ddsketch.stored_max())?
            .avg(ddsketch.stored_avg())?
            .sum(ddsketch.stored_sum())?
            .k(|keys| keys.add_many_mapped(ddsketch.bins(), |bin| bin.key()))?
            .n(|counts| counts.add_many_mapped(ddsketch.bins(), |bin| bin.count()))?;
        Ok(())
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use datadog_protos::metrics::{MetricPayload, MetricSeries, MetricType, Sketch, SketchPayload};
    use ddsketch::DDSketch;
    use protobuf::Message as _;
    use saluki_core::data_model::{
        event::metric::{context::Context, Metric, MetricMetadata, MetricOrigin, MetricValues},
        tags::{SharedTagSet, Tag, TagSet},
    };
    use saluki_io::compression::CompressionScheme;
    use stringtheory::MetaString;

    use super::{v1, MetricsEndpoint, MetricsEndpointEncoder};
    use crate::common::datadog::{
        io::RB_BUFFER_CHUNK_SIZE,
        request_builder::{EndpointEncoder as _, RequestBuilder},
    };

    fn tag_set<const N: usize>(tags: [&'static str; N]) -> TagSet {
        tags.into_iter().map(Tag::from_static).collect()
    }

    fn encode_with(encoder: &mut MetricsEndpointEncoder, metric: &Metric) -> Vec<u8> {
        let mut buffer = Vec::new();
        encoder.encode(metric, &mut buffer).expect("metric should encode");
        buffer
    }

    fn encode(endpoint: MetricsEndpoint, metric: &Metric) -> Vec<u8> {
        encode_with(&mut MetricsEndpointEncoder::from_endpoint(endpoint), metric)
    }

    fn encode_series_with(encoder: &mut MetricsEndpointEncoder, metric: &Metric) -> MetricSeries {
        let mut payload =
            MetricPayload::parse_from_bytes(&encode_with(encoder, metric)).expect("payload should decode");
        assert_eq!(
            1,
            payload.series.len(),
            "each encoded input should hold exactly one series"
        );
        payload.series.remove(0)
    }

    fn encode_series(metric: &Metric) -> MetricSeries {
        encode_series_with(
            &mut MetricsEndpointEncoder::from_endpoint(MetricsEndpoint::SeriesV2),
            metric,
        )
    }

    fn encode_sketch(metric: &Metric) -> Sketch {
        let mut payload =
            SketchPayload::parse_from_bytes(&encode(MetricsEndpoint::Sketches, metric)).expect("payload should decode");
        assert_eq!(
            1,
            payload.sketches.len(),
            "each encoded input should hold exactly one sketch"
        );
        payload.sketches.remove(0)
    }

    /// Encodes the metrics with one request builder and returns the body of its single request.
    async fn encode_request_body(endpoint: MetricsEndpoint, metrics: &[Metric]) -> Vec<u8> {
        let mut request_builder = RequestBuilder::new(
            MetricsEndpointEncoder::from_endpoint(endpoint),
            CompressionScheme::noop(),
            RB_BUFFER_CHUNK_SIZE,
        )
        .await
        .expect("request builder should be created");
        for metric in metrics {
            let result = request_builder
                .encode(metric.clone())
                .await
                .expect("metric should encode");
            assert!(result.is_none(), "every metric should fit in one payload");
        }

        let mut requests = request_builder.flush().await;
        assert_eq!(1, requests.len(), "every metric should be in one request");
        let (_, _, _, request) = requests.remove(0).expect("request should be built");
        request.into_body().into_bytes().to_vec()
    }

    fn resources(series: &MetricSeries) -> Vec<(&str, &str)> {
        series
            .resources
            .iter()
            .map(|resource| (resource.type_.as_str(), resource.name.as_str()))
            .collect()
    }

    #[test]
    fn series_moves_device_and_internal_resource_tags_to_resources() {
        let context = Context::from_static_parts(
            "series.resources",
            &[
                "env:prod",
                "device:eth0",
                "dd.internal.resource:pod:pod-a",
                "dd.internal.resource:malformed",
                "dd.internal.resource:container:container-a",
                "device",
                "dd.internal.resource",
            ],
        )
        .with_host(MetaString::from_static("host-a"));
        let metric = Metric::gauge(context, 1.0);

        let series = encode_series(&metric);
        assert_eq!(series.tags, ["env:prod", "device", "dd.internal.resource"]);
        assert_eq!(
            resources(&series),
            [
                ("host", "host-a"),
                ("device", "eth0"),
                ("pod", "pod-a"),
                ("container", "container-a")
            ]
        );
    }

    #[test]
    fn hostless_series_moves_device_tag_to_a_resource() {
        let context = Context::from_static_parts("series.hostless", &["env:prod", "device:eth0"]);
        let metric = Metric::gauge(context, 1.0);

        let series = encode_series(&metric);
        assert_eq!(series.tags, ["env:prod"]);
        assert_eq!(resources(&series), [("device", "eth0")]);
    }

    // DogStatsD origin enrichment adds the tags of the origin as origin tags of the context. The encoder reads them
    // like the instrumented tags and the additional tags.
    #[test]
    fn series_moves_device_and_internal_resource_origin_and_additional_tags_to_resources() {
        let context = Context::from_static_parts("series.origin", &["env:prod"])
            .with_host(MetaString::from_static("host-a"))
            .with_origin_tags(tag_set(["team:core", "device:eth0", "dd.internal.resource:pod:pod-a"]));
        let additional_tags = SharedTagSet::from(tag_set(["dd.internal.resource:container:container-a"]));
        let metric = Metric::gauge(context, 1.0);

        let mut encoder =
            MetricsEndpointEncoder::from_endpoint(MetricsEndpoint::SeriesV2).with_additional_tags(additional_tags);
        let series = encode_series_with(&mut encoder, &metric);
        assert_eq!(series.tags, ["env:prod", "team:core"]);
        assert_eq!(
            resources(&series),
            [
                ("host", "host-a"),
                ("device", "eth0"),
                ("pod", "pod-a"),
                ("container", "container-a")
            ]
        );
    }

    #[test]
    fn sketch_keeps_device_and_internal_resource_tags_as_tags() {
        let context = Context::from_static_parts(
            "sketch.resources",
            &["env:prod", "device:eth0", "dd.internal.resource:pod:pod-a"],
        )
        .with_host(MetaString::from_static("host-a"));
        let metric = Metric::distribution(context, [1.0, 2.0]);

        let sketch = encode_sketch(&metric);
        assert_eq!(
            sketch.tags,
            ["env:prod", "device:eth0", "dd.internal.resource:pod:pod-a"]
        );
        assert_eq!(sketch.host, "host-a");
    }

    #[test]
    fn histogram_vs_sketch_identical_payload() {
        // For the same exact set of points, we should be able to construct either a histogram or distribution from
        // those points, and when encoded as a sketch payload, end up with the same exact payload.
        //
        // They should be identical because the goal is that we convert histograms into sketches in the same way we
        // would have originally constructed a sketch based on the same samples.
        let samples = &[1.0, 2.0, 3.0, 4.0, 5.0];
        let histogram = Metric::histogram("simple_samples", samples);
        let distribution = Metric::distribution("simple_samples", samples);

        let histogram_payload = encode(MetricsEndpoint::Sketches, &histogram);
        let distribution_payload = encode(MetricsEndpoint::Sketches, &distribution);

        assert_eq!(histogram_payload, distribution_payload);
    }

    #[test]
    fn encodes_zero_count_distribution_with_bins_and_zero_summary() {
        let mut sketch = DDSketch::default();
        sketch.insert_n(42.0, 10);
        sketch.set_count(0);
        sketch.set_sum(0.0);
        sketch.set_avg(0.0);
        sketch.set_min(0.0);
        sketch.set_max(0.0);

        let metric = Metric::from_parts(
            Context::from_static_parts("zero.count.distribution", &[]),
            MetricValues::distribution((123_u64, sketch)),
            MetricMetadata::default(),
        );

        let sketch_payload = encode_sketch(&metric);
        let dogsketch = sketch_payload
            .dogsketches()
            .first()
            .expect("payload should contain a sketch");
        assert_eq!(dogsketch.cnt(), 0);
        assert_eq!(dogsketch.min(), 0.0);
        assert_eq!(dogsketch.max(), 0.0);
        assert_eq!(dogsketch.avg(), 0.0);
        assert_eq!(dogsketch.sum(), 0.0);
        assert!(!dogsketch.k().is_empty());
        assert!(!dogsketch.n().is_empty());
    }

    #[test]
    fn input_valid() {
        // Our encoder should consider finite series metrics valid when set to either series endpoint, and similarly
        // for sketch metrics when set to the sketches endpoint.
        let counter = Metric::counter("counter", 1.0);
        let rate = Metric::rate("rate", 1.0, Duration::from_secs(1));
        let gauge = Metric::gauge("gauge", 1.0);
        let set = Metric::set("set", "foo");
        let non_finite_gauge = Metric::from_parts(
            Context::from_static_parts("non_finite_gauge", &[]),
            MetricValues::gauge([(1, f64::NAN), (2, f64::INFINITY), (3, f64::NEG_INFINITY)]),
            MetricMetadata::default(),
        );
        let histogram = Metric::histogram("histogram", [1.0, 2.0, 3.0]);
        let distribution = Metric::distribution("distribution", [1.0, 2.0, 3.0]);

        let series_v1 = MetricsEndpointEncoder::from_endpoint(MetricsEndpoint::SeriesV1);
        let series_v2 = MetricsEndpointEncoder::from_endpoint(MetricsEndpoint::SeriesV2);
        let sketches_endpoint = MetricsEndpointEncoder::from_endpoint(MetricsEndpoint::Sketches);

        for series_endpoint in [&series_v1, &series_v2] {
            assert!(series_endpoint.is_valid_input(&counter));
            assert!(series_endpoint.is_valid_input(&rate));
            assert!(series_endpoint.is_valid_input(&gauge));
            assert!(series_endpoint.is_valid_input(&set));
            assert!(!series_endpoint.is_valid_input(&non_finite_gauge));
            assert!(!series_endpoint.is_valid_input(&histogram));
            assert!(!series_endpoint.is_valid_input(&distribution));
        }

        assert!(!sketches_endpoint.is_valid_input(&counter));
        assert!(!sketches_endpoint.is_valid_input(&rate));
        assert!(!sketches_endpoint.is_valid_input(&gauge));
        assert!(!sketches_endpoint.is_valid_input(&set));
        assert!(sketches_endpoint.is_valid_input(&histogram));
        assert!(sketches_endpoint.is_valid_input(&distribution));
    }

    #[test]
    fn drops_non_finite_series_points() {
        let context = Context::from_static_parts("my.gauge", &[]);
        let gauge = Metric::from_parts(
            context,
            MetricValues::gauge([
                (1, 1.0_f64),
                (2, f64::NAN),
                (3, f64::INFINITY),
                (4, f64::NEG_INFINITY),
                (5, 2.0),
            ]),
            MetricMetadata::default(),
        );

        let series = encode_series(&gauge);
        let values: Vec<f64> = series.points.iter().map(|point| point.value).collect();
        assert_eq!(values, vec![1.0, 2.0]);
    }

    // The Agent writes the value of each point as it is:
    // https://github.com/DataDog/datadog-agent/blob/92824ec3d3f4a4c5b0926452999a39df5b4eb850/pkg/serializer/internal/metrics/iterable_series.go#L373-L390
    // ADP leaves out non-finite points. A metric with no finite point is not valid input, so the encoder is not
    // handed it. If it were, it would write no point.
    #[test]
    fn encodes_no_points_for_a_metric_of_only_non_finite_values() {
        let non_finite = Metric::from_parts(
            Context::from_static_parts("overflow.series", &[]),
            MetricValues::counter([(1, f64::NAN), (2, f64::INFINITY), (3, f64::NEG_INFINITY)]),
            MetricMetadata::default(),
        );

        let series = encode_series(&non_finite);
        assert!(series.points.is_empty());
    }

    #[test]
    fn series_writes_a_host_resource_only_for_a_non_empty_host() {
        let cases = [(None, 0), (Some(""), 0), (Some("h"), 1)];

        for (host, expected_resources) in cases {
            let context = Context::from_static_parts("host.series", &[]).with_host(host.map(MetaString::from_static));
            let metric = Metric::gauge(context, 1.0);
            let series = encode_series(&metric);
            assert_eq!(series.resources.len(), expected_resources, "host {host:?}");
            if let Some(resource) = series.resources.first() {
                assert_eq!(resource.type_, "host");
                assert_eq!(resource.name, "h");
            }
        }
    }

    #[test]
    fn encodes_zero_interval_rate_without_scaling() {
        let rate = Metric::rate("my.unnormalized.rate", 42.0, Duration::ZERO);

        let series = encode_series(&rate);
        assert_eq!(series.points.len(), 1);
        assert_eq!(series.points[0].value, 42.0);
    }

    #[test]
    fn input_data_point_count_tracks_metric_values() {
        let counter = Metric::counter("counter", [(123, 1.0), (124, 2.0)]);
        let histogram = Metric::histogram("histogram", [1.0, 2.0, 3.0]);

        let series_endpoint = MetricsEndpointEncoder::from_endpoint(MetricsEndpoint::SeriesV2);
        let sketches_endpoint = MetricsEndpointEncoder::from_endpoint(MetricsEndpoint::Sketches);

        assert_eq!(series_endpoint.input_data_point_count(&counter), 2);
        assert_eq!(sketches_endpoint.input_data_point_count(&histogram), 1);
    }

    #[test]
    fn series_type_follows_the_metric_values() {
        let cases = [
            (Metric::counter("counter", 1.0), MetricType::COUNT),
            (Metric::rate("rate", 1.0, Duration::from_secs(1)), MetricType::RATE),
            (Metric::gauge("gauge", 1.0), MetricType::GAUGE),
            (Metric::set("set", "a"), MetricType::GAUGE),
        ];

        for (metric, expected) in cases {
            assert_eq!(expected, encode_series(&metric).type_(), "{}", metric.context().name());
        }
    }

    #[test]
    fn series_encoding_writes_every_field() {
        let context = Context::from_parts(
            "my.rate",
            tag_set([
                "env:prod",
                "dd.internal.resource:aws_instance:i-1",
                "dd.internal.resource:malformed",
                "dd.internal.resource",
            ]),
        )
        .with_origin_tags(tag_set(["env:prod", "dd.internal.resource:a:b:c"]))
        .with_host(MetaString::from_static("host-a"));
        let metadata = MetricMetadata::default()
            .with_source_type(Some("my-check".into()))
            .with_unit(MetaString::from_static("second"));
        let rate = Metric::from_parts(
            context,
            MetricValues::rate([(100, 20.0), (110, f64::NAN)], Duration::from_secs(10)),
            metadata,
        );

        let mut encoder = MetricsEndpointEncoder::from_endpoint(MetricsEndpoint::SeriesV2)
            .with_additional_tags(SharedTagSet::from(tag_set(["team:core", "env:prod"])));
        let series = encode_series_with(&mut encoder, &rate);

        assert_eq!("my.rate", series.metric());
        // The overlapping `env:prod` tag is written once.
        assert_eq!(series.tags, ["env:prod", "dd.internal.resource", "team:core"]);

        // The host resource comes first. Malformed resource tags are dropped, and a bare `dd.internal.resource` tag
        // stays a tag.
        assert_eq!(
            vec![("host", "host-a"), ("a", "b:c"), ("aws_instance", "i-1")],
            resources(&series)
        );

        assert_eq!("my-check", series.source_type_name());
        assert!(series.metadata.is_none());
        assert_eq!(MetricType::RATE, series.type_());
        assert_eq!("second", series.unit());
        let points = series
            .points
            .iter()
            .map(|point| (point.timestamp, point.value))
            .collect::<Vec<_>>();
        assert_eq!(vec![(100, 2.0)], points, "rate values should be scaled by the interval");
        assert_eq!(10, series.interval());
    }

    #[test]
    fn series_encoding_writes_origin_metadata() {
        let metadata = MetricMetadata::default().with_origin(MetricOrigin::OriginMetadata {
            product: 10,
            subproduct: 11,
            product_detail: 12,
        });
        let gauge = Metric::from_parts(
            Context::from_static_parts("my.gauge", &[]),
            MetricValues::gauge([1.0_f64]),
            metadata,
        );

        let series = encode_series(&gauge);

        let origin = &series.metadata.origin;
        assert_eq!(10, origin.origin_product);
        assert_eq!(11, origin.origin_category);
        assert_eq!(12, origin.origin_service);
        assert_eq!("", series.source_type_name());
        assert!(
            series.resources.is_empty(),
            "a series without a host has no host resource"
        );
        assert_eq!(MetricType::GAUGE, series.type_());
        assert_eq!(0, series.interval());
    }

    #[test]
    fn sketch_encoding_writes_every_field() {
        let context = Context::from_parts("my.distribution", tag_set(["env:prod", "dd.internal.resource:a:b"]))
            .with_origin_tags(tag_set(["env:prod", "region:us"]))
            .with_host(MetaString::from_static("host-a"));
        let metadata = MetricMetadata::default().with_origin(MetricOrigin::OriginMetadata {
            product: 10,
            subproduct: 11,
            product_detail: 12,
        });
        let mut ddsketch = DDSketch::default();
        ddsketch.insert_many(&[1.0, 2.0, 2.0, 50.0]);
        let distribution = Metric::from_parts(
            context,
            MetricValues::distribution((100_u64, ddsketch.clone())),
            metadata,
        );

        let sketch = encode_sketch(&distribution);

        assert_eq!("my.distribution", sketch.metric());
        assert_eq!("host-a", sketch.host());
        // Resource tags are written as plain tags, and the overlapping `env:prod` tag is written once.
        assert_eq!(sketch.tags, ["env:prod", "dd.internal.resource:a:b", "region:us"]);

        let origin = &sketch.metadata.origin;
        assert_eq!(10, origin.origin_product);
        assert_eq!(11, origin.origin_category);
        assert_eq!(12, origin.origin_service);

        assert_eq!(1, sketch.dogsketches.len());
        let dogsketch = &sketch.dogsketches[0];
        assert_eq!(100, dogsketch.ts);
        assert_eq!(4, dogsketch.cnt);
        assert_eq!(ddsketch.stored_min(), dogsketch.min);
        assert_eq!(ddsketch.stored_max(), dogsketch.max);
        assert_eq!(ddsketch.stored_avg(), dogsketch.avg);
        assert_eq!(ddsketch.stored_sum(), dogsketch.sum);
        assert_eq!(
            ddsketch.bins().iter().map(|bin| bin.key()).collect::<Vec<_>>(),
            dogsketch.k
        );
        assert_eq!(
            ddsketch.bins().iter().map(|bin| bin.count()).collect::<Vec<_>>(),
            dogsketch.n
        );
    }

    // The request builder reuses one encoder for every metric of a payload. Each metric must encode the same as it would
    // with a new encoder.
    #[tokio::test]
    async fn a_payload_is_the_concatenation_of_each_encoded_metric() {
        let context = Context::from_static_parts("rich", &["env:prod", "device:eth0", "dd.internal.resource:pod:a"])
            .with_host(MetaString::from_static("host-a"));
        let metadata = MetricMetadata::default().with_origin(MetricOrigin::OriginMetadata {
            product: 1,
            subproduct: 2,
            product_detail: 3,
        });
        let cases = [
            (
                MetricsEndpoint::SeriesV2,
                vec![
                    Metric::from_parts(context.clone(), MetricValues::gauge([1.0_f64]), metadata.clone()),
                    Metric::counter("plain", 2.0),
                ],
            ),
            (
                MetricsEndpoint::Sketches,
                vec![
                    Metric::from_parts(context, MetricValues::distribution([1.0, 2.0]), metadata),
                    Metric::distribution("plain", [3.0]),
                ],
            ),
        ];

        for (endpoint, metrics) in cases {
            let expected = metrics
                .iter()
                .flat_map(|metric| encode(endpoint, metric))
                .collect::<Vec<_>>();
            assert_eq!(expected, encode_request_body(endpoint, &metrics).await, "{endpoint:?}");
        }
    }

    // The OTLP translator gives a usage beacon the source type `System`, and its own tests check that. This test starts
    // from a metric with that metadata, and checks that the encoder writes the source type.
    #[test]
    fn usage_beacon_encodes_the_system_source_type() {
        let beacon = Metric::from_parts(
            Context::from_static_parts("datadog.agent.otlp.metrics", &[])
                .with_host(MetaString::from_static("beacon-host")),
            MetricValues::gauge((1_u64, 1.0_f64)),
            MetricMetadata::default().with_source_type(Some(Arc::from("System"))),
        );

        let series = encode_series(&beacon);
        assert_eq!(series.source_type_name, "System");
        assert_eq!(series.points.len(), 1);
        assert_eq!(series.points[0].value, 1.0);
    }

    #[test]
    fn series_v1_endpoint_routing() {
        // SeriesV1 advertises the V1 URI, JSON content type, and the {"series":[...]} framing.
        let encoder = MetricsEndpointEncoder::from_endpoint(MetricsEndpoint::SeriesV1);
        assert_eq!(encoder.endpoint_uri().path(), "/api/v1/series");
        assert_eq!(encoder.content_type(), "application/json");
        assert_eq!(encoder.get_payload_prefix(), Some(v1::SERIES_PAYLOAD_PREFIX));
        assert_eq!(encoder.get_payload_suffix(), Some(v1::SERIES_PAYLOAD_SUFFIX));
        assert_eq!(encoder.get_input_separator(), Some(v1::SERIES_INPUT_SEPARATOR));

        // V2 series stays on protobuf with no framing.
        let v2 = MetricsEndpointEncoder::from_endpoint(MetricsEndpoint::SeriesV2);
        assert_eq!(v2.endpoint_uri().path(), "/api/v2/series");
        assert_eq!(v2.content_type(), "application/x-protobuf");
        assert!(v2.get_payload_prefix().is_none());
    }
}
