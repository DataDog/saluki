use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use datadog_protos::events::EventsPayload;
use serde::{Deserialize, Serialize};
use stele::{Event, IntakeRequest, RequestRoute};

use crate::app::{
    requests::{records_after, LatestRows, RequestSeq},
    RequestHead,
};

#[derive(Clone)]
pub struct EventsState {
    requests: Arc<Mutex<Vec<IntakeRequest<Vec<Event>>>>>,
    seq: RequestSeq,
}

/// The JSON payload posted to /intake/ by the stock Datadog Agent.
#[derive(Deserialize, Serialize)]
pub struct IntakePayload {
    pub events: Option<HashMap<String, Vec<IntakeEvent>>>,
}

/// A single event from the /intake/ JSON format.
#[derive(Deserialize, Serialize)]
pub struct IntakeEvent {
    pub msg_title: Option<String>,
    pub msg_text: Option<String>,
    pub alert_type: Option<String>,
    pub aggregation_key: Option<String>,
    pub host: Option<String>,
    pub priority: Option<String>,
    pub tags: Option<Vec<String>>,
    pub timestamp: Option<i64>,
}

impl EventsState {
    pub(crate) fn new(seq: RequestSeq) -> Self {
        Self {
            requests: Arc::new(Mutex::new(Vec::new())),
            seq,
        }
    }

    /// Dumps the events of all requests, in the order that the requests arrived.
    pub fn dump_events(&self) -> Vec<Event> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .flat_map(|request| request.items().iter().cloned())
            .collect()
    }

    /// Dumps the requests that carried events, and have a number greater than `after`.
    pub fn dump_requests_after(&self, after: u64) -> Vec<IntakeRequest<Vec<Event>>> {
        records_after(&self.requests.lock().unwrap(), after)
    }

    /// Adds a row to `rows` for each `User-Agent` that sent a request.
    pub fn latest(&self, rows: &mut LatestRows) {
        rows.add(RequestRoute::Events, &self.requests.lock().unwrap());
    }

    pub fn merge_events_payload(&self, head: RequestHead, payload: EventsPayload) {
        self.record_request(head, Event::from_events_payload(payload));
    }

    pub fn merge_intake_payload(&self, head: RequestHead, payload: IntakePayload) {
        let mut new_events = Vec::new();
        for (source_type, events) in payload.events.unwrap_or_default() {
            for intake_event in events {
                let event = Event::from_intake_event(
                    intake_event.msg_title.unwrap_or_default(),
                    intake_event.msg_text.unwrap_or_default(),
                    intake_event.alert_type.unwrap_or_default(),
                    intake_event.aggregation_key.unwrap_or_default(),
                    intake_event.host.unwrap_or_default(),
                    intake_event.priority.unwrap_or_default(),
                    source_type.clone(),
                    intake_event.tags.unwrap_or_default(),
                    intake_event.timestamp.unwrap_or(0),
                );
                new_events.push(event);
            }
        }

        self.record_request(head, new_events);
    }

    fn record_request(&self, head: RequestHead, events: Vec<Event>) {
        let mut requests = self.requests.lock().unwrap();
        requests.push(head.into_request(events, self.seq.next()));
    }
}
