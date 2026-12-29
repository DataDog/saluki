//! Applies global tags to trace chunks and spans.
//!
//! The trace-agent writes the origin to the chunk and adds all other tags to every span before sanitizing it.
//! See <https://github.com/DataDog/datadog-agent/blob/8c16757707054a5c6611510798a0588aba1b6723/pkg/trace/agent/agent.go#L580-L598>.

use std::sync::Arc;

use async_trait::async_trait;
use saluki_core::{
    accounting::{MemoryBounds, MemoryBoundsBuilder},
    components::{
        transforms::{SynchronousTransform, SynchronousTransformBuilder},
        BuildContext,
    },
    data_model::event::trace::{AttributeValue, Trace},
    topology::EventsBuffer,
};
use saluki_error::GenericError;
use stringtheory::MetaString;

use crate::common::datadog::TAG_ORIGIN;

/// Configuration for the global tags transform.
pub struct TraceGlobalTagsConfiguration(TraceGlobalTags);

impl TraceGlobalTagsConfiguration {
    /// Creates a transform configuration from the given tags.
    ///
    /// `_dd.origin` sets the chunk origin. Other tags overwrite attributes of the same name on every span.
    pub fn new(tags: impl IntoIterator<Item = (String, String)>) -> Self {
        let shared = |s: String| MetaString::try_inline(&s).unwrap_or_else(|| Arc::<str>::from(s).into());
        let mut transform = TraceGlobalTags {
            origin: None,
            span_tags: Vec::new(),
        };
        for (key, value) in tags {
            if key == TAG_ORIGIN {
                transform.origin = Some(shared(value));
            } else {
                transform.span_tags.push((shared(key), shared(value)));
            }
        }
        Self(transform)
    }
}

#[async_trait]
impl SynchronousTransformBuilder for TraceGlobalTagsConfiguration {
    async fn build(&self, _context: BuildContext) -> Result<Box<dyn SynchronousTransform + Send>, GenericError> {
        Ok(Box::new(self.0.clone()))
    }
}

impl MemoryBounds for TraceGlobalTagsConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder
            .minimum()
            .with_single_value::<TraceGlobalTags>("component struct")
            .with_array::<(MetaString, MetaString)>("span tags", self.0.span_tags.len());
    }
}

#[derive(Clone)]
struct TraceGlobalTags {
    origin: Option<MetaString>,
    span_tags: Vec<(MetaString, MetaString)>,
}

