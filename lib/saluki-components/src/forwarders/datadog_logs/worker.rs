//! Fan-out of logs payloads to the destinations.
//!
//! The worker follows the Agent's rules for logs with several destinations:
//!
//! - It waits until at least one reliable destination accepts a payload before it takes the next one, except as described
//!   below for the failover region. A destination that isn't retrying accepts a payload once its queue has room.
//! - A reliable destination that is retrying gets a payload only if its queue has room, once another one accepted it.
//!   Otherwise, the destination loses that payload.
//! - An unreliable destination gets a payload under the same condition, whatever its state.
//!
//! The destination of the failover region is reliable, with two more rules:
//!
//! - It gets only the payloads that can go to the failover region. While `failover_logs` is on, the worker doesn't wait
//!   for a destination that is retrying to accept the other payloads. The primary region can be down for good, and the
//!   payloads for the failover region wait behind them. Only `failover_logs` decides this, even while `enabled` is off.
//! - It accepts a payload without sending it while the failover isn't active. So a payload that can go to the failover
//!   region doesn't wait for a primary region that is down.
//!
//! The retry state comes before the state of the failover. So if the failover stops while the failover region is
//! retrying, that region still gets the payloads that its queue has room for, until it recovers.
//!
//! So a reliable destination that is retrying doesn't hold up the others. Without a failover region, the pipeline waits
//! while all of them retry. A reliable destination with a full queue holds up the others until it has room or starts to
//! retry. The Agent's [`worker`][worker] and [`DestinationSender`][sender] implement these rules.
//!
//! [worker]: https://github.com/DataDog/datadog-agent/blob/3869c55a0f41f23837c6d28db24c8389a285d2be/comp/logs-library/sender/worker.go
//! [sender]: https://github.com/DataDog/datadog-agent/blob/3869c55a0f41f23837c6d28db24c8389a285d2be/comp/logs-library/sender/destination_sender.go

use std::sync::Arc;

use futures::{stream::FuturesUnordered, StreamExt as _};
use saluki_common::sync::live::Live;
use saluki_error::{generic_error, GenericError};
use tokio::{
    select,
    sync::{
        mpsc::{self, error::TrySendError},
        watch,
    },
};
use tracing::{debug, info};

use super::{destination::LogsPayload, telemetry::LogsForwarderTelemetry, LogsFailoverState};

/// Sends each payload to the destinations.
pub(super) struct Worker {
    reliable: Vec<DestinationSender>,
    unreliable: Vec<DestinationSender>,
    telemetry: LogsForwarderTelemetry,
}

impl Worker {
    /// Creates a worker.
    ///
    /// `reliable` must not be empty: outside a failover, a payload has to reach a reliable destination before the worker
    /// takes the next one.
    pub(super) fn new(
        reliable: Vec<DestinationSender>, unreliable: Vec<DestinationSender>, telemetry: LogsForwarderTelemetry,
    ) -> Self {
        Self {
            reliable,
            unreliable,
            telemetry,
        }
    }

    /// Sends `payload` to the destinations, and returns once at least one reliable destination accepted it.
    ///
    /// While `failover_logs` is on, a payload that can't go to the failover region doesn't wait for a destination that is
    /// retrying.
    ///
    /// # Errors
    ///
    /// Returns an error if a destination stopped.
    pub(super) async fn dispatch(&mut self, payload: LogsPayload) -> Result<(), GenericError> {
        // The destinations share one encoded payload.
        let payload = Arc::new(payload);

        loop {
            let mut accepted = false;
            for destination in &mut self.reliable {
                accepted |= if destination.takes(&payload) {
                    destination.send(&payload).await?
                } else {
                    destination.failover_logs()
                };
            }
            if accepted {
                break;
            }
            self.wait_for_reliable_destination(&payload).await;
        }

        for destination in &self.reliable {
            if destination.takes(&payload) && !destination.accepted_last && !destination.try_send(&payload)? {
                self.track_queue_full(&payload, true);
            }
        }
        for destination in &self.unreliable {
            if !destination.try_send(&payload)? {
                self.track_queue_full(&payload, false);
            }
        }

        Ok(())
    }

