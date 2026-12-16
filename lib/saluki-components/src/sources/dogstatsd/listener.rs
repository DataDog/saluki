//! Running the source: accepting connections, reading streams, and pinning the origin of what is read.

use std::{future::Future, io, num::NonZeroUsize, pin::Pin, sync::Arc, time::Duration};

use async_trait::async_trait;
use bytes::Buf;
use saluki_common::sync::{
    shutdown::ShutdownHandle,
    work_queue::{self, WorkQueueReceiver, WorkQueueSender},
};
use saluki_core::{
    accounting::MemoryLimiter,
    components::sources::*,
    data_model::origin::RawOrigin,
    pooling::{ElasticObjectPool, ObjectPool as _},
    runtime::{self, state::ResourceLease, ShutdownStrategy},
};
use saluki_env::{workload::EntityId, WorkloadProvider};
use saluki_error::GenericError;
use saluki_io::{
    buf::{BytesBuffer, CollapsibleReadWriteIoBuffer as _, FixedSizeVec, ReadIoBuffer as _},
    net::{listener::Listener, ConnectionAddress, ListenAddress, ProcessIdentity, Stream},
};
use tokio::{
    pin, select,
    time::{interval, Interval, MissedTickBehavior},
};
use tracing::{debug, error, info, trace, warn};

use super::{
    build_metrics, get_adjusted_buffer_size, get_framer, BufferDecodeContext, DecodeOutcome, DecoderContext,
    DogStatsDDecoder, DogStatsDListening, DogStatsDReplayControl, DsdFramer, EolRequired, ForwarderMetrics, Metrics,
    PacketForwarder, PacketForwarderTarget, ProcessOrigin, REPLAY_CREDENTIALS_GID,
};

/// DogStatsD source.
pub struct DogStatsD {
    pub(super) listeners: Vec<ResourceLease<Listener>>,
    pub(super) decoder_worker_count: NonZeroUsize,
    pub(super) io_buffer_pool: ElasticObjectPool<BytesBuffer>,
    pub(super) io_buffer_queue_capacity: usize,
    pub(super) io_buffer_pool_shrinker: Pin<Box<dyn Future<Output = ()> + Send>>,
    pub(super) decoder_context: DecoderContext,
    pub(super) eol_required: EolRequired,
    pub(super) workload_provider: Option<Arc<dyn WorkloadProvider + Send + Sync>>,
    pub(super) packet_forwarder_target: Option<PacketForwarderTarget>,
    pub(super) replay_control: DogStatsDReplayControl,
    pub(super) listening: DogStatsDListening,
}

/// How a listener's sockets deliver data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Transport {
    /// Each read is a whole datagram. Datagrams are decoded on the shared decoder pool.
    Datagram,

    /// Reads are chunks of an ordered stream. Each connection is decoded inline, by its own handler.
    Stream,
}

impl Transport {
    pub(super) fn is_eof(self, bytes_read: usize) -> bool {
        match self {
            Self::Datagram => true,
            Self::Stream => bytes_read == 0,
        }
    }
}

/// What a listener counts as one received packet.
///
/// While a capture is ongoing, a listener that captures traffic writes one capture record per non-empty packet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PacketUnit {
    /// One read: a datagram.
    Read,

    /// One length-prefixed outer frame.
    OuterFrame,

    /// One message.
    Message,
}

/// State shared by every stream of one listener, and by the datagrams queued from them.
pub(super) struct ListenerState {
    pub(super) listen_addr: ListenAddress,
    pub(super) transport: Transport,
    pub(super) framer: DsdFramer,
    pub(super) packet_unit: PacketUnit,
    /// Whether traffic capture covers this listener. Only local transports are captured.
    pub(super) capture_enabled: bool,
    pub(super) metrics: Metrics,
    pub(super) memory_limiter: MemoryLimiter,
    pub(super) packet_forwarder: Option<PacketForwarder>,
    pub(super) io_buffer_pool: ElasticObjectPool<BytesBuffer>,
    pub(super) decoder_context: DecoderContext,
    pub(super) workload_provider: Option<Arc<dyn WorkloadProvider + Send + Sync>>,
}

