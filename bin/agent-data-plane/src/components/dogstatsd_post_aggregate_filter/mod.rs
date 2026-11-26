//! DogStatsD post-aggregate metric filter transform.
//!
//! Drops post-aggregation scalar metrics whose generated histogram aggregate names match the metric filterlist.
use std::sync::LazyLock;

use async_trait::async_trait;
use saluki_common::sync::live::Live;
use saluki_components::destinations::DogStatsDClientTelemetryConfiguration;
use saluki_core::accounting::{MemoryBounds, MemoryBoundsBuilder};
use saluki_core::{
    components::{
        transforms::{Transform, TransformBuilder, TransformContext},
        BuildContext,
    },
    data_model::event::{metric::Metric, Event, EventType},
    observability::ComponentMetricsExt,
    topology::{EventsBuffer, OutputDefinition},
};
use saluki_error::GenericError;
use saluki_metrics::MetricsBuilder;
use saluki_transform_kernels::filterlist::PostAggregateFilterKernel;
use tokio::select;
use tracing::{debug, error};

use crate::components::dogstatsd_filterlist::MetricNameFilter;

mod telemetry;

use self::telemetry::Telemetry;

pub(crate) const CLIENT_TELEMETRY_OUTPUT: &str = "client_telemetry";

/// DogStatsD post-aggregate metric filter configuration.
///
/// This transform mirrors the Agent time-sampler metric filter for DogStatsD histogram aggregate series after the
/// aggregate transform has expanded histograms into scalar metrics.
pub struct DogStatsDPostAggregateFilterConfiguration {
    metric_filter: Live<MetricNameFilter>,
    histogram_aggregates: Vec<String>,
    histogram_percentiles: Vec<String>,
}

impl DogStatsDPostAggregateFilterConfiguration {
    /// Creates a new `DogStatsDPostAggregateFilterConfiguration`.
    ///
    /// Like the Agent, a percentile that isn't a number from `0.0` through `1.0` is skipped.
    pub fn new(
        metric_filter: Live<MetricNameFilter>, histogram_aggregates: &[String], histogram_percentiles: &[String],
    ) -> Self {
        Self {
            metric_filter,
            histogram_aggregates: histogram_aggregates.to_vec(),
            histogram_percentiles: histogram_percentiles.to_vec(),
        }
    }
}

#[async_trait]
impl TransformBuilder for DogStatsDPostAggregateFilterConfiguration {
    fn input_event_type(&self) -> EventType {
        EventType::Metric
    }

    fn outputs(&self) -> &[OutputDefinition<EventType>] {
        static OUTPUTS: LazyLock<[OutputDefinition<EventType>; 2]> = LazyLock::new(|| {
            [
                OutputDefinition::default_output(EventType::Metric),
                OutputDefinition::named_output(CLIENT_TELEMETRY_OUTPUT, EventType::Metric),
            ]
        });
        &*OUTPUTS
    }

    async fn build(&self, context: BuildContext) -> Result<Box<dyn Transform + Send>, GenericError> {
        let metrics_builder = MetricsBuilder::from_component_context(context.component_context());
        let kernel = PostAggregateFilterKernel::new(
            &self.metric_filter,
            &self.histogram_aggregates,
            &self.histogram_percentiles,
        );
        let filter = DogStatsDPostAggregateFilter {
            kernel,
            metric_filter: self.metric_filter.clone(),
            telemetry: Telemetry::new(&metrics_builder),
        };

        Ok(Box::new(filter))
    }
}

impl MemoryBounds for DogStatsDPostAggregateFilterConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder
            .minimum()
            .with_single_value::<DogStatsDPostAggregateFilter>("component struct");
    }
}

struct DogStatsDPostAggregateFilter {
    kernel: PostAggregateFilterKernel,
    metric_filter: Live<MetricNameFilter>,
    telemetry: Telemetry,
}

impl DogStatsDPostAggregateFilter {
    fn sync_matcher(&mut self) {
        self.kernel.update_filter(&self.metric_filter);
    }

    fn should_filter_metric(&self, metric: &Metric) -> bool {
        self.kernel.should_filter(metric)
    }

