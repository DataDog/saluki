//! Unit tests for the DogStatsD source.
//!
//! Fixtures shared by more than one test module live here. Each submodule covers one concern of the source.

mod config;
mod decoder;
mod origin_capture;
mod readers;
mod supervision;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex as StdMutex,
    },
};

use bytes::{Buf as _, BufMut as _};
use metrics::{Key, Label};
use saluki_core::{
    components::{
        sources::{SourceBuilder as _, SourceContext},
        test_util::{ContextParts, Outputs, TestComponentDriver},
        ComponentContext,
    },
    data_model::{
        origin::{OriginTagCardinality, RawOrigin},
        tags::SharedTagSet,
    },
    pooling::helpers::get_pooled_object_via_builder,
    topology::EventsBuffer,
};
use saluki_env::{
    workload::{origin::ResolvedOrigin, EntityId},
    WorkloadProvider,
};
use saluki_io::{
    buf::{BytesBuffer, FixedSizeVec},
    deser::codec::dogstatsd::{DogStatsDCodec, DogStatsDCodecConfiguration, MetricPacket, ParsedPacket},
    net::{ConnectionAddress, ListenAddress, ProcessCredentials, ProcessIdentity},
};
use stringtheory::MetaString;

use super::{
    build_io_buffer_pool, filters::EnablePayloadsConfiguration, metrics::build_metrics, BufferDecodeContext,
    ContextResolvers, DecodeOutcome, DecoderContext, DogStatsDCaptureControl, DogStatsDConfiguration, DogStatsDDecoder,
    ListenerState, Received,
};
use crate::common::datadog::dogstatsd::{test_support::wait_until_inactive, TrafficCaptureReader};

const TEST_WINDOWS_PIPE_SECURITY_DESCRIPTOR: &str = "D:AI(A;;GA;;;WD)";

const TEST_BUFFER_SIZE: usize = 8192;

/// PID that [`pid_container_provider`] maps to [`pid_container_entity`].
const TEST_PID: i32 = 42;

fn test_component_context() -> ComponentContext {
    ComponentContext::test_source("dogstatsd_test")
}

/// A workload provider that maps PIDs to containers, and counts the lookups.
#[derive(Default)]
struct PidTestWorkloadProvider {
    pid_map: StdMutex<HashMap<u32, EntityId>>,
    resolution_count: AtomicUsize,
}

impl PidTestWorkloadProvider {
    fn with_pid_mapping(process_id: u32, entity_id: EntityId) -> Self {
        let mut pid_map = HashMap::new();
        pid_map.insert(process_id, entity_id);
        Self {
            pid_map: StdMutex::new(pid_map),
            resolution_count: AtomicUsize::new(0),
        }
    }

    fn resolution_count(&self) -> usize {
        self.resolution_count.load(Ordering::Relaxed)
    }

    #[cfg(target_os = "linux")]
    fn set_pid_mapping(&self, process_id: u32, entity_id: EntityId) {
        self.pid_map
            .lock()
            .expect("PID map lock should not be poisoned")
            .insert(process_id, entity_id);
    }
}

impl WorkloadProvider for PidTestWorkloadProvider {
    fn get_tags_for_entity(&self, _: &EntityId, _: OriginTagCardinality) -> Option<SharedTagSet> {
        None
    }

    fn get_resolved_origin(&self, _: RawOrigin<'_>) -> Option<ResolvedOrigin> {
        None
    }

    fn get_container_id_for_origin(&self, origin: &RawOrigin<'_>) -> Option<MetaString> {
        self.resolution_count.fetch_add(1, Ordering::Relaxed);
        self.pid_map
            .lock()
            .expect("PID map lock should not be poisoned")
            .get(&origin.process_id()?)
            .cloned()?
            .try_into_container()
    }
}

fn pid_container_entity() -> EntityId {
    EntityId::Container("pid-container".into())
}

/// A workload provider that maps [`TEST_PID`] to [`pid_container_entity`].
fn pid_container_provider() -> PidTestWorkloadProvider {
    PidTestWorkloadProvider::with_pid_mapping(TEST_PID as u32, pid_container_entity())
}

/// The address of a Unix socket peer whose credentials carry `pid`.
fn creds_peer(pid: i32) -> ConnectionAddress {
    ConnectionAddress::ProcessLike(ProcessIdentity::Credentials(ProcessCredentials { pid, uid: 0, gid: 0 }))
}

/// Builds the key of a counter that the test source registers, from its name and the labels after the component's own.
fn source_counter(name: &'static str, labels: &[(&'static str, &str)]) -> Key {
    let component_labels = [
        Label::from_static_parts("component_id", "dogstatsd_test"),
        Label::from_static_parts("component_type", "source"),
    ];
    let labels = labels.iter().map(|(key, value)| Label::new(*key, value.to_string()));
    Key::from_parts(name, component_labels.into_iter().chain(labels).collect::<Vec<_>>())
}