impl ListenerState {
    pub(super) fn new(
        context: &SourceContext, listen_addr: ListenAddress, eol_required: bool,
        packet_forwarder: Option<PacketForwarder>, io_buffer_pool: ElasticObjectPool<BytesBuffer>,
        decoder_context: DecoderContext, workload_provider: Option<Arc<dyn WorkloadProvider + Send + Sync>>,
    ) -> Self {
        let (transport, packet_unit, capture_enabled) = match &listen_addr {
            ListenAddress::Udp(_) => (Transport::Datagram, PacketUnit::Read, false),
            ListenAddress::Unixgram(_) => (Transport::Datagram, PacketUnit::Read, true),
            ListenAddress::Tcp(_) => (Transport::Stream, PacketUnit::OuterFrame, false),
            ListenAddress::Unix(_) => (Transport::Stream, PacketUnit::OuterFrame, true),
            ListenAddress::NamedPipe { .. } => (Transport::Stream, PacketUnit::Message, true),
        };

        Self {
            framer: get_framer(&listen_addr, eol_required),
            metrics: build_metrics(
                &listen_addr,
                context.component_context(),
                decoder_context.origin_telemetry_enabled,
            ),
            memory_limiter: context.topology_context().memory_limiter().clone(),
            listen_addr,
            transport,
            packet_unit,
            capture_enabled,
            packet_forwarder,
            io_buffer_pool,
            decoder_context,
            workload_provider,
        }
    }

    /// Returns fresh decode state for one connection, or for one datagram.
    pub(super) fn decode_context(&self) -> BufferDecodeContext<'_> {
        BufferDecodeContext {
            listener: self,
            last_pid: None,
        }
    }

    /// Waits for memory capacity, and returns the buffer for the next read.
    ///
    /// A retained buffer, holding a partial frame, is collapsed and reused. Otherwise, a buffer comes from the pool.
    async fn next_buffer(&self, retained: Option<BytesBuffer>) -> BytesBuffer {
        self.memory_limiter.wait_for_capacity().await;

        match retained {
            Some(mut buffer) => {
                buffer.collapse();
                buffer
            }
            None => acquire_io_buffer(&self.io_buffer_pool).await,
        }
    }

    /// Reads from `stream` into `buffer`.
    ///
    /// The sender's origin is pinned at read time, since its PID may be reused before the read is decoded.
    ///
    /// This is cancel-safe: the caller owns `buffer`, and no bytes are lost if the future is dropped.
    async fn receive(&self, stream: &mut Stream, buffer: &mut BytesBuffer) -> io::Result<Received> {
        let (bytes_read, peer_addr) = stream.receive(buffer).await?;
        let process_origin =
            resolve_process_origin(&self.decoder_context, self.workload_provider.as_deref(), &peer_addr);
        Ok(Received {
            bytes_read,
            peer_addr,
            process_origin,
        })
    }

    /// Records a failed read, and returns whether the stream it came from should keep reading.
    fn receive_failed(&self, error: &io::Error) -> DecodeOutcome {
        let listen_addr = &self.listen_addr;
        self.metrics.packet_receive_failure().increment(1);
        match self.transport {
            Transport::Datagram => {
                warn!(%listen_addr, %error, "I/O error while reading datagram. Continuing listener.");
                DecodeOutcome::Continue
            }
            Transport::Stream => {
                warn!(%listen_addr, %error, "I/O error while reading stream. Stopping stream.");
                DecodeOutcome::Stop
            }
        }
    }
}

/// One read from a socket: how many bytes landed at the end of the buffer, and who sent them.
pub(super) struct Received {
    pub(super) bytes_read: usize,
    pub(super) peer_addr: ConnectionAddress,
    pub(super) process_origin: Option<ProcessOrigin>,
}

/// A datagram waiting for the decoder pool.
pub(super) struct QueuedDatagram {
    pub(super) listener: Arc<ListenerState>,
    pub(super) buffer: BytesBuffer,
    pub(super) received: Received,
}

