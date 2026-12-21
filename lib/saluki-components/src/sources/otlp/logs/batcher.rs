//! The OTLP logs batcher.
//!
//! The batcher groups the log records of the requests that the sending queue took, before the logs converter translates
//! them. It follows the batcher of the Core Agent's OTLP logs exporter, which `otlp_config.logs.batch` configures:
//!
//! - A batch is ready once it holds `min_size` log records.
//! - A batch never holds more than `max_size` log records, if set. A request that doesn't fit is split across batches.
//! - A batch that holds fewer than `min_size` log records is ready `flush_timeout` after the batcher started it.

use std::mem;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use otlp_protos::opentelemetry::proto::logs::v1::{ResourceLogs, ScopeLogs};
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

impl LogsBatch {
    fn append(&mut self, mut resource_logs: Vec<ResourceLogs>, records: usize, admission: &Arc<Admission>) {
        self.resource_logs.append(&mut resource_logs);
        self.records += records;
        self.admissions.push(Arc::clone(admission));
    }
}

/// Groups queued logs requests into batches.
pub(in crate::sources::otlp) struct LogsBatcher {
    settings: OtlpLogsBatchSettings,
    /// The batch that isn't ready yet, and the time at which it is ready anyway.
    current: Option<(LogsBatch, Instant)>,
}

impl LogsBatcher {
    pub(in crate::sources::otlp) fn new(settings: OtlpLogsBatchSettings) -> Self {
        Self {
            settings,
            current: None,
        }
    }

    /// Returns the time at which the batch that isn't ready yet becomes ready, or `None` if there is no such batch.
    pub(in crate::sources::otlp) fn deadline(&self) -> Option<Instant> {
        self.current.as_ref().map(|(_, deadline)| *deadline)
    }

    /// Adds a queued request at time `now`, and returns the batches that are ready, in order.
    pub(in crate::sources::otlp) fn push(&mut self, logs: QueuedLogs, now: Instant) -> Vec<LogsBatch> {
        let QueuedLogs {
            mut resource_logs,
            mut records,
            admission,
        } = logs;
        let admission = Arc::new(admission);

        let mut ready = Vec::new();
        let (mut batch, mut deadline) = match self.current.take() {
            Some((batch, deadline)) => (batch, Some(deadline)),
            None => (LogsBatch::default(), None),
        };
        loop {
            let room = self
                .settings
                .max_size
                .map_or(usize::MAX, |max_size| max_size.get().saturating_sub(batch.records));
            if records <= room {
                batch.append(resource_logs, records, &admission);
                break;
            }
            if room > 0 {
                let head = split_off_records(&mut resource_logs, room);
                batch.append(head, room, &admission);
                records -= room;
            }
            ready.push(mem::take(&mut batch));
            deadline = None;
        }

        if batch.records >= self.settings.min_size {
            ready.push(batch);
        } else {
            // As in the Core Agent, the timer of a batch starts when the batch starts.
            let deadline = deadline.unwrap_or(now + self.settings.flush_timeout);
            self.current = Some((batch, deadline));
        }
        ready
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

/// Removes the first `count` log records from `resource_logs`, and returns them with their resources and scopes.
///
/// A resource or scope whose log records end up on both sides is copied to both sides, as the Core Agent's batcher does.
fn split_off_records(resource_logs: &mut Vec<ResourceLogs>, mut count: usize) -> Vec<ResourceLogs> {
    let mut head = Vec::new();
    let mut rest = mem::take(resource_logs).into_iter();
    for resource in rest.by_ref() {
        let records = resource
            .scope_logs
            .iter()
            .map(|scope| scope.log_records.len())
            .sum::<usize>();
        if records <= count {
            count -= records;
            head.push(resource);
            if count == 0 {
                break;
            }
            continue;
        }

        let ResourceLogs {
            resource,
            scope_logs,
            schema_url,
        } = resource;
        let mut head_scopes = Vec::new();
        let mut rest_scopes = Vec::new();
        for mut scope in scope_logs {
            let records = scope.log_records.len();
            if count == 0 {
                rest_scopes.push(scope);
            } else if records <= count {
                count -= records;
                head_scopes.push(scope);
            } else {
                let rest_records = scope.log_records.split_off(count);
                count = 0;
                rest_scopes.push(ScopeLogs {
                    scope: scope.scope.clone(),
                    log_records: rest_records,
                    schema_url: scope.schema_url.clone(),
                });
                head_scopes.push(scope);
            }
        }
        head.push(ResourceLogs {
            resource: resource.clone(),
            scope_logs: head_scopes,
            schema_url: schema_url.clone(),
        });
        resource_logs.push(ResourceLogs {
            resource,
            scope_logs: rest_scopes,
            schema_url,
        });
        break;
    }
    resource_logs.extend(rest);
    head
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

    fn all_bodies(batches: &[LogsBatch]) -> Vec<Vec<String>> {
        batches.iter().map(bodies).collect()
    }

    #[test]
    fn a_batch_smaller_than_min_size_waits_for_the_flush_timeout() {
        let start = Instant::now();
        let mut batcher = batcher(4, 0);

        assert!(batcher.push(queued(vec![resource("a", &[2])]), start).is_empty());
        assert_eq!(batcher.deadline(), Some(start + FLUSH_TIMEOUT));

        // A request added later doesn't move the deadline of the batch.
        let later = start + Duration::from_millis(150);
        assert!(batcher.push(queued(vec![resource("b", &[1])]), later).is_empty());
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

        assert!(batcher.push(queued(vec![resource("a", &[3])]), start).is_empty());
        let ready = batcher.push(queued(vec![resource("b", &[2])]), start);
        assert_eq!(all_bodies(&ready), [["a0.0", "a0.1", "a0.2", "b0.0", "b0.1"]]);
        assert_eq!(batcher.deadline(), None);
    }

    #[test]
    fn a_zero_min_size_makes_every_request_a_batch() {
        let start = Instant::now();
        let mut batcher = batcher(0, 0);
        let ready = batcher.push(queued(vec![resource("a", &[1]), resource("b", &[1])]), start);
        assert_eq!(all_bodies(&ready), [["a0.0", "b0.0"]]);
        assert_eq!(batcher.deadline(), None);
    }

    #[test]
    fn max_size_splits_a_request_across_batches() {
        let start = Instant::now();
        let mut batcher = batcher(3, 3);

        // The current batch takes one record of the request to fill up to `max_size`, the next batch takes the next
        // three, and the last record starts a batch that waits for more.
        assert!(batcher.push(queued(vec![resource("a", &[2])]), start).is_empty());
        let later = start + Duration::from_millis(100);
        let ready = batcher.push(queued(vec![resource("b", &[2, 1]), resource("c", &[2])]), later);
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
        let ready = batcher.push(queued(vec![resource("a", &[5])]), start);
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
        let mut ready = batcher.push(request, Instant::now());
        assert_eq!(ready.len(), 2);

        let retry = || queue.try_send(vec![resource("b", &[1])]);
        drop(ready.remove(0));
        assert!(retry().is_err(), "the second batch still holds a part of the request");
        drop(ready);
        retry().expect("the request should have given its place back");
    }

    #[test]
    fn flush_returns_the_batch_that_waits() {
        let mut batcher = batcher(10, 0);
        assert!(batcher.flush().is_none());
        assert!(batcher
            .push(queued(vec![resource("a", &[1])]), Instant::now())
            .is_empty());
        let batch = batcher.flush().expect("the batch should be returned");
        assert_eq!(bodies(&batch), ["a0.0"]);
        assert!(batcher.flush().is_none());
    }
}
