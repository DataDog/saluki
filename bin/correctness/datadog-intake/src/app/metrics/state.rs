use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use datadog_protos::metrics::{v3::Payload as V3Payload, MetricPayload, SketchPayload};
use saluki_error::GenericError;
use stele::{IntakeRequest, Metric, RequestRoute};

use crate::app::{
    requests::{records_after, LatestRows, RequestSeq},
    RequestHead,
};

#[derive(Clone)]
pub struct MetricsState {
    requests: Arc<Mutex<Vec<IntakeRequest<Vec<Metric>>>>>,
    seq: RequestSeq,
}

impl MetricsState {
    /// Creates a new `MetricsState`.
    pub(crate) fn new(seq: RequestSeq) -> Self {
        Self {
            requests: Arc::new(Mutex::new(Vec::new())),
            seq,
        }
    }

    /// Dumps the metrics of all requests, in the order that the requests arrived.
    pub fn dump_metrics(&self) -> Vec<Metric> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .flat_map(|request| request.items().iter().cloned())
            .collect()
    }

    /// Dumps the requests that carried metrics, and have a number greater than `after`.
    pub fn dump_requests_after(&self, after: u64) -> Vec<IntakeRequest<Vec<Metric>>> {
        records_after(&self.requests.lock().unwrap(), after)
    }

    /// Adds a row to `rows` for each `User-Agent` that sent a request.
    pub fn latest(&self, rows: &mut LatestRows) {
        rows.add(RequestRoute::Metrics, &self.requests.lock().unwrap());
    }

    /// Merges the given series v2 payload into the current metrics state.
    pub fn merge_series_v2_payload(&self, head: RequestHead, payload: MetricPayload) -> Result<(), GenericError> {
        let metrics = Metric::try_from_series_v2(payload)?;
        self.record_request(head, metrics);

        Ok(())
    }

    /// Merges the given sketch payload into the current metrics state.
    pub fn merge_sketch_payload(&self, head: RequestHead, payload: SketchPayload) -> Result<(), GenericError> {
        let metrics = Metric::try_from_sketch(payload)?;
        self.record_request(head, metrics);

        Ok(())
    }

    /// Merges the given metrics v3 payload into the current metrics state.
    pub fn merge_v3_payload(&self, head: RequestHead, payload: V3Payload) -> Result<(), GenericError> {
        let metrics = Metric::try_from_v3(payload)?;
        self.record_request(head, metrics);

        Ok(())
    }

    /// Merges the given series v1 payload into the current metrics state.
    pub fn merge_series_v1_payload(&self, head: RequestHead, bytes: &[u8]) -> Result<(), GenericError> {
        let metrics = Metric::try_from_series_v1(bytes)?;
        self.record_request(head, metrics);

        Ok(())
    }

    /// Records metrics that arrived over gRPC, as a request to `path` with the given headers.
    ///
    /// They are kept and dumped like the metrics of an HTTP request, so a case reads them in the same way. The
    /// headers are the ones of the call, which the listener has already stripped of credentials.
    pub fn merge_grpc_metrics(&self, path: &str, headers: &BTreeMap<String, String>, metrics: Vec<Metric>) {
        let headers = headers.iter().map(|(name, value)| (name.as_str(), value.as_str()));
        let mut requests = self.requests.lock().unwrap();
        let arrival = self.seq.next();
        requests.push(IntakeRequest::new(path, headers, metrics).with_arrival(arrival.seq, arrival.received_at));
    }

    fn record_request(&self, head: RequestHead, metrics: Vec<Metric>) {
        let mut requests = self.requests.lock().unwrap();
        requests.push(head.into_request(metrics, self.seq.next()));
    }
}
