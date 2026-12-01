use std::{
    sync::{
        atomic::{
            AtomicBool, AtomicU64,
            Ordering::{AcqRel, Relaxed},
        },
        mpsc as std_mpsc, Arc,
    },
    time::{Duration, Instant},
};

use metrics::gauge;
use saluki_common::time::get_unix_timestamp_nanos;
use saluki_error::{generic_error, GenericError};
use thingbuf::mpsc::{self, errors::TrySendError};
use tracing::Event;

use super::event::{CondensedEvent, EventHydrator};
use super::event_buffer::EventBuffer;
use super::render::render_segments;
use super::segment::CompressedSegments;
use super::RingBufferConfig;

const METRICS_PUBLISH_INTERVAL: Duration = Duration::from_secs(1);

struct Metrics {
    // Locally tracked values.
    events_total: u64,
    events_live: u64,
    segments_live: u64,
    segments_dropped_total: u64,
    compressed_bytes_live: u64,
    bytes_live: u64,
    oldest_timestamp_nanos: u128,

    // Shared with the write side, which increments it when the channel is full.
    events_dropped_total: Arc<AtomicU64>,

    last_publish: Instant,
}

impl Metrics {
    fn new(events_dropped_total: Arc<AtomicU64>) -> Self {
        Self {
            events_total: 0,
            events_live: 0,
            segments_live: 0,
            segments_dropped_total: 0,
            compressed_bytes_live: 0,
            bytes_live: 0,
            oldest_timestamp_nanos: 0,
            events_dropped_total,
            last_publish: Instant::now(),
        }
    }

    fn publish(&mut self) {
        let event_coverage_dur = if self.oldest_timestamp_nanos > 0 {
            elapsed_since(self.oldest_timestamp_nanos)
        } else {
            Duration::ZERO
        };
        gauge!("crb_events_total").set(self.events_total as f64);
        gauge!("crb_events_live").set(self.events_live as f64);
        gauge!("crb_events_dropped_total").set(self.events_dropped_total.load(Relaxed) as f64);
        gauge!("crb_segments_live").set(self.segments_live as f64);
        gauge!("crb_segments_dropped_total").set(self.segments_dropped_total as f64);
        gauge!("crb_compressed_bytes_live").set(self.compressed_bytes_live as f64);
        gauge!("crb_bytes_live").set(self.bytes_live as f64);
        gauge!("crb_coverage_secs").set(event_coverage_dur.as_secs() as f64);
        self.last_publish = Instant::now();
    }

    fn publish_if_elapsed(&mut self) {
        if self.last_publish.elapsed() >= METRICS_PUBLISH_INTERVAL {
            self.publish();
        }
    }
}

/// Internal state for the processor.
pub struct ProcessorState {
    config: RingBufferConfig,
    pub compressed_segments: CompressedSegments,
    pub event_buffer: EventBuffer,
    metrics: Metrics,
}

impl ProcessorState {
    pub fn new(config: RingBufferConfig, events_dropped_total: Arc<AtomicU64>) -> Self {
        let event_buffer = EventBuffer::from_compression_level(config.compression_level);
        Self {
            config,
            compressed_segments: CompressedSegments::default(),
            event_buffer,
            metrics: Metrics::new(events_dropped_total),
        }
    }

    pub fn total_size_bytes(&self) -> usize {
        self.compressed_segments.size_bytes() + self.event_buffer.size_bytes()
    }

    pub fn add_event(&mut self, event: &CondensedEvent) -> Result<(), GenericError> {
        // Encode the event into our event buffer.
        self.event_buffer.encode_event(event)?;
        self.metrics.events_total += 1;

        // If we haven't started tracking the oldest event timestamp, do so now.
        if self.metrics.oldest_timestamp_nanos == 0 {
            self.metrics.oldest_timestamp_nanos = self.event_buffer.oldest_timestamp_nanos();
        }

        // Flush whenever the event buffer reaches the minimum segment size. Capping each segment at
        // `min_uncompressed_segment_size_bytes` keeps drops bounded to a predictable amplitude and makes retention much
        // more stable, at the cost of not extracting a marginal extra compression ratio from oversized startup
        // segments.
        if self.event_buffer.size_bytes() >= self.config.min_uncompressed_segment_size_bytes {
            let compressed_segment = self.event_buffer.flush()?;
            self.compressed_segments.add_segment(compressed_segment);
        }

        // Ensure that we're under our configured size limits by potentially dropping old segments.
        self.ensure_size_limits()?;

        self.update_size_metrics();

        Ok(())
    }