    fn transform_buffer(&self, buffer: &mut EventsBuffer) {
        if self.kernel.is_noop() {
            return;
        }

        buffer.retain_events::<Metric, _>(|metric| {
            let should_filter = self.should_filter_metric(metric);
            if should_filter {
                self.telemetry.increment_filtered_metrics();
            }

            !should_filter
        });
    }
}

#[async_trait]
impl Transform for DogStatsDPostAggregateFilter {
    async fn run(mut self: Box<Self>, mut context: TransformContext) -> Result<(), GenericError> {
        let mut health = context.take_health_handle();
        health.mark_ready();

        debug!("DogStatsD post-aggregate filter transform started.");

        let mirror_client_telemetry = context.dispatcher().is_named_output_connected(CLIENT_TELEMETRY_OUTPUT);
        let mut client_telemetry_buffer = context.dispatcher().event_buffer_manager();

        loop {
            select! {
                _ = health.live() => continue,
                maybe_events = context.events().next() => match maybe_events {
                    Some(mut events) => {
                        self.transform_buffer(&mut events);

                        // Mirror only the rates consumed by the telemetry destination, after applying the filter.
                        if mirror_client_telemetry {
                            for metric in events.events::<Metric>().filter(|metric| {
                                DogStatsDClientTelemetryConfiguration::accepts_metric(metric)
                            }) {
                                let full = client_telemetry_buffer.try_push(Event::Metric(metric.clone()));
                                assert!(full.is_none(), "a subset of the input buffer fits in one buffer");
                            }
                            if let Some(telemetry) = client_telemetry_buffer.consume() {
                                if let Err(e) = context.dispatcher().dispatch_named(CLIENT_TELEMETRY_OUTPUT, telemetry).await {
                                    error!(error = %e, "Failed to dispatch client telemetry events.");
                                }
                            }
                        }

                        if let Err(e) = context.dispatcher().dispatch(events).await {
                            error!(error = %e, "Failed to dispatch events.");
                        }
                    },
                    None => break,
                },
                metric_filter = self.metric_filter.changed() => {
                    self.sync_matcher();
                    debug!(?metric_filter, "Updated metric filter.");
                },
            }
        }

        debug!("DogStatsD post-aggregate filter transform stopped.");

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use metrics::set_default_local_recorder;
    use saluki_core::{
        components::test_util::{ComponentControl, Output, TestComponentDriver},
        data_model::event::{
            metric::{context::Context, Metric},
            Event,
        },
        topology::EventsBuffer,
    };
    use saluki_metrics::{test::TestRecorder, MetricsBuilder};

    use super::*;
    use crate::components::dogstatsd_post_aggregate_filter::telemetry::FILTERED_METRICS_METRIC;

    #[tokio::test]
    async fn mirrors_only_supported_rates_that_survive_the_post_aggregate_filter() {
        const SENT: &str = "datadog.dogstatsd.client.bytes_sent";
        const DROPPED: &str = "datadog.dogstatsd.client.bytes_dropped_queue";
        let rate = |name: &'static str| {
            let context = Context::from_static_parts(name, &["client:go", "client_transport:uds"]);
            Metric::rate(context, [(100, 7.0), (110, 3.0)], Duration::from_secs(10))
        };
        let input = [
            Metric::gauge(SENT, 1.0),
            rate(SENT),
            rate(DROPPED),
            rate("datadog.dogstatsd.client.bytes_unknown"),
            Metric::gauge("app.requests", 1.0),
        ];
        for blocked in [false, true] {
            let filter = MetricNameFilter {
                values: if blocked { vec![DROPPED.to_string()] } else { vec![] },
                match_prefix: true,
                prefix_rules: vec![],
            };
            let builder = DogStatsDPostAggregateFilterConfiguration::new(Live::new_fixed(filter), &[], &[]);
            let (control, mut outputs) = TestComponentDriver::transform(builder).await.unwrap();
            control.send_events(input.iter().cloned().map(Event::Metric)).await;
            control.shutdown().await.unwrap();

            let primary = outputs.default_output().collect_events().await;
            let telemetry = outputs.named_output(CLIENT_TELEMETRY_OUTPUT).collect_events().await;
            let into_metrics = |events: Vec<Event>| {
                events
                    .into_iter()
                    .map(|event| event.try_into_metric().expect("metric output"))
                    .collect::<Vec<_>>()
            };
            let mut expected_primary = input.to_vec();
            if blocked {
                expected_primary.remove(2);
            }
            let expected_telemetry = if blocked { &input[1..2] } else { &input[1..3] };
            assert_eq!(into_metrics(primary), expected_primary, "blocked: {blocked}");
            assert_eq!(into_metrics(telemetry), expected_telemetry, "blocked: {blocked}");
        }
    }

