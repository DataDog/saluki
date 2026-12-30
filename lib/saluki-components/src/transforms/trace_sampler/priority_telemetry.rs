//! Sampling priority telemetry of Datadog traces, emitted as metric events.
//!
//! Matches the trace-agent's `datadog.trace_agent.receiver.traces_priority`, a receiver stat that it counts as it
//! samples each trace: the receiver tags of the payload, then a `priority` tag. The tag is the trace's sampling priority
//! when it is between -10 and 10, or `none` when the trace has no priority. The trace-agent doesn't count a priority
//! outside that range. It also doesn't count traces that the probabilistic sampler or Error Tracking standalone mode
//! decides, but it still reports their tag combinations with a zero `priority:none` count.
//!
//! As with the receiver and normalizer telemetry, counts accumulate for one window and are reported as rates over the
//! window. Like the trace-agent, the `priority:none` count is reported for every tag combination, zero or not, and the
//! other priorities only when positive. Only traces from the native Datadog trace intake count: they are the ones with
//! receiver tags.

use std::time::{Duration, Instant};

use saluki_common::collections::FastHashMap;
use saluki_common::time::get_unix_timestamp;
use saluki_core::data_model::event::metric::context::Context;
use saluki_core::data_model::event::metric::{Metric, MetricMetadata, MetricValues};
use saluki_core::data_model::event::trace::{PayloadFields, SamplingPriority};
use saluki_core::data_model::event::Event;
use saluki_core::data_model::tags::TagSet;
use stringtheory::MetaString;

use super::telemetry::WINDOW;
use crate::common::traces::{telemetry_window_interval, TracerTags};

/// Cap on distinct receiver tag combinations held in one window.
///
/// The tags come from request headers and payloads, so this bounds the window against a client sending many distinct
/// values. Combinations beyond the cap count under the untagged key, so the window holds at most `MAX_TAG_KEYS + 1`
/// keys, as the receiver and normalizer windows do.
pub(super) const MAX_TAG_KEYS: usize = 1_000;

/// The largest absolute sampling priority the trace-agent counts.
const MAX_ABS_PRIORITY: i32 = 10;

const METRIC_TRACES_PRIORITY: &str = "datadog.trace_agent.receiver.traces_priority";

/// Counts of traces by sampling priority, for one tag combination.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct PriorityCounts {
    none: u64,
    /// The count of priority `p` is at `MAX_ABS_PRIORITY + p`.
    by_priority: [u64; (MAX_ABS_PRIORITY * 2 + 1) as usize],
}

impl PriorityCounts {
    fn record(&mut self, priority: Option<SamplingPriority>) {
        match priority {
            None | Some(SamplingPriority::NoPriority) => self.none += 1,
            Some(priority) => {
                let priority = priority.as_i32();
                if (-MAX_ABS_PRIORITY..=MAX_ABS_PRIORITY).contains(&priority) {
                    self.by_priority[(MAX_ABS_PRIORITY + priority) as usize] += 1;
                }
            }
        }
    }
}

/// Priority counts accumulated over one telemetry window, keyed by receiver tags.
pub(super) struct PriorityWindow {
    started: Instant,
    counts: FastHashMap<TracerTags, PriorityCounts>,
    hostname: Option<MetaString>,
}

impl PriorityWindow {
    pub(super) fn new(hostname: Option<MetaString>) -> Self {
        Self {
            started: Instant::now(),
            counts: FastHashMap::default(),
            hostname,
        }
    }

    /// Counts a trace of `payload` with the sampling priority `priority`, or no priority.
    ///
    /// Traces without receiver tags, such as OTLP traces, don't count.
    pub(super) fn record(&mut self, payload: &PayloadFields, priority: Option<SamplingPriority>) {
        if let Some(counts) = self.counts_mut(payload) {
            counts.record(priority);
        }
    }

    /// Adds the tag combination of `payload` to the window without counting a trace.
    ///
    /// The trace-agent reports `priority:none` for every tag combination its receiver sees, so a trace whose priority
    /// isn't counted still reports a zero `priority:none` count.
    pub(super) fn register(&mut self, payload: &PayloadFields) {
        self.counts_mut(payload);
    }

    /// Returns the counts of the tag combination of `payload`, or `None` if `payload` has no receiver tags.
    fn counts_mut(&mut self, payload: &PayloadFields) -> Option<&mut PriorityCounts> {
        if payload.receiver().endpoint_version.is_empty() {
            return None;
        }
        let mut tags = TracerTags::from_payload(payload);
        if self.counts.len() >= MAX_TAG_KEYS && !self.counts.contains_key(&tags) {
            tags = TracerTags::default();
        }
        Some(self.counts.entry(tags).or_default())
    }

    /// Reports the window's counts as rates over the window, as DogStatsD flushes the trace-agent's counts, then
    /// resets the window.
    pub(super) fn take_window_events(&mut self) -> Vec<Event> {
        self.take_window_events_at(get_unix_timestamp())
    }