    /// Renders every event currently held, oldest first, as newline-delimited text.
    ///
    /// Any events still sitting in the event buffer are flushed into a segment first, so that the rendered output
    /// includes the most recent events rather than stopping at the last segment boundary. That produces a
    /// smaller-than-usual final segment, trading a little compression ratio for not needing a second decode path for
    /// un-flushed columnar data.
    pub fn render_captured_events(&mut self) -> Vec<u8> {
        if self.event_buffer.event_count() > 0 {
            match self.event_buffer.flush() {
                Ok(segment) => self.compressed_segments.add_segment(segment),
                Err(e) => eprintln!(
                    "Failed to flush pending events while capturing compressed ring buffer contents: {}",
                    e
                ),
            }

            self.update_size_metrics();
        }

        render_segments(&self.compressed_segments)
    }

    fn update_size_metrics(&mut self) {
        self.metrics.events_live = (self.compressed_segments.event_count() + self.event_buffer.event_count()) as u64;
        self.metrics.segments_live = self.compressed_segments.segment_count() as u64;
        self.metrics.segments_dropped_total = self.compressed_segments.segments_dropped_total();
        self.metrics.compressed_bytes_live = self.compressed_segments.size_bytes() as u64;
        self.metrics.bytes_live = self.total_size_bytes() as u64;
    }

    fn ensure_size_limits(&mut self) -> Result<(), GenericError> {
        let mut dropped_segments = false;

        // While our total size exceeds the maximum allowed size, remove the oldest segment.
        while self.total_size_bytes() > self.config.max_ring_buffer_size_bytes
            && self.compressed_segments.size_bytes() > 0
        {
            self.compressed_segments.drop_oldest_segment();
            dropped_segments = true;
        }

        if dropped_segments {
            self.metrics.oldest_timestamp_nanos = self.compressed_segments.oldest_timestamp_nanos();
        }

        Ok(())
    }
}

/// A request for the processor to render everything it currently holds.
struct CaptureRequest {
    responder: std_mpsc::Sender<Vec<u8>>,
}

/// A handle for reading back the log events currently held by the ring buffer.
///
/// The handle is cheap to clone and can be used from any thread. Captures are served by the processor thread, which
/// owns all of the stored data, so taking a capture never contends with the write path.
#[derive(Clone)]
pub struct LogCaptureHandle {
    requests_tx: std_mpsc::Sender<CaptureRequest>,
}

impl LogCaptureHandle {
    /// Renders every log event currently held by the ring buffer, oldest first, as newline-delimited text.
    ///
    /// This blocks the calling thread. The processor serves capture requests in between the events it is already
    /// processing, so a capture can take up to roughly one second to start being served even when the ring buffer is
    /// idle. Callers should budget for that on top of the time taken to decompress and render the stored segments.
    ///
    /// # Errors
    ///
    /// Returns an error if the processor thread is no longer running, or if it did not respond within `timeout`.
    pub fn capture_with_timeout(&self, timeout: Duration) -> Result<Vec<u8>, GenericError> {
        let (responder, responses_rx) = std_mpsc::channel();

        self.requests_tx
            .send(CaptureRequest { responder })
            .map_err(|_| generic_error!("Compressed ring buffer processor is no longer running."))?;

        responses_rx
            .recv_timeout(timeout)
            .map_err(|e| generic_error!("Failed to capture stored log events: {}", e))
    }
}

/// Shared state for the write side of the ring buffer.
pub struct WriterState {
    events_tx: mpsc::blocking::Sender<CondensedEvent>,
    events_dropped_total: Arc<AtomicU64>,
    events_tx_closed: AtomicBool,
}

impl WriterState {
    pub fn add_event(&self, event: &Event<'_>) {
        thread_local! {
            static VALUE_BUF: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
        }

        match self.events_tx.try_send_ref() {
            Ok(mut slot) => {
                with_scratch_buf(&VALUE_BUF, |buf| EventHydrator::hydrate(&mut slot, buf, event));
            }

            // The channel is full because the processor has fallen behind, usually because it's compressing a
            // segment. Dropping the event is deliberate: this runs inline on whichever thread emitted the log, so
            // waiting for capacity would push compression latency directly into the application's own work.
            Err(TrySendError::Full(_)) => {
                self.events_dropped_total.fetch_add(1, Relaxed);
            }

            // The processor thread is gone, so nothing more will ever be captured. We only want to report this once,
            // since otherwise we'd just end up spamming stderr on every subsequent event.
            Err(_) => {
                if !self.events_tx_closed.swap(true, AcqRel) {
                    eprintln!("Failed to send event to background thread for compressed ring buffer. Debug logging will not be present.");
                }
            }
        }
    }
}

pub fn create_and_spawn_processor(config: RingBufferConfig) -> (WriterState, LogCaptureHandle) {
    let (events_tx, events_rx) = mpsc::blocking::channel(1024);
    let (requests_tx, requests_rx) = std_mpsc::channel();
    let events_dropped_total = Arc::new(AtomicU64::new(0));

    let writer_state = WriterState {
        events_tx,
        events_dropped_total: Arc::clone(&events_dropped_total),
        events_tx_closed: AtomicBool::new(false),
    };

    let processor_state = ProcessorState::new(config, events_dropped_total);
    std::thread::spawn(move || run_processor(events_rx, requests_rx, processor_state));

    (writer_state, LogCaptureHandle { requests_tx })
}