#[async_trait]
impl Source for DogStatsD {
    async fn run(mut self: Box<Self>, mut context: SourceContext) -> Result<(), GenericError> {
        let global_shutdown = context.take_shutdown_handle();
        pin!(global_shutdown);

        let mut health = context.take_health_handle();

        // Ensure our I/O buffer pool handles any necessary upkeep in the background.
        runtime::worker("io_buffer_pool_shrinker", self.io_buffer_pool_shrinker)
            .with_shutdown_strategy(ShutdownStrategy::Brutal)
            .spawn();

        // Create a bounded "work queue" for our decoders aligned to the configured number of decoder tasks.
        let (datagram_sender, datagram_receivers) =
            work_queue::bounded(self.decoder_worker_count, self.io_buffer_queue_capacity);
        let decoder_context = self.decoder_context;

        // Decoders are spawned with an infinite shutdown timeout as we expect them to drain their work queues until
        // closed, which only occurs once every listener and stream handler has shutdown and no more work queue senders
        // exist. This ensures we don't lose any in-flight datagrams. Out-of-order shutdowns between the various
        // subtasks would otherwise drop them.
        for (worker_id, datagram_receiver) in datagram_receivers.into_iter().enumerate() {
            let decoder_source_context = context.clone();
            let decoder_context = decoder_context.clone();

            runtime::worker(
                format!("datagram_decoder_{worker_id}"),
                drive_datagram_decoder(datagram_receiver, decoder_source_context, decoder_context),
            )
            .with_shutdown_timeout(Duration::MAX)
            .spawn();
        }

        // Spawn our packet forwarder if configured.
        //
        // The packet forwarder is shared across all listeners, and is spawned like the decoder tasks: it
        // has an infinite shutdown timeout and uses the closing of its input channel as a signal to stop, ensuring
        // that all packets are drained and forwarded before completing.
        //
        // TODO: Build the packet forwarder worker only when packet forwarding is configured, and spawn it directly.
        let packet_forwarder = self
            .packet_forwarder_target
            .as_ref()
            .map(|target| target.to_forwarder(ForwarderMetrics::new(context.component_context())));
        if let Some(packet_forwarder) = &packet_forwarder {
            packet_forwarder.spawn();
        }

        // Spawn all configured listeners.
        //
        // In some cases, such as `dogstatsd_require_listener: false`, there may be no listeners that are spawned.
        let has_listeners = !self.listeners.is_empty();
        for listener in self.listeners {
            let task_name = format!("listener_{}", listener.listen_address().listener_type());
            let listener_source_context = context.clone();

            // TODO: Create a health handle for each listener.
            //
            // We need to rework `HealthRegistry` to look a little more like `ComponentRegistry` so that we can have it
            // already be scoped properly, otherwise all we can do here at present is either have a relative name, like
            // `uds-stream`, or try and hardcode the full component name, which we will inevitably forget to update if
            // we tweak the topology configuration, etc.
            let listen_addr = listener.listen_address().clone();
            let listener_state = Arc::new(ListenerState::new(
                &context,
                listen_addr.clone(),
                self.eol_required.for_listener(&listen_addr),
                packet_forwarder.clone(),
                self.io_buffer_pool.clone(),
                decoder_context.clone(),
                self.workload_provider.clone(),
            ));
            let datagram_sender = datagram_sender.clone();

            // Listeners act as the entrypoint to the component, and have no terminal condition of their own, so they
            // have to respond to the shutdown signal, unlike decoders and other ancillary workers.
            runtime::worker_with_shutdown(task_name, move |process_shutdown| {
                process_listener(
                    listener_source_context,
                    listener,
                    listener_state,
                    datagram_sender,
                    process_shutdown,
                )
            })
            .with_shutdown_timeout(Duration::MAX)
            .needed()
            .spawn();
        }
        drop(datagram_sender);
        drop(packet_forwarder);

        // The capture and replay APIs reject requests until the listeners and decoders run.
        decoder_context.traffic_capture.set_ready(true);
        self.replay_control.set_ready(true);

        // The build bound every listener, so the kernel already queues traffic for them, and each one now has a task
        // that accepts it.
        if has_listeners {
            self.listening.mark_listening();
        }

        health.mark_ready();
        debug!("DogStatsD source started.");

        // Wait for the global shutdown signal, then notify listeners to shutdown.
        //
        // We also handle liveness here, which doesn't really matter for _this_ task, since the real work is happening
        // in the listeners, but we need to satisfy the health checker.
        loop {
            select! {
                _ = &mut global_shutdown => {
                    debug!("Received shutdown signal.");
                    break
                },
                _ = health.live() => continue,
            }
        }

        // This return stops the listeners, and after they stop, the decoders drain. The source finishes when all of its
        // children finish.
        debug!("Stopping DogStatsD source...");

        decoder_context.traffic_capture.set_ready(false);
        self.replay_control.set_ready(false);

        Ok(())
    }
}

