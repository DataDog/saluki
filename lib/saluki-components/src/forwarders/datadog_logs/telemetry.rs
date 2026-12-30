//! Telemetry of the logs forwarder.

use metrics::Counter;
use saluki_metrics::MetricsBuilder;

/// Telemetry of the logs forwarder.
///
/// The destinations share these counters, and each destination counts its own copy of a payload. So a log that goes to
/// two destinations counts twice, as in the Agent's [`LogsSent`][logs_sent].
///
/// [logs_sent]: https://github.com/DataDog/datadog-agent/blob/3869c55a0f41f23837c6d28db24c8389a285d2be/comp/logs-library/client/http/destination.go#L380
#[derive(Clone)]
pub(super) struct LogsForwarderTelemetry {
    /// Logs in payloads that the intake accepted.
    events_sent: Counter,

    /// Bytes of the payloads that the intake accepted.
    bytes_sent: Counter,

    /// Logs in payloads that the intake rejected for good.
    events_dropped_rejected: Counter,

    /// Logs in payloads that failed in a destination that doesn't retry.
    events_dropped_failed: Counter,

    /// Logs in payloads that a reliable destination lost because its queue was full.
    events_dropped_queue_reliable: Counter,

    /// Logs in payloads that an unreliable destination lost because its queue was full.
    events_dropped_queue_unreliable: Counter,

    /// Attempts that failed, retried or not.
    failed_attempts: Counter,

    /// Attempts that waited for a backoff first.
    ///
    /// The name differs from the `network_http_requests_retries_total` of the shared forwarder: the status of the
    /// shared forwarder reports those as transactions, and the Agent doesn't count logs requests as transactions.
    retries: Counter,
}

impl LogsForwarderTelemetry {
    /// Registers the telemetry of the logs forwarder.
    pub(super) fn from_builder(builder: &MetricsBuilder) -> Self {
        let queue_full = |reliable| {
            builder.register_counter_with_tags(
                "component_events_dropped_total",
                ["intentional:true", "drop_reason:queue_limit", reliable],
            )
        };
        Self {
            events_sent: builder.register_counter("component_events_sent_total"),
            bytes_sent: builder.register_counter("component_bytes_sent_total"),
            events_dropped_rejected: builder.register_counter_with_tags(
                "component_events_dropped_total",
                ["intentional:false", "drop_reason:http_rejected"],
            ),
            events_dropped_failed: builder.register_counter_with_tags(
                "component_events_dropped_total",
                ["intentional:false", "drop_reason:http_failure"],
            ),
            events_dropped_queue_reliable: queue_full("reliable:true"),
            events_dropped_queue_unreliable: queue_full("reliable:false"),
            failed_attempts: builder.register_counter_with_tags("component_errors_total", ["error_type:http_send"]),
            retries: builder.register_counter("logs_forwarder_retries_total"),
        }
    }

    /// Tracks a payload that the intake accepted.
    pub(super) fn track_sent(&self, events: usize, bytes: usize) {
        self.events_sent.increment(events as u64);
        self.bytes_sent.increment(bytes as u64);
    }

    /// Tracks a payload that the intake rejected for good.
    pub(super) fn track_rejected(&self, events: usize) {
        self.events_dropped_rejected.increment(events as u64);
    }

    /// Tracks a payload that failed in a destination that doesn't retry.
    pub(super) fn track_not_retried(&self, events: usize) {
        self.events_dropped_failed.increment(events as u64);
    }

    /// Tracks a payload that a destination lost because its queue was full.
    pub(super) fn track_queue_full(&self, events: usize, reliable: bool) {
        let dropped = if reliable {
            &self.events_dropped_queue_reliable
        } else {
            &self.events_dropped_queue_unreliable
        };
        dropped.increment(events as u64);
    }

    /// Tracks an attempt that failed.
    pub(super) fn track_failed_attempt(&self) {
        self.failed_attempts.increment(1);
    }

    /// Tracks an attempt that waited for a backoff.
    pub(super) fn track_retry(&self) {
        self.retries.increment(1);
    }
}