    fn filter_with(
        values: Vec<&str>, match_prefix: bool, histogram_aggregates: Vec<&str>, histogram_percentiles: Vec<&str>,
        telemetry: Telemetry,
    ) -> DogStatsDPostAggregateFilter {
        let histogram_aggregates = histogram_aggregates
            .into_iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let histogram_percentiles = histogram_percentiles
            .into_iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let metric_filter = MetricNameFilter {
            values: values.into_iter().map(ToString::to_string).collect(),
            match_prefix,
            prefix_rules: Vec::new(),
        };

        let kernel = PostAggregateFilterKernel::new(&metric_filter, &histogram_aggregates, &histogram_percentiles);
        DogStatsDPostAggregateFilter {
            kernel,
            metric_filter: Live::new_fixed(metric_filter),
            telemetry,
        }
    }

    fn noop_filter(values: Vec<&str>, match_prefix: bool) -> DogStatsDPostAggregateFilter {
        filter_with(
            values,
            match_prefix,
            vec!["max", "median", "avg", "count"],
            vec!["0.95"],
            Telemetry::noop(),
        )
    }

    fn filter_metric_names(filter: &DogStatsDPostAggregateFilter, metrics: Vec<Metric>) -> Vec<String> {
        let mut buffer = EventsBuffer::default();
        for metric in metrics {
            assert!(buffer.try_push(Event::Metric(metric)).is_none());
        }

        filter.transform_buffer(&mut buffer);

        let mut names = buffer
            .into_iter()
            .map(|event| event.try_into_metric().unwrap().context().name().to_string())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    // Mirrors Datadog Agent time-sampler filtering of generated histogram series:
    // https://github.com/DataDog/datadog-agent/blob/12213fe95538f47d98d73bd945a87b3e24189285/pkg/aggregator/time_sampler_test.go#L546
    #[test]
    fn exact_match_filters_only_configured_histogram_aggregate_names() {
        let filter = noop_filter(vec!["request.duration.max"], false);

        let names = filter_metric_names(
            &filter,
            vec![
                Metric::gauge("request.duration.max", 1.0),
                Metric::gauge("request.duration.avg", 1.0),
                Metric::gauge("request.duration", 1.0),
            ],
        );

        assert_eq!(names, vec!["request.duration", "request.duration.avg"]);
    }

    // Mirrors Datadog Agent histogram-specific filterlist derivation:
    // https://github.com/DataDog/datadog-agent/blob/12213fe95538f47d98d73bd945a87b3e24189285/comp/filterlist/impl/filterlist_test.go#L19
    #[test]
    fn prefix_match_keeps_global_prefix_behavior() {
        let filter = noop_filter(vec!["request.duration", "db.query.max"], true);

        let names = filter_metric_names(
            &filter,
            vec![
                Metric::gauge("request.duration.max", 1.0),
                Metric::gauge("db.query.max", 1.0),
                Metric::gauge("db.query.max.extra", 1.0),
            ],
        );

        assert!(names.is_empty());
    }

    // Mirrors Datadog Agent histogram-specific filterlist derivation:
    // https://github.com/DataDog/datadog-agent/blob/12213fe95538f47d98d73bd945a87b3e24189285/comp/filterlist/impl/filterlist_test.go#L19
    #[test]
    fn prefix_rules_apply_to_histogram_outputs_with_global_exceptions() {
        let metric_filter = MetricNameFilter {
            values: Vec::new(),
            match_prefix: false,
            prefix_rules: vec![crate::components::dogstatsd_filterlist::MetricPrefixRule {
                prefix: "requests.".to_string(),
                except_prefix: vec!["requests.keep.".to_string()],
                except_exact: vec!["requests.exact.keep.avg".to_string()],
            }],
        };

        let kernel = PostAggregateFilterKernel::new(&metric_filter, &["avg".to_string()], &[]);
        let filter = DogStatsDPostAggregateFilter {
            kernel,
            metric_filter: Live::new_fixed(metric_filter),
            telemetry: Telemetry::noop(),
        };

        let names = filter_metric_names(
            &filter,
            vec![
                Metric::gauge("requests.db.avg", 1.0),
                Metric::gauge("requests.keep.db.avg", 1.0),
                Metric::gauge("requests.exact.keep.avg", 1.0),
            ],
        );

        assert_eq!(names, vec!["requests.exact.keep.avg", "requests.keep.db.avg"]);
    }

    #[test]
    fn non_histogram_filterlist_entries_are_ignored() {
        let filter = noop_filter(vec!["custom.metric"], false);

        let names = filter_metric_names(
            &filter,
            vec![
                Metric::gauge("custom.metric", 1.0),
                Metric::gauge("custom.metric.max", 1.0),
            ],
        );

        assert_eq!(names, vec!["custom.metric", "custom.metric.max"]);
    }

    // Mirrors Datadog Agent histogram-specific filterlist derivation:
    // https://github.com/DataDog/datadog-agent/blob/12213fe95538f47d98d73bd945a87b3e24189285/comp/filterlist/impl/filterlist_test.go#L19
    #[test]
    fn histogram_filter_subset_matches_agent_suffix_selection() {
        let filter = filter_with(
            vec![
                "foo",
                "bar",
                "baz",
                "foomax",
                "foo.avg",
                "foo.max",
                "foo.count",
                "baz.73percentile",
                "bar.50percentile",
                "bar.22percentile",
                "count",
            ],
            false,
            vec!["avg", "max", "median"],
            vec!["0.73", "0.22"],
            Telemetry::noop(),
        );

        assert!(filter.should_filter_metric(&Metric::gauge("foo.avg", 1.0)));
        assert!(filter.should_filter_metric(&Metric::gauge("foo.max", 1.0)));
        assert!(filter.should_filter_metric(&Metric::gauge("baz.73percentile", 1.0)));
        assert!(filter.should_filter_metric(&Metric::gauge("bar.22percentile", 1.0)));
        assert!(!filter.should_filter_metric(&Metric::gauge("foo.count", 1.0)));
        assert!(!filter.should_filter_metric(&Metric::gauge("bar.50percentile", 1.0)));
        assert!(!filter.should_filter_metric(&Metric::gauge("foomax", 1.0)));
    }

    // Mirrors Datadog Agent percentile suffix generation:
    // https://github.com/DataDog/datadog-agent/blob/12213fe95538f47d98d73bd945a87b3e24189285/pkg/metrics/histogram.go#L53
    #[test]
    fn filters_percentile_suffixes_like_aggregate_configuration() {
        let filter = filter_with(
            vec!["request.duration.95percentile", "request.duration.30percentile"],
            false,
            vec![],
            vec!["0.95", "0.299"],
            Telemetry::noop(),
        );

        let names = filter_metric_names(
            &filter,
            vec![
                Metric::gauge("request.duration.95percentile", 1.0),
                Metric::gauge("request.duration.30percentile", 1.0),
                Metric::gauge("request.duration.29percentile", 1.0),
            ],
        );

        assert_eq!(names, vec!["request.duration.29percentile"]);
    }

    #[test]
    fn invalid_percentiles_are_skipped() {
        // Like the Agent's `ParsePercentiles`, a value that isn't a number, or a number outside [0.0, 1.0], is skipped
        // and the valid percentiles around it still apply. Aggregates are kept as configured.
        let to_strings = |values: &[&str]| values.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let suffixes = saluki_transform_kernels::filterlist::HistogramSuffixes::new(
            &to_strings(&["max", "p99"]),
            &to_strings(&["abc", "0.95", "1.1", "-0.1"]),
        );

        let values = suffixes.values().iter().map(|v| v.as_ref()).collect::<Vec<&str>>();
        assert_eq!(values, ["max", "p99", "95percentile"]);
    }

    // Mirrors Datadog Agent time-sampler filtering, which filters series while keeping sketches:
    // https://github.com/DataDog/datadog-agent/blob/12213fe95538f47d98d73bd945a87b3e24189285/pkg/aggregator/time_sampler_test.go#L546
    #[test]
    fn sketch_metrics_are_not_filtered() {
        let filter = noop_filter(
            vec![
                "distribution.duration.max",
                "histogram.duration.max",
                "gauge.duration.max",
            ],
            false,
        );

        let names = filter_metric_names(
            &filter,
            vec![
                Metric::distribution("distribution.duration.max", [1.0, 2.0, 3.0]),
                Metric::histogram("histogram.duration.max", [1.0, 2.0, 3.0]),
                Metric::gauge("gauge.duration.max", 1.0),
            ],
        );

        assert_eq!(names, vec!["distribution.duration.max", "histogram.duration.max"]);
    }

    // Mirrors Datadog Agent runtime metric filterlist update behavior:
    // https://github.com/DataDog/datadog-agent/blob/12213fe95538f47d98d73bd945a87b3e24189285/pkg/aggregator/demultiplexer_agent_test.go#L390
    #[tokio::test]
    async fn typed_live_updates_rebuild_the_effective_matcher() {
        /// Sends one gauge for each histogram aggregate the test filters, and returns the names of those kept, sorted.
        async fn kept_probes(
            control: &ComponentControl<EventsBuffer>, output: &mut Output<EventsBuffer>,
        ) -> Vec<String> {
            control
                .send_events(
                    ["request.duration.max", "request.duration.avg"]
                        .map(|name| Event::Metric(Metric::gauge(name, 1.0))),
                )
                .await;
            let buffer = output
                .next()
                .await
                .expect("the transform should dispatch what it keeps");
            let mut kept = buffer
                .into_iter()
                .filter_map(Event::try_into_metric)
                .map(|metric| metric.context().name().to_string())
                .collect::<Vec<_>>();
            kept.sort();
            kept
        }

        let (mut publisher, source) = saluki_common::sync::live::channel(MetricNameFilter {
            values: vec!["request.duration.max".to_string()],
            match_prefix: false,
            prefix_rules: Vec::new(),
        });
        let metric_filter = source.live(|filter| filter);
        let aggregates = ["max", "median", "avg", "count"].map(String::from);
        let builder = DogStatsDPostAggregateFilterConfiguration::new(metric_filter, &aggregates, &["0.95".to_string()]);
        let (control, mut outputs) = TestComponentDriver::transform(builder)
            .await
            .expect("post-aggregate filter should build");
        let output = outputs.default_output();

        assert_eq!(kept_probes(&control, output).await, ["request.duration.avg"]);

        publisher.publish(MetricNameFilter {
            values: vec!["request.duration.avg".to_string()],
            match_prefix: false,
            prefix_rules: Vec::new(),
        });

        // Nothing counts updates, so keep probing until the transform has applied this one.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match kept_probes(&control, output).await.as_slice() {
                    [kept] if kept == "request.duration.max" => break,
                    [kept] if kept == "request.duration.avg" => tokio::time::sleep(Duration::from_millis(5)).await,
                    other => panic!("exactly one of the probes should be filtered, got {other:?}"),
                }
            }
        })
        .await
        .expect("timed out waiting for the typed metric filter update to apply");

        control
            .shutdown()
            .await
            .expect("post-aggregate filter run should succeed");
    }

    // Mirrors Datadog Agent filtered-metrics telemetry increment in the time sampler:
    // https://github.com/DataDog/datadog-agent/blob/12213fe95538f47d98d73bd945a87b3e24189285/pkg/aggregator/time_sampler.go#L201
    #[test]
    fn telemetry_counts_filtered_metrics() {
        let recorder = TestRecorder::default();
        let _local = set_default_local_recorder(&recorder);

        let telemetry = Telemetry::new(&MetricsBuilder::default());
        let filter = filter_with(
            vec!["request.duration.max", "request.duration.avg"],
            false,
            vec!["max", "avg"],
            vec![],
            telemetry,
        );

        let names = filter_metric_names(
            &filter,
            vec![
                Metric::gauge("request.duration.max", 1.0),
                Metric::gauge("request.duration.avg", 1.0),
                Metric::gauge(Context::from_static_parts("request.duration.count", &[]), 1.0),
            ],
        );

        assert_eq!(names, vec!["request.duration.count"]);
        assert_eq!(recorder.counter(FILTERED_METRICS_METRIC), Some(2));
    }
}
