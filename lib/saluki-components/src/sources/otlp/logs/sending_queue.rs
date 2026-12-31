//! The OTLP logs sending queue.
//!
//! The queue sits between the servers and the logs converter. It holds each logs request from the moment the source
//! accepts it until the converter has dispatched its logs, as the sending queue of the Core Agent's OTLP logs exporter
//! does. A request that finds the queue full gets [`UnavailableError::LogsSendingQueueFull`], so the servers answer
//! `503` over HTTP and `Unavailable` over gRPC, and the client retries the request later.
//!
//! The queue takes a whole request or none of it, so a client that retries a rejected request repeats no log.
//!
//! The Core Agent's queue frees a place only when the request is done
//! ([source](https://github.com/open-telemetry/opentelemetry-collector/blob/exporter/exporterhelper/v0.166.0/exporter/exporterhelper/internal/queue/memory_queue.go#L190-L199)),
//! and its batcher marks a request done only after the batch that holds it is exported
//! ([source](https://github.com/open-telemetry/opentelemetry-collector/blob/exporter/exporterhelper/v0.166.0/exporter/exporterhelper/internal/queuebatch/partition_batcher.go#L288-L293)).
//! So a request that waits in a batch keeps its place, here as in the Core Agent.

use std::sync::Arc;

use otlp_protos::opentelemetry::proto::logs::v1::ResourceLogs;
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::common::otlp::unavailable::UnavailableError;

/// The number of logs requests that the sending queue holds.
///
/// As in the Core Agent's OTLP logs exporter, the queue counts export requests, whatever the number of log records or
/// bytes in each, and holds up to 1000 of them. Issue #4071 tracks a byte limit.
pub(in crate::sources::otlp) const LOGS_SENDING_QUEUE_MAX_REQUESTS: usize = 1000;

/// The bounded queue of logs requests that wait for the logs converter.
pub(in crate::sources::otlp) struct LogsSendingQueue {
    places: Arc<Semaphore>,
    tx: mpsc::Sender<QueuedLogs>,
}

impl LogsSendingQueue {
    /// Creates a queue that holds up to `max_requests` requests, and returns the receiver that the logs converter
    /// reads.
    pub(in crate::sources::otlp) fn new(max_requests: usize) -> (Self, mpsc::Receiver<QueuedLogs>) {
        let max_requests = max_requests.clamp(1, Semaphore::MAX_PERMITS);
        // A request holds its place in the queue until the converter dispatches its logs, which is after the converter
        // takes it from the channel. The channel thus never holds more than `max_requests` requests.
        let (tx, rx) = mpsc::channel(max_requests);
        let queue = Self {
            places: Arc::new(Semaphore::new(max_requests)),
            tx,
        };
        (queue, rx)
    }

    /// Adds the resource logs of one request to the queue.
    ///
    /// A request without log records takes no place in the queue, as the Core Agent's OTLP receiver accepts such a
    /// request and passes nothing on.
    ///
    /// # Errors
    ///
    /// If the queue is full, [`UnavailableError::LogsSendingQueueFull`] is returned. If the converter has stopped,
    /// [`UnavailableError::ConverterClosed`] is returned. In both cases, the queue takes nothing from the request.
    pub(in crate::sources::otlp) fn try_send(&self, resource_logs: Vec<ResourceLogs>) -> Result<(), UnavailableError> {
        let records = record_count(&resource_logs);
        if records == 0 {
            return Ok(());
        }

        let place = Arc::clone(&self.places)
            .try_acquire_owned()
            .map_err(|_| UnavailableError::LogsSendingQueueFull)?;
        let queued = QueuedLogs {
            resource_logs,
            records,
            admission: Admission { _place: place },
        };
        // A rejected request drops its admission, which gives its place back to the queue.
        self.tx.try_send(queued).map_err(|e| match e {
            TrySendError::Full(_) => UnavailableError::LogsSendingQueueFull,
            TrySendError::Closed(_) => UnavailableError::ConverterClosed,
        })
    }
}

/// The place of one request in the sending queue.
///
/// Dropping it gives the place back to the queue.
#[derive(Debug)]
pub(in crate::sources::otlp) struct Admission {
    _place: OwnedSemaphorePermit,
}

/// The resource logs of one request that the sending queue took.
#[derive(Debug)]
pub(in crate::sources::otlp) struct QueuedLogs {
    /// The resource logs of the request.
    pub resource_logs: Vec<ResourceLogs>,

    /// The number of log records in `resource_logs`.
    pub records: usize,

    /// The place of the request in the sending queue.
    pub admission: Admission,
}

/// Returns the number of log records in `resource_logs`.
pub(super) fn record_count(resource_logs: &[ResourceLogs]) -> usize {
    resource_logs
        .iter()
        .flat_map(|resource_logs| &resource_logs.scope_logs)
        .map(|scope_logs| scope_logs.log_records.len())
        .sum()
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::common::v1::{any_value, AnyValue};
    use otlp_protos::opentelemetry::proto::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};

    use super::{LogsSendingQueue, UnavailableError};

    fn resource_logs(records: usize, body: &str) -> ResourceLogs {
        ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: vec![
                    LogRecord {
                        body: Some(AnyValue {
                            value: Some(any_value::Value::StringValue(body.to_string())),
                        }),
                        ..Default::default()
                    };
                    records
                ],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn assert_full(result: Result<(), UnavailableError>) {
        assert!(
            matches!(result, Err(UnavailableError::LogsSendingQueueFull)),
            "expected a full queue, got {result:?}"
        );
    }

    #[test]
    fn the_queue_holds_up_to_its_number_of_requests() {
        let (queue, mut rx) = LogsSendingQueue::new(2);
        queue.try_send(vec![resource_logs(1, "a")]).expect("first request fits");
        queue
            .try_send(vec![resource_logs(1, "b")])
            .expect("second request fits");
        assert_full(queue.try_send(vec![resource_logs(1, "c")]));

        // Reading a request doesn't free its place: the converter holds it until it dispatches the logs.
        let first = rx.try_recv().expect("the first request should be queued");
        assert_full(queue.try_send(vec![resource_logs(1, "c")]));

        drop(first);
        queue
            .try_send(vec![resource_logs(1, "c")])
            .expect("a freed place takes a request");
    }

    #[test]
    fn a_request_takes_one_place_whatever_its_size() {
        let (queue, mut rx) = LogsSendingQueue::new(1);
        let large = vec![resource_logs(5000, &"x".repeat(1000)), resource_logs(5000, "y")];
        queue
            .try_send(large)
            .expect("an empty queue takes a request of any size");
        assert_full(queue.try_send(vec![resource_logs(1, "a")]));
        assert_eq!(rx.try_recv().expect("the request should be queued").records, 10_000);
    }

    #[test]
    fn a_request_without_log_records_takes_no_place() {
        let (queue, mut rx) = LogsSendingQueue::new(1);
        queue.try_send(Vec::new()).expect("an empty request is accepted");
        queue
            .try_send(vec![ResourceLogs::default()])
            .expect("a request without log records is accepted");
        assert!(rx.try_recv().is_err(), "an empty request should not be queued");

        queue
            .try_send(vec![resource_logs(1, "a")])
            .expect("the queue is still empty");
    }

    #[test]
    fn a_closed_queue_rejects_a_request_and_keeps_no_place() {
        let (queue, rx) = LogsSendingQueue::new(1);
        drop(rx);
        for _ in 0..2 {
            let result = queue.try_send(vec![resource_logs(1, "a")]);
            assert!(
                matches!(result, Err(UnavailableError::ConverterClosed)),
                "expected a closed converter, got {result:?}"
            );
        }
    }
}
