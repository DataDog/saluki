use std::time::Duration;

use saluki_io::net::ProcessCredentialsError;
use saluki_metrics::test::TestRecorder;

use super::*;
use crate::sources::dogstatsd::{build_capture_record, REPLAY_CREDENTIALS_GID};
use crate::sources::dogstatsd::{
    origin_detection_error_for_telemetry, resolve_process_origin, DecodeOutcome, ProcessOrigin,
};

/// Starts a capture written to a fresh temporary directory, returned alongside it to keep it alive.
fn start_capture() -> (tempfile::TempDir, DogStatsDCaptureControl, PathBuf) {
    let capture_directory = tempfile::tempdir().expect("temporary capture directory should be created");
    let capture = DogStatsDCaptureControl::new(capture_directory.path().to_path_buf(), 1);
    capture.set_ready(true);
    let capture_path = capture
        .start_capture(None, Duration::from_secs(30), false)
        .expect("capture should start");
    (capture_directory, capture, capture_path)
}

#[tokio::test]
async fn named_pipe_messages_are_written_to_an_active_capture() {
    let (_capture_directory, capture, capture_path) = start_capture();
    let listener = capturing_listener_state(named_pipe_listen_address(), &capture);
    let mut fixture = DecoderFixture::for_listener(&listener);
    let peer_addr = ConnectionAddress::ProcessLike(ProcessIdentity::Unavailable);

    // Each message is one capture record, and empty messages are skipped.
    let payload = b"captured.named_pipe.one:1|c\n\ncaptured.named_pipe.two:1|c\n";
    let io_buffer = test_io_buffer(payload, TEST_BUFFER_SIZE);
    let (outcome, _) = fixture
        .decode_once(&mut listener.decode_context(), io_buffer, payload.len(), &peer_addr)
        .await;
    assert_eq!(outcome, DecodeOutcome::Continue);
    stop_capture(&capture);

    assert_eq!(
        read_capture_records(&capture_path),
        [
            (b"captured.named_pipe.one:1|c".to_vec(), 0),
            (b"captured.named_pipe.two:1|c".to_vec(), 0),
        ]
    );
}

#[tokio::test]
async fn each_listener_counts_and_captures_packets_at_its_own_unit() {
    let messages: [&[u8]; 4] = [b"unit.one:1|c", b"unit.two:1|c", b"unit.three:1|c", b"unit.four:1|c"];
    let newline_delimited = messages.join(&b'\n');
    let newline_terminated = [&newline_delimited[..], b"\n"].concat();
    // Two outer frames of two messages each.
    let outer_frames = [&messages[..2], &messages[2..]]
        .iter()
        .map(|pair| pair.join(&b'\n'))
        .collect::<Vec<_>>();
    let length_prefixed = outer_frames
        .iter()
        .flat_map(|frame| length_delimited(frame))
        .collect::<Vec<_>>();

    let messages_as_records = messages.iter().map(|message| message.to_vec()).collect::<Vec<_>>();
    let tcp_addr = ListenAddress::Tcp(([127, 0, 0, 1], 8125).into());
    let udp_addr = ListenAddress::Udp(([127, 0, 0, 1], 8125).into());
    // Each case is a listener, what it reads, how many packets that counts as, and the records it captures.
    let cases = [
        (udp_addr, &newline_delimited, 1, vec![]),
        (
            ListenAddress::Unixgram("/tmp/dsd.sock".into()),
            &newline_delimited,
            1,
            vec![newline_delimited.clone()],
        ),
        (tcp_addr, &length_prefixed, 2, vec![]),
        (
            ListenAddress::Unix("/tmp/dsd.socket".into()),
            &length_prefixed,
            2,
            outer_frames.clone(),
        ),
        (named_pipe_listen_address(), &newline_terminated, 4, messages_as_records),
    ];

    for (listen_addr, payload, expected_packets, expected_records) in cases {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let (_capture_directory, capture, capture_path) = start_capture();
        let listener_type = listen_addr.listener_type();
        let listener = capturing_listener_state(listen_addr, &capture);
        let mut fixture = DecoderFixture::for_listener(&listener);

        let io_buffer = test_io_buffer(payload, TEST_BUFFER_SIZE);
        let (outcome, io_buffer) = fixture
            .decode_once(
                &mut listener.decode_context(),
                io_buffer,
                payload.len(),
                &creds_peer(TEST_PID),
            )
            .await;
        assert_eq!(outcome, DecodeOutcome::Continue, "{listener_type}");
        assert_eq!(io_buffer.remaining(), 0, "{listener_type}");
        stop_capture(&capture);

        assert_eq!(
            recorder.counter(source_counter(
                "component_packets_received_total",
                &[("listener_type", listener_type), ("state", "ok")],
            )),
            Some(expected_packets),
            "packets counted by {listener_type}"
        );
        let records = read_capture_records(&capture_path)
            .into_iter()
            .map(|(payload, _)| payload)
            .collect::<Vec<_>>();
        assert_eq!(records, expected_records, "records captured by {listener_type}");
    }
}

