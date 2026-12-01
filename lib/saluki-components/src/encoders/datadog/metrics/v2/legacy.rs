//! The encoder that writes V2 series and sketches with `CodedOutputStream`, kept to test that the `piecemeal` encoder
//! writes the same bytes.
//!
//! This module only exists for one commit: it's removed before the change is merged.

use std::num::NonZeroU64;

use datadog_protos::metrics as proto;
use ddsketch::DDSketch;
use protobuf::{rt::WireType, CodedOutputStream, Enum};
use saluki_common::iter::ReusableDeduplicator;
use saluki_core::data_model::{
    event::metric::{Metric, MetricOrigin, MetricValues},
    tags::{BorrowedTag, SharedTagSet},
};
use tracing::warn;

use super::super::{metric_tags, sketch_has_emittable_values};

mod constants {
    pub const RESOURCES_TYPE_FIELD_NUMBER: u32 = 1;
    pub const RESOURCES_NAME_FIELD_NUMBER: u32 = 2;
    pub const METADATA_ORIGIN_FIELD_NUMBER: u32 = 1;
    pub const ORIGIN_ORIGIN_PRODUCT_FIELD_NUMBER: u32 = 4;
    pub const ORIGIN_ORIGIN_CATEGORY_FIELD_NUMBER: u32 = 5;
    pub const ORIGIN_ORIGIN_SERVICE_FIELD_NUMBER: u32 = 6;
    pub const METRIC_POINT_VALUE_FIELD_NUMBER: u32 = 1;
    pub const METRIC_POINT_TIMESTAMP_FIELD_NUMBER: u32 = 2;
    pub const DOGSKETCH_TS_FIELD_NUMBER: u32 = 1;
    pub const DOGSKETCH_CNT_FIELD_NUMBER: u32 = 2;
    pub const DOGSKETCH_MIN_FIELD_NUMBER: u32 = 3;
    pub const DOGSKETCH_MAX_FIELD_NUMBER: u32 = 4;
    pub const DOGSKETCH_AVG_FIELD_NUMBER: u32 = 5;
    pub const DOGSKETCH_SUM_FIELD_NUMBER: u32 = 6;
    pub const DOGSKETCH_K_FIELD_NUMBER: u32 = 7;
    pub const DOGSKETCH_N_FIELD_NUMBER: u32 = 8;
    pub const SERIES_RESOURCES_FIELD_NUMBER: u32 = 1;
    pub const SERIES_METRIC_FIELD_NUMBER: u32 = 2;
    pub const SERIES_TAGS_FIELD_NUMBER: u32 = 3;
    pub const SERIES_POINTS_FIELD_NUMBER: u32 = 4;
    pub const SERIES_TYPE_FIELD_NUMBER: u32 = 5;
    pub const SERIES_UNIT_FIELD_NUMBER: u32 = 6;
    pub const SERIES_SOURCE_TYPE_NAME_FIELD_NUMBER: u32 = 7;
    pub const SERIES_INTERVAL_FIELD_NUMBER: u32 = 8;
    pub const SERIES_METADATA_FIELD_NUMBER: u32 = 9;
    pub const SKETCH_METRIC_FIELD_NUMBER: u32 = 1;
    pub const SKETCH_HOST_FIELD_NUMBER: u32 = 2;
    pub const SKETCH_TAGS_FIELD_NUMBER: u32 = 4;
    pub const SKETCH_DOGSKETCHES_FIELD_NUMBER: u32 = 7;
    pub const SKETCH_METADATA_FIELD_NUMBER: u32 = 8;
}

fn field_number_for_metric_type(metric: &Metric) -> u32 {
    match metric.values() {
        MetricValues::Counter(..) | MetricValues::Rate(..) | MetricValues::Gauge(..) | MetricValues::Set(..) => 1,
        MetricValues::Histogram(..) | MetricValues::Distribution(..) => 1,
    }
}

fn get_message_size(raw_msg_size: usize) -> Result<u32, protobuf::Error> {
    const MAX_MESSAGE_SIZE: u64 = i32::MAX as u64;

    // Individual messages cannot be larger than `i32::MAX`, so check that here before proceeding.
    if raw_msg_size as u64 > MAX_MESSAGE_SIZE {
        return Err(std::io::Error::other("message size exceeds limit (2147483648 bytes)").into());
    }

    Ok(raw_msg_size as u32)
}

