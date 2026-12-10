use std::sync::{Arc, Mutex};

use stele::{Log, LogsRequest, RequestRoute};

use crate::app::{
    requests::{records_after, LatestRows, RequestSeq},
    RequestHead,
};

#[derive(Clone)]
pub struct LogsState {
    requests: Arc<Mutex<Vec<LogsRequest>>>,
    seq: RequestSeq,
}

impl LogsState {
    pub(crate) fn new(seq: RequestSeq) -> Self {
        Self {
            requests: Arc::new(Mutex::new(Vec::new())),
            seq,
        }
    }

    /// Dumps the requests that have a number greater than `after`.
    pub fn dump_requests_after(&self, after: u64) -> Vec<LogsRequest> {
        records_after(&self.requests.lock().unwrap(), after)
    }

    /// Adds a row to `rows` for each `User-Agent` that sent a request.
    pub fn latest(&self, rows: &mut LatestRows) {
        rows.add(RequestRoute::Logs, &self.requests.lock().unwrap());
    }

    /// Stores the request, with the next number.
    pub fn merge_request(&self, head: RequestHead, logs: Vec<Log>) {
        let mut requests = self.requests.lock().unwrap();
        requests.push(head.into_logs_request(logs, self.seq.next()));
    }
}
