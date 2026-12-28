//! The OTLP logs batcher.
//!
//! The batcher groups the log records of the requests that the sending queue took, before the logs converter translates
//! them. It follows the batcher of the Core Agent's OTLP logs exporter, which `otlp_config.logs.batch` configures:
//!
//! - A batch is ready once it holds `min_size` log records.
//! - A batch never holds more than `max_size` log records, if set. A request that doesn't fit is split across batches.
//! - A batch that holds fewer than `min_size` log records is ready `flush_timeout` after the batcher started it.

use std::collections::VecDeque;
use std::mem;
use std::num::NonZeroUsize;
use std::slice;
use std::sync::Arc;
use std::time::Duration;

use otlp_protos::opentelemetry::proto::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use tokio::time::Instant;

use super::sending_queue::{record_count, Admission, QueuedLogs};

/// OTLP logs batching settings.
#[derive(Clone, Debug, PartialEq)]
pub struct OtlpLogsBatchSettings {
    /// The number of log records that makes a batch ready.
    pub min_size: usize,

    /// The largest number of log records in a batch, or `None` for no limit.
    pub max_size: Option<NonZeroUsize>,

    /// The time after which a batch that holds fewer than `min_size` log records is ready.
    pub flush_timeout: Duration,
}

/// A batch of log records, ready for translation.
#[derive(Debug, Default)]
pub(in crate::sources::otlp) struct LogsBatch {
    /// The resource logs of the batch.
    pub resource_logs: Vec<ResourceLogs>,

    /// The number of log records in `resource_logs`.
    pub records: usize,

    /// The places in the sending queue of the requests that the batch holds a part of.
    ///
    /// A request split across batches keeps its place until every batch that holds a part of it is dropped.
    pub admissions: Vec<Arc<Admission>>,
}

/// Groups queued logs requests into batches.
///
/// After [`push`][Self::push], call [`next_ready`][Self::next_ready] until it returns `None`. A request that spans
/// several batches is split one batch at a time, so the caller can dispatch each batch before the next one exists.
pub(in crate::sources::otlp) struct LogsBatcher {
    settings: OtlpLogsBatchSettings,
    /// The batch that isn't ready yet, and the time at which it is ready anyway.
    current: Option<(LogsBatch, Instant)>,
    /// The part of the last pushed request that isn't in a batch yet.
    pending: Option<PendingRequest>,
}

impl LogsBatcher {
    pub(in crate::sources::otlp) fn new(settings: OtlpLogsBatchSettings) -> Self {
        Self {
            settings,
            current: None,
            pending: None,
        }
    }

    /// Returns the time at which the batch that isn't ready yet becomes ready, or `None` if there is no such batch.
    pub(in crate::sources::otlp) fn deadline(&self) -> Option<Instant> {
        self.current.as_ref().map(|(_, deadline)| *deadline)
    }

    /// Adds a queued request.
    ///
    /// The batcher takes the records of the request in the following calls to [`next_ready`][Self::next_ready].
    pub(in crate::sources::otlp) fn push(&mut self, logs: QueuedLogs) {
        debug_assert!(self.pending.is_none(), "the previous request should be fully batched");
        let QueuedLogs {
            resource_logs,
            records,
            admission,
        } = logs;
        self.pending = Some(PendingRequest {
            resources: resource_logs.into(),
            scopes: VecDeque::new(),
            log_records: VecDeque::new(),
            remaining_records: records,
            admission: Arc::new(admission),
        });
    }

    /// Returns the next batch that is ready at time `now`, or `None` once the pushed request is fully batched.
    pub(in crate::sources::otlp) fn next_ready(&mut self, now: Instant) -> Option<LogsBatch> {
        let pending = self.pending.as_mut()?;
        let (mut batch, deadline) = match self.current.take() {
            Some((batch, deadline)) => (batch, Some(deadline)),
            None => (LogsBatch::default(), None),
        };

        let room = self
            .settings
            .max_size
            .map_or(usize::MAX, |max_size| max_size.get().saturating_sub(batch.records));
        pending.append_to(&mut batch, room);
        if pending.remaining_records == 0 {
            self.pending = None;
        }

        let full = self
            .settings
            .max_size
            .is_some_and(|max_size| batch.records >= max_size.get());
        if full || batch.records >= self.settings.min_size {
            return Some(batch);
        }

        // Only a request that is fully batched leaves a batch that isn't full. As in the Core Agent, the timer of a
        // batch starts when the batch starts.
        let deadline = deadline.unwrap_or(now + self.settings.flush_timeout);
        self.current = Some((batch, deadline));
        None
    }