    /// Waits for a change that can let a reliable destination accept `payload`.
    async fn wait_for_reliable_destination(&mut self, payload: &LogsPayload) {
        let mut recoveries = self
            .reliable
            .iter_mut()
            .map(|destination| destination.may_accept(payload))
            .collect::<FuturesUnordered<_>>();
        recoveries.next().await;
    }

    fn track_queue_full(&self, payload: &LogsPayload, reliable: bool) {
        self.telemetry.track_queue_full(payload.event_count, reliable);
        debug!(
            event_count = payload.event_count,
            reliable, "Dropping the copy of a logs payload for a destination with a full queue."
        );
    }
}

/// The worker's side of one destination.
pub(super) struct DestinationSender {
    payloads: mpsc::Sender<Arc<LogsPayload>>,
    is_retrying: watch::Receiver<bool>,

    /// Whether the last call to [`send`](Self::send) accepted its payload.
    accepted_last: bool,

    /// The state of the failover, for the destination of the failover region.
    failover: Option<FailoverGate>,
}

/// Decides whether the destination of the failover region sends the payloads that it accepts.
struct FailoverGate {
    state: Live<LogsFailoverState>,

    /// Whether the failover was active at the last check.
    open: bool,
}

impl FailoverGate {
    /// Returns whether the failover is active, and logs a change.
    fn is_open(&mut self) -> bool {
        self.state.refresh();
        let open = self.state.enabled && self.state.failover_logs;
        if open != self.open {
            self.open = open;
            if open {
                info!("The logs failover is active. Logs also go to the failover region.");
            } else {
                info!("The logs failover is not active. No new logs go to the failover region.");
            }
        }
        open
    }
}

impl DestinationSender {
    /// Creates the sender of a destination that takes its payloads from the other end of `payloads`.
    pub(super) fn new(payloads: mpsc::Sender<Arc<LogsPayload>>, is_retrying: watch::Receiver<bool>) -> Self {
        Self {
            payloads,
            is_retrying,
            accepted_last: false,
            failover: None,
        }
    }

    /// Makes this the sender of the destination of the failover region.
    pub(super) fn with_failover(mut self, state: Live<LogsFailoverState>) -> Self {
        self.failover = Some(FailoverGate { state, open: false });
        self
    }

    /// Returns whether `payload` can go to this destination.
    fn takes(&self, payload: &LogsPayload) -> bool {
        self.failover.is_none() || payload.is_mrf
    }

    /// Returns whether this is the destination of the failover region, and `failover_logs` is on.
    fn failover_logs(&mut self) -> bool {
        self.failover.as_mut().is_some_and(|failover| {
            // The encoder marks no payload while the failover isn't active, so this is where a stop gets logged.
            failover.is_open();
            failover.state.failover_logs
        })
    }

    /// Hands `payload` over once the queue has room, and returns `true`.
    ///
    /// Returns `false` if the destination is retrying, or starts to retry before the queue has room. While the failover
    /// isn't active, the destination of the failover region returns `true` without taking the payload.
    async fn send(&mut self, payload: &Arc<LogsPayload>) -> Result<bool, GenericError> {
        self.accepted_last = false;
        // Like the Agent, check this before the state of the failover.
        if *self.is_retrying.borrow() {
            return Ok(false);
        }
        // Like the Agent, check the state of the failover only once. A failover that stops during the wait below doesn't
        // end the wait: https://github.com/DataDog/datadog-agent/blob/3869c55a0f41f23837c6d28db24c8389a285d2be/comp/logs-library/sender/destination_sender.go#L117-L126
        if self.failover.as_mut().is_some_and(|failover| !failover.is_open()) {
            self.accepted_last = true;
            return Ok(true);
        }

        // If the queue gets room just as the destination starts to retry, the payload can still go in the queue. The
        // Agent has the same race, and the destination doesn't lose the payload:
        // https://github.com/DataDog/datadog-agent/blob/3869c55a0f41f23837c6d28db24c8389a285d2be/comp/logs-library/sender/destination_sender.go#L122-L126
        let permit = select! {
            biased;
            permit = self.payloads.reserve() => permit.map_err(|_| destination_stopped())?,
            _ = self.is_retrying.wait_for(|retrying| *retrying) => return Ok(false),
        };
        permit.send(Arc::clone(payload));
        self.accepted_last = true;
        Ok(true)
    }

