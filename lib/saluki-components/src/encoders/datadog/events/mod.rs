use std::io;

use async_trait::async_trait;
use datadog_protos::events::builders::{EventBuilder, EventsPayloadBuilder};
use http::{uri::PathAndQuery, HeaderValue, Method, Uri};
use piecemeal::{ScratchBuffer, ScratchWriter};
use saluki_common::iter::ReusableDeduplicator;
use saluki_core::{
    accounting::{MemoryBounds, MemoryBoundsBuilder},
    components::{encoders::*, BuildContext},
    data_model::{
        event::{eventd::EventD, Event, EventType},
        payload::{HttpPayload, Payload, PayloadMetadata, PayloadType},
        tags::Tag,
    },
    observability::ComponentMetricsExt as _,
    topology::PayloadsDispatcher,
};
use saluki_error::{ErrorContext as _, GenericError};
use saluki_io::compression::CompressionScheme;
use saluki_metrics::MetricsBuilder;
use tracing::{debug, error, warn};

use crate::common::datadog::{
    clamp_payload_limits,
    io::RB_BUFFER_CHUNK_SIZE,
    request_builder::{EndpointEncoder, FlushedRequest, RequestBuilder},
    telemetry::ComponentTelemetry,
    DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT, DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT,
};

const MAX_EVENTS_PER_PAYLOAD: usize = 100;

static CONTENT_TYPE_PROTOBUF: HeaderValue = HeaderValue::from_static("application/x-protobuf");

/// Datadog Events incremental encoder.
///
/// Generates Datadog Events payloads for the Datadog platform.
#[derive(Debug)]
pub struct DatadogEventsConfiguration {
    /// Maximum compressed size, in bytes, of an events payload.
    ///
    /// This uses the same generic event payload setting as the Datadog Agent. ADP sends events to
    /// `/api/v1/events_batch`, so the effective value is clamped to that endpoint's global intake limit of 3,200,000
    /// bytes. If set to `0`, every non-empty compressed payload exceeds the limit and is dropped during flush.
    ///
    /// Defaults to 2,621,440 bytes.
    pub max_payload_size: usize,

    /// Maximum uncompressed size, in bytes, of an events payload.
    ///
    /// This uses the same generic event payload setting as the Datadog Agent. ADP sends events to
    /// `/api/v1/events_batch`, so the effective value is clamped to that endpoint's global intake limit of 62,914,560
    /// bytes. Values smaller than the minimum endpoint framing size prevent the request builder from starting.
    ///
    /// Defaults to 4,194,304 bytes.
    pub max_uncompressed_payload_size: usize,

    /// Compression kind to use for the request payloads.
    ///
    /// Defaults to `zstd`.
    pub compressor_kind: String,

    /// The compression level to use when `zstd` is the algorithm.
    ///
    /// Ignored for algorithms other than `zstd`.
    pub zstd_level: i32,

    /// Whether to log event payload contents before encoding.
    ///
    /// This logs decoded event objects, not the encoded HTTP body.
    ///
    /// Defaults to `false`.
    pub log_payloads: bool,
}

#[async_trait]
impl IncrementalEncoderBuilder for DatadogEventsConfiguration {
    type Output = DatadogEvents;

    fn input_event_type(&self) -> EventType {
        EventType::EventD
    }

    fn output_payload_type(&self) -> PayloadType {
        PayloadType::Http
    }

    async fn build(&self, context: BuildContext) -> Result<Self::Output, GenericError> {
        let metrics_builder = MetricsBuilder::from_component_context(context.component_context());
        let telemetry = ComponentTelemetry::from_builder(&metrics_builder);
        let compression_scheme = CompressionScheme::new(&self.compressor_kind, self.zstd_level);

        // Create our request builder.
        let mut request_builder =
            RequestBuilder::new(EventsEndpointEncoder::new(), compression_scheme, RB_BUFFER_CHUNK_SIZE).await?;
        let (uncompressed_limit, compressed_limit) = clamp_payload_limits(
            self.max_uncompressed_payload_size,
            self.max_payload_size,
            DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT,
            DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT,
        );
        request_builder.with_len_limits(uncompressed_limit, compressed_limit)?;
        request_builder.with_max_inputs_per_payload(MAX_EVENTS_PER_PAYLOAD);

        Ok(DatadogEvents {
            request_builder,
            telemetry,
            log_payloads: self.log_payloads,
        })
    }
}