    /// Returns the batch that isn't ready yet if its deadline passed at time `now`.
    pub(in crate::sources::otlp) fn flush_expired(&mut self, now: Instant) -> Option<LogsBatch> {
        match self.deadline() {
            Some(deadline) if deadline <= now => self.flush(),
            _ => None,
        }
    }

    /// Returns the batch that isn't ready yet, if any.
    pub(in crate::sources::otlp) fn flush(&mut self) -> Option<LogsBatch> {
        self.current.take().map(|(batch, _)| batch)
    }
}

/// A cursor over the records that a request still holds.
///
/// Groups that fit move whole. To split a group, the cursor moves its children into the next queue.
/// The group stays at the front with its metadata until that queue is empty. Draining from the front leaves the
/// remaining records in place.
struct PendingRequest {
    resources: VecDeque<ResourceLogs>,
    /// The remaining scopes of the front resource, if it spans batches.
    scopes: VecDeque<ScopeLogs>,
    /// The remaining records of the front scope, if it spans batches.
    log_records: VecDeque<LogRecord>,
    remaining_records: usize,
    admission: Arc<Admission>,
}

impl PendingRequest {
    /// Adds up to `limit` records and keeps the request's queue admission with the batch.
    fn append_to(&mut self, batch: &mut LogsBatch, limit: usize) {
        let count = limit.min(self.remaining_records);
        let mut room = count;
        while room > 0 {
            let Some(resource) = self.take_resource(&mut room) else {
                break;
            };
            batch.resource_logs.push(resource);
        }

        let taken = count - room;
        batch.records += taken;
        batch.admissions.push(Arc::clone(&self.admission));
        self.remaining_records -= taken;
    }

    /// Takes the front resource or the part that fits in `room`.
    fn take_resource(&mut self, room: &mut usize) -> Option<ResourceLogs> {
        if self.scopes.is_empty() {
            let resource = self.resources.front_mut()?;
            let records = record_count(slice::from_ref(resource));
            if records <= *room {
                *room -= records;
                return self.resources.pop_front();
            }
            self.scopes = mem::take(&mut resource.scope_logs).into();
        }

        let mut scope_logs = Vec::new();
        while *room > 0 {
            let Some(scope) = self.take_scope(room) else {
                break;
            };
            scope_logs.push(scope);
        }

        let mut resource = if self.scopes.is_empty() {
            self.resources.pop_front()?
        } else {
            self.resources.front()?.clone()
        };
        resource.scope_logs = scope_logs;
        Some(resource)
    }