impl SynchronousTransform for TraceGlobalTags {
    fn transform_buffer(&mut self, buffer: &mut EventsBuffer) {
        if self.origin.is_none() && self.span_tags.is_empty() {
            return;
        }

        for trace in buffer.events_mut::<Trace>() {
            if let Some(origin) = &self.origin {
                trace.origin = origin.clone();
            }
            if !self.span_tags.is_empty() {
                for span in trace.spans_mut() {
                    for (key, value) in &self.span_tags {
                        span.attributes
                            .insert(key.clone(), AttributeValue::String(value.clone()));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use datadog_agent_apm::global_tags::{AAS_SITE_NAME, AAS_SITE_TYPE, ECS_MANAGED_INSTANCES_ORIGIN};
    use saluki_common::collections::FastHashMap;
    use saluki_core::{
        components::test_util::TestComponentDriver,
        data_model::event::{
            trace::{Span, SpanEvent, SpanLink, TraceIngestInfo},
            Event,
        },
    };

    use super::*;
    use crate::transforms::{ChainedConfiguration, ReplaceRule, TraceTagReplacerConfiguration};

    const OTLP: TraceIngestInfo = TraceIngestInfo::Otlp {
        receiver_sampling_rate: 1.0,
    };
    const SITE_NAME: &str = "production-application-site-name";

    fn trace(ingest: TraceIngestInfo) -> Trace {
        let mut root = Span::new("service", "root", "resource", "web", 1, 0, 0, 1, 0);
        let mut child = Span::new("service", "child", "resource", "web", 2, 1, 0, 1, 0);
        root.attributes
            .insert(AAS_SITE_NAME.into(), AttributeValue::String("incoming site".into()));
        child.attributes.insert(AAS_SITE_NAME.into(), AttributeValue::Int(1));
        let mut attrs = FastHashMap::default();
        attrs.insert(AAS_SITE_NAME.into(), AttributeValue::String("untouched".into()));
        let root = root
            .with_span_events(vec![SpanEvent::new(0, "event").with_attributes(attrs.clone())])
            .with_span_links(vec![SpanLink::new(3, 4).with_attributes(attrs.clone())]);
        let mut trace = Trace::new(vec![root, child], ingest);
        trace.attributes = Arc::new(attrs);
        trace
    }

    fn config(tags: &[(&str, &str)]) -> TraceGlobalTagsConfiguration {
        TraceGlobalTagsConfiguration::new(tags.iter().map(|&(key, value)| (key.to_owned(), value.to_owned())))
    }

    async fn apply(tags: &[(&str, &str)], traces: Vec<Trace>) -> Vec<Event> {
        let (control, mut output) = TestComponentDriver::synchronous_transform(config(tags)).await.unwrap();
        control.send_events(traces.into_iter().map(Event::Trace)).await;
        control.shutdown().await.unwrap();
        output.collect_events().await
    }

    #[tokio::test]
    async fn adds_global_tags_to_every_span_and_overwrites_existing_attributes() {
        let traces = vec![trace(TraceIngestInfo::Datadog), trace(OTLP)];
        let tags = [(AAS_SITE_NAME, SITE_NAME), (AAS_SITE_TYPE, "")];
        let actual = apply(&tags, traces.clone()).await;
        let expected: Vec<_> = traces
            .into_iter()
            .map(|mut trace| {
                for span in trace.spans_mut() {
                    for (key, value) in tags {
                        span.attributes.insert(key.into(), AttributeValue::String(value.into()));
                    }
                }
                Event::Trace(trace)
            })
            .collect();
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn sets_the_chunk_origin_without_changing_span_origins() {
        let mut native = trace(TraceIngestInfo::Datadog);
        native.origin = "rum".into();
        let mut otlp = trace(OTLP);
        otlp.spans_mut()[0]
            .attributes
            .insert(TAG_ORIGIN.into(), AttributeValue::String("synthetics-browser".into()));
        let traces = vec![native, otlp];
        let actual = apply(&[(TAG_ORIGIN, ECS_MANAGED_INSTANCES_ORIGIN)], traces.clone()).await;
        let expected: Vec<_> = traces
            .into_iter()
            .map(|mut trace| {
                trace.origin = ECS_MANAGED_INSTANCES_ORIGIN.into();
                Event::Trace(trace)
            })
            .collect();
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn an_empty_configuration_leaves_traces_unchanged() {
        let mut trace = trace(OTLP);
        trace.origin = "rum".into();
        assert_eq!(apply(&[], vec![trace.clone()]).await, [Event::Trace(trace)]);
    }

    #[tokio::test]
    async fn replacement_rewrites_global_span_tags_but_not_the_chunk_origin() {
        let tags = config(&[(AAS_SITE_NAME, SITE_NAME), (TAG_ORIGIN, ECS_MANAGED_INSTANCES_ORIGIN)]);
        let rules = [(AAS_SITE_NAME, SITE_NAME), (TAG_ORIGIN, ECS_MANAGED_INSTANCES_ORIGIN)]
            .into_iter()
            .map(|(name, pattern)| ReplaceRule {
                name: name.to_owned(),
                pattern: pattern.to_owned(),
                repl: "redacted".to_owned(),
            })
            .collect();
        let chain = ChainedConfiguration::default()
            .with_transform_builder("global_tags", tags)
            .with_transform_builder("replace_tags", TraceTagReplacerConfiguration::new(rules, false));
        let (control, mut outputs) = TestComponentDriver::transform(chain).await.unwrap();
        control.send_event(Event::Trace(trace(OTLP))).await;
        control.shutdown().await.unwrap();
        let events = outputs.default_output().collect_events().await;

        let [Event::Trace(trace)] = events.as_slice() else {
            panic!("expected one trace, got {events:?}");
        };
        assert_eq!(trace.origin.as_ref(), ECS_MANAGED_INSTANCES_ORIGIN);
        for span in trace.spans() {
            assert_eq!(
                span.attributes.get(AAS_SITE_NAME),
                Some(&AttributeValue::String("redacted".into()))
            );
        }
    }
}