impl MemoryBounds for DatadogEventsConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        // TODO: How do we properly represent the requests we can generate that may be sitting around in-flight?
        //
        // Theoretically, we'll end up being limited by the size of the downstream forwarder's interconnect, and however
        // many payloads it will buffer internally... so realistically the firm limit boils down to the forwarder itself
        // but we'll have a hard time in the forwarder knowing the maximum size of any given payload being sent in, which
        // then makes it hard to calculate a proper firm bound even though we know the rest of the values required to
        // calculate the firm bound.
        builder.minimum().with_single_value::<DatadogEvents>("component struct");

        builder
            .firm()
            // Capture the size of the "split re-encode" buffer in the request builder, which is where we keep owned
            // versions of events that we encode in case we need to actually re-encode them during a split operation.
            .with_array::<EventD>("events split re-encode buffer", MAX_EVENTS_PER_PAYLOAD);
    }
}

pub struct DatadogEvents {
    request_builder: RequestBuilder<EventsEndpointEncoder>,
    telemetry: ComponentTelemetry,
    log_payloads: bool,
}

#[async_trait]
impl IncrementalEncoder for DatadogEvents {
    async fn process_event(&mut self, event: Event) -> Result<ProcessResult, GenericError> {
        let eventd = match event.try_into_event_d() {
            Some(eventd) => eventd,
            None => return Ok(ProcessResult::Continue),
        };

        if self.log_payloads {
            debug!(event = ?eventd, "Flushing event.");
        }

        match self.request_builder.encode(eventd).await {
            Ok(None) => Ok(ProcessResult::Continue),
            Ok(Some(eventd)) => Ok(ProcessResult::FlushRequired(Event::EventD(eventd))),
            Err(e) => {
                if e.is_recoverable() {
                    warn!(error = %e, "Failed to encode Datadog event due to recoverable error. Continuing...");

                    // TODO: Get the actual number of events dropped from the error itself.
                    self.telemetry.events_dropped_encoder().increment(1);

                    Ok(ProcessResult::Continue)
                } else {
                    Err(e).error_context("Failed to encode Datadog event due to unrecoverable error.")
                }
            }
        }
    }

    async fn flush(&mut self, dispatcher: &PayloadsDispatcher) -> Result<usize, FlushError> {
        let mut dispatched_events = 0;
        let pending_events = self.request_builder.pending_inputs();

        let maybe_requests = self.request_builder.flush().await;
        for maybe_request in maybe_requests {
            match maybe_request {
                Ok(FlushedRequest { inputs, request, .. }) => {
                    let payload_meta = PayloadMetadata::from_event_count(inputs);
                    let http_payload = HttpPayload::new(payload_meta, request);
                    let payload = Payload::Http(http_payload);

                    dispatcher
                        .dispatch(payload)
                        .await
                        .map_err(|source| FlushError::new(dispatched_events, source))?;
                    dispatched_events += inputs;
                }
                Err(e) => error!(error = %e, "Failed to build Datadog events payload. Continuing..."),
            }
        }

        // Events that were queued but not dispatched were in a payload that couldn't be built, such as one that exceeded
        // the size limit and couldn't be split. They're gone, so report them as dropped.
        let dropped_events = pending_events.saturating_sub(dispatched_events);
        if dropped_events > 0 {
            self.telemetry.events_dropped_encoder().increment(dropped_events as u64);
        }

        Ok(dispatched_events)
    }
}

#[derive(Debug)]
struct EventsEndpointEncoder {
    scratch: ScratchWriter<Vec<u8>>,
    tags_deduplicator: ReusableDeduplicator<Tag>,
}

