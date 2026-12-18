use async_trait::async_trait;
use saluki_core::accounting::{MemoryBounds, MemoryBoundsBuilder};
use saluki_core::{
    components::{transforms::*, BuildContext},
    data_model::{event::metric::Metric, tags::Tag},
    topology::EventsBuffer,
};
use saluki_error::GenericError;

/// Name prefix of the metrics that the trace components emit under the trace-agent's names.
const TRACE_AGENT_METRIC_PREFIX: &str = "datadog.trace_agent.";

/// Trace metrics tags synchronous transform.
///
/// Adds the `source:adp` and `version` tags to the metrics that carry the trace-agent's names, so that they stay
/// apart from the series of the Datadog Agent's own trace-agent. The `version` tag holds the ADP version, the value
/// that `datadog.agent.data_plane.running` carries. The transform keeps every other metric as it is.
///
/// Connect the telemetry outputs of the trace components to this transform before the metrics pipeline.
#[derive(Default)]
pub struct TraceMetricsTagsConfiguration;

#[async_trait]
impl SynchronousTransformBuilder for TraceMetricsTagsConfiguration {
    async fn build(&self, _context: BuildContext) -> Result<Box<dyn SynchronousTransform + Send>, GenericError> {
        Ok(Box::new(TraceMetricsTags::new(
            saluki_metadata::get_app_details().version().raw(),
        )))
    }
}

impl MemoryBounds for TraceMetricsTagsConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        // Capture the size of the heap allocation when the component is built.
        builder
            .minimum()
            .with_single_value::<TraceMetricsTags>("component struct");
    }
}

struct TraceMetricsTags {
    source_tag: Tag,
    version_tag: Tag,
}

impl TraceMetricsTags {
    fn new(version: &str) -> Self {
        Self {
            source_tag: Tag::from("source:adp"),
            version_tag: Tag::from(format!("version:{version}")),
        }
    }

    fn tag_metric(&self, metric: &mut Metric) {
        if !metric.context().name().starts_with(TRACE_AGENT_METRIC_PREFIX) {
            return;
        }

        metric.context_mut().mutate_tags(|tags| {
            tags.insert_tag(self.source_tag.clone());
            // The trace-agent's `receiver.error` metric already carries the endpoint version in a `version` tag, such
            // as `version:v0.4`. Keep that tag instead of adding a second `version` tag.
            if tags.get_single_tag("version").is_none() {
                tags.insert_tag(self.version_tag.clone());
            }
        });
    }
}

impl SynchronousTransform for TraceMetricsTags {
    fn transform_buffer(&mut self, event_buffer: &mut EventsBuffer) {
        for metric in event_buffer.events_mut::<Metric>() {
            self.tag_metric(metric);
        }
    }
}

#[cfg(test)]
mod tests {
    use saluki_core::{
        components::transforms::SynchronousTransform,
        data_model::event::{
            metric::{context::Context, Metric, MetricValues},
            Event,
        },
        topology::EventsBuffer,
    };
    use stringtheory::MetaString;

    use super::TraceMetricsTags;

    fn transform_metric(name: &'static str, tags: &[&'static str], host: Option<&'static str>) -> Metric {
        let context = Context::from_static_parts(name, tags).with_host(host.map(MetaString::from_static));
        let mut events = EventsBuffer::default();
        assert!(events.try_push(Event::Metric(Metric::gauge(context, 2.0))).is_none());

        TraceMetricsTags::new("1.2.3").transform_buffer(&mut events);

        events
            .into_iter()
            .next()
            .and_then(Event::try_into_metric)
            .expect("metric event")
    }

    #[test]
    fn transform_tags_only_the_trace_agent_metrics() {
        // The expected tags keep the existing tags first. A `version` tag that exists already stays alone.
        let cases = [
            (
                "trace-agent metric",
                "datadog.trace_agent.receiver.trace",
                vec!["lang:go", "env:prod"],
                vec!["lang:go", "env:prod", "source:adp", "version:1.2.3"],
            ),
            (
                "trace-agent metric without tags",
                "datadog.trace_agent.sampler.seen",
                vec![],
                vec!["source:adp", "version:1.2.3"],
            ),
            (
                "trace-agent metric with a version tag",
                "datadog.trace_agent.receiver.error",
                vec!["error:format-error", "version:v0.4"],
                vec!["error:format-error", "version:v0.4", "source:adp"],
            ),
            (
                "other metric",
                "datadog.agent.data_plane.running",
                vec!["env:prod"],
                vec!["env:prod"],
            ),
            (
                "metric with the prefix without its dot",
                "datadog.trace_agentx.receiver.trace",
                vec![],
                vec![],
            ),
        ];

        for (case, name, tags, expected) in cases {
            let metric = transform_metric(name, &tags, Some("host-a"));

            let actual: Vec<_> = metric.context().tags().into_iter().collect();
            assert_eq!(actual, expected, "{case}: tags");
            assert_eq!(metric.context().name(), name, "{case}: name");
            assert_eq!(metric.context().host(), Some("host-a"), "{case}: host");
            assert_eq!(metric.values(), &MetricValues::gauge(2.0), "{case}: value");
        }
    }
}
