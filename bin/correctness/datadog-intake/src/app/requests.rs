//! The numbering of stored requests, and the routes that let a reader find the newest ones.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use axum::{
    extract::State,
    Json,
};
use saluki_common::time::{Timestamp, TimestampFormat};
use serde::Deserialize;
use stele::{IntakeRequest, LatestRequest, LogsRequest, RequestRoute};
use tracing::debug;

use super::traces::TracesState;
use super::{events::EventsState, logs::LogsState, metrics::MetricsState, service_checks::ServiceChecksState};

/// One counter that numbers every request that the intake stores, across all of its routes.
///
/// A state takes the next number while it holds the lock of its records, just before it pushes the record. That keeps
/// the records of a route in the order of their numbers.
#[derive(Clone, Default)]
pub struct RequestSeq {
    last: Arc<AtomicU64>,
}

impl RequestSeq {
    /// Takes the next number, and notes the time.
    pub fn next(&self) -> Arrival {
        let received_at = Timestamp::now()
            .expect("the system clock is in the range of timestamps")
            .format(TimestampFormat::Rfc3339UtcMillis)
            .to_string();

        Arrival {
            seq: self.last.fetch_add(1, Ordering::Relaxed) + 1,
            received_at,
        }
    }
}

/// The number and the time that the intake gives to a request that it stores.
pub struct Arrival {
    pub seq: u64,
    pub received_at: String,
}

/// The `after` query parameter of the routes that answer with records.
///
/// It holds the number of the newest record that the reader has seen, or 0 when the parameter is absent. The intake
/// numbers from 1, so 0 selects every record.
#[derive(Deserialize)]
pub struct After {
    #[serde(default)]
    pub after: u64,
}

/// What the numbering needs from a stored record.
pub trait Record {
    /// Returns the number of the record.
    fn seq(&self) -> u64;

    /// Returns the `User-Agent` header of the request, if it had one.
    fn user_agent(&self) -> Option<&str>;

    /// Returns the arrival time of the record, if it has one.
    fn received_at(&self) -> Option<&str>;
}

impl<T> Record for IntakeRequest<T> {
    fn seq(&self) -> u64 {
        IntakeRequest::seq(self)
    }

    fn user_agent(&self) -> Option<&str> {
        self.header("user-agent")
    }

    fn received_at(&self) -> Option<&str> {
        IntakeRequest::received_at(self)
    }
}

impl Record for LogsRequest {
    fn seq(&self) -> u64 {
        LogsRequest::seq(self)
    }

    fn user_agent(&self) -> Option<&str> {
        self.header("user-agent")
    }

    fn received_at(&self) -> Option<&str> {
        LogsRequest::received_at(self)
    }
}

/// Returns a copy of the records with a number greater than `after`.
///
/// The records must be in the order of their numbers. This finds the first one that is newer, and clones only from
/// there.
pub fn records_after<R>(records: &[R], after: u64) -> Vec<R>
where
    R: Record + Clone,
{
    let start = records.partition_point(|record| record.seq() <= after);
    records[start..].to_vec()
}

/// The rows of the latest request for each route and `User-Agent`.
#[derive(Default)]
pub struct LatestRows {
    rows: Vec<LatestRequest>,
}

impl LatestRows {
    /// Adds a row for each `User-Agent` that sent one of the records of `route`.
    ///
    /// The records must be in the order of their numbers, so the last one with a `User-Agent` is its latest. The row
    /// copies the strings of that record only.
    pub fn add<R: Record>(&mut self, route: RequestRoute, records: &[R]) {
        let mut latest: Vec<(Option<&str>, u64, &R)> = Vec::new();
        for record in records {
            match latest
                .iter_mut()
                .find(|(user_agent, _, _)| *user_agent == record.user_agent())
            {
                Some((_, requests, last)) => {
                    *requests += 1;
                    *last = record;
                }
                None => latest.push((record.user_agent(), 1, record)),
            }
        }

        self.rows
            .extend(latest.into_iter().map(|(user_agent, requests, last)| LatestRequest {
                route,
                user_agent: user_agent.map(str::to_string),
                requests,
                seq: last.seq(),
                received_at: last.received_at().map(str::to_string),
            }));
    }