impl EventsEndpointEncoder {
    fn new() -> Self {
        Self {
            scratch: ScratchWriter::default(),
            tags_deduplicator: ReusableDeduplicator::new(),
        }
    }
}

impl EndpointEncoder for EventsEndpointEncoder {
    type Input = EventD;
    type EncodeError = io::Error;

    fn encoder_name() -> &'static str {
        "events"
    }

    fn compressed_size_limit(&self) -> usize {
        DEFAULT_INTAKE_COMPRESSED_SIZE_LIMIT
    }

    fn uncompressed_size_limit(&self) -> usize {
        DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT
    }

    fn encode(&mut self, input: &Self::Input, buffer: &mut Vec<u8>) -> Result<(), Self::EncodeError> {
        let mut payload = EventsPayloadBuilder::new(&mut self.scratch);
        payload.add_events(|event| write_event(event, input, &mut self.tags_deduplicator))?;
        payload.finish(buffer)
    }

    fn endpoint_uri(&self) -> Uri {
        PathAndQuery::from_static("/api/v1/events_batch").into()
    }

    fn endpoint_method(&self) -> Method {
        Method::POST
    }

    fn content_type(&self) -> HeaderValue {
        CONTENT_TYPE_PROTOBUF.clone()
    }
}

/// Writes an event.
///
/// Fields are written in field number order, and empty fields are left out, so the output is the canonical encoding
/// of the event.
fn write_event<S: ScratchBuffer>(
    event: &mut EventBuilder<'_, S>, eventd: &EventD, tags_deduplicator: &mut ReusableDeduplicator<Tag>,
) -> io::Result<()> {
    if !eventd.title().is_empty() {
        event.title(eventd.title())?;
    }

    if !eventd.text().is_empty() {
        event.text(eventd.text())?;
    }

    if let Some(timestamp) = eventd.timestamp().filter(|ts| *ts != 0) {
        event.ts(timestamp as i64)?;
    }

    if let Some(priority) = eventd.priority() {
        event.priority(priority.as_str())?;
    }

    if let Some(hostname) = eventd.hostname().filter(|hostname| !hostname.is_empty()) {
        event.host(hostname)?;
    }

    let chained_tags = eventd.tags().into_iter().chain(eventd.origin_tags());
    let deduplicated_tags = tags_deduplicator.deduplicated(chained_tags);
    event.tags(|tags| tags.add_many(deduplicated_tags))?;

    if let Some(alert_type) = eventd.alert_type() {
        event.alert_type(alert_type.as_str())?;
    }

    if let Some(aggregation_key) = eventd.aggregation_key() {
        event.aggregation_key(aggregation_key)?;
    }

    if let Some(source_type_name) = eventd.source_type_name() {
        event.source_type_name(source_type_name)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use datadog_protos::events as proto;
    use proptest::prelude::*;
    use protobuf::Message as _;
    use saluki_common::iter::ReusableDeduplicator;
    use saluki_core::data_model::{
        event::eventd::{AlertType, EventD, Priority},
        tags::{Tag, TagSet},
    };
    use saluki_io::compression::CompressionScheme;
    use stringtheory::MetaString;

    use super::EventsEndpointEncoder;
    use crate::common::datadog::{
        io::RB_BUFFER_CHUNK_SIZE,
        request_builder::{EndpointEncoder as _, FlushedRequest, RequestBuilder},
        DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT,
    };

    fn tag_set<const N: usize>(tags: [&'static str; N]) -> TagSet {
        tags.into_iter().map(Tag::from_static).collect()
    }

    fn encode(encoder: &mut EventsEndpointEncoder, eventd: &EventD) -> Vec<u8> {
        let mut buffer = Vec::new();
        encoder.encode(eventd, &mut buffer).expect("event should encode");
        buffer
    }

    fn encode_and_decode(eventd: &EventD) -> proto::Event {
        let buffer = encode(&mut EventsEndpointEncoder::new(), eventd);
        let mut payload = proto::EventsPayload::parse_from_bytes(&buffer).expect("payload should decode");
        assert_eq!(
            1,
            payload.events.len(),
            "each encoded input should hold exactly one event"
        );
        payload.events.remove(0)
    }

    /// Builds the message for an event with the generated `protobuf` types.
    ///
    /// `protobuf` writes fields in field number order and leaves out empty fields, so this is the reference for the
    /// bytes that the encoder writes.
    fn reference_event(eventd: &EventD) -> proto::Event {
        let mut event = proto::Event::new();
        event.set_title(eventd.title().into());
        event.set_text(eventd.text().into());

        if let Some(timestamp) = eventd.timestamp() {
            event.set_ts(timestamp as i64);
        }

        if let Some(priority) = eventd.priority() {
            event.set_priority(priority.as_str().into());
        }

        if let Some(alert_type) = eventd.alert_type() {
            event.set_alert_type(alert_type.as_str().into());
        }

        if let Some(hostname) = eventd.hostname() {
            event.set_host(hostname.into());
        }

        if let Some(aggregation_key) = eventd.aggregation_key() {
            event.set_aggregation_key(aggregation_key.into());
        }

        if let Some(source_type_name) = eventd.source_type_name() {
            event.set_source_type_name(source_type_name.into());
        }

        let mut tags_deduplicator = ReusableDeduplicator::new();
        let chained_tags = eventd.tags().into_iter().chain(eventd.origin_tags());
        event.set_tags(
            tags_deduplicator
                .deduplicated(chained_tags)
                .map(|tag| tag.as_str().into())
                .collect(),
        );

        event
    }

    fn arb_string() -> impl Strategy<Value = String> {
        prop_oneof![Just(String::new()), "\\PC{1,16}"]
    }

    fn arb_tag_set() -> impl Strategy<Value = TagSet> {
        // A small alphabet makes overlaps between the event tags and the origin tags likely.
        prop::collection::vec(prop_oneof![Just(String::new()), "[ab]{1,2}(:[ab]{1,2})?"], 0..6)
            .prop_map(|tags| tags.into_iter().map(Tag::from).collect())
    }

    fn arb_eventd() -> impl Strategy<Value = EventD> {
        (
            (arb_string(), arb_string(), proptest::option::of(any::<u64>())),
            (
                proptest::option::of(prop_oneof![Just(Priority::Normal), Just(Priority::Low)]),
                proptest::option::of(prop_oneof![
                    Just(AlertType::Info),
                    Just(AlertType::Error),
                    Just(AlertType::Warning),
                    Just(AlertType::Success),
                ]),
            ),
            (proptest::option::of(arb_string()), arb_string(), arb_string()),
            (arb_tag_set(), arb_tag_set()),
        )
            .prop_map(
                |(
                    (title, text, timestamp),
                    (priority, alert_type),
                    (hostname, aggregation_key, source_type_name),
                    (tags, origin_tags),
                )| {
                    EventD::new(title, text)
                        .with_timestamp(timestamp)
                        .with_priority(priority)
                        .with_alert_type(alert_type)
                        .with_hostname(hostname.map(MetaString::from))
                        .with_aggregation_key(MetaString::from(aggregation_key))
                        .with_source_type_name(MetaString::from(source_type_name))
                        .with_tags(tags)
                        .with_origin_tags(origin_tags)
                },
            )
    }

    #[test]
    fn encode_maps_all_documented_fields() {
        let eventd = EventD::new("deploy", "release rolled out")
            .with_timestamp(1_700_000_000u64)
            .with_priority(Priority::Low)
            .with_alert_type(AlertType::Error)
            .with_hostname(MetaString::from_static("host-a"))
            .with_aggregation_key(MetaString::from_static("deploy-key"))
            .with_source_type_name(MetaString::from_static("my-source"));

        let encoded = encode_and_decode(&eventd);

        assert_eq!("deploy", encoded.title());
        assert_eq!("release rolled out", encoded.text());
        assert_eq!(1_700_000_000, encoded.ts());
        assert_eq!("low", encoded.priority());
        assert_eq!("error", encoded.alert_type());
        assert_eq!("host-a", encoded.host());
        assert_eq!("deploy-key", encoded.aggregation_key());
        assert_eq!("my-source", encoded.source_type_name());
    }

    #[test]
    fn encode_applies_defaults_and_skips_empty_string_fields() {
        // `EventD::new` defaults the priority to `normal` and the alert type to `info`. An unset timestamp and the
        // empty host/aggregation-key/source-type fields are treated as absent and left at their protobuf defaults.
        let eventd = EventD::new("title-only", "body");
        let encoded = encode_and_decode(&eventd);

        assert_eq!("title-only", encoded.title());
        assert_eq!("body", encoded.text());
        assert_eq!(0, encoded.ts());
        assert_eq!("normal", encoded.priority());
        assert_eq!("info", encoded.alert_type());
        assert_eq!("", encoded.host());
        assert_eq!("", encoded.aggregation_key());
        assert_eq!("", encoded.source_type_name());
        assert!(encoded.tags().is_empty());
    }

    #[test]
    fn encode_deduplicates_tags_across_origin_tags() {
        // Event tags and origin tags are chained then deduplicated, so an overlapping tag is written only once.
        let eventd = EventD::new("dedup", "body")
            .with_tags(tag_set(["env:prod", "team:core"]))
            .with_origin_tags(tag_set(["env:prod", "region:us"]));
        let encoded = encode_and_decode(&eventd);

        let tags = encoded.tags().iter().map(String::as_str).collect::<BTreeSet<_>>();
        assert_eq!(BTreeSet::from(["env:prod", "team:core", "region:us"]), tags);
        assert_eq!(
            3,
            encoded.tags().len(),
            "the overlapping `env:prod` tag should not be duplicated"
        );
    }

    #[tokio::test]
    async fn split_payloads_decode_to_every_event_in_order() {
        let titles = ["first", "second", "third", "fourth"];
        let events = titles
            .iter()
            .map(|title| EventD::new(*title, "body").with_tags(tag_set(["env:prod"])))
            .collect::<Vec<_>>();

        let mut request_builder = RequestBuilder::new(
            EventsEndpointEncoder::new(),
            CompressionScheme::noop(),
            RB_BUFFER_CHUNK_SIZE,
        )
        .await
        .expect("request builder should be created");
        for eventd in &events {
            let result = request_builder
                .encode(eventd.clone())
                .await
                .expect("event should encode");
            assert!(result.is_none(), "every event should fit in the first payload");
        }

        // Without compression, the payload is as large as the encoded events, so this limit makes the request builder
        // split the payload in two, and encode each event again.
        let mut encoder = EventsEndpointEncoder::new();
        let payload_len = events
            .iter()
            .map(|eventd| encode(&mut encoder, eventd).len())
            .sum::<usize>();
        request_builder
            .with_len_limits(DEFAULT_INTAKE_UNCOMPRESSED_SIZE_LIMIT, payload_len - 1)
            .expect("limits should be valid");

        let mut decoded_titles = Vec::new();
        let requests = request_builder.flush().await;
        assert_eq!(2, requests.len(), "the payload should be split in two");
        for request in requests {
            let FlushedRequest {
                inputs: event_count,
                request,
                ..
            } = request.expect("request should be built");
            let body = request.into_body().into_bytes();
            let payload = proto::EventsPayload::parse_from_bytes(&body).expect("payload should decode");
            assert_eq!(event_count, payload.events.len());
            decoded_titles.extend(payload.events.iter().map(|event| event.title().to_string()));
        }

        assert_eq!(titles.as_slice(), decoded_titles.as_slice());
    }

    proptest! {
        #[test]
        fn property_test_encoded_events_match_reference_encoding(events in prop::collection::vec(arb_eventd(), 1..4)) {
            // One encoder for every event, so that state left over from a previous event would show up.
            let mut encoder = EventsEndpointEncoder::new();
            for eventd in &events {
                let mut expected = proto::EventsPayload::new();
                expected.events.push(reference_event(eventd));
                let expected = expected.write_to_bytes().expect("reference payload should encode");

                prop_assert_eq!(encode(&mut encoder, eventd), expected);
            }
        }
    }
}