    fn take_window_events_at(&mut self, timestamp: u64) -> Vec<Event> {
        let interval = telemetry_window_interval(self.started, WINDOW);
        self.started = Instant::now();
        let mut events = Vec::new();
        let host = &self.hostname;
        for (tags, counts) in self.counts.drain() {
            events.push(counter(
                host,
                tags.tag_set(Some(("priority", "none"))),
                timestamp,
                counts.none,
                interval,
            ));
            for (i, count) in counts.by_priority.into_iter().enumerate() {
                if count > 0 {
                    let priority = (i as i32 - MAX_ABS_PRIORITY).to_string();
                    let tag_set = tags.tag_set(Some(("priority", &priority)));
                    events.push(counter(host, tag_set, timestamp, count, interval));
                }
            }
        }
        events
    }
}

fn counter(host: &Option<MetaString>, tags: TagSet, timestamp: u64, count: u64, interval: Duration) -> Event {
    Event::Metric(Metric::from_parts(
        Context::from_parts(MetaString::from_static(METRIC_TRACES_PRIORITY), tags).with_host(host.clone()),
        MetricValues::rate((timestamp, count as f64), interval),
        MetricMetadata::default(),
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use saluki_core::data_model::event::trace::ReceiverMetadata;

    use super::*;

    const TS: u64 = 1_700_000_000;
    const HOST: &str = "sampler-host";

    fn payload(endpoint_version: &str, service: &str) -> PayloadFields {
        PayloadFields {
            receiver: Some(Arc::new(ReceiverMetadata {
                lang: MetaString::from("python"),
                tracer_version: MetaString::from("2.0.0"),
                endpoint_version: MetaString::from(endpoint_version),
                connection_type: MetaString::from("uds"),
                service: MetaString::from(service),
                ..ReceiverMetadata::new()
            })),
            ..PayloadFields::default()
        }
    }

    /// Returns each metric's name, tags in order, and values after checking its host.
    fn metrics(events: &[Event]) -> Vec<(String, Vec<String>, MetricValues)> {
        let mut metrics: Vec<(String, Vec<String>, MetricValues)> = events
            .iter()
            .map(|event| {
                let metric = event.try_as_metric().expect("only metrics are reported");
                assert_eq!(metric.context().host(), Some(HOST), "missing host on {metric:?}");
                let tags = metric.context().tags().into_iter().map(|tag| tag.to_string());
                (
                    metric.context().name().to_string(),
                    tags.collect(),
                    metric.values().clone(),
                )
            })
            .collect();
        metrics.sort_by(|a, b| a.1.cmp(&b.1));
        metrics
    }

    #[test]
    fn window_reports_priorities_with_receiver_tags() {
        let mut window = PriorityWindow::new(Some(MetaString::from_static(HOST)));
        let checkout = payload("v0.4", "checkout");
        window.record(&checkout, Some(SamplingPriority::AutoKeep));
        window.record(&checkout, Some(SamplingPriority::AutoKeep));
        window.record(&checkout, Some(SamplingPriority::UserDrop));
        window.record(&checkout, Some(SamplingPriority::UserKeep));
        // Outside the range the trace-agent counts.
        window.record(&checkout, Some(SamplingPriority::from(11)));
        // Without a priority.
        window.record(&payload("v0.4", "cart"), None);
        // Without receiver tags, as an OTLP trace.
        window.record(&PayloadFields::default(), Some(SamplingPriority::AutoKeep));
        window.register(&PayloadFields::default());
        // Seen, but without a counted priority.
        window.register(&payload("v0.4", "search"));

        let rate = |value: f64| MetricValues::rate((TS, value), WINDOW);
        let tags = |service: &str, priority: &str| {
            [
                "lang:python".to_string(),
                "tracer_version:2.0.0".to_string(),
                "endpoint_version:v0.4".to_string(),
                "connection_type:uds".to_string(),
                format!("service:{service}"),
                format!("priority:{priority}"),
            ]
            .to_vec()
        };
        let name = METRIC_TRACES_PRIORITY.to_string();
        assert_eq!(
            metrics(&window.take_window_events_at(TS)),
            [
                (name.clone(), tags("cart", "none"), rate(1.0)),
                (name.clone(), tags("checkout", "-1"), rate(1.0)),
                (name.clone(), tags("checkout", "1"), rate(2.0)),
                (name.clone(), tags("checkout", "2"), rate(1.0)),
                // As the trace-agent, `priority:none` is reported even when zero.
                (name.clone(), tags("checkout", "none"), rate(0.0)),
                (name, tags("search", "none"), rate(0.0)),
            ]
        );
        assert!(window.take_window_events_at(TS).is_empty(), "the window resets");
    }

    #[test]
    fn window_overflow_counts_untagged() {
        let mut window = PriorityWindow::new(None);
        for i in 0..=MAX_TAG_KEYS {
            window.record(&payload("v0.4", &i.to_string()), Some(SamplingPriority::AutoKeep));
        }
        assert_eq!(window.counts.len(), MAX_TAG_KEYS + 1);
        assert_eq!(window.counts[&TracerTags::default()].by_priority[11], 1);
    }
}