/// Feeds `data` through the decoder the same way the connected stream reader does: each read fills whatever
/// space is left in the I/O buffer after collapsing any partial frame retained from the previous read.
async fn feed_connected_stream(
    fixture: &mut DecoderFixture, context: &mut BufferDecodeContext<'_>, mut io_buffer: BytesBuffer, mut data: &[u8],
    peer_addr: &ConnectionAddress,
) -> BytesBuffer {
    use saluki_io::buf::CollapsibleReadWriteIoBuffer as _;

    while !data.is_empty() {
        io_buffer.collapse();
        let bytes_read = io_buffer.remaining_mut().min(data.len());
        io_buffer.put_slice(&data[..bytes_read]);
        data = &data[bytes_read..];

        let (outcome, returned_buffer) = fixture.decode_once(context, io_buffer, bytes_read, peer_addr).await;
        assert_eq!(outcome, DecodeOutcome::Continue);
        io_buffer = returned_buffer;
    }
    io_buffer
}

/// The state of a listener on `listen_addr` that writes to `capture`.
fn capturing_listener_state(listen_addr: ListenAddress, capture: &DogStatsDCaptureControl) -> ListenerState {
    ListenerState {
        decoder_context: DecoderContext {
            traffic_capture: capture.clone(),
            ..test_decoder_context(false)
        },
        ..test_listener_state(listen_addr)
    }
}

/// A decoder for a UDS stream listener that writes to `capture`.
fn capturing_stream_decoder(capture: &DogStatsDCaptureControl) -> (ListenerState, DecoderFixture) {
    let listener = capturing_listener_state(ListenAddress::Unix("/tmp/dsd.socket".into()), capture);
    // The metrics output holds more buffers than the test dispatches, so nothing needs to drain it.
    let fixture = DecoderFixture::for_listener(&listener);
    (listener, fixture)
}

fn stream_test_payloads(count: usize) -> Vec<Vec<u8>> {
    // 57 lines of 26 bytes gives 1,486-byte frames, which never align with the 8,192-byte I/O buffer.
    (0..count).map(|_| b"capture.stream.metric:1|c\n".repeat(57)).collect()
}

#[tokio::test]
async fn uds_stream_capture_records_every_outer_frame_across_reads() {
    let peer_addr = creds_peer(TEST_PID);
    let (_capture_directory, capture, capture_path) = start_capture();
    let (listener, mut fixture) = capturing_stream_decoder(&capture);
    let mut context = listener.decode_context();

    let payloads = stream_test_payloads(40);
    let stream = payloads
        .iter()
        .flat_map(|payload| length_delimited(payload))
        .collect::<Vec<_>>();
    let io_buffer = test_io_buffer(&[], TEST_BUFFER_SIZE);
    let io_buffer = feed_connected_stream(&mut fixture, &mut context, io_buffer, &stream, &peer_addr).await;
    assert_eq!(io_buffer.remaining(), 0);

    stop_capture(&capture);
    let records = read_capture_records(&capture_path);
    assert_eq!(records.len(), payloads.len());
    for ((payload, pid), expected) in records.iter().zip(&payloads) {
        assert_eq!(payload, expected);
        assert_eq!(*pid, TEST_PID);
    }
}

