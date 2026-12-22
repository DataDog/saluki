//! The OTLP logs batcher.
//!
//! The batcher groups the log records of the requests that the sending queue took, before the logs converter translates
//! them. It follows the batcher of the Core Agent's OTLP logs exporter, which `otlp_config.logs.batch` configures:
//!
//! - A batch is ready once it holds `min_size` log records.
//! - A batch never holds more than `max_size` log records, if set. A request that doesn't fit is split across batches.
//! - A batch that holds fewer than `min_size` log records is ready `flush_timeout` after the batcher started it.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;
use std::vec;

use otlp_protos::opentelemetry::proto::common::v1::InstrumentationScope;
use otlp_protos::opentelemetry::proto::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use otlp_protos::opentelemetry::proto::resource::v1::Resource;
use tokio::time::Instant;

use super::sending_queue::{Admission, QueuedLogs};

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
            resources: resource_logs.into_iter(),
            partial: None,
            records,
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
        let (mut resource_logs, records) = pending.take(room);
        batch.resource_logs.append(&mut resource_logs);
        batch.records += records;
        batch.admissions.push(Arc::clone(&pending.admission));
        if pending.records == 0 {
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

/// The part of a request that isn't in a batch yet.
///
/// The batcher consumes the request from front to back. Each log record moves once, so splitting a request into many
/// batches takes time and memory linear in its size.
struct PendingRequest {
    /// The resources that are untouched.
    resources: vec::IntoIter<ResourceLogs>,
    /// The resource whose first log records are in a batch already.
    partial: Option<PartialResource>,
    /// The number of log records that aren't in a batch yet.
    records: usize,
    admission: Arc<Admission>,
}

impl PendingRequest {
    /// Takes up to `count` log records, and returns them with their resources and scopes, and their number.
    ///
    /// A resource or scope whose log records end up in two batches is copied to both, as the Core Agent's batcher does.
    fn take(&mut self, count: usize) -> (Vec<ResourceLogs>, usize) {
        let taken = count.min(self.records);
        let mut left = taken;
        let mut resource_logs = Vec::new();
        while left > 0 {
            if self.partial.is_none() {
                let resource = self.resources.next().expect("the request should hold the records left");
                let records = record_count(&resource.scope_logs);
                if records <= left {
                    left -= records;
                    resource_logs.push(resource);
                    continue;
                }
                let ResourceLogs {
                    resource,
                    scope_logs,
                    schema_url,
                } = resource;
                self.partial = Some(PartialResource {
                    resource,
                    schema_url,
                    scopes: scope_logs.into_iter(),
                    partial: None,
                });
            }

            let partial = self.partial.as_mut().expect("a resource should be partly taken");
            let (scope_logs, records) = partial.take(left);
            left -= records;
            resource_logs.push(if partial.is_empty() {
                let partial = self.partial.take().expect("a resource should be partly taken");
                ResourceLogs {
                    resource: partial.resource,
                    scope_logs,
                    schema_url: partial.schema_url,
                }
            } else {
                ResourceLogs {
                    resource: partial.resource.clone(),
                    scope_logs,
                    schema_url: partial.schema_url.clone(),
                }
            });
        }
        self.records -= taken;
        (resource_logs, taken)
    }
}

/// A resource whose first log records are in a batch already.
struct PartialResource {
    resource: Option<Resource>,
    schema_url: String,
    /// The scopes that are untouched.
    scopes: vec::IntoIter<ScopeLogs>,
    /// The scope whose first log records are in a batch already.
    partial: Option<PartialScope>,
}

impl PartialResource {
    /// Takes up to `count` log records of the resource, and returns them with their scopes, and their number.
    fn take(&mut self, mut count: usize) -> (Vec<ScopeLogs>, usize) {
        let mut taken = 0;
        let mut scope_logs = Vec::new();
        while count > 0 {
            if self.partial.is_none() {
                let Some(scope) = self.scopes.next() else {
                    break;
                };
                let records = scope.log_records.len();
                if records <= count {
                    count -= records;
                    taken += records;
                    scope_logs.push(scope);
                    continue;
                }
                let ScopeLogs {
                    scope,
                    log_records,
                    schema_url,
                } = scope;
                self.partial = Some(PartialScope {
                    scope,
                    schema_url,
                    records: log_records.into_iter(),
                });
            }

            let partial = self.partial.as_mut().expect("a scope should be partly taken");
            let log_records: Vec<LogRecord> = partial.records.by_ref().take(count).collect();
            count -= log_records.len();
            taken += log_records.len();
            scope_logs.push(if partial.records.len() == 0 {
                let partial = self.partial.take().expect("a scope should be partly taken");
                ScopeLogs {
                    scope: partial.scope,
                    log_records,
                    schema_url: partial.schema_url,
                }
            } else {
                ScopeLogs {
                    scope: partial.scope.clone(),
                    log_records,
                    schema_url: partial.schema_url.clone(),
                }
            });
        }
        (scope_logs, taken)
    }

    /// Returns whether every scope of the resource is taken.
    fn is_empty(&self) -> bool {
        self.partial.is_none() && self.scopes.len() == 0
    }
}

/// A scope whose first log records are in a batch already.
struct PartialScope {
    scope: Option<InstrumentationScope>,
    schema_url: String,
    /// The log records that aren't in a batch yet.
    records: vec::IntoIter<LogRecord>,
}

fn record_count(scope_logs: &[ScopeLogs]) -> usize {
    scope_logs.iter().map(|scope| scope.log_records.len()).sum()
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