pub(super) fn build_io_buffer_pool(
    min_buffers: usize, max_buffers: usize, buffer_size: usize,
) -> (ElasticObjectPool<BytesBuffer>, impl Future<Output = ()> + Send) {
    saluki_antithesis::always_le!(
        buffer_size,
        usize::MAX - 4,
        "dogstatsd buffer size add does not overflow",
        { "buffer_size": buffer_size }
    );
    let adjusted_buffer_size = get_adjusted_buffer_size(buffer_size);
    ElasticObjectPool::with_builder("dsd_packet_bufs", min_buffers, max_buffers, move || {
        FixedSizeVec::with_capacity(adjusted_buffer_size)
    })
}

async fn process_listener(
    source_context: SourceContext, mut listener: ResourceLease<Listener>, listener_state: Arc<ListenerState>,
    datagram_sender: WorkQueueSender<QueuedDatagram>, process_shutdown: ShutdownHandle,
) {
    pin!(process_shutdown);

    let listen_addr = &listener_state.listen_addr;

    info!(%listen_addr, "DogStatsD listener started.");

    loop {
        select! {
            // This signal fires when the body of the source returns. That return closes the scope that this listener
            // belongs to.
            _ = &mut process_shutdown => {
                debug!(%listen_addr, "Received shutdown signal. Waiting for existing stream handlers to finish...");
                break;
            }
            result = listener.accept() => match result {
                Ok(stream) => {
                    debug!(%listen_addr, "Spawning new stream handler.");

                    let task_name = format!("conn_{}", listen_addr.listener_type());

                    // Each handler is a child of the listener. Thus, the listener does not finish until its stream
                    // handlers finish. The handlers receive the shutdown signal when the listener no longer accepts
                    // connections.
                    let handler_source_context = source_context.clone();
                    let handler_state = Arc::clone(&listener_state);
                    let handler_datagram_sender = datagram_sender.clone();
                    runtime::worker_with_shutdown(task_name, move |shutdown| {
                        process_stream(stream, handler_source_context, handler_state, handler_datagram_sender, shutdown)
                    })
                    .spawn();
                }
                Err(e) => {
                    error!(%listen_addr, error = %e, "Failed to accept connection. Stopping listener.");
                    break
                }
            }
        }
    }

    info!(%listen_addr, "DogStatsD listener stopped accepting connections.");
}

async fn process_stream(
    stream: Stream, source_context: SourceContext, listener_state: Arc<ListenerState>,
    datagram_sender: WorkQueueSender<QueuedDatagram>, shutdown_handle: ShutdownHandle,
) {
    select! {
        _ = shutdown_handle => {
            debug!("Stream handler received shutdown signal.");
        },
        _ = drive_stream(stream, source_context, listener_state, datagram_sender) => {},
    }
}

pub(super) async fn drive_connectionless_stream(
    mut stream: Stream, mut datagram_sender: WorkQueueSender<QueuedDatagram>, listener_state: Arc<ListenerState>,
) {
    let listen_addr = &listener_state.listen_addr;
    debug!(%listen_addr, "Datagram reader started.");

    loop {
        let mut buffer = listener_state.next_buffer(None).await;
        let received = match listener_state.receive(&mut stream, &mut buffer).await {
            Ok(received) => received,
            Err(error) => {
                listener_state.receive_failed(&error);
                continue;
            }
        };

        let queued = QueuedDatagram {
            listener: Arc::clone(&listener_state),
            buffer,
            received,
        };
        if datagram_sender.send(queued).await.is_err() {
            debug!(%listen_addr, "Failed to enqueue DogStatsD packet for decoding: receiver dropped.");
            break;
        }
    }

    debug!(%listen_addr, "Datagram reader stopped.");
}

async fn acquire_io_buffer(io_buffer_pool: &ElasticObjectPool<BytesBuffer>) -> BytesBuffer {
    let buffer = io_buffer_pool.acquire().await;
    trace!(
        remaining = buffer.remaining(),
        capacity = buffer.capacity(),
        "Acquired new buffer from pool."
    );
    buffer
}

/// Builds the interval that flushes buffered events at least every 100 milliseconds while a decoder is otherwise idle.
fn buffer_flush_interval() -> Interval {
    let mut buffer_flush = interval(Duration::from_millis(100));
    buffer_flush.set_missed_tick_behavior(MissedTickBehavior::Delay);
    buffer_flush
}

