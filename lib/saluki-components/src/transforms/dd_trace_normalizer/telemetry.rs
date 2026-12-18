//! Normalizer telemetry, emitted as metric events.
//!
//! This matches the trace-agent's normalizer counters, which it publishes as
//! `datadog.trace_agent.normalizer.traces_dropped` and `datadog.trace_agent.normalizer.spans_malformed` with a `reason`
//! tag, plus the receiver tags of the payload. It also reports the spans of the dropped traces as
//! `datadog.trace_agent.receiver.spans_dropped`, with the receiver tags only. The trace-agent publishes that count for
//! every tag combination, zero or not; the normalizer only reports it when positive. As with the trace sampler, counts accumulate for one window and are
//! reported through the transform's metrics output, so the metrics reach the backend under their published names.

use std::time::{Duration, Instant};

use libdd_trace_normalization::normalizer_v1::{DropReason, MalformedReason, NormalizeObserver};
use saluki_common::collections::FastHashMap;
use saluki_common::time::get_unix_timestamp;
use saluki_core::data_model::{
    event::{
        metric::{Metric, MetricMetadata, MetricValues},
        trace::PayloadFields,
        Event,
    },
    tags::TagSet,
};
use stringtheory::MetaString;

use crate::common::traces::metrics::TraceAgentMetric;
use crate::common::traces::{telemetry_window_interval, TracerTags};

/// How long a telemetry window accumulates counts before reporting.
pub(super) const WINDOW: Duration = Duration::from_secs(10);

/// Cap on distinct tracer tag combinations held in one window.
///
/// The tags come from tracer payloads, so this bounds the window against a client sending many distinct values.
/// Combinations beyond the cap count under the untagged key, so the window holds at most `MAX_TAG_KEYS + 1` keys.
pub(super) const MAX_TAG_KEYS: usize = 1_000;

/// Returns the index of `reason` in [`ReasonCounts`].
///
/// The match is exhaustive, so a reason that `libdd-trace-normalization` adds doesn't compile until it has an index.
const fn drop_index(reason: DropReason) -> usize {
    match reason {
        DropReason::EmptyTrace => 0,
        DropReason::TraceIdZero => 1,
        DropReason::SpanIdZero => 2,
    }
}

/// Returns the index of `reason` in [`ReasonCounts`]. See [`drop_index`].
const fn malformed_index(reason: MalformedReason) -> usize {
    match reason {
        MalformedReason::ServiceEmpty => 0,
        MalformedReason::ServiceTruncate => 1,
        MalformedReason::ServiceInvalid => 2,
        MalformedReason::PeerServiceTruncate => 3,
        MalformedReason::PeerServiceInvalid => 4,
        MalformedReason::BaseServiceTruncate => 5,
        MalformedReason::BaseServiceInvalid => 6,
        MalformedReason::SpanNameEmpty => 7,
        MalformedReason::SpanNameTruncate => 8,
        MalformedReason::SpanNameInvalid => 9,
        MalformedReason::ResourceEmpty => 10,
        MalformedReason::TypeTruncate => 11,
        MalformedReason::InvalidStartDate => 12,
        MalformedReason::InvalidDuration => 13,
        MalformedReason::InvalidHttpStatusCode => 14,
        MalformedReason::DuplicateSpanId => 15,
    }
}

/// Per-reason counts of dropped traces and malformed spans, and the count of spans in the dropped traces.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ReasonCounts {
    dropped: [u64; DropReason::ALL.len()],
    malformed: [u64; MalformedReason::ALL.len()],
    spans_dropped: u64,
}

impl ReasonCounts {
    /// Counts a trace of `spans` spans that is dropped for `reason`.
    pub(super) fn drop(&mut self, reason: DropReason, spans: usize) {
        self.dropped[drop_index(reason)] += 1;
        self.spans_dropped += spans as u64;
    }

    fn is_empty(&self) -> bool {
        self.spans_dropped == 0
            && self
                .dropped
                .iter()
                .chain(self.malformed.iter())
                .all(|count| *count == 0)
    }

    fn merge(&mut self, other: &Self) {
        self.spans_dropped += other.spans_dropped;
        for (total, count) in self.dropped.iter_mut().zip(other.dropped) {
            *total += count;
        }
        for (total, count) in self.malformed.iter_mut().zip(other.malformed) {
            *total += count;
        }
    }
}

