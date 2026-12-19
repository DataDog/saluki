use async_trait::async_trait;
use saluki_core::accounting::{MemoryBounds, MemoryBoundsBuilder};
use saluki_core::{
    components::{transforms::*, BuildContext},
    data_model::{event::metric::Metric, tags::Tag},
    topology::EventsBuffer,
};
use saluki_error::GenericError;

/// Metric prefix tags synchronous transform.
///
/// Adds a list of tags to every metric whose name starts with one of a list of prefixes. The transform appends the
/// tags after the tags that the metric has, and skips a tag that the metric already has with the same name and value.
/// A metric with any other name stays as it is.
pub struct MetricPrefixTagsConfiguration {
    prefixes: Vec<String>,
    tags: Vec<String>,
}

impl MetricPrefixTagsConfiguration {
    /// Creates a `MetricPrefixTagsConfiguration` that adds `tags` to every metric whose name starts with one of
    /// `prefixes`.
    ///
    /// Each tag has the `name:value` form, or is a bare name.
    pub fn new(prefixes: Vec<String>, tags: Vec<String>) -> Self {
        Self { prefixes, tags }
    }
}

#[async_trait]
impl SynchronousTransformBuilder for MetricPrefixTagsConfiguration {
    async fn build(&self, _context: BuildContext) -> Result<Box<dyn SynchronousTransform + Send>, GenericError> {
        Ok(Box::new(MetricPrefixTags::new(&self.prefixes, &self.tags)))
    }
}

impl MemoryBounds for MetricPrefixTagsConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        // Capture the size of the heap allocation when the component is built.
        builder
            .minimum()
            .with_single_value::<MetricPrefixTags>("component struct");
    }
}

struct MetricPrefixTags {
    prefixes: Vec<String>,
    tags: Vec<Tag>,
}

impl MetricPrefixTags {
    fn new(prefixes: &[String], tags: &[String]) -> Self {
        Self {
            prefixes: prefixes.to_vec(),
            tags: tags.iter().map(|tag| Tag::from(tag.as_str())).collect(),
        }
    }

    fn tag_metric(&self, metric: &mut Metric) {
        let name = metric.context().name();
        if !self.prefixes.iter().any(|prefix| name.starts_with(prefix.as_str())) {
            return;
        }

        metric.context_mut().mutate_tags(|tags| {
            for tag in &self.tags {
                tags.insert_tag(tag.clone());
            }
        });
    }
}

impl SynchronousTransform for MetricPrefixTags {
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

    use super::MetricPrefixTags;

    fn transform_metric(name: &'static str, tags: &[&'static str], host: Option<&'static str>) -> Metric {
        let context = Context::from_static_parts(name, tags).with_host(host.map(MetaString::from_static));
        let mut events = EventsBuffer::default();
        assert!(events.try_push(Event::Metric(Metric::gauge(context, 2.0))).is_none());

        let prefixes = ["app.", "copy.app."].map(String::from);
        let tags = ["source:test", "version:1.2.3"].map(String::from);
        MetricPrefixTags::new(&prefixes, &tags).transform_buffer(&mut events);

        events
            .into_iter()
            .next()
            .and_then(Event::try_into_metric)
            .expect("metric event")
    }

    #[test]
    fn transform_tags_only_the_metrics_with_a_configured_prefix() {
        // The expected tags keep the existing tags first. The transform adds every configured tag, even when the
        // metric has a tag with the same name and another value, and never adds a tag twice.
        let cases = [
            (
                "metric with the first prefix",
                "app.receiver.trace",
                vec!["lang:go", "env:prod"],
                vec!["lang:go", "env:prod", "source:test", "version:1.2.3"],
            ),
            (
                "metric with the first prefix and without tags",
                "app.sampler.seen",
                vec![],
                vec!["source:test", "version:1.2.3"],
            ),
            (
                "metric with the second prefix",
                "copy.app.receiver.serve_traces_ms",
                vec!["success:true"],
                vec!["success:true", "source:test", "version:1.2.3"],
            ),
            (
                "metric with a version tag",
                "app.receiver.error",
                vec!["error:format-error", "version:v0.4"],
                vec!["error:format-error", "version:v0.4", "source:test", "version:1.2.3"],
            ),
            (
                "metric with a duplicate tag",
                "app.receiver.trace",
                vec!["source:test", "lang:go"],
                vec!["source:test", "lang:go", "version:1.2.3"],
            ),
            ("other metric", "other.running", vec!["env:prod"], vec!["env:prod"]),
            (
                "metric with a prefix without its dot",
                "appx.receiver.trace",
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