fn get_message_size_from_buffer(buf: &[u8]) -> Result<u32, protobuf::Error> {
    get_message_size(buf.len())
}

pub(super) fn encode_single_metric(
    metric: &Metric, additional_tags: &SharedTagSet, output_buf: &mut Vec<u8>, primary_scratch_buf: &mut Vec<u8>,
    secondary_scratch_buf: &mut Vec<u8>, packed_scratch_buf: &mut Vec<u8>,
    tags_deduplicator: &mut ReusableDeduplicator<str>,
) -> Result<(), protobuf::Error> {
    let mut output_stream = CodedOutputStream::vec(output_buf);
    let field_number = field_number_for_metric_type(metric);

    write_nested_message(&mut output_stream, primary_scratch_buf, field_number, |os| {
        // Depending on the metric type, we write out the appropriate fields.
        match metric.values() {
            MetricValues::Counter(..) | MetricValues::Rate(..) | MetricValues::Gauge(..) | MetricValues::Set(..) => {
                encode_series_metric(metric, additional_tags, os, secondary_scratch_buf, tags_deduplicator)
            }
            MetricValues::Histogram(..) | MetricValues::Distribution(..) => encode_sketch_metric(
                metric,
                additional_tags,
                os,
                secondary_scratch_buf,
                packed_scratch_buf,
                tags_deduplicator,
            ),
        }
    })
}

fn encode_series_metric(
    metric: &Metric, additional_tags: &SharedTagSet, output_stream: &mut CodedOutputStream<'_>,
    scratch_buf: &mut Vec<u8>, tags_deduplicator: &mut ReusableDeduplicator<str>,
) -> Result<(), protobuf::Error> {
    // Write the metric name and tags.
    output_stream.write_string(constants::SERIES_METRIC_FIELD_NUMBER, metric.context().name())?;

    let deduplicated_tags = tags_deduplicator.deduplicated(metric_tags(metric, additional_tags));
    write_series_tags(deduplicated_tags, output_stream, scratch_buf)?;

    // Set the host resource.
    write_resource(
        output_stream,
        scratch_buf,
        "host",
        metric.context().host().unwrap_or_default(),
    )?;

    // Write the origin metadata, if it exists.
    if let Some(origin) = metric.metadata().origin() {
        match origin {
            MetricOrigin::SourceType(source_type) => {
                output_stream.write_string(constants::SERIES_SOURCE_TYPE_NAME_FIELD_NUMBER, source_type.as_ref())?;
            }
            MetricOrigin::OriginMetadata {
                product,
                subproduct,
                product_detail,
            } => {
                write_origin_metadata(
                    output_stream,
                    scratch_buf,
                    constants::SERIES_METADATA_FIELD_NUMBER,
                    *product,
                    *subproduct,
                    *product_detail,
                )?;
            }
        }
    }

    // Now write out our metric type, points, and interval (if applicable).
    let (metric_type, points, maybe_interval) = match metric.values() {
        MetricValues::Counter(points) => (proto::MetricType::COUNT, points.into_iter(), None),
        MetricValues::Rate(points, interval) => (proto::MetricType::RATE, points.into_iter(), Some(interval)),
        MetricValues::Gauge(points) => (proto::MetricType::GAUGE, points.into_iter(), None),
        MetricValues::Set(points) => (proto::MetricType::GAUGE, points.into_iter(), None),
        _ => unreachable!(),
    };

    output_stream.write_enum(constants::SERIES_TYPE_FIELD_NUMBER, metric_type.value())?;

    if let Some(unit) = metric.metadata().unit() {
        output_stream.write_string(constants::SERIES_UNIT_FIELD_NUMBER, unit)?;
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

        write_point(output_stream, scratch_buf, value, timestamp)?;
    }

    if let Some(interval) = maybe_interval {
        output_stream.write_int64(constants::SERIES_INTERVAL_FIELD_NUMBER, interval.as_secs() as i64)?;
    }

    Ok(())
}

#[inline]
fn emittable(point: f64) -> bool {
    point.is_finite()
}