impl NormalizeObserver for ReasonCounts {
    fn malformed(&mut self, reason: MalformedReason) {
        self.malformed[malformed_index(reason)] += 1;
    }
}

/// Counts accumulated over one telemetry window, keyed by tracer tags.
pub(super) struct NormalizerWindow {
    started: Instant,
    counts: FastHashMap<TracerTags, ReasonCounts>,
    hostname: Option<MetaString>,
}

impl Default for NormalizerWindow {
    fn default() -> Self {
        Self::new(None)
    }
}

impl NormalizerWindow {
    pub(super) fn new(hostname: Option<MetaString>) -> Self {
        Self {
            started: Instant::now(),
            counts: FastHashMap::default(),
            hostname,
        }
    }

    /// Adds one trace's counts under the tags of its payload.
    pub(super) fn record(&mut self, payload: &PayloadFields, counts: &ReasonCounts) {
        if counts.is_empty() {
            return;
        }
        let mut tags = TracerTags::from_payload(payload);
        if self.counts.len() >= MAX_TAG_KEYS && !self.counts.contains_key(&tags) {
            tags = TracerTags::default();
        }
        self.counts.entry(tags).or_default().merge(counts);
    }

    /// Reports every non-zero count as a rate over the window, as DogStatsD flushes the trace-agent's counts, then
    /// resets the window.
    pub(super) fn take_window_events(&mut self) -> Vec<Event> {
        self.take_window_events_at(get_unix_timestamp())
    }

    fn take_window_events_at(&mut self, timestamp: u64) -> Vec<Event> {
        let interval = telemetry_window_interval(self.started, WINDOW);
        self.started = Instant::now();
        let mut events = Vec::new();
        for (tags, counts) in self.counts.drain() {
            if counts.spans_dropped > 0 {
                events.push(counter_event(
                    TraceAgentMetric::RECEIVER_SPANS_DROPPED,
                    self.hostname.clone(),
                    tags.tag_set(None),
                    timestamp,
                    counts.spans_dropped,
                    interval,
                ));
            }
            for reason in DropReason::ALL {
                let count = counts.dropped[drop_index(reason)];
                if count > 0 {
                    events.push(counter_event(
                        TraceAgentMetric::NORMALIZER_TRACES_DROPPED,
                        self.hostname.clone(),
                        tags.tag_set(Some(("reason", reason.as_str()))),
                        timestamp,
                        count,
                        interval,
                    ));
                }
            }
            for reason in MalformedReason::ALL {
                let count = counts.malformed[malformed_index(reason)];
                if count > 0 {
                    events.push(counter_event(
                        TraceAgentMetric::NORMALIZER_SPANS_MALFORMED,
                        self.hostname.clone(),
                        tags.tag_set(Some(("reason", reason.as_str()))),
                        timestamp,
                        count,
                        interval,
                    ));
                }
            }
        }
        events
    }
}