fn processed_metric_key(listener_type: &str, origin: Option<&str>) -> Key {
    let mut labels = vec![("listener_type", listener_type), ("message_type", "metrics")];
    labels.extend(origin.map(|origin| ("origin", origin)));
    source_counter("component_events_received_total", &labels)
}

fn parse_metric(input: &[u8]) -> MetricPacket<'_> {
    let codec = DogStatsDCodec::from_configuration(DogStatsDCodecConfiguration::default());
    match codec.decode_packet(input) {
        Ok(ParsedPacket::Metric(packet)) => packet,
        _ => panic!("{} should parse as a metric", String::from_utf8_lossy(input)),
    }
}

/// Builds the context of the source, along with its outputs.
///
/// Only useful for tests that drive pieces of the source directly. Hold the returned parts for as long as the test
/// runs, since they keep the outputs open. A test that runs the source itself goes through the driver, as the tests
/// in the `supervision` module do.
fn test_source_context() -> ContextParts<SourceContext, (), Outputs<EventsBuffer>> {
    TestComponentDriver::options()
        .with_component_id("dogstatsd_test")
        .source_context(DogStatsDConfiguration::for_test().outputs())
        .expect("the source's outputs should be valid")
}

fn test_decoder_context(origin_detection_enabled: bool) -> DecoderContext {
    DecoderContext {
        codec: DogStatsDCodec::from_configuration(DogStatsDCodecConfiguration::default()),
        context_resolvers: ContextResolvers::for_tests(true, None),
        default_hostname: MetaString::from_static("default-hostname"),
        enable_payloads: EnablePayloadsConfiguration::for_test(),
        origin_detection_enabled,
        origin_telemetry_enabled: false,
        stream_log_too_big: false,
        disable_verbose_logs: false,
        additional_tags: Vec::<String>::new().into(),
        traffic_capture: DogStatsDCaptureControl::new(PathBuf::new(), 1),
    }
}

fn test_io_buffer(payload: &[u8], capacity: usize) -> BytesBuffer {
    let mut buffer: BytesBuffer = get_pooled_object_via_builder(|| FixedSizeVec::with_capacity(capacity));
    buffer.put_slice(payload);
    buffer
}

fn named_pipe_listen_address() -> ListenAddress {
    ListenAddress::named_pipe_with_input_buffer_size(
        "datadog-dogstatsd",
        TEST_WINDOWS_PIPE_SECURITY_DESCRIPTOR,
        TEST_BUFFER_SIZE as u32,
    )
}

/// The state of a listener on `listen_addr` with a single-buffer I/O pool, no forwarder, and no required EOL.
fn test_listener_state(listen_addr: ListenAddress) -> ListenerState {
    let (io_buffer_pool, _shrinker) = build_io_buffer_pool(1, 1, TEST_BUFFER_SIZE);
    ListenerState::new(
        &test_source_context().context,
        listen_addr.clone(),
        false,
        None,
        io_buffer_pool,
        test_decoder_context(false),
        None,
    )
}

/// Prefixes `payload` with its length, as a UDS stream client frames it.
fn length_delimited(payload: &[u8]) -> Vec<u8> {
    let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(payload);
    frame
}

/// A decoder wired to a test source context, along with the outputs it dispatches to.
struct DecoderFixture {
    decoder: DogStatsDDecoder,
    outputs: Outputs<EventsBuffer>,
}

impl DecoderFixture {
    fn new(decoder_context: DecoderContext) -> Self {
        let source = test_source_context();
        Self {
            decoder: DogStatsDDecoder::new(source.context, decoder_context),
            outputs: source.outputs,
        }
    }

    /// Returns a decoder that shares the decoder context of `listener`, as the handler of a connected stream does.
    fn for_listener(listener: &ListenerState) -> Self {
        Self::new(listener.decoder_context.clone())
    }

    /// Hands `io_buffer`, holding `bytes_read` freshly read bytes, to the decoder, and returns the outcome along with
    /// the I/O buffer, which keeps any partial frame.
    async fn decode_once(
        &mut self, context: &mut BufferDecodeContext<'_>, mut io_buffer: BytesBuffer, bytes_read: usize,
        peer_addr: &ConnectionAddress,
    ) -> (DecodeOutcome, BytesBuffer) {
        let received = Received {
            bytes_read,
            peer_addr: peer_addr.clone(),
            process_origin: None,
        };
        let outcome = self.decoder.decode(context, &mut io_buffer, &received).await;
        (outcome, io_buffer)
    }
}

/// Stops `capture` and waits for its writer to finish.
fn stop_capture(capture: &DogStatsDCaptureControl) {
    capture.stop_capture();
    wait_until_inactive(|| capture.is_ongoing());
}

/// Reads every record of the capture file at `path` as its payload and PID.
fn read_capture_records(path: &Path) -> Vec<(Vec<u8>, i32)> {
    let mut reader = TrafficCaptureReader::from_path(path).expect("capture should be readable");
    let mut records = Vec::new();
    while let Some(record) = reader.read_next().expect("capture record should decode") {
        records.push((record.payload, record.pid));
    }
    records
}