fn encode_sketch_metric(
    metric: &Metric, additional_tags: &SharedTagSet, output_stream: &mut CodedOutputStream<'_>,
    scratch_buf: &mut Vec<u8>, packed_scratch_buf: &mut Vec<u8>, tags_deduplicator: &mut ReusableDeduplicator<str>,
) -> Result<(), protobuf::Error> {
    // Write the metric name and tags.
    output_stream.write_string(constants::SKETCH_METRIC_FIELD_NUMBER, metric.context().name())?;

    let deduplicated_tags = tags_deduplicator.deduplicated(metric_tags(metric, additional_tags));
    write_sketch_tags(deduplicated_tags, output_stream, scratch_buf)?;

    // Write the host.
    output_stream.write_string(
        constants::SKETCH_HOST_FIELD_NUMBER,
        metric.context().host().unwrap_or_default(),
    )?;

    // Set the origin metadata, if it exists.
    if let Some(MetricOrigin::OriginMetadata {
        product,
        subproduct,
        product_detail,
    }) = metric.metadata().origin()
    {
        write_origin_metadata(
            output_stream,
            scratch_buf,
            constants::SKETCH_METADATA_FIELD_NUMBER,
            *product,
            *subproduct,
            *product_detail,
        )?;
    }

    // Write out our sketches.
    match metric.values() {
        MetricValues::Distribution(sketches) => {
            for (timestamp, value) in sketches {
                write_dogsketch(output_stream, scratch_buf, packed_scratch_buf, timestamp, value)?;
            }
        }
        MetricValues::Histogram(points) => {
            for (timestamp, histogram) in points {
                // We convert histograms to sketches to be able to write them out in the payload.
                let mut ddsketch = DDSketch::default();
                for sample in histogram.samples() {
                    ddsketch.insert_n(sample.value.into_inner(), sample.weight.0 as u64);
                }

                write_dogsketch(output_stream, scratch_buf, packed_scratch_buf, timestamp, &ddsketch)?;
            }
        }
        _ => unreachable!(),
    }

    Ok(())
}

fn write_resource(
    output_stream: &mut CodedOutputStream<'_>, scratch_buf: &mut Vec<u8>, resource_type: &str, resource_name: &str,
) -> Result<(), protobuf::Error> {
    write_nested_message(
        output_stream,
        scratch_buf,
        constants::SERIES_RESOURCES_FIELD_NUMBER,
        |os| {
            os.write_string(constants::RESOURCES_TYPE_FIELD_NUMBER, resource_type)?;
            os.write_string(constants::RESOURCES_NAME_FIELD_NUMBER, resource_name)
        },
    )
}

fn write_origin_metadata(
    output_stream: &mut CodedOutputStream<'_>, scratch_buf: &mut Vec<u8>, field_number: u32, origin_product: u32,
    origin_category: u32, origin_service: u32,
) -> Result<(), protobuf::Error> {
    // TODO: Figure out how to cleanly use `write_nested_message` here.

    scratch_buf.clear();

    {
        let mut origin_output_stream = CodedOutputStream::vec(scratch_buf);
        origin_output_stream.write_uint32(constants::ORIGIN_ORIGIN_PRODUCT_FIELD_NUMBER, origin_product)?;
        origin_output_stream.write_uint32(constants::ORIGIN_ORIGIN_CATEGORY_FIELD_NUMBER, origin_category)?;
        origin_output_stream.write_uint32(constants::ORIGIN_ORIGIN_SERVICE_FIELD_NUMBER, origin_service)?;
        origin_output_stream.flush()?;
    }

    // We do a little song and dance here because the `Origin` message is embedded inside of `Metadata`, so we need to
    // write out field numbers/length delimiters in order: `Metadata`, and then `Origin`... but we write out origin
    // message to the scratch buffer first... so we write out our `Metadata` preamble stuff to get its length, and then
    // use that in conjunction with the `Origin` message size to write out the full `Metadata` message.
    let origin_message_size = get_message_size_from_buffer(scratch_buf)?;

    let mut metadata_preamble_buf = [0; 64];
    let metadata_preamble_len = {
        let mut metadata_output_stream = CodedOutputStream::bytes(&mut metadata_preamble_buf[..]);
        metadata_output_stream.write_tag(constants::METADATA_ORIGIN_FIELD_NUMBER, WireType::LengthDelimited)?;
        metadata_output_stream.write_raw_varint32(origin_message_size)?;
        metadata_output_stream.flush()?;
        metadata_output_stream.total_bytes_written() as usize
    };

    let metadata_message_size = get_message_size(scratch_buf.len() + metadata_preamble_len)?;

    output_stream.write_tag(field_number, WireType::LengthDelimited)?;
    output_stream.write_raw_varint32(metadata_message_size)?;
    output_stream.write_raw_bytes(&metadata_preamble_buf[..metadata_preamble_len])?;
    output_stream.write_raw_bytes(scratch_buf)
}