fn counter_event(
    metric: TraceAgentMetric, hostname: Option<MetaString>, tags: TagSet, timestamp: u64, count: u64,
    interval: Duration,
) -> Event {
    Event::Metric(Metric::from_parts(
        metric.context(tags, hostname),
        MetricValues::rate((timestamp, count as f64), interval),
        MetricMetadata::default(),
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use saluki_core::data_model::event::trace::ReceiverMetadata;

    use super::*;
    use crate::common::traces::metrics::version_tag;

    const TS: u64 = 1_700_000_000;
    const HOST: &str = "normalizer-host";

    /// Returns whether `events` holds the counter, under `tags` and the `source:adp` and `version` tags.
    fn has_counter(events: &[Event], metric_name: TraceAgentMetric, tags: &[&str], value: f64) -> bool {
        let version = version_tag();
        let tags = tags
            .iter()
            .copied()
            .chain(["source:adp", version.as_str()])
            .collect::<Vec<_>>();
        events.iter().any(|event| {
            let Some(metric) = event.try_as_metric() else {
                return false;
            };
            metric.context().name() == metric_name.name()
                && metric.context().host() == Some(HOST)
                && metric.context().tags().len() == tags.len()
                && tags.iter().all(|tag| metric.context().tags().has_tag(tag))
                && *metric.values() == MetricValues::rate((TS, value), WINDOW)
        })
    }

    #[test]
    fn reason_indices_are_distinct() {
        // `ReasonCounts` holds one count for each reason, so each reason needs its own index.
        let mut dropped: Vec<_> = DropReason::ALL.into_iter().map(drop_index).collect();
        dropped.sort_unstable();
        assert_eq!(dropped, (0..DropReason::ALL.len()).collect::<Vec<_>>());
        let mut malformed: Vec<_> = MalformedReason::ALL.into_iter().map(malformed_index).collect();
        malformed.sort_unstable();
        assert_eq!(malformed, (0..MalformedReason::ALL.len()).collect::<Vec<_>>());
    }

    #[test]
    fn window_reports_non_zero_counts_with_tracer_tags() {
        let payload = PayloadFields {
            // The body's language and tracer version don't tag the counts: the request headers do.
            language_name: MetaString::from("body-lang"),
            tracer_version: MetaString::from("body-version"),
            receiver: Some(Arc::new(ReceiverMetadata {
                lang: MetaString::from("python"),
                tracer_version: MetaString::from("2.0.0"),
                service: MetaString::from("checkout"),
                interpreter: MetaString::from("CPython"),
                endpoint_version: MetaString::from("v0.4"),
                connection_type: MetaString::from("uds"),
                ..ReceiverMetadata::new()
            })),
            ..PayloadFields::default()
        };
        let mut counts = ReasonCounts::default();
        counts.drop(DropReason::TraceIdZero, 3);
        counts.malformed(MalformedReason::ServiceEmpty);
        counts.malformed(MalformedReason::ServiceEmpty);

        let mut window = NormalizerWindow::new(Some(MetaString::from_static(HOST)));
        window.record(&payload, &counts);
        window.record(&payload, &ReasonCounts::default());
        let events = window.take_window_events_at(TS);

        assert_eq!(events.len(), 3, "{events:?}");
        assert!(has_counter(
            &events,
            TraceAgentMetric::RECEIVER_SPANS_DROPPED,
            &[
                "lang:python",
                "interpreter:CPython",
                "tracer_version:2.0.0",
                "endpoint_version:v0.4",
                "connection_type:uds",
                "service:checkout",
            ],
            3.0
        ));
        assert!(has_counter(
            &events,
            TraceAgentMetric::NORMALIZER_TRACES_DROPPED,
            &[
                "lang:python",
                "interpreter:CPython",
                "tracer_version:2.0.0",
                "endpoint_version:v0.4",
                "connection_type:uds",
                "service:checkout",
                "reason:trace_id_zero"
            ],
            1.0
        ));
        assert!(has_counter(
            &events,
            TraceAgentMetric::NORMALIZER_SPANS_MALFORMED,
            &[
                "lang:python",
                "interpreter:CPython",
                "tracer_version:2.0.0",
                "endpoint_version:v0.4",
                "connection_type:uds",
                "service:checkout",
                "reason:service_empty"
            ],
            2.0
        ));
        assert!(window.take_window_events().is_empty(), "the window resets");
    }

    #[test]
    fn counts_are_rates_over_the_measured_window() {
        let mut counts = ReasonCounts::default();
        counts.drop(DropReason::SpanIdZero, 1);
        // As when a slow dispatch delays the window's report.
        let mut window = NormalizerWindow {
            started: Instant::now() - Duration::from_millis(13_400),
            ..NormalizerWindow::default()
        };
        window.record(&PayloadFields::default(), &counts);

        let events = window.take_window_events_at(TS);
        assert_eq!(
            *events[0].try_as_metric().unwrap().values(),
            MetricValues::rate((TS, 1.0), Duration::from_secs(13))
        );
    }

    #[test]
    fn window_overflow_counts_untagged() {
        let mut counts = ReasonCounts::default();
        counts.malformed(MalformedReason::ResourceEmpty);

        let mut window = NormalizerWindow::default();
        for i in 0..=MAX_TAG_KEYS {
            let payload = PayloadFields {
                receiver: Some(Arc::new(ReceiverMetadata {
                    tracer_version: MetaString::from(i.to_string()),
                    ..ReceiverMetadata::new()
                })),
                ..PayloadFields::default()
            };
            window.record(&payload, &counts);
        }
        assert_eq!(window.counts.len(), MAX_TAG_KEYS + 1);
        assert_eq!(window.counts.get(&TracerTags::default()), Some(&counts));
    }
}