    /// Takes the front scope or the part that fits in `room`.
    fn take_scope(&mut self, room: &mut usize) -> Option<ScopeLogs> {
        if self.log_records.is_empty() {
            let scope = self.scopes.front_mut()?;
            let records = scope.log_records.len();
            if records <= *room {
                *room -= records;
                return self.scopes.pop_front();
            }
            self.log_records = mem::take(&mut scope.log_records).into();
        }

        let count = (*room).min(self.log_records.len());
        let mut log_records = Vec::with_capacity(count);
        log_records.extend(self.log_records.drain(..count));
        *room -= count;

        let mut scope = if self.log_records.is_empty() {
            self.scopes.pop_front()?
        } else {
            self.scopes.front()?.clone()
        };
        scope.log_records = log_records;
        Some(scope)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::time::Duration;

    use otlp_protos::opentelemetry::proto::common::v1::{any_value, AnyValue, InstrumentationScope};
    use otlp_protos::opentelemetry::proto::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
    use otlp_protos::opentelemetry::proto::resource::v1::Resource;
    use tokio::time::Instant;

    use super::{LogsBatch, LogsBatcher, OtlpLogsBatchSettings};
    use crate::sources::otlp::logs::sending_queue::{record_count, LogsSendingQueue, QueuedLogs};

    const FLUSH_TIMEOUT: Duration = Duration::from_millis(200);

    fn batcher(min_size: usize, max_size: usize) -> LogsBatcher {
        LogsBatcher::new(OtlpLogsBatchSettings {
            min_size,
            max_size: NonZeroUsize::new(max_size),
            flush_timeout: FLUSH_TIMEOUT,
        })
    }

    fn record(body: &str) -> LogRecord {
        LogRecord {
            body: Some(AnyValue {
                value: Some(any_value::Value::StringValue(body.to_string())),
            }),
            ..Default::default()
        }
    }

    /// Returns one resource logs named `name`, with one scope per entry of `scopes`, each with that many records.
    ///
    /// The body of each record names its resource, scope, and position.
    fn resource(name: &str, scopes: &[usize]) -> ResourceLogs {
        ResourceLogs {
            resource: Some(Resource {
                dropped_attributes_count: 1,
                ..Default::default()
            }),
            scope_logs: scopes
                .iter()
                .enumerate()
                .map(|(scope, &records)| ScopeLogs {
                    scope: Some(InstrumentationScope {
                        name: format!("{name}{scope}"),
                        ..Default::default()
                    }),
                    log_records: (0..records).map(|i| record(&format!("{name}{scope}.{i}"))).collect(),
                    schema_url: format!("scope-{name}{scope}"),
                })
                .collect(),
            schema_url: format!("resource-{name}"),
        }
    }

    /// Queues `resource_logs` in a queue of its own, and returns the queued request.
    fn queued(resource_logs: Vec<ResourceLogs>) -> QueuedLogs {
        let (queue, mut rx) = LogsSendingQueue::new(1);
        queue.try_send(resource_logs).expect("an empty queue takes the request");
        rx.try_recv().expect("the request should be queued")
    }

    /// Returns the bodies of the records of `batch`, each prefixed with the names of its resource and scope.
    fn bodies(batch: &LogsBatch) -> Vec<String> {
        assert_eq!(batch.records, record_count(&batch.resource_logs), "{batch:?}");
        let mut bodies = Vec::new();
        for resource in &batch.resource_logs {
            for scope in &resource.scope_logs {
                let scope_name = &scope.scope.as_ref().expect("the scope should be kept").name;
                assert_eq!(scope.schema_url, format!("scope-{scope_name}"));
                assert!(
                    resource.schema_url.starts_with("resource-"),
                    "the resource should be kept"
                );
                for log in &scope.log_records {
                    let Some(any_value::Value::StringValue(body)) =
                        log.body.as_ref().and_then(|body| body.value.as_ref())
                    else {
                        panic!("expected a string body");
                    };
                    bodies.push(body.clone());
                }
            }
        }
        bodies
    }

    /// Pushes `logs` at time `now`, and returns every batch that is ready.
    fn push(batcher: &mut LogsBatcher, logs: QueuedLogs, now: Instant) -> Vec<LogsBatch> {
        batcher.push(logs);
        std::iter::from_fn(|| batcher.next_ready(now)).collect()
    }

    fn all_bodies(batches: &[LogsBatch]) -> Vec<Vec<String>> {
        batches.iter().map(bodies).collect()
    }

    #[test]
    fn a_batch_smaller_than_min_size_waits_for_the_flush_timeout() {
        let start = Instant::now();
        let mut batcher = batcher(4, 0);

        assert!(push(&mut batcher, queued(vec![resource("a", &[2])]), start).is_empty());
        assert_eq!(batcher.deadline(), Some(start + FLUSH_TIMEOUT));

        // A request added later doesn't move the deadline of the batch.
        let later = start + Duration::from_millis(150);
        assert!(push(&mut batcher, queued(vec![resource("b", &[1])]), later).is_empty());
        assert_eq!(batcher.deadline(), Some(start + FLUSH_TIMEOUT));

        assert!(batcher
            .flush_expired(start + FLUSH_TIMEOUT - Duration::from_nanos(1))
            .is_none());
        let batch = batcher
            .flush_expired(start + FLUSH_TIMEOUT)
            .expect("the batch should be ready at its deadline");
        assert_eq!(bodies(&batch), ["a0.0", "a0.1", "b0.0"]);
        assert_eq!(batcher.deadline(), None);
        assert!(batcher.flush_expired(start + 10 * FLUSH_TIMEOUT).is_none());
    }

    #[test]
    fn a_batch_is_ready_once_it_holds_min_size_records() {
        let start = Instant::now();
        let mut batcher = batcher(4, 0);

        assert!(push(&mut batcher, queued(vec![resource("a", &[3])]), start).is_empty());
        let ready = push(&mut batcher, queued(vec![resource("b", &[2])]), start);
        assert_eq!(all_bodies(&ready), [["a0.0", "a0.1", "a0.2", "b0.0", "b0.1"]]);
        assert_eq!(batcher.deadline(), None);
    }

    #[test]
    fn a_zero_min_size_makes_every_request_a_batch() {
        let start = Instant::now();
        let mut batcher = batcher(0, 0);
        let ready = push(
            &mut batcher,
            queued(vec![resource("a", &[1]), resource("b", &[1])]),
            start,
        );
        assert_eq!(all_bodies(&ready), [["a0.0", "b0.0"]]);
        assert_eq!(batcher.deadline(), None);
    }

    #[test]
    fn max_size_splits_a_request_across_batches() {
        let start = Instant::now();
        let mut batcher = batcher(3, 3);

        // The current batch takes one record of the request to fill up to `max_size`, the next batch takes the next
        // three, and the last record starts a batch that waits for more.
        assert!(push(&mut batcher, queued(vec![resource("a", &[2])]), start).is_empty());
        let later = start + Duration::from_millis(100);
        let ready = push(
            &mut batcher,
            queued(vec![resource("b", &[2, 1]), resource("c", &[2])]),
            later,
        );
        assert_eq!(
            all_bodies(&ready),
            [vec!["a0.0", "a0.1", "b0.0"], vec!["b0.1", "b1.0", "c0.0"]]
        );
        // A batch that starts with the rest of a request gets a new deadline.
        assert_eq!(batcher.deadline(), Some(later + FLUSH_TIMEOUT));
        let rest = batcher.flush().expect("the last record should wait");
        assert_eq!(bodies(&rest), ["c0.1"]);
    }

    #[test]
    fn a_split_copies_the_resource_and_scope_to_both_sides() {
        let start = Instant::now();
        let mut batcher = batcher(1, 2);
        let ready = push(&mut batcher, queued(vec![resource("a", &[5])]), start);
        assert_eq!(
            all_bodies(&ready),
            [vec!["a0.0", "a0.1"], vec!["a0.2", "a0.3"], vec!["a0.4"]]
        );
        for batch in &ready {
            let [resource] = batch.resource_logs.as_slice() else {
                panic!("expected one resource, got {batch:?}");
            };
            assert_eq!(resource.resource.as_ref().map(|r| r.dropped_attributes_count), Some(1));
        }
    }

    #[test]
    fn a_split_continues_past_empty_scopes_and_resources() {
        let mut batcher = batcher(1, 2);
        let ready = push(
            &mut batcher,
            queued(vec![resource("a", &[4, 0]), resource("b", &[]), resource("c", &[0, 1])]),
            Instant::now(),
        );

        assert_eq!(
            all_bodies(&ready),
            [vec!["a0.0", "a0.1"], vec!["a0.2", "a0.3"], vec!["c1.0"]]
        );
    }

    #[test]
    fn a_request_holds_its_place_in_the_queue_until_every_batch_of_it_is_dropped() {
        let (queue, mut rx) = LogsSendingQueue::new(1);
        queue
            .try_send(vec![resource("a", &[3])])
            .expect("an empty queue takes the request");
        let request = rx.try_recv().expect("the request should be queued");

        let mut batcher = batcher(1, 2);
        let mut ready = push(&mut batcher, request, Instant::now());
        assert_eq!(ready.len(), 2);

        let retry = || queue.try_send(vec![resource("b", &[1])]);
        drop(ready.remove(0));
        assert!(retry().is_err(), "the second batch still holds a part of the request");
        drop(ready);
        retry().expect("the request should have given its place back");
    }

    #[test]
    fn a_split_request_yields_one_batch_at_a_time() {
        let now = Instant::now();
        let mut batcher = batcher(2, 2);
        batcher.push(queued(vec![resource("a", &[3]), resource("b", &[2])]));

        let first = batcher.next_ready(now).expect("the first batch should be ready");
        assert_eq!(bodies(&first), ["a0.0", "a0.1"]);
        assert!(
            batcher.pending.is_some(),
            "the rest of the request should wait for the next call"
        );

        let rest: Vec<_> = std::iter::from_fn(|| batcher.next_ready(now)).collect();
        assert_eq!(all_bodies(&rest), [["a0.2", "b0.0"]]);
        assert!(batcher.pending.is_none());

        // The last record is fewer than `min_size`, so it waits for the flush timeout.
        assert_eq!(batcher.deadline(), Some(now + FLUSH_TIMEOUT));
        let last = batcher.flush().expect("the last record should wait");
        assert_eq!(bodies(&last), ["b0.1"]);
    }

    #[test]
    fn a_split_moves_each_record_into_a_batch_of_its_exact_size() {
        let mut batcher = batcher(1, 1000);
        let ready = push(&mut batcher, queued(vec![resource("a", &[100_000])]), Instant::now());
        assert_eq!(ready.len(), 100);
        for batch in &ready {
            let log_records = &batch.resource_logs[0].scope_logs[0].log_records;
            assert_eq!(log_records.len(), 1000);
            assert_eq!(log_records.capacity(), 1000, "a batch should hold no spare room");
        }
    }

    #[test]
    fn flush_returns_the_batch_that_waits() {
        let mut batcher = batcher(10, 0);
        assert!(batcher.flush().is_none());
        assert!(push(&mut batcher, queued(vec![resource("a", &[1])]), Instant::now()).is_empty());
        let batch = batcher.flush().expect("the batch should be returned");
        assert_eq!(bodies(&batch), ["a0.0"]);
        assert!(batcher.flush().is_none());
    }
}
