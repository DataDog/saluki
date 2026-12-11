use std::sync::{Arc, Mutex};

use serde::{Deserialize, Deserializer};
use stele::{IntakeRequest, RequestRoute, ServiceCheck};

use crate::app::{
    requests::{records_after, LatestRows, RequestSeq},
    RequestHead,
};

#[derive(Clone)]
pub struct ServiceChecksState {
    requests: Arc<Mutex<Vec<IntakeRequest<Vec<ServiceCheck>>>>>,
    seq: RequestSeq,
}

// DDA sends explicit `null` for optional string/array fields rather than omitting them.
// `#[serde(default)]` alone handles absent fields but not null, so we need this helper.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// A single item from the `/api/v1/check_run` JSON array payload.
#[derive(Deserialize)]
pub struct CheckRunItem {
    #[serde(rename = "check")]
    pub name: String,
    pub status: u8,
    #[serde(rename = "host_name", default, deserialize_with = "null_as_default")]
    pub hostname: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub message: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub timestamp: Option<u64>,
}

impl ServiceChecksState {
    pub(crate) fn new(seq: RequestSeq) -> Self {
        Self {
            requests: Arc::new(Mutex::new(Vec::new())),
            seq,
        }
    }

    /// Dumps the service checks of all requests, in the order that the requests arrived.
    pub fn dump_checks(&self) -> Vec<ServiceCheck> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .flat_map(|request| request.items().iter().cloned())
            .collect()
    }

    /// Dumps the requests that carried service checks, and have a number greater than `after`.
    pub fn dump_requests_after(&self, after: u64) -> Vec<IntakeRequest<Vec<ServiceCheck>>> {
        records_after(&self.requests.lock().unwrap(), after)
    }

    /// Adds a row to `rows` for each `User-Agent` that sent a request.
    pub fn latest(&self, rows: &mut LatestRows) {
        rows.add(RequestRoute::ServiceChecks, &self.requests.lock().unwrap());
    }

    pub fn merge_check_run_payload(&self, head: RequestHead, items: Vec<CheckRunItem>) {
        let new_checks: Vec<ServiceCheck> = items
            .into_iter()
            .map(|item| {
                ServiceCheck::from_check_run(
                    item.name,
                    item.status,
                    item.hostname,
                    item.message,
                    item.tags,
                    item.timestamp,
                )
            })
            .collect();

        let mut requests = self.requests.lock().unwrap();
        requests.push(head.into_request(new_checks, self.seq.next()));
    }
}