#[tokio::test]
async fn uds_stream_capture_starting_mid_frame_captures_from_next_whole_frame_and_stops_cleanly() {
    let peer_addr = ConnectionAddress::ProcessLike(ProcessIdentity::Unavailable);
    let capture_directory = tempfile::tempdir().expect("temporary capture directory should be created");
    let capture = DogStatsDCaptureControl::new(capture_directory.path().to_path_buf(), 1);
    capture.set_ready(true);
    let (listener, mut fixture) = capturing_stream_decoder(&capture);
    let mut context = listener.decode_context();

    let payloads = stream_test_payloads(20);
    let stream = payloads
        .iter()
        .flat_map(|payload| length_delimited(payload))
        .collect::<Vec<_>>();
    let frame_len = stream.len() / payloads.len();

    // Before capture starts, deliver the first frame plus half of the second.
    let split = frame_len + frame_len / 2;
    let io_buffer = test_io_buffer(&[], TEST_BUFFER_SIZE);
    let io_buffer = feed_connected_stream(&mut fixture, &mut context, io_buffer, &stream[..split], &peer_addr).await;
    assert_eq!(io_buffer.remaining(), frame_len / 2);

    let capture_path = capture
        .start_capture(None, Duration::from_secs(30), false)
        .expect("capture should start");
    let io_buffer = feed_connected_stream(&mut fixture, &mut context, io_buffer, &stream[split..], &peer_addr).await;
    stop_capture(&capture);
    let records = read_capture_records(&capture_path);

    assert_eq!(records.len(), payloads.len() - 1);
    for ((payload, _), expected) in records.iter().zip(&payloads[1..]) {
        assert_eq!(payload, expected);
    }

    // Once capture has stopped, the connection keeps decoding.
    let more = length_delimited(&payloads[0]);
    let io_buffer = feed_connected_stream(&mut fixture, &mut context, io_buffer, &more, &peer_addr).await;
    assert_eq!(io_buffer.remaining(), 0);
}

#[tokio::test]
async fn uds_stream_empty_outer_frames_count_as_packets_but_are_not_captured() {
    let recorder = TestRecorder::default();
    let _recorder_guard = metrics::set_default_local_recorder(&recorder);
    let (_capture_directory, capture, capture_path) = start_capture();
    let (listener, mut fixture) = capturing_stream_decoder(&capture);

    let stream = [length_delimited(b""), length_delimited(b"empty.neighbor:1|c\n")].concat();
    let io_buffer = test_io_buffer(&stream, TEST_BUFFER_SIZE);
    let (outcome, _) = fixture
        .decode_once(
            &mut listener.decode_context(),
            io_buffer,
            stream.len(),
            &creds_peer(TEST_PID),
        )
        .await;
    assert_eq!(outcome, DecodeOutcome::Continue);
    stop_capture(&capture);

    assert_eq!(
        recorder.counter(source_counter(
            "component_packets_received_total",
            &[("listener_type", "unix"), ("state", "ok")],
        )),
        Some(2)
    );
    assert_eq!(
        read_capture_records(&capture_path),
        [(b"empty.neighbor:1|c\n".to_vec(), TEST_PID)]
    );
}

#[tokio::test]
async fn uds_stream_capture_keeps_last_pid_for_reads_without_credentials() {
    let (_capture_directory, capture, capture_path) = start_capture();
    let (listener, mut fixture) = capturing_stream_decoder(&capture);
    let mut context = listener.decode_context();

    // The first read carries the sender's credentials, and the second carries none.
    let payloads = stream_test_payloads(2);
    let unavailable = ConnectionAddress::ProcessLike(ProcessIdentity::Unavailable);
    let mut io_buffer = test_io_buffer(&[], TEST_BUFFER_SIZE);
    for (payload, peer_addr) in payloads.iter().zip([creds_peer(TEST_PID), unavailable]) {
        let frame = length_delimited(payload);
        io_buffer = feed_connected_stream(&mut fixture, &mut context, io_buffer, &frame, &peer_addr).await;
    }
    assert_eq!(io_buffer.remaining(), 0);

    stop_capture(&capture);
    let pids = read_capture_records(&capture_path)
        .into_iter()
        .map(|(_, pid)| pid)
        .collect::<Vec<_>>();
    assert_eq!(pids, [TEST_PID, TEST_PID]);
}

#[tokio::test]
async fn origin_telemetry_records_resolved_origin_only_when_origin_detection_is_enabled() {
    // Counts of processed metrics with the resolved origin, and with the empty origin.
    let cases = [(false, None, Some(1)), (true, Some(1), Some(0))];

    for (origin_detection_enabled, resolved_count, unresolved_count) in cases {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let listen_addr = ListenAddress::Unixgram("/tmp/dsd.sock".into());
        let metrics = build_metrics(&listen_addr, &test_component_context(), true);
        let decoder_ctx = test_decoder_context(origin_detection_enabled);
        let mut fixture = DecoderFixture::new(decoder_ctx.clone());
        let process_origin =
            resolve_process_origin(&decoder_ctx, Some(&pid_container_provider()), &creds_peer(TEST_PID));

        let event = fixture
            .decoder
            .handle_frame(b"test_metric:1|c", &metrics, process_origin.as_ref())
            .expect("frame should parse");

        assert!(event.is_some(), "origin detection enabled: {origin_detection_enabled}");
        assert_eq!(
            recorder.counter(processed_metric_key("unixgram", Some("container_id://pid-container"))),
            resolved_count,
            "resolved origin, origin detection enabled: {origin_detection_enabled}"
        );
        assert_eq!(
            recorder.counter(processed_metric_key("unixgram", Some(""))),
            unresolved_count,
            "empty origin, origin detection enabled: {origin_detection_enabled}"
        );
    }
}