    fn into_sorted(mut self) -> Vec<LatestRequest> {
        self.rows
            .sort_by(|a, b| (a.route, &a.user_agent).cmp(&(b.route, &b.user_agent)));
        self.rows
    }
}

/// The states of every route that keeps request records.
#[derive(Clone)]
pub struct RequestStates {
    pub events: EventsState,
    pub logs: LogsState,
    pub metrics: MetricsState,
    pub service_checks: ServiceChecksState,
    pub traces: TracesState,
}

impl RequestStates {
    /// Creates the states, which all take their numbers from one new counter.
    pub fn new() -> Self {
        let seq = RequestSeq::default();

        Self {
            events: EventsState::new(seq.clone()),
            logs: LogsState::new(seq.clone()),
            metrics: MetricsState::new(seq.clone()),
            service_checks: ServiceChecksState::new(seq.clone()),
            traces: TracesState::new(seq.clone()),
        }
    }
}

/// Answers the latest request for each route and `User-Agent`.
///
/// The handler locks each state in turn and clones no items, so the answer is a few rows however large the dumps are.
pub async fn handle_requests_latest(State(states): State<RequestStates>) -> Json<Vec<LatestRequest>> {
    debug!("Got request for the latest requests.");

    let mut rows = LatestRows::default();
    states.metrics.latest(&mut rows);
    states.traces.latest(&mut rows);
    states.logs.latest(&mut rows);
    states.events.latest(&mut rows);
    states.service_checks.latest(&mut rows);

    Json(rows.into_sorted())
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use datadog_protos::traces::{AgentPayload, Span as ProtoSpan, TraceChunk, TracerPayload};
    use protobuf::Message as _;
    use saluki_common::time::Timestamp;
    use stele::{IntakeRequest, LatestRequest, LogsRequest, Metric, RequestRoute, ServiceCheck, Span};

    use crate::app::test_util::{get_json, get_status, post, router, USER_AGENT};

    const SERIES_PATH: &str = "/api/v1/series";
    const SERIES_BODY: &[u8] =
        br#"{"series":[{"metric":"v1.gauge","points":[[100,5.0]],"tags":[],"host":"h","type":"gauge","interval":0}]}"#;

    fn span_body() -> Vec<u8> {
        let mut span = ProtoSpan::new();
        span.set_service("svc".into());
        span.set_name("op".into());

        let mut chunk = TraceChunk::new();
        chunk.set_spans(vec![span]);

        let mut tracer_payload = TracerPayload::new();
        tracer_payload.set_chunks(vec![chunk]);

        let mut payload = AgentPayload::new();
        payload.set_tracerPayloads(vec![tracer_payload]);
        payload.write_to_bytes().unwrap()
    }

    /// Checks the arrival time of a stored request, and returns its number.
    fn checked_seq(seq: u64, received_at: Option<&str>) -> u64 {
        let received_at = received_at.expect("a stored request has an arrival time");
        // For example `2026-12-10T10:00:31.204Z`.
        assert_eq!(received_at.len(), 24, "{received_at}");
        assert!(received_at.parse::<Timestamp>().is_ok(), "{received_at}");

        seq
    }

    fn seqs<T>(requests: &[IntakeRequest<T>]) -> Vec<u64> {
        requests
            .iter()
            .map(|request| checked_seq(request.seq(), request.received_at()))
            .collect()
    }

    fn row(route: RequestRoute, requests: u64, seq: u64) -> (RequestRoute, Option<String>, u64, u64) {
        (route, Some(USER_AGENT.to_string()), requests, seq)
    }

    async fn latest(router: &axum::Router) -> Vec<(RequestRoute, Option<String>, u64, u64)> {
        let rows: Vec<LatestRequest> = get_json(router, "/requests/latest").await;
        assert!(rows.iter().all(|row| row.received_at.is_some()));

        rows.into_iter()
            .map(|row| (row.route, row.user_agent, row.requests, row.seq))
            .collect()
    }

    #[tokio::test]
    async fn stored_requests_are_numbered_in_order_across_routes() {
        let router = router();

        let posts = [
            (SERIES_PATH, SERIES_BODY.to_vec()),
            ("/api/v0.2/traces", span_body()),
            ("/api/v2/logs", br#"[{"message":"hello"}]"#.to_vec()),
            ("/api/v1/check_run", br#"[{"check":"c","status":0}]"#.to_vec()),
        ];
        for (path, body) in posts {
            assert_eq!(post(&router, path, None, body).await, StatusCode::ACCEPTED);
        }

        let requests: Vec<IntakeRequest<Vec<Metric>>> = get_json(&router, "/metrics/dump_requests").await;
        assert_eq!(seqs(&requests), [1]);

        let requests: Vec<IntakeRequest<Vec<Span>>> = get_json(&router, "/traces/dump_span_requests").await;
        assert_eq!(seqs(&requests), [2]);

        let requests: Vec<LogsRequest> = get_json(&router, "/logs/dump").await;
        let logs_seqs: Vec<u64> = requests
            .iter()
            .map(|request| checked_seq(request.seq(), request.received_at()))
            .collect();
        assert_eq!(logs_seqs, [3]);

        let requests: Vec<IntakeRequest<Vec<ServiceCheck>>> = get_json(&router, "/service_checks/dump_requests").await;
        assert_eq!(seqs(&requests), [4]);

        assert_eq!(
            latest(&router).await,
            [
                row(RequestRoute::Metrics, 1, 1),
                row(RequestRoute::Spans, 1, 2),
                row(RequestRoute::Logs, 1, 3),
                row(RequestRoute::ServiceChecks, 1, 4),
            ]
        );
    }

    #[tokio::test]
    async fn after_answers_only_the_newer_records() {
        let router = router();
        for _ in 0..3 {
            assert_eq!(
                post(&router, SERIES_PATH, None, SERIES_BODY.to_vec()).await,
                StatusCode::ACCEPTED
            );
        }

        let seqs = |path: &'static str| async {
            let requests: Vec<IntakeRequest<Vec<Metric>>> = get_json(&router, path).await;
            seqs(&requests)
        };
        assert_eq!(seqs("/metrics/dump_requests").await, [1, 2, 3]);
        assert_eq!(seqs("/metrics/dump_requests?after=1").await, [2, 3]);
        assert_eq!(seqs("/metrics/dump_requests?after=3").await, Vec::<u64>::new());
        assert_eq!(
            get_status(&router, "/metrics/dump_requests?after=x").await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn a_request_that_is_not_stored_takes_no_number() {
        let router = router();

        let not_stored = [
            (SERIES_PATH, b"{\"series\":".to_vec(), StatusCode::BAD_REQUEST),
            (SERIES_PATH, b"{}".to_vec(), StatusCode::ACCEPTED),
            ("/intake/", br#"{"os":"linux"}"#.to_vec(), StatusCode::OK),
        ];
        for (path, body, expected) in not_stored {
            assert_eq!(post(&router, path, None, body).await, expected, "{path}");
        }
        assert!(latest(&router).await.is_empty());

        assert_eq!(
            post(&router, SERIES_PATH, None, SERIES_BODY.to_vec()).await,
            StatusCode::ACCEPTED
        );

        let requests: Vec<IntakeRequest<Vec<Metric>>> = get_json(&router, "/metrics/dump_requests").await;
        assert_eq!(seqs(&requests), [1]);
        assert_eq!(latest(&router).await, [row(RequestRoute::Metrics, 1, 1)]);
    }
}