    /// Hands `payload` over if the queue has room now. Returns `false` if the queue is full.
    fn try_send(&self, payload: &Arc<LogsPayload>) -> Result<bool, GenericError> {
        match self.payloads.try_send(Arc::clone(payload)) {
            Ok(()) => Ok(true),
            Err(TrySendError::Full(_)) => Ok(false),
            Err(TrySendError::Closed(_)) => Err(destination_stopped()),
        }
    }

    /// Waits until the destination might accept `payload`, after it didn't.
    async fn may_accept(&mut self, payload: &LogsPayload) {
        if let Some(failover) = self.failover.as_mut().filter(|_| !payload.is_mrf) {
            failover.state.changed().await;
            return;
        }
        // The channel closes when the destination stops, and the next send reports that.
        let _ = self.is_retrying.wait_for(|retrying| !*retrying).await;
    }
}

fn destination_stopped() -> GenericError {
    generic_error!("A logs destination stopped before the input of the forwarder closed.")
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use http::Request;
    use saluki_common::{buf::FrozenChunkedBytesBuffer, sync::live};
    use saluki_metrics::{test::TestRecorder, MetricsBuilder};
    use tokio_test::{assert_pending, assert_ready, task::spawn};

    use super::*;

    /// The end of a destination that a test controls.
    struct TestDestination {
        payloads: mpsc::Receiver<Arc<LogsPayload>>,
        is_retrying: watch::Sender<bool>,
    }

    impl TestDestination {
        /// Creates a destination with a queue of `capacity` payloads, and its sender.
        fn new(capacity: usize) -> (Self, DestinationSender) {
            let (payloads_tx, payloads) = mpsc::channel(capacity);
            let (is_retrying, is_retrying_rx) = watch::channel(false);
            let sender = DestinationSender::new(payloads_tx, is_retrying_rx);
            (Self { payloads, is_retrying }, sender)
        }

        /// Takes the payloads out of the queue, and returns their numbers.
        fn drain(&mut self) -> Vec<usize> {
            std::iter::from_fn(|| self.payloads.try_recv().ok())
                .map(|payload| payload.event_count)
                .collect()
        }
    }

    /// Returns a payload that its event count identifies.
    fn payload(number: usize) -> LogsPayload {
        LogsPayload {
            request: Request::new(FrozenChunkedBytesBuffer::from(Bytes::from_static(b"[]"))),
            event_count: number,
            is_mrf: false,
        }
    }

    /// Returns a payload that can go to the failover region.
    fn mrf_payload(number: usize) -> LogsPayload {
        LogsPayload {
            is_mrf: true,
            ..payload(number)
        }
    }

    fn failover_state(enabled: bool, failover_logs: bool) -> LogsFailoverState {
        LogsFailoverState { enabled, failover_logs }
    }

    fn worker(reliable: Vec<DestinationSender>, unreliable: Vec<DestinationSender>) -> Worker {
        Worker::new(
            reliable,
            unreliable,
            LogsForwarderTelemetry::from_builder(&MetricsBuilder::default()),
        )
    }

    fn dropped(recorder: &TestRecorder, reliable: &'static str) -> Option<u64> {
        recorder.counter((
            "component_events_dropped_total",
            &[
                ("intentional", "true"),
                ("drop_reason", "queue_limit"),
                ("reliable", reliable),
            ],
        ))
    }

    #[tokio::test]
    async fn every_destination_gets_the_same_encoded_payload() {
        let (mut primary, primary_tx) = TestDestination::new(1);
        let (mut secondary, secondary_tx) = TestDestination::new(1);
        let (mut unreliable, unreliable_tx) = TestDestination::new(1);

        worker(vec![primary_tx, secondary_tx], vec![unreliable_tx])
            .dispatch(payload(1))
            .await
            .unwrap();

        let first = primary.payloads.try_recv().unwrap();
        assert!(Arc::ptr_eq(&first, &secondary.payloads.try_recv().unwrap()));
        assert!(Arc::ptr_eq(&first, &unreliable.payloads.try_recv().unwrap()));
    }

    #[tokio::test]
    async fn a_retrying_reliable_destination_keeps_only_what_its_queue_holds() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let (mut stalled, stalled_tx) = TestDestination::new(2);
        let (mut healthy, healthy_tx) = TestDestination::new(8);
        stalled.is_retrying.send_replace(true);
        let mut worker = worker(vec![stalled_tx, healthy_tx], vec![]);

        for number in 1..=5 {
            worker.dispatch(payload(number)).await.unwrap();
        }

        assert_eq!(vec![1, 2, 3, 4, 5], healthy.drain());
        assert_eq!(vec![1, 2], stalled.drain());
        assert_eq!(Some(3 + 4 + 5), dropped(&recorder, "true"));
        assert_eq!(Some(0), dropped(&recorder, "false"));
    }

    #[tokio::test]
    async fn a_reliable_destination_that_is_only_slow_holds_up_the_worker() {
        let (mut slow, slow_tx) = TestDestination::new(1);
        let (mut healthy, healthy_tx) = TestDestination::new(8);
        let mut worker = worker(vec![slow_tx, healthy_tx], vec![]);
        worker.dispatch(payload(1)).await.unwrap();

        let mut dispatch = spawn(worker.dispatch(payload(2)));
        assert_pending!(dispatch.poll());

        // Room in the queue ends the wait, and the slow destination loses nothing.
        assert_eq!(vec![1], slow.drain());
        assert!(dispatch.is_woken());
        assert_ready!(dispatch.poll()).unwrap();
        drop(dispatch);
        assert_eq!(vec![2], slow.drain());
        assert_eq!(vec![1, 2], healthy.drain());
    }

    #[tokio::test]
    async fn a_destination_that_starts_to_retry_stops_holding_up_the_worker() {
        let (mut stalled, stalled_tx) = TestDestination::new(1);
        let (mut healthy, healthy_tx) = TestDestination::new(8);
        let mut worker = worker(vec![stalled_tx, healthy_tx], vec![]);
        worker.dispatch(payload(1)).await.unwrap();

        let mut dispatch = spawn(worker.dispatch(payload(2)));
        assert_pending!(dispatch.poll());
        stalled.is_retrying.send_replace(true);
        assert!(dispatch.is_woken());
        assert_ready!(dispatch.poll()).unwrap();
        drop(dispatch);

        assert_eq!(vec![1], stalled.drain());
        assert_eq!(vec![1, 2], healthy.drain());
    }

    #[tokio::test]
    async fn the_worker_waits_while_every_reliable_destination_retries() {
        let (mut primary, primary_tx) = TestDestination::new(8);
        let (mut secondary, secondary_tx) = TestDestination::new(8);
        let (mut unreliable, unreliable_tx) = TestDestination::new(8);
        primary.is_retrying.send_replace(true);
        secondary.is_retrying.send_replace(true);
        let mut worker = worker(vec![primary_tx, secondary_tx], vec![unreliable_tx]);

        let mut dispatch = spawn(worker.dispatch(payload(1)));
        assert_pending!(dispatch.poll());
        assert!(primary.drain().is_empty());
        assert!(secondary.drain().is_empty());
        assert!(unreliable.drain().is_empty(), "no reliable destination has the payload");

        // One recovery is enough. The other one gets its copy because its queue has room.
        secondary.is_retrying.send_replace(false);
        assert!(dispatch.is_woken());
        assert_ready!(dispatch.poll()).unwrap();
        drop(dispatch);
        assert_eq!(vec![1], primary.drain());
        assert_eq!(vec![1], secondary.drain());
        assert_eq!(vec![1], unreliable.drain());
    }

    #[tokio::test]
    async fn an_unreliable_destination_never_holds_up_the_worker() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let (mut primary, primary_tx) = TestDestination::new(8);
        let (mut unreliable, unreliable_tx) = TestDestination::new(1);
        let mut worker = worker(vec![primary_tx], vec![unreliable_tx]);

        for number in 1..=3 {
            worker.dispatch(payload(number)).await.unwrap();
        }

        assert_eq!(vec![1, 2, 3], primary.drain());
        assert_eq!(vec![1], unreliable.drain());
        assert_eq!(Some(2 + 3), dropped(&recorder, "false"));
        assert_eq!(Some(0), dropped(&recorder, "true"));
    }

    #[tokio::test]
    async fn the_failover_region_gets_only_the_payloads_that_can_go_there() {
        let recorder = TestRecorder::default();
        let _local = metrics::set_default_local_recorder(&recorder);
        let (mut primary, primary_tx) = TestDestination::new(8);
        let (mut failover, failover_tx) = TestDestination::new(8);
        let failover_tx = failover_tx.with_failover(Live::new_fixed(failover_state(true, true)));
        let mut worker = worker(vec![primary_tx, failover_tx], vec![]);

        worker.dispatch(payload(1)).await.unwrap();
        worker.dispatch(mrf_payload(2)).await.unwrap();
        worker.dispatch(payload(3)).await.unwrap();

        assert_eq!(vec![1, 2, 3], primary.drain());
        assert_eq!(vec![2], failover.drain());
        assert_eq!(Some(0), dropped(&recorder, "true"));
    }

    #[tokio::test]
    async fn the_failover_region_gets_payloads_only_while_the_failover_is_active() {
        let (mut publisher, source) = live::channel(failover_state(true, false));
        let (mut primary, primary_tx) = TestDestination::new(8);
        let (mut failover, failover_tx) = TestDestination::new(8);
        let failover_tx = failover_tx.with_failover(source.live(|state| state));
        let mut worker = worker(vec![primary_tx, failover_tx], vec![]);

        for (number, state) in [
            (1, (true, false)),
            (2, (true, true)),
            (3, (false, true)),
            (4, (true, true)),
        ] {
            publisher.publish(failover_state(state.0, state.1));
            worker.dispatch(mrf_payload(number)).await.unwrap();
        }

        assert_eq!(vec![1, 2, 3, 4], primary.drain());
        assert_eq!(vec![2, 4], failover.drain());
    }

    /// While `failover_logs` is off, a payload that can't go to the failover region waits for the primary region, so
    /// that it isn't lost.
    #[tokio::test]
    async fn a_payload_for_the_primary_region_waits_while_the_failover_is_not_active() {
        let (mut publisher, source) = live::channel(failover_state(true, false));
        let (mut primary, primary_tx) = TestDestination::new(1);
        let (mut failover, failover_tx) = TestDestination::new(8);
        let failover_tx = failover_tx.with_failover(source.live(|state| state));
        let mut worker = worker(vec![primary_tx, failover_tx], vec![]);
        worker.dispatch(payload(1)).await.unwrap();
        primary.is_retrying.send_replace(true);

        let mut dispatch = spawn(worker.dispatch(payload(2)));
        assert_pending!(dispatch.poll());

        // The failover starts, so the worker goes on, and the full queue of the primary region loses the payload.
        publisher.publish(failover_state(true, true));
        assert!(dispatch.is_woken());
        assert_ready!(dispatch.poll()).unwrap();
        drop(dispatch);
        assert_eq!(vec![1], primary.drain());

        worker.dispatch(mrf_payload(3)).await.unwrap();
        assert_eq!(vec![3], failover.drain());
        assert_eq!(vec![3], primary.drain());
    }

    /// Like the Agent, only `failover_logs` decides whether a payload waits for the primary region.
    #[tokio::test]
    async fn a_payload_for_the_primary_region_does_not_wait_while_only_failover_logs_is_on() {
        let (mut primary, primary_tx) = TestDestination::new(1);
        let (mut failover, failover_tx) = TestDestination::new(8);
        let failover_tx = failover_tx.with_failover(Live::new_fixed(failover_state(false, true)));
        primary.is_retrying.send_replace(true);
        let mut worker = worker(vec![primary_tx, failover_tx], vec![]);

        for number in 1..=2 {
            worker.dispatch(payload(number)).await.unwrap();
        }

        assert_eq!(vec![1], primary.drain(), "the full queue loses the second payload");
        assert!(failover.drain().is_empty());
    }

    #[tokio::test]
    async fn a_payload_for_the_failover_region_waits_while_both_regions_retry() {
        let (primary, primary_tx) = TestDestination::new(8);
        let (mut failover, failover_tx) = TestDestination::new(8);
        let failover_tx = failover_tx.with_failover(Live::new_fixed(failover_state(true, true)));
        primary.is_retrying.send_replace(true);
        failover.is_retrying.send_replace(true);
        let mut worker = worker(vec![primary_tx, failover_tx], vec![]);

        let mut dispatch = spawn(worker.dispatch(mrf_payload(1)));
        assert_pending!(dispatch.poll());
        failover.is_retrying.send_replace(false);
        assert!(dispatch.is_woken());
        assert_ready!(dispatch.poll()).unwrap();
        drop(dispatch);
        assert_eq!(vec![1], failover.drain());
    }

    /// Like the Agent, a failover region that is retrying keeps getting payloads after the failover stops.
    #[tokio::test]
    async fn a_retrying_failover_region_gets_payloads_after_the_failover_stops() {
        let (mut primary, primary_tx) = TestDestination::new(8);
        let (mut failover, failover_tx) = TestDestination::new(8);
        let failover_tx = failover_tx.with_failover(Live::new_fixed(failover_state(true, false)));
        failover.is_retrying.send_replace(true);
        let mut worker = worker(vec![primary_tx, failover_tx], vec![]);

        worker.dispatch(mrf_payload(1)).await.unwrap();
        failover.is_retrying.send_replace(false);
        worker.dispatch(mrf_payload(2)).await.unwrap();

        assert_eq!(vec![1, 2], primary.drain());
        assert_eq!(vec![1], failover.drain());
    }

    /// Like the Agent, a payload for the failover region doesn't wait for the primary region while the failover isn't
    /// active.
    #[tokio::test]
    async fn a_payload_for_the_failover_region_does_not_wait_while_the_failover_is_not_active() {
        let (mut primary, primary_tx) = TestDestination::new(1);
        let (mut failover, failover_tx) = TestDestination::new(8);
        let failover_tx = failover_tx.with_failover(Live::new_fixed(failover_state(true, false)));
        primary.is_retrying.send_replace(true);
        let mut worker = worker(vec![primary_tx, failover_tx], vec![]);

        for number in 1..=2 {
            worker.dispatch(mrf_payload(number)).await.unwrap();
        }

        assert_eq!(vec![1], primary.drain(), "the full queue loses the second payload");
        assert!(failover.drain().is_empty());
    }

    #[tokio::test]
    async fn a_stopped_destination_is_an_error() {
        let (primary, primary_tx) = TestDestination::new(1);
        drop(primary);

        assert!(worker(vec![primary_tx], vec![]).dispatch(payload(1)).await.is_err());
    }
}
