use async_trait::async_trait;
use saluki_core::{
    accounting::{MemoryBounds, MemoryBoundsBuilder},
    components::{destinations::*, BuildContext, ComponentContext},
    data_model::{
        event::{
            metric::{Metric, MetricValues},
            EventType,
        },
        tags::BorrowedTag,
    },
};
use saluki_error::GenericError;
use saluki_metrics::{static_metrics, Counter};
use tokio::select;
use tracing::debug;

#[derive(Clone, Copy)]
struct ClientTelemetryTags {
    client: &'static str,
    client_transport: &'static str,
}

impl ClientTelemetryTags {
    fn from_metric(metric: &Metric) -> Self {
        let mut tags = Self {
            client: "unknown",
            client_transport: "unknown",
        };
        for tag in metric.context().tags() {
            match BorrowedTag::from(tag).name_and_value() {
                ("client", value) => tags.client = normalize_client_library(value),
                ("client_transport", value) => tags.client_transport = normalize_client_transport(value),
                _ => {}
            }
            if tags.client != "unknown" && tags.client_transport != "unknown" {
                break;
            }
        }
        tags
    }
}

pub(super) fn normalize_client_library(client: Option<&str>) -> &'static str {
    match client {
        Some("go") => "go",
        Some("py") => "py",
        Some("java") => "java",
        Some("ruby") => "ruby",
        Some("csharp") => "csharp",
        Some("php") => "php",
        Some("rust") => "rust",
        _ => "unknown",
    }
}

pub(super) fn normalize_client_transport(transport: Option<&str>) -> &'static str {
    match transport {
        Some("udp") => "udp",
        Some("uds") => "uds",
        Some("uds-stream") => "uds-stream",
        Some("uds-datagram") => "uds-datagram",
        Some("pipe") => "pipe",
        Some("namedpipe") => "namedpipe",
        Some("named_pipe") => "named_pipe",
        Some("custom") => "custom",
        Some("http") => "http",
        _ => "unknown",
    }
}

#[static_metrics(prefix = dogstatsd_client_telemetry, labels(component_id, component_type))]
#[derive(Clone)]
struct ClientTelemetryCounters {
    #[metric(mapped(client, client_transport))]
    bytes_sent: Counter,
    #[metric(mapped(client, client_transport))]
    bytes_dropped: Counter,
    #[metric(mapped(client, client_transport))]
    bytes_dropped_queue: Counter,
    #[metric(mapped(client, client_transport))]
    bytes_dropped_writer: Counter,
}

enum ClientTelemetryMetric {
    Sent,
    Dropped,
    DroppedQueue,
    DroppedWriter,
}

impl ClientTelemetryMetric {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "datadog.dogstatsd.client.bytes_sent" => Some(Self::Sent),
            "datadog.dogstatsd.client.bytes_dropped" => Some(Self::Dropped),
            "datadog.dogstatsd.client.bytes_dropped_queue" => Some(Self::DroppedQueue),
            "datadog.dogstatsd.client.bytes_dropped_writer" => Some(Self::DroppedWriter),
            _ => None,
        }
    }
}

/// Configuration for the DogStatsD client telemetry destination.
#[derive(Default)]
pub struct DogStatsDClientTelemetryConfiguration;

impl DogStatsDClientTelemetryConfiguration {
    /// Returns whether this destination consumes a rate metric with this exact name.
    pub fn accepts_metric(metric: &Metric) -> bool {
        matches!(metric.values(), MetricValues::Rate(..))
            && ClientTelemetryMetric::from_name(metric.context().name()).is_some()
    }
}

#[async_trait]
impl DestinationBuilder for DogStatsDClientTelemetryConfiguration {
    fn input_event_type(&self) -> EventType {
        EventType::Metric
    }

    async fn build(&self, context: BuildContext) -> Result<Box<dyn Destination + Send>, GenericError> {
        Ok(Box::new(DogStatsDClientTelemetry::new(context.component_context())))
    }
}

impl MemoryBounds for DogStatsDClientTelemetryConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder
            .minimum()
            .with_single_value::<DogStatsDClientTelemetry>("destination struct");
    }
}

/// Mirrors supported DogStatsD client telemetry metrics into ADP internal telemetry.
pub struct DogStatsDClientTelemetry {
    counters: ClientTelemetryCounters,
}

impl DogStatsDClientTelemetry {
    pub(super) fn new(component_context: &ComponentContext) -> Self {
        Self {
            counters: ClientTelemetryCounters::new(
                component_context.component_id(),
                component_context.component_type().as_str(),
            ),
        }
    }

    pub(super) fn record_metric(&self, metric: &Metric) {
        let MetricValues::Rate(values, _) = metric.values() else {
            return;
        };
        let Some(metric_kind) = ClientTelemetryMetric::from_name(metric.context().name()) else {
            return;
        };

        // Select the counter by client tags so separate contexts keep their client dimensions.
        let tags = ClientTelemetryTags::from_metric(metric);
        let counter = match metric_kind {
            ClientTelemetryMetric::Sent => self.counters.bytes_sent(tags.client, tags.client_transport),
            ClientTelemetryMetric::Dropped => self.counters.bytes_dropped(tags.client, tags.client_transport),
            ClientTelemetryMetric::DroppedQueue => {
                self.counters.bytes_dropped_queue(tags.client, tags.client_transport)
            }
            ClientTelemetryMetric::DroppedWriter => {
                self.counters.bytes_dropped_writer(tags.client, tags.client_transport)
            }
        };
        // A delayed aggregate flush can carry several closed buckets for one context. Add each bucket's byte count.
        for (_, value) in values {
            if value.is_finite() && value >= 0.0 && value.fract() == 0.0 && value <= u64::MAX as f64 {
                counter.increment(value as u64);
            }
        }
    }
}

#[async_trait]
impl Destination for DogStatsDClientTelemetry {
    async fn run(self: Box<Self>, mut context: DestinationContext) -> Result<(), GenericError> {
        let mut health = context.take_health_handle();
        health.mark_ready();
        debug!("DogStatsD client telemetry destination started.");

        loop {
            select! {
                _ = health.live() => continue,
                maybe_events = context.events().next() => match maybe_events {
                    Some(events) => {
                        for metric in events.into_events::<Metric>() {
                            self.record_metric(&metric);
                        }
                    },
                    None => break,
                },
            }
        }

        debug!("DogStatsD client telemetry destination stopped.");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use saluki_core::data_model::event::metric::{context::Context, Metric};

    use super::ClientTelemetryTags;

    #[test]
    fn bare_client_tags_overwrite_recognized_values() {
        let from_tags = |tags: &[&'static str]| {
            let context = Context::from_static_parts("datadog.dogstatsd.client.bytes_sent", tags);
            ClientTelemetryTags::from_metric(&Metric::rate(context, 1.0, Duration::from_secs(1)))
        };

        let recognized = from_tags(&["client:go", "client_transport:udp"]);
        assert_eq!((recognized.client, recognized.client_transport), ("go", "udp"));

        let overwritten = from_tags(&["client:go", "client", "client_transport:udp", "client_transport"]);
        assert_eq!(
            (overwritten.client, overwritten.client_transport),
            ("unknown", "unknown")
        );
    }
}