async fn drive_datagram_decoder(
    mut datagram_receiver: WorkQueueReceiver<QueuedDatagram>, source_context: SourceContext,
    decoder_context: DecoderContext,
) {
    let mut decoder = DogStatsDDecoder::new(source_context, decoder_context);
    let mut buffer_flush = buffer_flush_interval();

    loop {
        select! {
            maybe_datagram = datagram_receiver.recv() => {
                let Some(QueuedDatagram { listener, mut buffer, received }) = maybe_datagram else {
                    break;
                };

                let outcome = decoder.decode(&mut listener.decode_context(), &mut buffer, &received).await;
                debug_assert_eq!(outcome, DecodeOutcome::Continue);
            }
            _ = buffer_flush.tick() => {
                decoder.flush_events().await;
            }
        }
    }

    decoder.flush_events().await;
    debug!("Datagram decoder drained its queue.");
}

async fn drive_stream(
    stream: Stream, source_context: SourceContext, listener_state: Arc<ListenerState>,
    datagram_sender: WorkQueueSender<QueuedDatagram>,
) {
    match listener_state.transport {
        Transport::Datagram => drive_connectionless_stream(stream, datagram_sender, listener_state).await,
        Transport::Stream => drive_connected_stream(stream, source_context, &listener_state).await,
    }
}

/// Reads and decodes a connected stream until it ends or fails.
///
/// Reads and decodes alternate on this one task: a stream is ordered, so there is nothing to decode until the read
/// before it is done.
pub(super) async fn drive_connected_stream(
    mut stream: Stream, source_context: SourceContext, listener_state: &ListenerState,
) {
    let ListenerState {
        listen_addr,
        metrics,
        decoder_context,
        ..
    } = listener_state;

    let mut decoder = DogStatsDDecoder::new(source_context, decoder_context.clone());
    let mut decode_context = listener_state.decode_context();
    let mut buffer_flush = buffer_flush_interval();

    debug!(%listen_addr, "Stream handler started.");
    metrics.connections_active().increment(1);

    // Holds a partial frame between reads, and the buffer acquired for the next read across flush ticks.
    let mut retained_buffer: Option<BytesBuffer> = None;
    loop {
        // Waiting for memory capacity or a pool buffer can take a while, so keep flushing what's already decoded.
        let next_buffer = listener_state.next_buffer(retained_buffer.take());
        pin!(next_buffer);
        let mut buffer = loop {
            select! {
                buffer = &mut next_buffer => break buffer,
                _ = buffer_flush.tick() => decoder.flush_events().await,
            }
        };

        // A flush tick that wins the race loses no bytes, since `receive` is cancel-safe.
        select! {
            result = listener_state.receive(&mut stream, &mut buffer) => {
                let outcome = match result {
                    Ok(received) => decoder.decode(&mut decode_context, &mut buffer, &received).await,
                    Err(e) => listener_state.receive_failed(&e),
                };
                if outcome == DecodeOutcome::Stop {
                    break;
                }

                // Return a drained buffer to the pool rather than holding it while the connection idles.
                if !buffer.has_remaining() {
                    continue;
                }
            },
            _ = buffer_flush.tick() => {
                decoder.flush_events().await;
            },
        }

        retained_buffer = Some(buffer);
    }

    decoder.flush_events().await;
    metrics.connections_active().decrement(1);

    debug!(%listen_addr, "Stream handler stopped.");
}

pub(super) fn process_id_from_peer_addr(peer_addr: &ConnectionAddress) -> Option<i32> {
    match peer_addr {
        ConnectionAddress::ProcessLike(ProcessIdentity::Credentials(creds)) => Some(creds.pid),
        _ => None,
    }
}

pub(super) fn resolve_process_origin(
    decoder_context: &DecoderContext, workload_provider: Option<&(dyn WorkloadProvider + Send + Sync)>,
    peer_addr: &ConnectionAddress,
) -> Option<ProcessOrigin> {
    if !decoder_context.origin_detection_enabled && !decoder_context.traffic_capture.is_ongoing() {
        return None;
    }

    let creds = peer_addr.process_credentials()?;
    if creds.gid == REPLAY_CREDENTIALS_GID {
        return Some(ProcessOrigin::Replay(creds.uid));
    }

    let process_id = u32::try_from(creds.pid).ok()?;
    let mut origin = RawOrigin::default();
    origin.set_process_id(process_id);
    let container_id = workload_provider.and_then(|provider| provider.get_container_id_for_origin(&origin));
    Some(ProcessOrigin::Pinned(container_id.map(EntityId::Container)))
}