#[test]
fn origin_detection_telemetry_errors_require_origin_detection_and_received_bytes() {
    // Which credential errors count is up to `ProcessIdentity::is_telemetry_error`, so a single error suffices here.
    let peer_addr = ConnectionAddress::ProcessLike(ProcessIdentity::Error(ProcessCredentialsError::ZeroPid));
    let cases = [
        (true, 1, Some(ProcessCredentialsError::ZeroPid)),
        (false, 1, None),
        (true, 0, None),
    ];

    for (origin_detection_enabled, bytes_read, expected) in cases {
        let error = origin_detection_error_for_telemetry(origin_detection_enabled, bytes_read, &peer_addr);
        assert_eq!(
            error.map(|error| error.identifier()),
            expected.map(|error| error.identifier()),
            "origin detection enabled: {origin_detection_enabled}, bytes read: {bytes_read}"
        );
    }
}

#[test]
fn resolve_process_origin_pins_live_entity() {
    let (_capture_directory, traffic_capture, _) = start_capture();
    let decoder_ctx = DecoderContext {
        traffic_capture: traffic_capture.clone(),
        ..test_decoder_context(true)
    };

    assert_eq!(
        resolve_process_origin(&decoder_ctx, Some(&pid_container_provider()), &creds_peer(TEST_PID)),
        Some(ProcessOrigin::Pinned(Some(pid_container_entity())))
    );

    stop_capture(&traffic_capture);
}

#[test]
fn resolve_process_origin_skips_live_lookup_when_unused() {
    let workload_provider = pid_container_provider();
    let decoder_ctx = test_decoder_context(false);

    assert_eq!(
        resolve_process_origin(&decoder_ctx, Some(&workload_provider), &creds_peer(TEST_PID)),
        None
    );
    assert_eq!(workload_provider.resolution_count(), 0);
}

#[tokio::test]
async fn resolve_process_origin_pins_live_entity_during_capture() {
    let workload_provider = pid_container_provider();
    let (_capture_directory, traffic_capture, _) = start_capture();

    let decoder_ctx = DecoderContext {
        traffic_capture: traffic_capture.clone(),
        ..test_decoder_context(false)
    };

    assert_eq!(
        resolve_process_origin(&decoder_ctx, Some(&workload_provider), &creds_peer(TEST_PID)),
        Some(ProcessOrigin::Pinned(Some(pid_container_entity())))
    );
    assert_eq!(workload_provider.resolution_count(), 1);

    stop_capture(&traffic_capture);
}

#[test]
fn build_capture_record_ignores_payload_local_data() {
    let record = build_capture_record(None, None, b"test.metric:1|c|c:ci-local-container\n");

    assert_eq!(record.container_id, None);
}

#[test]
fn resolve_process_origin_pins_nothing_without_workload_provider() {
    let peer_addr = ConnectionAddress::ProcessLike(ProcessIdentity::Credentials(ProcessCredentials {
        pid: 12345,
        uid: 1000,
        gid: 1000,
    }));

    let decoder_ctx = test_decoder_context(true);

    assert_eq!(
        resolve_process_origin(&decoder_ctx, None, &peer_addr),
        Some(ProcessOrigin::Pinned(None))
    );
}

#[test]
fn resolve_process_origin_unpacks_captured_pid_when_replay_gid_present() {
    let captured_pid: u32 = 99887766;
    let peer_addr = ConnectionAddress::ProcessLike(ProcessIdentity::Credentials(ProcessCredentials {
        pid: 12345,        // our PID (irrelevant for replay)
        uid: captured_pid, // captured PID packed by the sender
        gid: REPLAY_CREDENTIALS_GID,
    }));

    let (_capture_directory, traffic_capture, _) = start_capture();

    let decoder_ctx = DecoderContext {
        traffic_capture: traffic_capture.clone(),
        ..test_decoder_context(true)
    };

    assert_eq!(
        resolve_process_origin(&decoder_ctx, None, &peer_addr),
        Some(ProcessOrigin::Replay(captured_pid))
    );

    stop_capture(&traffic_capture);
}