fn run_processor(
    events_rx: mpsc::blocking::Receiver<CondensedEvent>, requests_rx: std_mpsc::Receiver<CaptureRequest>,
    mut processor_state: ProcessorState,
) {
    use thingbuf::mpsc::errors::RecvTimeoutError;

    loop {
        match events_rx.recv_ref_timeout(METRICS_PUBLISH_INTERVAL) {
            Ok(event) => {
                if let Err(e) = processor_state.add_event(&event) {
                    eprintln!("Failed to process event in compressed ring buffer: {}", e);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Closed) | Err(_) => break,
        }

        // Serve any pending capture requests. These are polled here rather than waited on, so that receiving events
        // stays the priority: when no events are arriving, a request waits at most `METRICS_PUBLISH_INTERVAL` for the
        // receive above to time out.
        while let Ok(request) = requests_rx.try_recv() {
            let rendered = processor_state.render_captured_events();

            // A failed send just means the requester gave up waiting, which is not our problem to report.
            let _ = request.responder.send(rendered);
        }

        processor_state.metrics.publish_if_elapsed();
    }

    // Final publish to capture any remaining state.
    processor_state.metrics.publish();
}

/// Returns the time elapsed since `timestamp_nanos`, or zero if `timestamp_nanos` is in the future.
///
/// The wall clock can step back past the timestamp of the oldest event.
fn elapsed_since(timestamp_nanos: u128) -> Duration {
    let now_ns = u128::from(get_unix_timestamp_nanos());
    Duration::from_nanos(now_ns.saturating_sub(timestamp_nanos) as u64)
}

/// Calls `f` with the scratch buffer in `key`, or with a new buffer if that one is unavailable.
///
/// The buffer is unavailable while an outer call on the same thread holds it, and after the thread-local is destroyed
/// during thread exit. Formatting event fields can cause the first case: a `Debug` or `Display` implementation can log,
/// or can panic into the panic hook, which also logs. A panic on the borrow inside the panic hook aborts the process.
fn with_scratch_buf(key: &'static std::thread::LocalKey<std::cell::RefCell<String>>, mut f: impl FnMut(&mut String)) {
    let used_shared_buf = key
        .try_with(|buf| match buf.try_borrow_mut() {
            Ok(mut buf) => {
                f(&mut buf);
                true
            }
            Err(_) => false,
        })
        .unwrap_or(false);

    if !used_shared_buf {
        f(&mut String::new());
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, time::Duration};

    use saluki_common::time::get_unix_timestamp_nanos;

    use super::{elapsed_since, with_scratch_buf};

    thread_local! {
        static BUF: RefCell<String> = const { RefCell::new(String::new()) };
    }

    #[test]
    fn elapsed_since_past_timestamp() {
        let ten_secs_ago = u128::from(get_unix_timestamp_nanos()) - Duration::from_secs(10).as_nanos();

        let elapsed = elapsed_since(ten_secs_ago);
        assert!(elapsed >= Duration::from_secs(10), "elapsed: {:?}", elapsed);
        assert!(elapsed < Duration::from_secs(60), "elapsed: {:?}", elapsed);
    }

    #[test]
    fn elapsed_since_future_timestamp_is_zero() {
        // Regression test: `Metrics::publish` subtracted the oldest event timestamp from the current time without
        // saturating. After the wall clock stepped back past the oldest event, the subtraction overflowed, which
        // panics the processor thread when overflow checks are on (as in the release profile).
        let one_hour_ahead = u128::from(get_unix_timestamp_nanos()) + Duration::from_secs(3600).as_nanos();

        assert_eq!(elapsed_since(one_hour_ahead), Duration::ZERO);
        assert_eq!(elapsed_since(u128::MAX), Duration::ZERO);
    }

    #[test]
    fn scratch_buf_is_reused_across_calls() {
        with_scratch_buf(&BUF, |buf| {
            buf.clear();
            buf.push_str("first");
        });

        with_scratch_buf(&BUF, |buf| assert_eq!(buf, "first"));
    }

    #[test]
    fn scratch_buf_falls_back_to_new_buffer_on_reentry() {
        // Regression test: `WriterState::add_event` held `borrow_mut()` on its thread-local buffer while it formatted
        // event fields. A field's `Debug` implementation that logged, or that panicked into the panic hook (which
        // logs), entered `add_event` again and panicked on the second borrow. Inside the panic hook, that aborts the
        // process.
        with_scratch_buf(&BUF, |outer| {
            outer.clear();
            outer.push_str("outer");

            let mut inner_calls = 0;
            with_scratch_buf(&BUF, |inner| {
                inner_calls += 1;
                assert!(inner.is_empty());
                inner.push_str("inner");
            });

            assert_eq!(inner_calls, 1);
            assert_eq!(outer, "outer");
        });
    }
}