fn write_point(
    output_stream: &mut CodedOutputStream<'_>, scratch_buf: &mut Vec<u8>, value: f64, timestamp: i64,
) -> Result<(), protobuf::Error> {
    write_nested_message(
        output_stream,
        scratch_buf,
        constants::SERIES_POINTS_FIELD_NUMBER,
        |os| {
            os.write_double(constants::METRIC_POINT_VALUE_FIELD_NUMBER, value)?;
            os.write_int64(constants::METRIC_POINT_TIMESTAMP_FIELD_NUMBER, timestamp)
        },
    )
}

fn write_dogsketch(
    output_stream: &mut CodedOutputStream<'_>, scratch_buf: &mut Vec<u8>, packed_scratch_buf: &mut Vec<u8>,
    timestamp: Option<NonZeroU64>, sketch: &DDSketch,
) -> Result<(), protobuf::Error> {
    if !sketch_has_emittable_values(sketch) {
        warn!("Attempted to write an empty sketch to sketches payload, skipping.");
        return Ok(());
    }

    write_nested_message(
        output_stream,
        scratch_buf,
        constants::SKETCH_DOGSKETCHES_FIELD_NUMBER,
        |os| {
            os.write_int64(
                constants::DOGSKETCH_TS_FIELD_NUMBER,
                timestamp.map_or(0, |ts| ts.get() as i64),
            )?;
            os.write_int64(constants::DOGSKETCH_CNT_FIELD_NUMBER, sketch.count() as i64)?;
            os.write_double(constants::DOGSKETCH_MIN_FIELD_NUMBER, sketch.stored_min())?;
            os.write_double(constants::DOGSKETCH_MAX_FIELD_NUMBER, sketch.stored_max())?;
            os.write_double(constants::DOGSKETCH_AVG_FIELD_NUMBER, sketch.stored_avg())?;
            os.write_double(constants::DOGSKETCH_SUM_FIELD_NUMBER, sketch.stored_sum())?;

            let bin_keys = sketch.bins().iter().map(|bin| bin.key());
            write_repeated_packed_from_iter(
                os,
                packed_scratch_buf,
                constants::DOGSKETCH_K_FIELD_NUMBER,
                bin_keys,
                |inner_os, value| inner_os.write_sint32_no_tag(value),
            )?;

            let bin_counts = sketch.bins().iter().map(|bin| bin.count());
            write_repeated_packed_from_iter(
                os,
                packed_scratch_buf,
                constants::DOGSKETCH_N_FIELD_NUMBER,
                bin_counts,
                |inner_os, value| inner_os.write_uint32_no_tag(value),
            )
        },
    )
}

fn write_tags<'a, I, F>(
    tags: I, output_stream: &mut CodedOutputStream<'_>, scratch_buf: &mut Vec<u8>, tag_encoder: F,
) -> Result<(), protobuf::Error>
where
    I: Iterator<Item = &'a str>,
    F: Fn(&str, &mut CodedOutputStream<'_>, &mut Vec<u8>) -> Result<(), protobuf::Error>,
{
    for tag in tags {
        tag_encoder(tag, output_stream, scratch_buf)?;
    }

    Ok(())
}

fn write_series_tags<'a, I>(
    tags: I, output_stream: &mut CodedOutputStream<'_>, scratch_buf: &mut Vec<u8>,
) -> Result<(), protobuf::Error>
where
    I: Iterator<Item = &'a str>,
{
    write_tags(tags, output_stream, scratch_buf, |tag, os, buf| {
        // If this is a resource tag, we'll convert it directly to a resource entry.
        match BorrowedTag::from(tag).name_and_value() {
            ("dd.internal.resource", value) => {
                if let Some((resource_type, resource_name)) = value.and_then(|value| value.split_once(':')) {
                    write_resource(os, buf, resource_type, resource_name)
                } else {
                    Ok(())
                }
            }
            // We're dealing with a normal tag.
            _ => os.write_string(constants::SERIES_TAGS_FIELD_NUMBER, tag),
        }
    })
}

fn write_sketch_tags<'a, I>(
    tags: I, output_stream: &mut CodedOutputStream<'_>, scratch_buf: &mut Vec<u8>,
) -> Result<(), protobuf::Error>
where
    I: Iterator<Item = &'a str>,
{
    write_tags(tags, output_stream, scratch_buf, |tag, os, _buf| {
        // We always write the tags as-is, without any special handling for resource tags.
        os.write_string(constants::SKETCH_TAGS_FIELD_NUMBER, tag)
    })
}

fn write_nested_message<F>(
    output_stream: &mut CodedOutputStream<'_>, scratch_buf: &mut Vec<u8>, field_number: u32, writer: F,
) -> Result<(), protobuf::Error>
where
    F: FnOnce(&mut CodedOutputStream<'_>) -> Result<(), protobuf::Error>,
{
    scratch_buf.clear();

    {
        let mut nested_output_stream = CodedOutputStream::vec(scratch_buf);
        writer(&mut nested_output_stream)?;
        nested_output_stream.flush()?;
    }

    output_stream.write_tag(field_number, WireType::LengthDelimited)?;

    let nested_message_size = get_message_size_from_buffer(scratch_buf)?;
    output_stream.write_raw_varint32(nested_message_size)?;
    output_stream.write_raw_bytes(scratch_buf)
}

fn write_repeated_packed_from_iter<I, T, F>(
    output_stream: &mut CodedOutputStream<'_>, scratch_buf: &mut Vec<u8>, field_number: u32, values: I, writer: F,
) -> Result<(), protobuf::Error>
where
    I: Iterator<Item = T>,
    F: Fn(&mut CodedOutputStream<'_>, T) -> Result<(), protobuf::Error>,
{
    // This is a helper function that lets us write out a packed repeated field from an iterator of values.
    // `CodedOutputStream` has similar functions to handle this, but they require a slice of values, which would mean we
    // need to either allocate a new vector each time to hold the values, or thread through two additional vectors (one
    // for `i32`, one for `u32`) to reuse the allocation... both of which are not great options.
    //
    // We've simply opted to pass through a _single_ vector that we can reuse, and write the packed values directly to
    // that, almost identically to how `CodedOutputStream::write_repeated_packed_*` methods would do it.

    scratch_buf.clear();

    {
        let mut packed_output_stream = CodedOutputStream::vec(scratch_buf);
        for value in values {
            writer(&mut packed_output_stream, value)?;
        }
        packed_output_stream.flush()?;
    }

    let data_size = get_message_size_from_buffer(scratch_buf)?;

    output_stream.write_tag(field_number, WireType::LengthDelimited)?;
    output_stream.write_raw_varint32(data_size)?;
    output_stream.write_raw_bytes(scratch_buf)
}

mod tests {
    use std::{num::NonZeroU64, sync::Arc, time::Duration};

    use datadog_protos::metrics::{MetricPayload, SketchPayload};
    use ddsketch::DDSketch;
    use proptest::prelude::*;
    use protobuf::Message as _;
    use saluki_common::iter::ReusableDeduplicator;
    use saluki_core::data_model::{
        event::metric::{context::Context, Metric, MetricMetadata, MetricOrigin, MetricValues, SketchPoints},
        tags::{SharedTagSet, Tag, TagSet},
    };
    use stringtheory::MetaString;

    use super::super::{MetricsEndpoint, MetricsEndpointEncoder};
    use crate::common::datadog::request_builder::EndpointEncoder as _;

    fn arb_tag() -> impl Strategy<Value = String> {
        prop_oneof![
            "[ab]{1,2}(:[ab]{1,2})?",
            Just(String::new()),
            Just("dd.internal.resource".to_string()),
            Just("dd.internal.resource:".to_string()),
            Just("dd.internal.resource::".to_string()),
            Just("dd.internal.resource:foo".to_string()),
            Just("dd.internal.resource:a:b:c".to_string()),
            "dd\\.internal\\.resource:[a-z]{0,4}:[a-z]{0,4}",
        ]
    }

    fn arb_tags() -> impl Strategy<Value = Vec<String>> {
        prop::collection::vec(arb_tag(), 0..6)
    }

    fn arb_name() -> impl Strategy<Value = String> {
        prop_oneof![
            Just(String::new()),
            "[a-z.]{1,12}",
            // Lengths near the one- to two-byte and two- to three-byte varint boundaries of the length prefixes.
            (100usize..140).prop_map(|len| "m".repeat(len)),
            (16300usize..16420).prop_map(|len| "m".repeat(len)),
        ]
    }

    fn arb_origin() -> impl Strategy<Value = Option<MetricOrigin>> {
        prop_oneof![
            Just(None),
            Just(Some(MetricOrigin::SourceType(Arc::from("")))),
            "[a-z]{1,8}".prop_map(|source_type| Some(MetricOrigin::SourceType(Arc::from(source_type)))),
            Just(Some(MetricOrigin::OriginMetadata {
                product: 0,
                subproduct: 0,
                product_detail: 0
            })),
            (any::<u32>(), any::<u32>(), any::<u32>()).prop_map(|(product, subproduct, product_detail)| Some(
                MetricOrigin::OriginMetadata {
                    product,
                    subproduct,
                    product_detail
                }
            )),
        ]
    }

    fn arb_value() -> impl Strategy<Value = f64> {
        prop_oneof![
            -1e6..1e6,
            any::<f64>(),
            Just(0.0),
            Just(f64::NAN),
            Just(f64::INFINITY),
            Just(f64::NEG_INFINITY),
        ]
    }

    fn arb_timestamp() -> impl Strategy<Value = u64> {
        prop_oneof![Just(0u64), 1u64..2_000_000_000, any::<u64>()]
    }

    fn arb_scalar_points() -> impl Strategy<Value = Vec<(u64, f64)>> {
        prop::collection::vec((arb_timestamp(), arb_value()), 0..5)
    }

    fn arb_interval() -> impl Strategy<Value = Duration> {
        prop_oneof![
            Just(Duration::ZERO),
            (1u64..1000).prop_map(Duration::from_millis),
            (1u64..60).prop_map(Duration::from_secs),
            (1001u64..5000).prop_map(Duration::from_millis),
        ]
    }

    fn arb_ddsketch() -> impl Strategy<Value = DDSketch> {
        let finite = -1e6..1e6f64;
        prop_oneof![
            // An empty sketch, which isn't written.
            Just(DDSketch::default()),
            prop::collection::vec(finite.clone(), 1..20).prop_map(|values| {
                let mut sketch = DDSketch::default();
                sketch.insert_many(&values);
                sketch
            }),
            // A zero count with bins.
            prop::collection::vec(finite, 1..5).prop_map(|values| {
                let mut sketch = DDSketch::default();
                sketch.insert_many(&values);
                sketch.set_count(0);
                sketch.set_sum(0.0);
                sketch.set_avg(0.0);
                sketch.set_min(0.0);
                sketch.set_max(0.0);
                sketch
            }),
            // A non-zero count with no bins.
            (1u64..100).prop_map(|count| {
                let mut sketch = DDSketch::default();
                sketch.set_count(count);
                sketch
            }),
        ]
    }

    fn arb_values() -> impl Strategy<Value = MetricValues> {
        prop_oneof![
            arb_scalar_points().prop_map(|points| MetricValues::counter(&points[..])),
            arb_scalar_points().prop_map(|points| MetricValues::gauge(&points[..])),
            (arb_scalar_points(), arb_interval())
                .prop_map(|(points, interval)| MetricValues::rate(&points[..], interval)),
            (prop::collection::vec("[a-c]{1,2}", 1..4), arb_timestamp()).prop_map(|(values, timestamp)| {
                let mut set = MetricValues::set(values[0].as_str());
                for value in &values[1..] {
                    set.merge(MetricValues::set(value.as_str()));
                }
                set.set_timestamp(timestamp);
                set
            }),
            prop::collection::vec((arb_timestamp(), arb_ddsketch()), 1..4).prop_map(|sketches| {
                MetricValues::distribution(
                    sketches
                        .into_iter()
                        .map(|(timestamp, sketch)| (NonZeroU64::new(timestamp), sketch))
                        .collect::<SketchPoints>(),
                )
            }),
            (prop::collection::vec(-1e6..1e6f64, 0..10), arb_timestamp()).prop_map(|(samples, timestamp)| {
                let mut histogram = MetricValues::histogram(&samples[..]);
                histogram.set_timestamp(timestamp);
                histogram
            }),
        ]
    }

    fn arb_metric() -> impl Strategy<Value = Metric> {
        (
            (arb_name(), arb_tags(), arb_tags()),
            prop::option::of(prop_oneof![Just(String::new()), "[a-z]{1,8}"]),
            arb_values(),
            (arb_origin(), prop::option::of("[a-z]{0,8}")),
        )
            .prop_map(|((name, tags, origin_tags), host, values, (origin, unit))| {
                let tags = tags.into_iter().map(Tag::from).collect::<TagSet>();
                let origin_tags = origin_tags.into_iter().map(Tag::from).collect::<TagSet>();
                let context = Context::from_parts(name, tags)
                    .with_origin_tags(origin_tags)
                    .with_host(host.map(MetaString::from));

                let mut metadata = MetricMetadata::default().with_origin(origin);
                if let Some(unit) = unit {
                    metadata = metadata.with_unit(unit);
                }

                Metric::from_parts(context, values, metadata)
            })
    }

    fn is_series(metric: &Metric) -> bool {
        matches!(
            metric.values(),
            MetricValues::Counter(..) | MetricValues::Rate(..) | MetricValues::Gauge(..) | MetricValues::Set(..)
        )
    }

    proptest! {
        #[test]
        fn property_test_v2_encoding_matches_legacy_encoder(
            metrics in prop::collection::vec(arb_metric(), 1..4),
            additional_tags in arb_tags(),
        ) {
            let additional_tags = additional_tags.into_iter().map(Tag::from).collect::<SharedTagSet>();

            // One encoder per endpoint, for every metric, so that state left over from a previous metric would show up.
            let mut series_encoder = MetricsEndpointEncoder::from_endpoint(MetricsEndpoint::SeriesV2)
                .with_additional_tags(additional_tags.clone());
            let mut sketches_encoder = MetricsEndpointEncoder::from_endpoint(MetricsEndpoint::Sketches)
                .with_additional_tags(additional_tags.clone());

            let mut primary_scratch_buf = Vec::new();
            let mut secondary_scratch_buf = Vec::new();
            let mut packed_scratch_buf = Vec::new();
            let mut tags_deduplicator = ReusableDeduplicator::new();

            for metric in &metrics {
                let encoder = if is_series(metric) { &mut series_encoder } else { &mut sketches_encoder };
                let mut actual = Vec::new();
                encoder.encode(metric, &mut actual).expect("metric should encode");

                let mut expected = Vec::new();
                super::encode_single_metric(
                    metric,
                    &additional_tags,
                    &mut expected,
                    &mut primary_scratch_buf,
                    &mut secondary_scratch_buf,
                    &mut packed_scratch_buf,
                    &mut tags_deduplicator,
                )
                .expect("legacy encoder should encode");

                if is_series(metric) {
                    let actual_payload = MetricPayload::parse_from_bytes(&actual).expect("payload should decode");
                    let expected_payload = MetricPayload::parse_from_bytes(&expected).expect("payload should decode");
                    // Re-encoding gives canonical bytes, which compare equal even for `NaN` values.
                    prop_assert_eq!(
                        actual_payload.write_to_bytes().unwrap(),
                        expected_payload.write_to_bytes().unwrap()
                    );
                    prop_assert_eq!(actual, expected);
                } else {
                    let actual_payload = SketchPayload::parse_from_bytes(&actual).expect("payload should decode");
                    let expected_payload = SketchPayload::parse_from_bytes(&expected).expect("payload should decode");
                    prop_assert_eq!(
                        actual_payload.write_to_bytes().unwrap(),
                        expected_payload.write_to_bytes().unwrap()
                    );

                    // `piecemeal` leaves out a packed field with no values, where the legacy encoder writes it empty.
                    let has_binless_sketch = expected_payload
                        .sketches
                        .iter()
                        .flat_map(|sketch| sketch.dogsketches.iter())
                        .any(|dogsketch| dogsketch.k.is_empty() && dogsketch.n.is_empty());
                    if !has_binless_sketch {
                        prop_assert_eq!(actual, expected);
                    }
                }
            }
        }
    }
}
